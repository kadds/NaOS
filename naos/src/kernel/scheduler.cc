#include "kernel/scheduler.hpp"
#include "freelibcxx/hash_map.hpp"
#include "kernel/cpu.hpp"
#include "kernel/irq.hpp"
#include "kernel/mm/new.hpp"
#include "kernel/preempt.hpp"
#include "kernel/schedulers/completely_fair.hpp"
#include "kernel/schedulers/round_robin.hpp"
#include "kernel/smp.hpp"
#include "kernel/timer.hpp"
#include "kernel/types.hpp"
#include "kernel/ucontext.hpp"

KLOG_MODULE(sched);
namespace task::scheduler
{

scheduler *real_time_schedulers;
scheduler *normal_schedulers;

void timer_tick(timeclock::microsecond_t) noexcept;

std::atomic_bool is_init = false;

task::thread_t *thread_to_reschedule;

std::atomic_bool reschedule_ready;
lock::spinlock_t reschedule_lock;
irq::registration *reschedule_registration;

irq::request_result reschedule_func(const irq::interrupt_info *, u64) noexcept
{
    reschedule_lock.lock();
    if (!reschedule_ready.load(std::memory_order_acquire))
    {
        task::thread_t *thd = thread_to_reschedule;
        thread_to_reschedule = nullptr;
        reschedule_ready.store(true, std::memory_order_release);
        if (thd != nullptr)
        {
            thd->scheduler->on_migrate(thd);
            thd->attributes &= ~(thread_attributes::on_migrate);
        }
    }
    reschedule_lock.unlock();
    return irq::request_result::ok;
}

bool reschedule_task_push(thread_t *task, u32 cpuid)
{
    if (task == nullptr || task == current() || task->state != thread_state::ready)
        return false;

    reschedule_lock.lock();
    if (!reschedule_ready.load(std::memory_order_acquire))
    {
        reschedule_lock.unlock();
        return false;
    }

    // KLOG_DEBUG("reschedule task cpu {} to cpu {}", task->cpuid, cpuid);
    thread_to_reschedule = task;
    task->attributes |= thread_attributes::on_migrate;
    reschedule_ready.store(false, std::memory_order_release);
    reschedule_lock.unlock();
    return true;
}

void cancel_reschedule(thread_t *task)
{
    reschedule_lock.lock();
    if (thread_to_reschedule == task)
    {
        thread_to_reschedule = nullptr;
        reschedule_ready.store(true, std::memory_order_release);
        task->attributes &= ~(thread_attributes::on_migrate);
    }
    reschedule_lock.unlock();
}

void init()
{
    if (cpu::current().is_bsp())
    {
        real_time_schedulers = memory::New<round_robin_scheduler>(memory::KernelCommonAllocatorV);
        normal_schedulers = memory::New<completely_fair_scheduler>(memory::KernelCommonAllocatorV);

        is_init = true;
        reschedule_ready = true;
        reschedule_registration = memory::New<irq::registration>(memory::KernelCommonAllocatorV);
        *reschedule_registration =
            irq::register_handler(irq::hard_vector::IPI_reschedule, irq::hard_handler::bind<&reschedule_func>());
    }
    (void)timer::schedule_after(5000, timer::timer_handler::bind<&timer_tick>());
}

void init_cpu()
{
    while (!is_init)
    {
        cpu_pause();
    }
    real_time_schedulers->init_cpu();
    normal_schedulers->init_cpu();
}

void add(thread_t *thread, scheduler_class scher)
{
    if (scher == scheduler_class::round_robin)
    {
        thread->scheduler = real_time_schedulers;
        thread->attributes |= thread_attributes::real_time;
    }
    else
    {
        thread->scheduler = normal_schedulers;
    }

    thread->scheduler->add(thread);
}

struct update_state_ipi_param
{
    thread_t *thread;
    thread_state state;
    bool wait_for_completion;
    std::atomic_uint32_t *wake_reference;
    std::atomic_bool completed{false};
    update_state_ipi_param(thread_t *thread, thread_state state, bool wait_for_completion,
                           std::atomic_uint32_t *wake_reference = nullptr)
        : thread(thread)
        , state(state)
        , wait_for_completion(wait_for_completion)
        , wake_reference(wake_reference)
    {
    }
};

void update_state_ipi(u64 data)
{
    update_state_ipi_param *p = reinterpret_cast<update_state_ipi_param *>(data);
    p->thread->scheduler->update_state(p->thread, p->state);
    // A wake-up must also make the CPU that owns the target reconsider its
    // current thread.  Merely inserting the target into the run queue leaves
    // the current thread running until the next scheduler tick, which turns
    // a same-CPU IPC round trip into a tick-sized delay.
    if (p->thread != current() && p->state == thread_state::ready)
        current()->attributes |= thread_attributes::need_schedule;
    if (p->wake_reference != nullptr)
        p->wake_reference->fetch_sub(1, std::memory_order_release);
    if (p->wait_for_completion)
        p->completed.store(true, std::memory_order_release);
    else
        memory::Delete<>(memory::KernelCommonAllocatorV, p);
}

void update_state(thread_t *thread, thread_state state)
{
    if (state == thread_state::ready)
        thread->wake_source_cpu.store(cpu::current().id(), std::memory_order_relaxed);
    if (thread->cpuid == cpu::current().id())
    {
        thread->scheduler->update_state(thread, state);
    }
    else
    {
        auto *param = memory::New<update_state_ipi_param>(memory::KernelCommonAllocatorV, thread, state, false);
        SMP::call_cpu(thread->cpuid, update_state_ipi, (u64)param);
    }
}

void update_state_async(thread_t *thread, thread_state state, std::atomic_uint32_t *wake_reference)
{
    if (state == thread_state::ready)
        thread->wake_source_cpu.store(cpu::current().id(), std::memory_order_relaxed);
    if (thread->cpuid == cpu::current().id())
    {
        thread->scheduler->update_state(thread, state);
        if (thread != current() && state == thread_state::ready)
            current()->attributes |= thread_attributes::need_schedule;
        if (wake_reference != nullptr)
            wake_reference->fetch_sub(1, std::memory_order_release);
        return;
    }

    auto *param =
        memory::New<update_state_ipi_param>(memory::KernelCommonAllocatorV, thread, state, false, wake_reference);
    if (param == nullptr)
    {
        update_state_sync(thread, state);
        if (wake_reference != nullptr)
            wake_reference->fetch_sub(1, std::memory_order_release);
        return;
    }
    SMP::call_cpu(thread->cpuid, update_state_ipi, (u64)param);
}

void update_state_sync(thread_t *thread, thread_state state)
{
    if (state == thread_state::ready)
        thread->wake_source_cpu.store(cpu::current().id(), std::memory_order_relaxed);
    if (thread->cpuid == cpu::current().id())
    {
        thread->scheduler->update_state(thread, state);
    }
    else
    {
        auto *param = memory::New<update_state_ipi_param>(memory::KernelCommonAllocatorV, thread, state, true);
        SMP::call_cpu(thread->cpuid, update_state_ipi, (u64)param);
        while (!param->completed.load(std::memory_order_acquire))
            cpu_pause();
        memory::Delete<>(memory::KernelCommonAllocatorV, param);
    }
}

struct remove_task__ipi_param
{
    thread_t *thread;
    remove_func func;
    u64 data;
    remove_task__ipi_param(thread_t *thread, remove_func func, u64 data)
        : thread(thread)
        , func(func)
        , data(data)
    {
    }
};

void remove_task_ipi(u64 data)
{
    remove_task__ipi_param *p = (remove_task__ipi_param *)data;
    remove(p->thread, p->func, p->data);
    memory::Delete<>(memory::KernelCommonAllocatorV, p);
}

void remove(thread_t *thread, remove_func func, u64 user_data)
{
    while (thread->attributes & thread_attributes::on_migrate)
        cpu_pause();

    if (thread->cpuid == cpu::current().id())
    {
        cpu::next_schedule_microtask_data_t data;
        data.data = user_data;
        data.func = func;
        // The queue belongs to this CPU. Interrupt exclusion is sufficient to
        // serialize it with scheduler::schedule(); taking a second spinlock
        // here can self-deadlock when a nested scheduling path observes the
        // same CPU queue.
        uctx::UninterruptibleController icu;
        icu.begin();
        thread->scheduler->update_state(thread, thread_state::stop);
        cpu::current().get_microtask_queue().push_back(data);
    }
    else
    {
        SMP::call_cpu(
            thread->cpuid, remove_task_ipi,
            (u64)memory::New<remove_task__ipi_param>(memory::KernelCommonAllocatorV, thread, func, user_data));
    }
}

void schedule()
{
    if (unlikely(!is_init))
        return;
    if (current() && !current()->preempt_data.preemptible())
    {
        KLOG_PANIC("schedule no preemptible.");
    }
    task::disable_preempt();

    const bool current_blocked = current() != nullptr && (current()->attributes & thread_attributes::block_to_stop);
    if (current_blocked)
    {
        // A blocking wait/exit has already removed the current normal task
        // from the runnable set. Let another normal task run before polling
        // real-time work; otherwise an always-runnable RT queue can starve
        // the task that is supposed to satisfy the wait.
        if (!normal_schedulers->schedule())
            real_time_schedulers->schedule();
    }
    else if (!real_time_schedulers->schedule())
    {
        normal_schedulers->schedule();
    }
    // This is a per-CPU queue.  No other CPU can access it, and interrupt
    // exclusion prevents an IPI/interrupt on this CPU from interleaving with
    // the queue mutation.
    uctx::UninterruptibleController icu;
    icu.begin();
    auto &cpu = cpu::current();
    auto &q = cpu.get_microtask_queue();
    while (!q.empty())
    {
        auto data = q.pop_back();
        icu.end();
        data.func(data.data);
        icu.begin();
    }
    icu.end();

    task::enable_preempt();
}

void timer_tick(timeclock::microsecond_t) noexcept
{
    // Automatic migration currently has to remain opt-in until the scheduler
    // can transfer a sleeping thread and its wait-queue ownership atomically.
    // Keeping runnable threads on their creation CPU preserves wakeup
    // locality and avoids losing a cross-CPU waiter during early boot.
    constexpr bool automatic_migration_enabled = false;
    (void)timer::schedule_after(5000, timer::timer_handler::bind<&timer_tick>());
    thread_t *thd = current();
    auto &load = cpu::current().edit_load_data();
    const auto now = timer::get_high_resolution_time();
    const auto delta = load.last_account_time == 0 ? 0 : now - load.last_account_time;
    load.last_account_time = now;
    auto &metrics = cpu::current().edit_metrics();
    const auto now_ns = timer::get_high_resolution_time_ns();
    const auto previous_account_ns = metrics.last_account_time_ns.exchange(now_ns, std::memory_order_relaxed);
    if (previous_account_ns != 0 && now_ns >= previous_account_ns)
    {
        const auto interval_ns = now_ns - previous_account_ns;
        const auto measured_irq_ns = metrics.pending_irq_time_ns.exchange(0, std::memory_order_relaxed);
        const auto irq_ns = measured_irq_ns < interval_ns ? measured_irq_ns : interval_ns;
        metrics.irq_time_ns.fetch_add(irq_ns, std::memory_order_relaxed);
        const auto non_irq_ns = interval_ns - irq_ns;
        if (thd == cpu::current().get_idle_task())
            metrics.idle_time_ns.fetch_add(non_irq_ns, std::memory_order_relaxed);
        else if (cpu::current().timer_was_kernel_space())
            metrics.kernel_time_ns.fetch_add(non_irq_ns, std::memory_order_relaxed);
        else
            metrics.user_time_ns.fetch_add(non_irq_ns, std::memory_order_relaxed);
        if (interval_ns != 0)
            metrics.accounted_time_intervals.fetch_add(1, std::memory_order_relaxed);
    }
    metrics.sample_time_ns.store(now_ns, std::memory_order_relaxed);
    if (delta != 0 && thd != nullptr && thd->process != nullptr &&
        (thd->process->attributes.load() & process_attributes::userspace) != 0)
    {
        if (cpu::current().timer_was_kernel_space())
            thd->statistics.sys_time += delta;
        else
            thd->statistics.user_time += delta;
    }

    uctx::UninterruptibleContext icu;

    if (thd->attributes & thread_attributes::real_time)
        real_time_schedulers->schedule_tick();
    else
    {
        if (real_time_schedulers->scheduleable_task_count() > 0)
        {
            thd->attributes |= thread_attributes::need_schedule;
        }
        normal_schedulers->schedule_tick();
    }

    if (!automatic_migration_enabled || !migrate_pre_check())
    {
        return;
    }

    u64 cpu_count = cpu::count();
    u64 min_fac = cpu::current().edit_load_data().recent_load_fac;
    u64 cur_id = cpu::current().id();
    cpu::cpu_data_t *targe_cpu = nullptr;
    for (u64 i = 0; i < cpu_count; i++)
    {
        if (cur_id == i)
            continue;
        auto &cpu = cpu::get(i);
        if (min_fac >= cpu.edit_load_data().recent_load_fac)
        {
            min_fac = cpu.edit_load_data().recent_load_fac;
            targe_cpu = &cpu;
        }
    }

    if (targe_cpu != nullptr && (cpu::current().edit_load_data().recent_load_fac - min_fac) > 100)
    {
        auto task = real_time_schedulers->get_migratable_task(targe_cpu->id());
        if (task != nullptr)
        {
            if (reschedule_task_push(task, targe_cpu->id()))
            {
                if (real_time_schedulers->commit_migrate(task))
                {
                    cpu::current().edit_metrics().migrations_out.fetch_add(1, std::memory_order_relaxed);
                    task->migrations_out.fetch_add(1, std::memory_order_relaxed);
                    if (task->state == thread_state::ready)
                        cpu::current().edit_metrics().runqueue_length.fetch_sub(1, std::memory_order_relaxed);
                    SMP::reschedule_cpu(targe_cpu->id());
                    return;
                }
                cancel_reschedule(task);
            }
        }

        task = normal_schedulers->get_migratable_task(targe_cpu->id());
        if (task != nullptr)
        {
            if (reschedule_task_push(task, targe_cpu->id()))
            {
                if (normal_schedulers->commit_migrate(task))
                {
                    cpu::current().edit_metrics().migrations_out.fetch_add(1, std::memory_order_relaxed);
                    task->migrations_out.fetch_add(1, std::memory_order_relaxed);
                    if (task->state == thread_state::ready)
                        cpu::current().edit_metrics().runqueue_length.fetch_sub(1, std::memory_order_relaxed);
                    SMP::reschedule_cpu(targe_cpu->id());
                }
                else
                    cancel_reschedule(task);
            }
        }
    }

    return;
}
// 10ms allow to reschedule
constexpr u64 load_calc_time_span = 10000;
constexpr u64 load_calc_times = 5;

bool migrate_pre_check()
{
    auto &cpu = cpu::current();
    auto &data = cpu.edit_load_data();
    auto time = timer::get_high_resolution_time();
    auto dt = time - data.last_load_time;
    if (dt < load_calc_time_span)
        return false;
    data.last_load_time = time;

    data.calcing_load_fac +=
        (real_time_schedulers->scheduleable_task_count() + normal_schedulers->scheduleable_task_count()) * 100;

    if (++data.load_calc_times >= load_calc_times)
    {
        data.recent_load_fac = data.calcing_load_fac / data.load_calc_times;
        data.load_calc_times = 0;
        return true;
    }
    return false;
}
} // namespace task::scheduler
