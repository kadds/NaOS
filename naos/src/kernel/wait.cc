#include "kernel/wait.hpp"
#include "kernel/cpu.hpp"
#include "kernel/scheduler.hpp"
#include "kernel/task.hpp"
#include "kernel/ucontext.hpp"
namespace task
{
namespace
{
bool process_exit_requested(const thread_t *thread)
{
    return thread != nullptr && thread->process != nullptr &&
           (thread->process->attributes.load(std::memory_order_acquire) & process_attributes::exiting) != 0;
}
} // namespace

wait_result wait_queue_t::do_wait_result(freelibcxx::function_ref<bool()> condition, const void *key_domain,
                                         const void *key_address, std::atomic_uint64_t *wake_sequence,
                                         bool register_before_check, freelibcxx::function_ref<bool()> interrupted,
                                         block_reason reason)
{
    auto *thd = current();
    kassert(!cpu::current_is_initialized() || cpu::current().inline_dispatch_depth == 0,
            "wait_queue_t::do_wait_result called inside inline_nonblocking kernel dispatch");
    if (process_exit_requested(thd))
        return wait_result::process_exit;
    const u64 signal_sequence = thd == nullptr ? 0 : thd->signal_wakeup_sequence.load(std::memory_order_acquire);
    const auto signal_pending = [thd, signal_sequence]() {
        return thd != nullptr && (thd->signal_wakeup_sequence.load(std::memory_order_acquire) != signal_sequence ||
                                  thd->process->signal_pack.has_unblocked_pending(
                                      thd->signal_block_mask.load(std::memory_order_acquire)));
    };
    const auto was_interrupted = [&]() { return signal_pending() || (interrupted && interrupted()); };
    if (was_interrupted())
        return wait_result::interrupted;
    if (!register_before_check && condition())
    {
        if (process_exit_requested(thd))
            return wait_result::process_exit;
        if (was_interrupted())
            return wait_result::interrupted;
        return wait_result::condition_met;
    }

    wait_context_t context(thd, condition, key_domain, key_address, wake_sequence);
    bool immediate = false;
    bool terminate = false;

    {
        uctx::RawSpinLockUninterruptibleContext ctx(lock);
        enqueue_locked(&context);
        if (register_before_check)
        {
            // The futex predicate is a bounded usercopy and does not sleep.
            // Registering it before this first check closes the check-to-stop
            // lost-wakeup window without evaluating arbitrary wait predicates
            // while holding a queue lock (epoll predicates may take another
            // object lock).
            thd->do_wait_queue_now = this;
            immediate = condition();
            terminate = process_exit_requested(thd);
            if (immediate || terminate)
            {
                unlink_locked(&context);
                thd->do_wait_queue_now = nullptr;
            }
        }

        if (!immediate && !terminate)
        {
            // Publish the blocked state while the waiter is visible to
            // notifiers. A notifier that runs immediately afterwards can
            // clear block_to_stop before schedule() switches away; a later
            // notifier finds the thread in the scheduler's blocked set.
            thd->attributes |= task::thread_attributes::voluntary_context_switch;
            thd->attributes |= task::thread_attributes::need_schedule;
            thd->do_wait_queue_now = this;
            thd->wait_reason.store(reason, std::memory_order_relaxed);
            scheduler::update_state(thd, thread_state::stop);
        }
    }

    if (terminate)
        return wait_result::process_exit;
    if (immediate)
    {
        if (process_exit_requested(thd))
            return wait_result::process_exit;
        if (was_interrupted())
            return wait_result::interrupted;
        return wait_result::condition_met;
    }

    const bool ready = condition();
    terminate = process_exit_requested(thd);
    const bool cancel = !terminate && was_interrupted();
    if (ready || terminate || cancel)
    {
        scheduler::update_state(thd, thread_state::ready);
        {
            uctx::RawSpinLockUninterruptibleContext ctx(lock);
            unlink_locked(&context);
            thd->do_wait_queue_now = nullptr;
        }
        if (terminate)
            return wait_result::process_exit;
        if (cancel)
            return wait_result::interrupted;
        return wait_result::condition_met;
    }

    bool interrupted_after_wakeup = false;
    for (;;)
    {
        scheduler::schedule();
        if (process_exit_requested(thd))
            break;
        if (context.interrupt_requested.load(std::memory_order_acquire) || was_interrupted())
        {
            interrupted_after_wakeup = true;
            break;
        }
        if (condition())
            break;

        bool registered = false;
        {
            uctx::RawSpinLockUninterruptibleContext ctx(lock);
            if (!context.queued)
            {
                thd->do_wait_queue_now = nullptr;
            }
            else
            {
                // The wake request only records that the scheduler made this
                // waiter runnable.  The predicate is the authority; consume
                // the request before arming the next sleep.
                context.wake_requested = false;
                thd->attributes |= task::thread_attributes::voluntary_context_switch;
                thd->attributes |= task::thread_attributes::need_schedule;
                thd->wait_reason.store(reason, std::memory_order_relaxed);
                scheduler::update_state(thd, thread_state::stop);
                registered = true;
            }
        }

        if (!registered)
        {
            if (process_exit_requested(thd))
                return wait_result::process_exit;
            if (context.interrupt_requested.load(std::memory_order_acquire) || was_interrupted())
                return wait_result::interrupted;
            return condition() ? wait_result::condition_met : wait_result::interrupted;
        }
        // The prior predicate check preceded rearming. A producer may have
        // published work in that interval while wake_requested was still set.
        // Check again after publishing the blocked state, with no queue lock.
        if (condition() || process_exit_requested(thd) || context.interrupt_requested.load(std::memory_order_acquire) ||
            was_interrupted())
        {
            scheduler::update_state(thd, thread_state::ready);
            interrupted_after_wakeup = was_interrupted();
            break;
        }
    }

    {
        uctx::RawSpinLockUninterruptibleContext ctx(lock);
        unlink_locked(&context);
        thd->do_wait_queue_now = nullptr;
    }

    if (process_exit_requested(thd))
        return wait_result::process_exit;
    if (interrupted_after_wakeup || context.interrupt_requested.load(std::memory_order_acquire) || was_interrupted())
        return wait_result::interrupted;

    return condition() ? wait_result::condition_met : wait_result::interrupted;
}

bool wait_queue_t::do_wait(freelibcxx::function_ref<bool()> condition, const void *key_domain, const void *key_address,
                           std::atomic_uint64_t *wake_sequence, bool register_before_check, block_reason reason)
{
    const auto result =
        do_wait_result(condition, key_domain, key_address, wake_sequence, register_before_check, nullptr, reason);
    if (result == wait_result::process_exit)
        do_exit_thread(0);
    return result == wait_result::condition_met;
}

bool wait_queue_t::block_current(freelibcxx::function_ref<bool()> condition, const void *key_domain,
                                 const void *key_address, block_reason reason)
{
    auto *thd = current();
    if (thd == nullptr || thd->do_wait_queue_now != nullptr)
        return false;

    auto &context = thd->async_wait_context;
    context.thd = thd;
    context.condition = nullptr;
    context.key_domain = key_domain;
    context.key_address = key_address;
    context.wake_sequence = nullptr;
    context.wake_requested = false;
    context.queued = false;
    context.prev = nullptr;
    context.next = nullptr;
    {
        uctx::RawSpinLockUninterruptibleContext ctx(lock);
        enqueue_locked(&context);
        thd->do_wait_queue_now = this;
        thd->attributes |= thread_attributes::voluntary_context_switch;
        thd->attributes |= thread_attributes::need_schedule;
        thd->wait_reason.store(reason, std::memory_order_relaxed);
        scheduler::update_state(thd, thread_state::stop);
    }

    // Register and publish the blocked state before evaluating the predicate
    // to prevent a lost wake-up.  Run it after dropping the queue lock because
    // a predicate may take another object's lock.
    if (condition != nullptr && condition())
    {
        {
            uctx::RawSpinLockUninterruptibleContext ctx(lock);
            unlink_locked(&context);
            if (thd->do_wait_queue_now == this)
                thd->do_wait_queue_now = nullptr;
        }
        scheduler::update_state(thd, thread_state::ready);
        return false;
    }
    return true;
}

u64 wait_queue_t::do_wake_up(u64 count)
{
    uctx::RawSpinLockUninterruptibleContext guard(lock);
    u64 woken = 0;
    for (auto *context = head; context != nullptr && woken < count;)
    {
        auto *next = context->next;
        if (!context->wake_requested)
        {
            wake_locked(context);
            ++woken;
        }
        context = next;
    }
    return woken;
}

bool wait_queue_t::interrupt(thread_t *thread)
{
    if (thread == nullptr)
        return false;
    uctx::RawSpinLockUninterruptibleContext guard(lock);
    for (auto *context = head; context != nullptr; context = context->next)
    {
        if (context->thd != thread)
            continue;
        context->interrupt_requested.store(true, std::memory_order_release);
        if (!context->wake_requested)
            wake_locked(context);
        return true;
    }
    return false;
}

u64 wait_queue_t::do_wake_up_matching(const void *key_domain, const void *key_address, u64 count)
{
    const u64 begin = reinterpret_cast<u64>(key_address);
    if (begin == ~u64{0})
        return 0;
    return do_wake_up_matching_range(key_domain, reinterpret_cast<const void *>(begin),
                                     reinterpret_cast<const void *>(begin + 1), count);
}

u64 wait_queue_t::do_wake_up_matching_range(const void *key_domain, const void *key_address_begin,
                                            const void *key_address_end, u64 count)
{
    const u64 begin = reinterpret_cast<u64>(key_address_begin);
    const u64 end = reinterpret_cast<u64>(key_address_end);
    if (begin >= end)
        return 0;

    uctx::RawSpinLockUninterruptibleContext guard(lock);
    u64 woken = 0;
    for (auto *context = head; context != nullptr && woken < count;)
    {
        auto *next = context->next;
        const u64 address = reinterpret_cast<u64>(context->key_address);
        if (context->key_domain == key_domain && address >= begin && address < end && !context->wake_requested)
        {
            if (context->wake_sequence)
                context->wake_sequence->fetch_add(1, std::memory_order_release);
            wake_locked(context);
            ++woken;
        }
        context = next;
    }

    return woken;
}

bool wait_queue_t::subscribe(wait_queue_subscription_t &subscription)
{
    if (subscription.notify == nullptr || subscription.release == nullptr ||
        subscription.queue.load(std::memory_order_acquire) != nullptr)
        return false;

    uctx::RawSpinLockUninterruptibleContext ctx(lock);
    if (subscription.queue.load(std::memory_order_acquire) != nullptr)
        return false;

    subscription.prev = subscription_tail;
    subscription.next = nullptr;
    if (subscription_tail != nullptr)
        subscription_tail->next = &subscription;
    else
        subscription_head = &subscription;
    subscription_tail = &subscription;
    subscription.queued = true;
    subscription.queue.store(this, std::memory_order_release);
    return true;
}

bool wait_queue_t::unsubscribe(wait_queue_subscription_t &subscription)
{
    if (subscription.queue.load(std::memory_order_acquire) != this)
        return false;

    bool removed = false;
    {
        uctx::RawSpinLockUninterruptibleContext ctx(lock);
        if (subscription.queue.load(std::memory_order_relaxed) == this && subscription.queued)
        {
            if (subscription.prev != nullptr)
                subscription.prev->next = subscription.next;
            else
                subscription_head = subscription.next;
            if (subscription.next != nullptr)
                subscription.next->prev = subscription.prev;
            else
                subscription_tail = subscription.prev;
            subscription.prev = nullptr;
            subscription.next = nullptr;
            subscription.queued = false;
            subscription.queue.store(nullptr, std::memory_order_release);
            removed = true;
        }
    }

    if (removed)
        subscription.release(subscription.context);
    return removed;
}

void wait_queue_t::notify_subscribers()
{
    wait_queue_subscription_t *subscribers = nullptr;
    {
        uctx::RawSpinLockUninterruptibleContext ctx(lock);
        subscribers = subscription_head;
        subscription_head = nullptr;
        subscription_tail = nullptr;
        for (auto *subscription = subscribers; subscription != nullptr; subscription = subscription->next)
        {
            subscription->queued = false;
            subscription->queue.store(nullptr, std::memory_order_release);
            subscription->prev = nullptr;
        }
    }

    while (subscribers != nullptr)
    {
        auto *subscription = subscribers;
        subscribers = subscription->next;
        subscription->next = nullptr;
        subscription->notify(subscription->context);
        subscription->release(subscription->context);
    }
}

void wait_queue_t::remove(thread_t *thread)
{
    uctx::RawSpinLockUninterruptibleContext ctx(lock);
    for (auto *context = head; context != nullptr;)
    {
        auto *next = context->next;
        if (thread == context->thd)
            unlink_locked(context);
        context = next;
    }
    if (thread != nullptr && thread->do_wait_queue_now == this)
        thread->do_wait_queue_now = nullptr;
}

void wait_queue_t::remove(process_t *process)
{
    uctx::RawSpinLockUninterruptibleContext ctx(lock);
    for (auto *context = head; context != nullptr;)
    {
        auto *next = context->next;
        if (process == context->thd->process)
            unlink_locked(context);
        context = next;
    }
}

void wait_queue_t::enqueue_locked(wait_context_t *context)
{
    context->queued = true;
    context->prev = tail;
    context->next = nullptr;
    if (tail != nullptr)
        tail->next = context;
    else
        head = context;
    tail = context;
}

void wait_queue_t::unlink_locked(wait_context_t *context)
{
    if (!context->queued)
        return;
    if (context->prev != nullptr)
        context->prev->next = context->next;
    else
        head = context->next;
    if (context->next != nullptr)
        context->next->prev = context->prev;
    else
        tail = context->prev;
    context->queued = false;
    context->prev = nullptr;
    context->next = nullptr;
}

void wait_queue_t::wake_locked(wait_context_t *context)
{
    auto *thread = context->thd;
    context->wake_requested = true;
    thread->wait_queue_wake_refs.fetch_add(1, std::memory_order_relaxed);
    if (context == &thread->async_wait_context)
    {
        // A newly resumed instruction may fault on a different page. Remove
        // the old registration before the thread becomes runnable.
        unlink_locked(context);
        if (thread->do_wait_queue_now == this)
            thread->do_wait_queue_now = nullptr;
    }
    // The scheduler owns a leaf runqueue lock. Complete the wake before
    // releasing the wait queue so it cannot arrive at a later wait instance.
    scheduler::update_state_async(thread, thread_state::ready, &thread->wait_queue_wake_refs);
}

} // namespace task
