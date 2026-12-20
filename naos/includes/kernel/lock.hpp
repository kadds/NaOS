#pragma once
#include "arch/klib.hpp"
#include "kernel/common.hpp"
#include <atomic>

/// Locks do not disable interrupts; use ucontext guards where needed.
namespace lock
{
struct spinlock_t
{
  private:
    std::atomic<u32> next{0};
    std::atomic<u32> serving{0};

  public:
    spinlock_t() = default;
    spinlock_t(const spinlock_t &) = delete;
    spinlock_t &operator=(const spinlock_t &) = delete;

    void lock()
    {
        const auto ticket = next.fetch_add(1, std::memory_order_relaxed);
        while (serving.load(std::memory_order_acquire) != ticket)
            cpu_pause();
    }

    bool try_lock()
    {
        auto ticket = serving.load(std::memory_order_acquire);
        return next.compare_exchange_strong(ticket, ticket + 1, std::memory_order_acquire, std::memory_order_relaxed);
    }

    void unlock() { serving.store(serving.load(std::memory_order_relaxed) + 1, std::memory_order_release); }
};

/// Writer-preferring read/write lock. Pending writers and readers share a
/// single atomic word so reader admission cannot race writer registration.
struct rw_lock_t
{
  private:
    static constexpr u64 reader_mask = 0xffffffffUL;
    static constexpr u64 writer_waiting = 1UL << 32;
    static constexpr u64 writer_active = 1UL << 63;
    std::atomic<u64> state{0};
    spinlock_t writers;

  public:
    rw_lock_t() = default;
    rw_lock_t(const rw_lock_t &) = delete;
    rw_lock_t &operator=(const rw_lock_t &) = delete;

    bool try_lock_read()
    {
        auto value = state.load(std::memory_order_relaxed);
        return value < reader_mask &&
               state.compare_exchange_strong(value, value + 1, std::memory_order_acquire, std::memory_order_relaxed);
    }

    void lock_read()
    {
        while (!try_lock_read())
            cpu_pause();
    }

    bool try_lock_write()
    {
        if (!writers.try_lock())
            return false;
        u64 value = 0;
        if (state.compare_exchange_strong(value, writer_active, std::memory_order_acquire, std::memory_order_relaxed))
            return true;
        writers.unlock();
        return false;
    }

    void lock_write()
    {
        state.fetch_add(writer_waiting, std::memory_order_relaxed);
        writers.lock();
        for (;;)
        {
            auto value = state.load(std::memory_order_relaxed);
            if ((value & (reader_mask | writer_active)) == 0 &&
                state.compare_exchange_weak(value, (value - writer_waiting) | writer_active, std::memory_order_acquire,
                                            std::memory_order_relaxed))
                return;
            cpu_pause();
        }
    }

    void unlock_read()
    {
        const auto previous = state.fetch_sub(1, std::memory_order_release);
#ifdef _DEBUG
        if ((previous & reader_mask) == 0 || (previous & writer_active) != 0)
            __builtin_trap();
#endif
        (void)previous;
    }

    void unlock_write()
    {
        const auto previous = state.fetch_and(~writer_active, std::memory_order_release);
#ifdef _DEBUG
        if ((previous & writer_active) == 0 || (previous & reader_mask) != 0)
            __builtin_trap();
#endif
        (void)previous;
        writers.unlock();
    }
};
} // namespace lock
