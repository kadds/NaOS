#include "kernel/schedulers/round_robin.hpp"
#include "kernel/cpu.hpp"
#include "kernel/schedulers/thread_transition.hpp"
#include "kernel/timer.hpp"

KLOG_MODULE(sched);
namespace task::scheduler
{
namespace
{
struct rr_list
{
    thread_t *head = nullptr;
    thread_t *tail = nullptr;
    u64 count = 0;

    void append(thread_t *thread)
    {
        auto &node = thread->rr_scheduler_data;
        node.previous = tail;
        node.next = nullptr;
        if (tail)
            tail->rr_scheduler_data.next = thread;
        else
            head = thread;
        tail = thread;
        ++count;
    }

    void remove(thread_t *thread)
    {
        auto &node = thread->rr_scheduler_data;
        if (node.previous)
            node.previous->rr_scheduler_data.next = node.next;
        else
            head = node.next;
        if (node.next)
            node.next->rr_scheduler_data.previous = node.previous;
        else
            tail = node.previous;
        node.previous = node.next = nullptr;
        --count;
    }
};

struct rr_queues
{
    rr_list ready;
    rr_list blocked;

    bool remove_ready(thread_t *thread)
    {
        if (!thread->rr_scheduler_data.queued)
            return false;
        ready.remove(thread);
        thread->rr_scheduler_data.queued = false;
        return true;
    }

    void remove_blocked(thread_t *thread)
    {
        if (thread->rr_scheduler_data.blocked)
        {
            blocked.remove(thread);
            thread->rr_scheduler_data.blocked = false;
        }
    }

    void add_ready(thread_t *thread)
    {
        kassert(!thread->rr_scheduler_data.queued && !thread->rr_scheduler_data.blocked, "duplicate RR ready entry");
        ready.append(thread);
        thread->rr_scheduler_data.queued = true;
    }

    void add_blocked(thread_t *thread)
    {
        kassert(!thread->rr_scheduler_data.queued && !thread->rr_scheduler_data.blocked, "duplicate RR blocked entry");
        blocked.append(thread);
        thread->rr_scheduler_data.blocked = true;
    }
};

rr_queues &get_queues(cpu::cpu_data_t &owner)
{
    return *static_cast<rr_queues *>(owner.get_schedule_data(static_cast<int>(scheduler_class::round_robin)));
}

constexpr u64 tick_period_ns = 5'000'000;
i64 calc_span_ns(thread_t *thread)
{
    return static_cast<i64>(((u64)thread->static_priority + 1000) / 100 * tick_period_ns);
}
} // namespace

void round_robin_scheduler::add(thread_t *thread, cpu::cpu_data_t &owner)
{
    thread->rr_scheduler_data = {};
    thread->rr_scheduler_data.rest_span_ns = calc_span_ns(thread);
    thread->schedule_data = &thread->rr_scheduler_data;
    get_queues(owner).add_ready(thread);
}

void round_robin_scheduler::remove(thread_t *thread, cpu::cpu_data_t &owner)
{
    auto &queues = get_queues(owner);
    queues.remove_ready(thread);
    queues.remove_blocked(thread);
    thread->rr_scheduler_data = {};
    thread->schedule_data = nullptr;
}

void round_robin_scheduler::update_state(thread_t *thread, thread_state state, cpu::cpu_data_t &owner)
{
    if (!detail::update_state(thread, state, get_queues(owner), owner))
        KLOG_PANIC("Invalid RR transition: {} -> {}", static_cast<u64>(thread->state.load()), static_cast<u64>(state));
}

void round_robin_scheduler::prepare_switch_out(thread_t *thread, cpu::cpu_data_t &owner)
{
    detail::prepare_switch_out(thread, get_queues(owner), owner);
    if (thread->rr_scheduler_data.rest_span_ns <= 0)
        thread->rr_scheduler_data.rest_span_ns = calc_span_ns(thread);
}

thread_t *round_robin_scheduler::pick_next(cpu::cpu_data_t &owner)
{
    auto *current = owner.get_task();
    for (auto *thread = get_queues(owner).ready.head; thread; thread = thread->rr_scheduler_data.next)
        if (detail::dispatchable(thread) && (thread->cpumask.mask & (1ul << owner.id())))
            return thread;
    if (current->scheduler == this && detail::can_keep_running(current, owner))
    {
        if (current->rr_scheduler_data.rest_span_ns <= 0)
            current->rr_scheduler_data.rest_span_ns = calc_span_ns(current);
        return current;
    }
    return nullptr;
}

void round_robin_scheduler::take_ready(thread_t *thread, cpu::cpu_data_t &owner)
{
    if (!get_queues(owner).remove_ready(thread))
        KLOG_PANIC("RR missing selected thread: tid={}", thread->tid);
}

void round_robin_scheduler::schedule_tick(u64 now_ns)
{
    detail::account_current_execution(cpu::current(), now_ns);
    auto *cur = current();
    if (cur->rr_scheduler_data.rest_span_ns <= 0 && !(cur->attributes & thread_attributes::need_schedule))
    {
        cpu::current().edit_metrics().time_slice_expirations.fetch_add(1, std::memory_order_relaxed);
        cur->attributes |= thread_attributes::need_schedule;
    }
}

u64 round_robin_scheduler::scheduleable_task_count(cpu::cpu_data_t &owner) { return get_queues(owner).ready.count; }

thread_t *round_robin_scheduler::get_migratable_task(cpu::cpu_data_t &source, u32 destination, bool affinity_only)
{
    for (auto *thread = get_queues(source).ready.head; thread; thread = thread->rr_scheduler_data.next)
        if (detail::dispatchable(thread) && thread != source.get_task() &&
            (thread->cpumask.mask & (1ul << destination)) &&
            (!affinity_only || !(thread->cpumask.mask & (1ul << source.id()))))
            return thread;
    return nullptr;
}

void round_robin_scheduler::migrate(thread_t *thread, cpu::cpu_data_t &source, cpu::cpu_data_t &destination)
{
    take_ready(thread, source);
    thread->cpuid.store(destination.id(), std::memory_order_release);
    get_queues(destination).add_ready(thread);
}

void round_robin_scheduler::set_affinity(thread_t *thread, cpu_mask_t mask, cpu::cpu_data_t &)
{
    thread->cpumask = mask;
}

void round_robin_scheduler::init_cpu()
{
    cpu::current().set_schedule_data(static_cast<int>(clazz), memory::New<rr_queues>(memory::KernelCommonAllocatorV));
}

void round_robin_scheduler::destroy_cpu()
{
    memory::Delete<>(memory::KernelCommonAllocatorV, &get_queues(cpu::current()));
}

round_robin_scheduler::round_robin_scheduler() = default;
} // namespace task::scheduler
