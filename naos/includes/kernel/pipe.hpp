#pragma once

#include "kernel/errno.hpp"
#include "kernel/kobject.hpp"
#include "kernel/ucontext.hpp"
#include "kernel/wait.hpp"

namespace dev::pipe
{
class state final : public kobject
{
  public:
    static constexpr u64 capacity = 4096;

    state()
        : kobject(kobject::type_e::unknown)
    {
    }

    void acquire_endpoint(bool reader)
    {
        uctx::RawSpinLockUninterruptibleContext guard(lock_);
        if (reader)
            readers_++;
        else
            writers_++;
    }

    void release_endpoint(bool reader)
    {
        {
            uctx::RawSpinLockUninterruptibleContext guard(lock_);
            if (reader)
                readers_--;
            else
                writers_--;
        }
        if (reader)
            writable_waiters_.do_wake_up();
        else
            readable_waiters_.do_wake_up();
        notify_readiness();
    }

    i64 try_read(byte *output, u64 count)
    {
        if (output == nullptr)
            return EINVAL;
        if (count == 0)
            return 0;

        u64 copied = 0;
        {
            uctx::RawSpinLockUninterruptibleContext guard(lock_);
            if (size_ == 0)
                return writers_ == 0 ? 0 : EAGAIN;
            copied = count < size_ ? count : size_;
            for (u64 index = 0; index < copied; ++index)
                output[index] = bytes_[(head_ + index) % capacity];
            head_ = (head_ + copied) % capacity;
            size_ -= copied;
        }
        writable_waiters_.do_wake_up();
        notify_readiness();
        return static_cast<i64>(copied);
    }

    i64 try_write(const byte *input, u64 count)
    {
        if (input == nullptr)
            return EINVAL;
        if (count == 0)
            return 0;

        u64 copied = 0;
        {
            uctx::RawSpinLockUninterruptibleContext guard(lock_);
            if (readers_ == 0)
                return EPIPE;
            const u64 available = capacity - size_;
            if (available < count && count <= capacity)
                return EAGAIN;
            copied = count < available ? count : available;
            const auto tail = (head_ + size_) % capacity;
            for (u64 index = 0; index < copied; ++index)
                bytes_[(tail + index) % capacity] = input[index];
            size_ += copied;
        }
        readable_waiters_.do_wake_up();
        notify_readiness();
        return static_cast<i64>(copied);
    }

    bool readable() const
    {
        uctx::RawSpinLockUninterruptibleContext guard(lock_);
        return size_ != 0 || writers_ == 0;
    }

    bool write_ready(u64 count) const
    {
        uctx::RawSpinLockUninterruptibleContext guard(lock_);
        return readers_ == 0 || capacity - size_ >= (count <= capacity ? count : capacity);
    }

    bool can_read() const
    {
        uctx::RawSpinLockUninterruptibleContext guard(lock_);
        return size_ != 0 || writers_ == 0;
    }

    bool can_write() const
    {
        uctx::RawSpinLockUninterruptibleContext guard(lock_);
        return readers_ != 0 && size_ < capacity;
    }

    bool readers_closed() const
    {
        uctx::RawSpinLockUninterruptibleContext guard(lock_);
        return readers_ == 0;
    }

    bool writers_closed() const
    {
        uctx::RawSpinLockUninterruptibleContext guard(lock_);
        return writers_ == 0;
    }

    task::wait_queue_t &readable_waiters() { return readable_waiters_; }
    task::wait_queue_t &writable_waiters() { return writable_waiters_; }

  private:
    mutable lock::spinlock_t lock_;
    byte bytes_[capacity]{};
    u64 head_ = 0;
    u64 size_ = 0;
    u64 readers_ = 0;
    u64 writers_ = 0;
    task::wait_queue_t readable_waiters_;
    task::wait_queue_t writable_waiters_;
};

class stream_endpoint final : public kobject
{
  public:
    static constexpr kobject::type_e type_of() { return kobject::type_e::pipe_stream; }
    static constexpr bool read_once = true;

    stream_endpoint(handle_t<state> shared, bool reader)
        : kobject(type_of())
        , shared_(std::move(shared))
        , reader_(reader)
    {
    }

    bool capability_is_unique() const override { return false; }
    void on_capability_acquire(capability::location) override { shared_->acquire_endpoint(reader_); }
    void on_capability_release(capability::location) override { shared_->release_endpoint(reader_); }
    void on_capability_handoff(capability::location from, capability::location) override
    {
        shared_->release_endpoint(reader_);
        (void)from;
    }

    na_signal_t capability_signals() const override
    {
        if (reader_)
        {
            const bool is_readable = shared_->readable();
            return (is_readable ? NA_SIGNAL_READABLE : 0) | (shared_->writers_closed() ? NA_SIGNAL_PEER_CLOSED : 0);
        }
        return (shared_->can_write() ? NA_SIGNAL_WRITABLE : 0) |
               (shared_->readers_closed() ? NA_SIGNAL_PEER_CLOSED : 0);
    }

    bool reader() const { return reader_; }
    state &shared() { return *shared_; }

  private:
    const kobject &readiness_source() const noexcept override { return *shared_; }

    handle_t<state> shared_;
    bool reader_;
};
} // namespace dev::pipe
