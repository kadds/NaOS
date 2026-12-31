#include "kernel/signal.hpp"
#include "kernel/arch/klib.hpp"
#include "kernel/mm/vm.hpp"
#include "kernel/task.hpp"
#include "kernel/ucontext.hpp"
KLOG_MODULE(kernel);
namespace task
{

void sig_ignore(process_t *proc, signal_info_t *info) {}

void sig_kill(process_t *proc, signal_info_t *info)
{
    KLOG_INFO("signal {}: kill process {}", info->number, proc->pid);
    task::exit_process(proc, 0, 0, info->number);
}

void sig_kill_dump(process_t *proc, signal_info_t *info)
{
    KLOG_INFO("signal {}: dump process {}", info->number, proc->pid);
    task::exit_process(proc, 0, task::exit_control_flags::core_dump, info->number);
}

void sig_stop(process_t *proc, signal_info_t *info)
{
    KLOG_INFO("signal {}: stop process {}", info->number, proc->pid);
    proc->last_stop_signal = info->number;
    task::stop_process(proc);
}

void sig_continue(process_t *proc, signal_info_t *info)
{
    KLOG_INFO("signal {}: continue process {}", info->number, proc->pid);
    proc->wait_stop_reported.store(false);
    proc->last_stop_signal = 0;
    task::continue_process(proc);
}

#define IGRE sig_ignore,
#define KILL sig_kill,
#define DUMP sig_kill_dump,
#define STOP sig_stop,
#define CONT sig_continue,

signal_func_t default_signal_handler[max_signal_count] = {
    KILL KILL KILL KILL                                             // 0-3
        DUMP DUMP DUMP DUMP                                         // 4-7
            KILL KILL DUMP KILL                                     // 8-11
                KILL KILL KILL KILL                                 // 12-15
                    KILL                                            // 16 SIGSTKFLT
                        IGRE CONT STOP STOP STOP STOP               // 17-22
                            IGRE IGRE IGRE IGRE IGRE IGRE IGRE IGRE // 23-30
};

signal_func_t default_signal_handler_for(signal_num_t num)
{
    if (num < max_signal_count && default_signal_handler[num] != nullptr)
        return default_signal_handler[num];
    return sig_kill;
}

void signal_pack_t::send(process_t *to, signal_num_t num, i64 error, i64 code, i64 status)
{
    if (to == nullptr || num == 0 || num >= max_signal_count)
        return;

    to->signals_delivered.fetch_add(1, std::memory_order_relaxed);

    auto t = task::current();
    signal_info_t info(num, error, code, t == nullptr ? 0 : t->process->pid, t == nullptr ? 0 : t->tid, status);
    if (num == signal::sigkill || num == signal::sigstop || num == signal::sigcout)
    {
        default_signal_handler_for(num)(to, &info);
        return;
    }

    bool queued = false;
    {
        uctx::RawSpinLockUninterruptibleContext guard(lock);
        if (unlikely(events.size() > 1024) || masks.is_ignore(num))
            return;
        events.push_back(std::move(info));
        pending_count.store(static_cast<u32>(events.size()), std::memory_order_release);
        queued = true;
    }
    if (queued)
    {
        wait_queue.do_wake_up();
        wait_queue.notify_subscribers();
        to->signal_readiness.notify_readiness();
        task::notify_signal_waiters(to, num);
    }
}

bool signal_pack_t::get_action(signal_num_t num, signal_action_t &action)
{
    if (num == 0 || num >= max_signal_count)
        return false;
    uctx::RawSpinLockUninterruptibleContext guard(lock);
    action = actions[num];
    return true;
}

void signal_pack_t::set_action(signal_num_t num, const signal_action_t &action)
{
    if (num == 0 || num >= max_signal_count)
        return;
    uctx::RawSpinLockUninterruptibleContext guard(lock);
    actions[num] = action;
}

bool signal_pack_t::set_action_and_disposition(signal_num_t num, const signal_action_t &action,
                                               signal_action_t *previous)
{
    if (num == 0 || num >= max_signal_count)
        return false;
    uctx::RawSpinLockUninterruptibleContext guard(lock);
    if (previous != nullptr)
        *previous = actions[num];
    actions[num] = action;
    const u64 bit = 1ULL << num;
    if (action.handler == 0)
    {
        masks.get_valid_set().set(masks.get_valid_set().get() & ~bit);
        masks.get_ignore_set().set(masks.get_ignore_set().get() & ~bit);
    }
    else
    {
        masks.get_valid_set().set(masks.get_valid_set().get() | bit);
        if (action.handler == 1)
            masks.get_ignore_set().set(masks.get_ignore_set().get() | bit);
        else
            masks.get_ignore_set().set(masks.get_ignore_set().get() & ~bit);
    }
    return true;
}

void signal_pack_t::reset_action(signal_num_t num)
{
    if (num == 0 || num >= max_signal_count)
        return;
    uctx::RawSpinLockUninterruptibleContext guard(lock);
    actions[num] = {};
}

void signal_pack_t::reset_action_and_disposition(signal_num_t num)
{
    if (num == 0 || num >= max_signal_count)
        return;
    uctx::RawSpinLockUninterruptibleContext guard(lock);
    actions[num] = {};
    masks.get_valid_set() -= num;
    masks.get_ignore_set() -= num;
}

void signal_pack_t::process_masks(u64 &valid, u64 &ignore)
{
    uctx::RawSpinLockUninterruptibleContext guard(lock);
    valid = masks.get_valid_set().get();
    ignore = masks.get_ignore_set().get();
}

void signal_pack_t::update_process_masks(int operation, bool update_valid, u64 valid, bool update_ignore, u64 ignore)
{
    uctx::RawSpinLockUninterruptibleContext guard(lock);
    auto update = [operation](u64 current, u64 value) {
        switch (operation)
        {
            case 2:
                return value;
            case 3:
                return current | value;
            case 4:
                return current & value;
            case 5:
                return current ^ value;
            case 6:
                return u64{0};
            default:
                return current;
        }
    };
    if (update_valid)
        masks.get_valid_set().set(update(masks.get_valid_set().get(), valid));
    if (update_ignore)
        masks.get_ignore_set().set(update(masks.get_ignore_set().get(), ignore));
    masks.get_valid_set() -= signal::sigkill;
    masks.get_valid_set() -= signal::sigstop;
    masks.get_ignore_set() -= signal::sigkill;
    masks.get_ignore_set() -= signal::sigstop;
}

bool signal_pack_t::has_unblocked_pending(u64 blocked_mask)
{
    if (likely(pending_count.load(std::memory_order_acquire) == 0))
        return false;
    uctx::RawSpinLockUninterruptibleContext guard(lock);
    for (const auto &event : events)
    {
        if (event.number > 0 && event.number < static_cast<i64>(max_signal_count) &&
            (blocked_mask & (1ULL << event.number)) == 0)
            return true;
    }
    return false;
}

bool signal_pack_t::has_pending_matching(u64 mask)
{
    if (likely(pending_count.load(std::memory_order_acquire) == 0))
        return false;
    uctx::RawSpinLockUninterruptibleContext guard(lock);
    for (const auto &event : events)
    {
        if (event.number > 0 && event.number < static_cast<i64>(max_signal_count) &&
            (mask & (1ULL << event.number)) != 0)
            return true;
    }
    return false;
}

bool signal_pack_t::take_pending_matching(u64 mask, signal_info_t &info)
{
    if (likely(pending_count.load(std::memory_order_acquire) == 0))
        return false;
    uctx::RawSpinLockUninterruptibleContext guard(lock);
    for (auto event = events.begin(); event != events.end();)
    {
        if (event->number <= 0 || event->number >= static_cast<i64>(max_signal_count))
        {
            event = events.remove(event);
            pending_count.store(static_cast<u32>(events.size()), std::memory_order_release);
            continue;
        }
        if ((mask & (1ULL << event->number)) == 0)
        {
            ++event;
            continue;
        }
        info = *event;
        events.remove(event);
        pending_count.store(static_cast<u32>(events.size()), std::memory_order_release);
        return true;
    }
    return false;
}

wait_result signal_pack_t::wait_for_matching(u64 mask)
{
    return wait_queue.do_wait_result([this, mask] { return has_pending_matching(mask); }, nullptr, nullptr, nullptr,
                                     false, nullptr, block_reason::notification);
}

bool signal_pack_t::is_ignored_or_blocked(signal_num_t num)
{
    uctx::RawSpinLockUninterruptibleContext guard(lock);
    return masks.is_ignored_or_blocked(num);
}

bool signal_pack_t::is_ignored(signal_num_t num)
{
    uctx::RawSpinLockUninterruptibleContext guard(lock);
    return masks.is_ignore(num);
}

void signal_pack_t::inherit_mask_from(signal_pack_t &other)
{
    uctx::RawSpinLockUninterruptibleContext guard(other.lock);
    masks = other.masks;
    const u64 ignored = masks.get_ignore_set().get();
    masks.get_valid_set().set(ignored);
    masks.get_block_set().set(0);
    memset(actions, 0, sizeof(actions));
    for (signal_num_t number = 1; number < max_signal_count; ++number)
    {
        if (other.actions[number].handler == 1)
            actions[number] = other.actions[number];
    }
}

void signal_pack_t::inherit_fork_from(signal_pack_t &other)
{
    uctx::RawSpinLockUninterruptibleContext guard(other.lock);
    masks = other.masks;
    memcpy(actions, other.actions, sizeof(actions));
}

void signal_pack_t::reset_for_exec()
{
    uctx::RawSpinLockUninterruptibleContext guard(lock);
    for (signal_num_t number = 1; number < max_signal_count; ++number)
    {
        if (actions[number].handler <= 1)
            continue;
        actions[number] = {};
        masks.get_valid_set() -= number;
        masks.get_ignore_set() -= number;
    }
}

bool signal_pack_t::take_pending(u64 blocked_mask, signal_info_t &info, signal_action_t &action)
{
    if (likely(pending_count.load(std::memory_order_acquire) == 0))
        return false;
    uctx::RawSpinLockUninterruptibleContext guard(lock);
    for (auto event = events.begin(); event != events.end();)
    {
        if (event->number <= 0 || event->number >= static_cast<i64>(max_signal_count))
        {
            event = events.remove(event);
            pending_count.store(static_cast<u32>(events.size()), std::memory_order_release);
            continue;
        }
        const auto number = static_cast<signal_num_t>(event->number);
        if ((blocked_mask & (1ULL << number)) != 0)
        {
            ++event;
            continue;
        }
        info = *event;
        action = actions[number];
        events.remove(event);
        pending_count.store(static_cast<u32>(events.size()), std::memory_order_release);
        return true;
    }
    return false;
}

void signal_pack_t::wait(signal_info_t *info)
{
    if (info == nullptr)
        return;
    for (;;)
    {
        wait_queue.do_wait([this]() { return has_unblocked_pending(0); }, nullptr, nullptr, nullptr, false,
                           task::block_reason::notification);
        signal_info_t pending{};
        signal_action_t action{};
        if (!take_pending(0, pending, action))
            continue;
        if (action.handler == 0)
        {
            default_signal_handler_for(static_cast<signal_num_t>(pending.number))(current_process(), &pending);
            continue;
        }
        if (action.handler == 1)
            continue;
        *info = pending;
        return;
    }
}

} // namespace task
