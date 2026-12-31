#include "kernel/scheduler.hpp"
#include "freelibcxx/hash_map.hpp"
#include "kernel/accounting.hpp"
#include "kernel/arch/pmu.hpp"
#include "kernel/cmdline.hpp"
#include "kernel/cpu.hpp"
#include "kernel/errno.hpp"
#include "kernel/irq.hpp"
#include "kernel/mm/kasan.hpp"
#include "kernel/mm/new.hpp"
#include "kernel/preempt.hpp"
#include "kernel/schedulers/completely_fair.hpp"
#include "kernel/schedulers/round_robin.hpp"
#include "kernel/schedulers/thread_transition.hpp"
#include "kernel/smp.hpp"
#include "kernel/task/profile_session.hpp"
#include "kernel/time/unsigned_math.hpp"
#include "kernel/timer.hpp"
#include "kernel/types.hpp"
#include "kernel/ucontext.hpp"

KLOG_MODULE(sched);
namespace task::scheduler
{

scheduler *real_time_schedulers;
scheduler *normal_schedulers;

std::atomic_bool is_init = false;

namespace
{
irq::registration *reschedule_registration;
std::atomic<u32> next_initial_cpu{0};
bool ipc_handoff_enabled = true;
constexpr bool automatic_migration_enabled = true;
constexpr u64 migration_cooldown_us = 10000;

irq::request_result reschedule_func(const irq::interrupt_info *, u64) noexcept
{
    if (auto *cur = current())
        cur->attributes |= thread_attributes::need_schedule;
    return irq::request_result::ok;
}

// Interrupts must remain disabled until the caller releases the queue.
cpu::cpu_data_t &lock_thread_rq(thread_t *thread)
{
    for (;;)
    {
        const auto id = thread->cpuid.load(std::memory_order_acquire);
        auto &owner = cpu::get(id);
        owner.rq_lock.lock();
        if (thread->cpuid.load(std::memory_order_relaxed) == id)
            return owner;
        owner.rq_lock.unlock();
    }
}

struct two_rq_guard
{
    cpu::cpu_data_t &first;
    cpu::cpu_data_t &second;
    two_rq_guard(cpu::cpu_data_t &a, cpu::cpu_data_t &b)
        : first(a.id() < b.id() ? a : b)
        , second(a.id() < b.id() ? b : a)
    {
        first.rq_lock.lock();
        if (&first != &second)
            second.rq_lock.lock();
    }
    ~two_rq_guard()
    {
        if (&first != &second)
            second.rq_lock.unlock();
        first.rq_lock.unlock();
    }
};

cpu::cpu_data_t *ready_cpu(u32 id)
{
    auto *owner = cpu::get_if_initialized(id);
    return owner && owner->scheduler_ready.load(std::memory_order_acquire) ? owner : nullptr;
}

u64 estimated_load(cpu::cpu_data_t &owner)
{
    return owner.get_metrics().runqueue_length.load(std::memory_order_relaxed) +
           (owner.get_task() != owner.get_idle_task() ? 1 : 0);
}

u32 select_initial_cpu(thread_t *thread)
{
    const u32 count = cpu::count();
    if (count == 1)
        return 0;
    const u32 start = next_initial_cpu.fetch_add(1, std::memory_order_relaxed) % count;
    u32 selected = cpu::current().id();
    u64 minimum = ~u64{0};
    for (u32 index = 0; index < count; ++index)
    {
        const u32 id = (start + index) % count;
        if (!(thread->cpumask.mask & (1ul << id)))
            continue;
        auto *owner = ready_cpu(id);
        if (!owner)
            continue;
        auto load = estimated_load(*owner);
        if (load < minimum || (load == minimum && selected == 0 && id != 0))
        {
            selected = id;
            minimum = load;
        }
    }
    return selected;
}

void request_reschedule(cpu::cpu_data_t &owner)
{
    if (owner.id() != cpu::current().id())
        SMP::reschedule_cpu(owner.id());
    else if (auto *cur = current())
        cur->attributes |= thread_attributes::need_schedule;
}

bool migrate_locked(thread_t *thread, cpu::cpu_data_t &source, cpu::cpu_data_t &destination)
{
    if (!thread || thread->cpuid.load(std::memory_order_relaxed) != source.id() ||
        thread->state != thread_state::ready || thread == source.get_task() || thread->exit_lifecycle.started() ||
        !(thread->cpumask.mask & (1ul << destination.id())))
        return false;
    thread->scheduler->migrate(thread, source, destination);
    if (!timer::high_resolution_time_is_cross_cpu_monotonic())
        thread->state_metrics_valid.store(false, std::memory_order_relaxed);
    source.edit_metrics().migrations_out.fetch_add(1, std::memory_order_relaxed);
    destination.edit_metrics().migrations_in.fetch_add(1, std::memory_order_relaxed);
    source.edit_metrics().runqueue_length.fetch_sub(1, std::memory_order_relaxed);
    destination.edit_metrics().runqueue_length.fetch_add(1, std::memory_order_relaxed);
    thread->migrations_out.fetch_add(1, std::memory_order_relaxed);
    thread->migrations_in.fetch_add(1, std::memory_order_relaxed);
    if (accounting::full_boundary_enabled())
        detail::account_current_execution(destination, timer::get_high_resolution_time_ns());
    timer::request_tick_restart(destination, thread->scheduler == real_time_schedulers
                                                 ? timer::tick_restart_reason::rt_ready
                                                 : timer::tick_restart_reason::migrate_in);
    return true;
}

bool should_preempt(cpu::cpu_data_t &owner, thread_t *thread)
{
    auto *cur = owner.get_task();
    if (cur == owner.get_idle_task())
        return true;
    if (thread->scheduler == real_time_schedulers)
        return cur->scheduler != real_time_schedulers;
    return cur->scheduler == normal_schedulers && thread->cfs_scheduler_data.vtime < cur->cfs_scheduler_data.vtime;
}

// A running thread which loses its affinity cannot be transferred until it
// leaves its stack. Find it again under both locks, without retaining a raw
// candidate pointer across the unlock/relock boundary.
void migrate_affinity(cpu::cpu_data_t &source)
{
    uctx::UninterruptibleContext interrupts;
    {
        uctx::RawSpinLockContext guard(source.rq_lock);
        if (!source.affinity_pending)
            return;
        source.affinity_pending = false;
    }
    for (u32 id = 0; id < cpu::count(); ++id)
    {
        auto *destination = ready_cpu(id);
        if (!destination || destination == &source)
            continue;
        bool reschedule = false;
        {
            two_rq_guard guard(source, *destination);
            for (auto *policy : {real_time_schedulers, normal_schedulers})
            {
                while (auto *thread = policy->get_migratable_task(source, id, true))
                {
                    if (!migrate_locked(thread, source, *destination))
                        break;
                    reschedule |= should_preempt(*destination, thread);
                }
            }
        }
        if (reschedule)
            request_reschedule(*destination);
    }
}

void drain_cleanup()
{
    // Only detach callbacks after their threads are off the CPU's stack.
    // Queue membership and metadata are cleared before the callback can free
    // anything; callbacks may acquire arbitrary higher-level locks.
    for (;;)
    {
        thread_t *thread = nullptr;
        {
            auto &owner = cpu::current();
            uctx::RawSpinLockUninterruptibleContext guard(owner.rq_lock);
            auto **link = &owner.cleanup_head;
            while (*link && *link == owner.get_task())
                link = &(*link)->scheduler_cleanup_next;
            if (!*link)
                return;
            thread = *link;
            *link = thread->scheduler_cleanup_next;
            thread->scheduler_cleanup_next = nullptr;
            thread->scheduler->remove(thread, owner);
        }
        auto func = thread->scheduler_cleanup;
        auto data = thread->scheduler_cleanup_data;
        thread->scheduler_cleanup = nullptr;
        func(data);
    }
}
} // namespace

void init()
{
    if (cpu::current().is_bsp())
    {
        ipc_handoff_enabled = cmdline::get_bool("ipc_handoff", true);
        real_time_schedulers = memory::New<round_robin_scheduler>(memory::KernelAllocatorV);
        normal_schedulers = memory::New<completely_fair_scheduler>(memory::KernelAllocatorV);
        reschedule_registration = memory::New<irq::registration>(memory::KernelAllocatorV);
        *reschedule_registration =
            irq::register_handler(irq::hard_vector::IPI_reschedule, irq::hard_handler::bind<&reschedule_func>());
        is_init.store(true, std::memory_order_release);
    }
}

void init_cpu()
{
    while (!is_init.load(std::memory_order_acquire))
        cpu_pause();
    real_time_schedulers->init_cpu();
    normal_schedulers->init_cpu();
    auto &owner = cpu::current();
    owner.edit_load_data().last_exec_account_ns = timer::get_high_resolution_time_ns();
    owner.scheduler_ready.store(true, std::memory_order_release);
    timer::start_scheduler_tick_cpu();
}

void add(thread_t *thread, scheduler_class scher)
{
    uctx::UninterruptibleContext interrupts;
    auto &owner = cpu::get(select_initial_cpu(thread));
    {
        uctx::RawSpinLockContext guard(owner.rq_lock);
        if (scher == scheduler_class::round_robin)
        {
            thread->scheduler = real_time_schedulers;
            thread->attributes |= thread_attributes::real_time;
        }
        else
            thread->scheduler = normal_schedulers;
        thread->cpuid.store(owner.id(), std::memory_order_release);
        thread->state_since_ns.store(timer::get_high_resolution_time_ns(), std::memory_order_relaxed);
        if (owner.id() != cpu::current().id() && !timer::high_resolution_time_is_cross_cpu_monotonic())
            thread->state_metrics_valid.store(false, std::memory_order_relaxed);
        thread->scheduler->add(thread, owner);
        owner.edit_metrics().runqueue_length.fetch_add(1, std::memory_order_relaxed);
        timer::request_tick_restart(owner, thread->scheduler == real_time_schedulers
                                               ? timer::tick_restart_reason::rt_ready
                                               : timer::tick_restart_reason::wakeup);
    }
    request_reschedule(owner);
}

void update_state(thread_t *thread, thread_state state)
{
    uctx::UninterruptibleContext interrupts;
    auto &owner = lock_thread_rq(thread);
    const auto prev_state = thread->state.load(std::memory_order_relaxed);
    if (state == thread_state::ready)
        thread->wake_source_cpu.store(cpu::current().id(), std::memory_order_relaxed);
    if (thread->scheduler != nullptr)
        thread->scheduler->update_state(thread, state, owner);
    if (ipc_handoff_enabled && state == thread_state::ready && prev_state == thread_state::stop &&
        thread->state == thread_state::ready && thread != owner.get_task() && thread->scheduler == normal_schedulers &&
        owner.id() == cpu::current().id())
    {
        const auto reason = thread->wait_reason.load(std::memory_order_relaxed);
        if (reason == block_reason::ipc_reply || reason == block_reason::wait_set ||
            reason == block_reason::ipc_receive)
            owner.ipc_handoff_hint = thread;
    }
    if (thread->state == thread_state::ready && !(thread->cpumask.mask & (1ul << owner.id())))
        owner.affinity_pending = true;
    const bool notify = (state == thread_state::ready && thread != owner.get_task()) ||
                        (state == thread_state::stop && thread == owner.get_task());
    if (state == thread_state::ready && thread->state == thread_state::ready && thread != owner.get_task())
        timer::request_tick_restart(owner, thread->scheduler == real_time_schedulers
                                               ? timer::tick_restart_reason::rt_ready
                                               : timer::tick_restart_reason::wakeup);
    owner.rq_lock.unlock();
    if (notify)
        request_reschedule(owner);
}

void update_state_async(thread_t *thread, thread_state state, std::atomic_uint32_t *wake_reference)
{
    update_state(thread, state);
    if (wake_reference)
        wake_reference->fetch_sub(1, std::memory_order_release);
}

void update_state_sync(thread_t *thread, thread_state state) { update_state(thread, state); }

void remove(thread_t *thread, remove_func func, u64 user_data)
{
    uctx::UninterruptibleContext interrupts;
    auto &owner = lock_thread_rq(thread);
    thread->scheduler->update_state(thread, thread_state::stop, owner);
    thread->scheduler_cleanup = func;
    thread->scheduler_cleanup_data = user_data;
    thread->scheduler_cleanup_next = owner.cleanup_head;
    owner.cleanup_head = thread;
    owner.rq_lock.unlock();
    request_reschedule(owner);
}

void set_cpu_mask(thread_t *thread, cpu_mask_t mask)
{
    uctx::UninterruptibleContext interrupts;
    // Reject masks with no initialized eligible CPU. A stopped thread can
    // retain its owner until it next becomes runnable.
    bool eligible = false;
    for (u32 id = 0; id < cpu::count(); ++id)
        if ((mask.mask & (1ul << id)) && ready_cpu(id))
            eligible = true;
    if (!eligible)
        return;
    auto &owner = lock_thread_rq(thread);
    if (thread->scheduler && thread->schedule_data)
        thread->scheduler->set_affinity(thread, mask, owner);
    else
        thread->cpumask = mask;
    const bool excluded = !(mask.mask & (1ul << owner.id()));
    const bool ready = thread->state == thread_state::ready;
    if (excluded)
        owner.affinity_pending = true;
    if (excluded)
        timer::request_tick_restart(owner, timer::tick_restart_reason::affinity);
    owner.rq_lock.unlock();
    if (excluded)
    {
        if (ready)
            migrate_affinity(owner);
        request_reschedule(owner);
    }
}

u64 online_cpu_mask()
{
    u64 mask = 0;
    const u32 count = cpu::count();
    for (u32 id = 0; id < count && id < 64; ++id)
    {
        if (ready_cpu(id))
            mask |= (1ull << id);
    }
    return mask;
}

i64 set_nice(thread_t *thread, i8 nice)
{
    if (thread == nullptr)
        return ENOENT;
    if (nice < -20 || nice > 19)
        return EINVAL;
    if ((thread->attributes.load(std::memory_order_acquire) & thread_attributes::real_time) != 0)
        return ENOTSUP;
    uctx::UninterruptibleContext interrupts;
    auto &owner = lock_thread_rq(thread);
    const i8 old_nice = thread->dynamic_priority;
    thread->dynamic_priority = nice;
    if (thread->schedule_data == &thread->cfs_scheduler_data)
    {
        thread->cfs_scheduler_data.vtime_delta = cfs_vtime_delta_for_nice(nice);
        thread->cfs_scheduler_data.vtime_remainder = 0;
    }
    const bool raised = nice < old_nice && thread->state == thread_state::ready;
    owner.rq_lock.unlock();
    if (raised)
        request_reschedule(owner);
    return 0;
}

namespace
{
constexpr u64 load_fixed_1 = 2048;
constexpr u64 load_exp_1 = 1884;  // e^(-5/60) * 2048
constexpr u64 load_exp_5 = 2014;  // e^(-5/300) * 2048
constexpr u64 load_exp_15 = 2037; // e^(-5/900) * 2048
constexpr u64 load_sample_interval_us = 5000000;

std::atomic<u64> load_avg_1m_fixed{0};
std::atomic<u64> load_avg_5m_fixed{0};
std::atomic<u64> load_avg_15m_fixed{0};
std::atomic<u64> last_load_avg_sample_us{0};

void sample_load_average_if_due(timeclock::microsecond_t now)
{
    if (now == 0)
        return;
    const u64 prev = last_load_avg_sample_us.load(std::memory_order_relaxed);
    if (prev != 0 && (now <= prev || now < prev + load_sample_interval_us))
        return;
    u64 expected = prev;
    if (!last_load_avg_sample_us.compare_exchange_strong(expected, now, std::memory_order_acq_rel,
                                                         std::memory_order_relaxed))
        return;

    u64 periods = 1;
    if (prev != 0)
    {
        periods = (now - prev) / load_sample_interval_us;
        if (periods == 0)
            periods = 1;
        if (periods > 4096)
            periods = 4096;
    }

    u64 active = 0;
    const u32 count = cpu::count();
    for (u32 id = 0; id < count; ++id)
    {
        if (auto *owner = ready_cpu(id))
            active += estimated_load(*owner);
    }
    const u64 active_fixed = active * load_fixed_1;
    auto update_ewma = [active_fixed, periods](std::atomic<u64> &slot, u64 exp) {
        for (u64 iteration = 0; iteration < periods; ++iteration)
        {
            const u64 cur = slot.load(std::memory_order_relaxed);
            const u64 next = (cur * exp + active_fixed * (load_fixed_1 - exp)) / load_fixed_1;
            slot.store(next, std::memory_order_relaxed);
        }
    };
    update_ewma(load_avg_1m_fixed, load_exp_1);
    update_ewma(load_avg_5m_fixed, load_exp_5);
    update_ewma(load_avg_15m_fixed, load_exp_15);
}
} // namespace

void get_load_average(u64 &avg1, u64 &avg5, u64 &avg15)
{
    sample_load_average_if_due(timer::get_high_resolution_time());
    auto to_milli = [](const std::atomic<u64> &slot) -> u64 {
        return (slot.load(std::memory_order_relaxed) * 1000 + load_fixed_1 / 2) / load_fixed_1;
    };
    avg1 = to_milli(load_avg_1m_fixed);
    avg5 = to_milli(load_avg_5m_fixed);
    avg15 = to_milli(load_avg_15m_fixed);
}

void finish_switch()
{
    auto &owner = cpu::current();
    auto *previous = owner.switch_previous;
    kassert(previous != nullptr, "finish_switch without a pending switch");
    if (previous->state == thread_state::ready && !(previous->cpumask.mask & (1ul << owner.id())))
        owner.affinity_pending = true;
    owner.switch_previous = nullptr;
#if defined(NAOS_KASAN_SHADOW)
    memory::kasan::set_thread_switch_stack_top(nullptr);
#endif
    owner.rq_lock.unlock();
    // Architecture state needs higher-level lease/debug locks. The incoming
    // thread is now running on its own stack, so the queue lock can be dropped.
    task::complete_switch_arch();
    if (task::profile_sampling_active())
        task::profile_update_current_cpu_slot();
    migrate_affinity(owner);
}

bool has_ready_tasks(cpu::cpu_data_t &owner) noexcept
{
    if (unlikely(!is_init.load(std::memory_order_acquire)))
        return false;
    return real_time_schedulers->scheduleable_task_count(owner) != 0 ||
           normal_schedulers->scheduleable_task_count(owner) != 0;
}

void schedule()
{
    if (unlikely(!is_init.load(std::memory_order_acquire)))
        return;
    if (current() && !current()->preempt_data.preemptible())
        KLOG_PANIC("schedule no preemptible.");
    task::disable_preempt();
    {
        uctx::UninterruptibleContext interrupts;
        auto &owner = cpu::current();
        owner.rq_lock.lock();
        auto *cur = owner.get_task();
        const auto start = timer::get_high_resolution_time_ns();
        owner.edit_metrics().schedule_count.fetch_add(1, std::memory_order_relaxed);
        detail::account_current_execution(owner, start);
        arch::pmu::sample_current_cpu();
        // Retain the existing preference for normal work after a blocking
        // operation; otherwise RT always precedes CFS.
        auto *handoff_hint = owner.ipc_handoff_hint;
        owner.ipc_handoff_hint = nullptr;
        thread_t *next = nullptr;
        if (ipc_handoff_enabled && handoff_hint != nullptr && handoff_hint != cur &&
            (cur->attributes & thread_attributes::block_to_stop) != 0 &&
            real_time_schedulers->scheduleable_task_count(owner) == 0)
        {
            next = static_cast<completely_fair_scheduler *>(normal_schedulers)->pick_handoff(owner, handoff_hint);
        }
        if (next == nullptr)
            next = pick_next(owner, *real_time_schedulers, *normal_schedulers);
        if (cur != next)
            owner.edit_load_data().last_account_time = start / timeclock::nanoseconds_per_microsecond;
        cur->attributes &= ~thread_attributes::need_schedule;

        const bool next_is_idle = next == owner.get_idle_task();
        const u64 ready_rt = real_time_schedulers->scheduleable_task_count(owner);
        const u64 ready_cfs = normal_schedulers->scheduleable_task_count(owner);
        const bool next_from_ready = next != cur && !next_is_idle;
        u64 other_ready = ready_rt + ready_cfs;
        if (next_from_ready && other_ready != 0)
            --other_ready;
        const bool cur_requeued = cur != next && cur != owner.get_idle_task() &&
                                  !(cur->attributes & thread_attributes::block_to_stop) &&
                                  !cur->exit_lifecycle.started();
        if (cur_requeued)
            ++other_ready;
        const bool can_busy_stop =
            !next_is_idle && other_ready == 0 && !owner.affinity_pending && owner.cleanup_head == nullptr;
        const bool next_is_user =
            !next_is_idle && next->process != nullptr &&
            (next->process->attributes.load(std::memory_order_relaxed) & process_attributes::userspace) != 0;
        timer::restore_tick_locked(owner, next_is_idle, can_busy_stop, start, next_is_user);

        if (cur != next)
        {
            commit_switch(owner, cur, next);
            owner.edit_load_data().last_sched_time = start / timeclock::nanoseconds_per_microsecond;
            owner.edit_load_data().schedule_times++;
            owner.switch_previous = cur;
        }
        const auto end = timer::get_high_resolution_time_ns();
        if (end >= start)
            owner.edit_metrics().scheduler_time_ns.fetch_add(end - start, std::memory_order_relaxed);
        if (cur != next)
            task::switch_thread(cur, next); // finish_switch releases the incoming CPU's rq_lock.
        else
            owner.rq_lock.unlock();
    }
    migrate_affinity(cpu::current());
    drain_cleanup();
    task::enable_preempt();
}

// Newly created threads have no suspended schedule() frame to drain cleanup.
ExportC void scheduler_start_thread()
{
    finish_switch();
    task::disable_preempt();
    arch::idt::enable();
    drain_cleanup();
    arch::idt::disable();
    task::enable_preempt();
}

void tick_from_timer(u64 now_ns, bool interrupted_user, bool have_context) noexcept
{
    auto *thd = current();
    auto &owner = cpu::current();
    const u64 now_us = now_ns / timeclock::nanoseconds_per_microsecond;
    sample_load_average_if_due(now_us);
    auto &load = owner.edit_load_data();
    auto &metrics = owner.edit_metrics();

    const bool idle_task = thd == owner.get_idle_task();
    cpu::account_state sample_state;
    if (idle_task)
        sample_state = cpu::account_state::idle;
    else if (have_context)
        sample_state = interrupted_user ? cpu::account_state::user : cpu::account_state::kernel;
    else
    {
        sample_state = owner.get_accounting().get_state();
        if (sample_state == cpu::account_state::idle || sample_state == cpu::account_state::irq)
            sample_state = cpu::account_state::kernel;
    }

    if (!accounting::full_boundary_enabled())
    {
        const u64 previous_account_us = load.last_account_time;
        load.last_account_time = now_us;
        if (previous_account_us != 0 && now_us > previous_account_us && thd != nullptr && thd->process != nullptr &&
            (thd->process->attributes.load(std::memory_order_relaxed) & process_attributes::userspace) != 0 &&
            sample_state != cpu::account_state::idle)
        {
            const u64 delta = now_us - previous_account_us;
            if (sample_state == cpu::account_state::user)
                thd->statistics.user_time += delta;
            else
                thd->statistics.sys_time += delta;
        }
        accounting::account_tick(owner, sample_state, now_ns);
    }
    metrics.sample_time_ns.store(now_ns, std::memory_order_relaxed);

    bool balance = false;
    {
        uctx::RawSpinLockUninterruptibleContext guard(owner.rq_lock);
        detail::account_current_execution(owner, now_ns);
        load.running_task_time += now_us > load.last_tick_time ? now_us - load.last_tick_time : 0;
        load.last_tick_time = now_us;
        if (thd->attributes & thread_attributes::real_time)
            real_time_schedulers->schedule_tick(now_ns);
        else
        {
            if (real_time_schedulers->scheduleable_task_count(owner) > 0)
                thd->attributes |= thread_attributes::need_schedule;
            normal_schedulers->schedule_tick(now_ns);
        }
        if (automatic_migration_enabled && cpu::count() > 1)
        {
            if (load.last_load_time == 0)
                load.last_load_time = now_us;
            if (now_us >= load.last_load_time + 10000)
            {
                u64 windows = (now_us - load.last_load_time) / 10000;
                if (windows == 0)
                    windows = 1;
                if (windows > 100000)
                    windows = 100000;
                load.last_load_time += windows * 10000;
                const u64 current_load =
                    (real_time_schedulers->scheduleable_task_count(owner) +
                     normal_schedulers->scheduleable_task_count(owner) + (thd != owner.get_idle_task() ? 1 : 0)) *
                    100;
                load.calcing_load_fac += current_load * windows;
                load.load_calc_times += windows;
                if (load.load_calc_times >= 5)
                {
                    load.recent_load_fac.store(load.calcing_load_fac / load.load_calc_times, std::memory_order_relaxed);
                    load.calcing_load_fac = 0;
                    load.load_calc_times = 0;
                    balance = now_us - load.last_migration_time >= migration_cooldown_us;
                }
            }
        }
    }
    if (!balance)
        return;
    cpu::cpu_data_t *destination = nullptr;
    auto &source = owner;
    auto minimum = load.recent_load_fac.load(std::memory_order_relaxed);
    for (u32 id = 0; id < cpu::count(); ++id)
    {
        auto *candidate = ready_cpu(id);
        if (!candidate || candidate == &source)
            continue;
        auto recent = estimated_load(*candidate) == 0
                          ? 0
                          : candidate->edit_load_data().recent_load_fac.load(std::memory_order_relaxed);
        if (minimum > recent && load.recent_load_fac.load(std::memory_order_relaxed) - recent > 100)
        {
            minimum = recent;
            destination = candidate;
        }
    }
    if (!destination)
        return;
    bool reschedule = false;
    {
        two_rq_guard guard(source, *destination);
        if (estimated_load(source) <= estimated_load(*destination) + 1)
            return;
        auto *thread = real_time_schedulers->get_migratable_task(source, destination->id(), false);
        if (!thread)
            thread = normal_schedulers->get_migratable_task(source, destination->id(), false);
        if (migrate_locked(thread, source, *destination))
        {
            load.last_migration_time = now_us;
            source.edit_metrics().load_balance_count.fetch_add(1, std::memory_order_relaxed);
            reschedule = should_preempt(*destination, thread);
        }
    }
    if (reschedule)
        request_reschedule(*destination);
}

void housekeeping_from_timer(u64 now_ns) noexcept
{
    auto &owner = cpu::current();
    auto *thd = current();
    const u64 now_us = now_ns / timeclock::nanoseconds_per_microsecond;
    sample_load_average_if_due(now_us);
    if (!accounting::full_boundary_enabled())
    {
        auto state = owner.get_accounting().get_state();
        if (thd == owner.get_idle_task())
            state = cpu::account_state::idle;
        else if (state == cpu::account_state::idle || state == cpu::account_state::irq)
            state = cpu::account_state::kernel;
        accounting::account_tick(owner, state, now_ns);
    }

    {
        uctx::RawSpinLockUninterruptibleContext guard(owner.rq_lock);
        detail::account_current_execution(owner, now_ns);
        const u64 rt_ready = real_time_schedulers->scheduleable_task_count(owner);
        const u64 cfs_ready = normal_schedulers->scheduleable_task_count(owner);
        const bool current_idle = thd == owner.get_idle_task();
        const bool has_ready = rt_ready + cfs_ready > 0 || owner.affinity_pending ||
                               (thd != nullptr && (thd->attributes & thread_attributes::need_schedule));
        if (has_ready)
        {
            timer::resume_tick_for_housekeeping_locked(owner, now_ns);
            if (rt_ready + cfs_ready > 0 && thd != nullptr)
                thd->attributes |= thread_attributes::need_schedule;
        }
        else if (thd != nullptr && !current_idle)
        {
            if (thd->attributes & thread_attributes::real_time)
                real_time_schedulers->schedule_tick(now_ns);
            else
                normal_schedulers->schedule_tick(now_ns);
        }
    }
}
} // namespace task::scheduler
