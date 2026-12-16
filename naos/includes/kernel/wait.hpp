#pragma once
#include "freelibcxx/function_ref.hpp"
#include "kernel/lock.hpp"
#include "mm/vm.hpp"
#include <atomic>
namespace task
{
struct process_t;

struct thread_t;
struct wait_queue_t;

enum class block_reason : unsigned char
{
    none = 0,
    ipc_send = 1,
    ipc_receive = 2,
    ipc_reply = 3,
    wait_set = 4,
    notification = 5,
    mutex = 6,
    futex = 7,
    sleep = 8,
    page_fault = 9,
    io = 10,
    other = 11,
};

/// A nonblocking notification registered against a wait queue. The owner
/// retains the context before subscribing; the queue releases that reference
/// after either notification or successful removal.
struct wait_queue_subscription_t
{
    void *context = nullptr;
    void (*notify)(void *) = nullptr;
    void (*release)(void *) = nullptr;
    wait_queue_subscription_t *prev = nullptr;
    wait_queue_subscription_t *next = nullptr;
    std::atomic<wait_queue_t *> queue{nullptr};
    bool queued = false;
};

enum class wait_result : unsigned char
{
    /// The wait predicate became true.
    condition_met,
    /// The interrupt predicate fired, or the queue removed this waiter first.
    interrupted,
    /// The current process is exiting; the caller must clean up, then exit.
    process_exit,
};

struct wait_context_t
{
    thread_t *thd;
    freelibcxx::function_ref<bool()> condition;
    // Optional identity used by multiplexed wait queues. A futex bucket is
    // shared by many user addresses, but FUTEX_WAKE must only make waiters
    // for the exact address in the exact address space runnable.
    const void *key_domain = nullptr;
    const void *key_address = nullptr;
    std::atomic_uint64_t *wake_sequence = nullptr;
    bool wake_requested = false;
    std::atomic_bool interrupt_requested{false};
    bool queued = false;
    bool pending_wake = false;
    wait_context_t *prev = nullptr;
    wait_context_t *next = nullptr;
    wait_context_t *pending_prev = nullptr;
    wait_context_t *pending_next = nullptr;
    wait_context_t(thread_t *thd, freelibcxx::function_ref<bool()> condition, const void *key_domain = nullptr,
                   const void *key_address = nullptr, std::atomic_uint64_t *wake_sequence = nullptr)
        : thd(thd)
        , condition(condition)
        , key_domain(key_domain)
        , key_address(key_address)
        , wake_sequence(wake_sequence)
    {
    }

    wait_context_t() = default;

    bool operator==(const wait_context_t &w) const { return thd == w.thd && condition == w.condition; }

    bool operator!=(const wait_context_t &w) const { return !operator==(w); }
};

struct wait_queue_t
{
    lock::spinlock_t lock;
    wait_context_t *head = nullptr;
    wait_context_t *tail = nullptr;
    wait_context_t *pending_head = nullptr;
    wait_context_t *pending_tail = nullptr;
    wait_queue_subscription_t *subscription_head = nullptr;
    wait_queue_subscription_t *subscription_tail = nullptr;

    ///
    /// \brief wait current task for condition at the wait queue
    ///
    /// \param condition a borrowed predicate; it must remain alive until do_wait returns
    ///
    /// Wait and return the reason. All stack-backed queue state is detached
    /// before this function returns; it never terminates the current thread.
    wait_result do_wait_result(freelibcxx::function_ref<bool()> condition, const void *key_domain = nullptr,
                               const void *key_address = nullptr, std::atomic_uint64_t *wake_sequence = nullptr,
                               bool register_before_check = false,
                               freelibcxx::function_ref<bool()> interrupted = nullptr,
                               block_reason reason = block_reason::other);

    /// Convenience entry for callers without wait-specific cleanup. A process
    /// exit request terminates the thread after the queue state is detached.
    bool do_wait(freelibcxx::function_ref<bool()> condition, const void *key_domain = nullptr,
                 const void *key_address = nullptr, std::atomic_uint64_t *wake_sequence = nullptr,
                 bool register_before_check = false, block_reason reason = block_reason::other);

    /// Register the current thread without evaluating a predicate or
    /// scheduling from the caller. Used by interrupt-context page faults;
    /// keyed page waiters are woken by the matching wait-queue operation.
    bool block_current(freelibcxx::function_ref<bool()> condition = nullptr, const void *key_domain = nullptr,
                       const void *key_address = nullptr, block_reason reason = block_reason::other);

    ///
    /// \brief try wake up task at queue
    ///
    /// \param queue the queue to wake up
    /// \param count maximum number of tasks to wake up
    u64 do_wake_up(u64 count = 0xFFFFFFFFFFFFFFFFUL);

    /// Interrupt a specific waiter even when its normal predicate is false.
    /// Used for application signals so a blocked syscall can return to the
    /// user return path and construct the signal frame.
    bool interrupt(thread_t *thread);

    /// Wake at most `count` waiters registered for one exact key. This keeps
    /// a hashed futex bucket from letting an unrelated waiter consume a
    /// FUTEX_WAKE(1) notification.
    u64 do_wake_up_matching(const void *key_domain, const void *key_address, u64 count = 0xFFFFFFFFFFFFFFFFUL);

    /// Wake waiters whose key address lies in the half-open range, within the
    /// selected domain. Used for page-state ranges completed by one pager job.
    u64 do_wake_up_matching_range(const void *key_domain, const void *key_address_begin, const void *key_address_end,
                                  u64 count = 0xFFFFFFFFFFFFFFFFUL);

    /// Subscribe an allocation-free notification to this queue. Notifications
    /// run after the queue lock is released. The caller must retain the
    /// context before subscribing; the release callback drops that reference.
    bool subscribe(wait_queue_subscription_t &subscription);
    /// Remove a queued subscription. Returns true only when this call removed
    /// it and invoked its release callback. A detached notification owns the
    /// reference and will release it after its callback returns.
    bool unsubscribe(wait_queue_subscription_t &subscription);
    /// Notify every asynchronous subscriber without changing thread waiters.
    void notify_subscribers();

    void remove(thread_t *thread);

    void remove(process_t *process);

  private:
    void enqueue_locked(wait_context_t *context);
    void unlink_locked(wait_context_t *context);
    void queue_pending_locked(wait_context_t *context);
    thread_t *pop_pending_locked();
};

} // namespace task
