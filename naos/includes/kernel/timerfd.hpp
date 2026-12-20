#pragma once
#include "kernel/kobject.hpp"
#include "kernel/lock.hpp"
#include "kernel/timer.hpp"
#include "kernel/wait.hpp"
#include "naos/abi.h"

namespace dev
{
class timerfd final : public kobject
{
  public:
    static constexpr type_e type_of() { return type_e::timerfd; }

    struct state
    {
        u64 interval_ns = 0;
        u64 remaining_ns = 0;
        bool armed = false;
    };

    timerfd(u32 clock_id, u32 flags);
    ~timerfd() override;

    u32 flags() const { return flags_; }
    na_signal_t capability_signals() const override;
    na_status_t settime(u32 flags, u64 interval_ns, u64 value_ns, state &old_state);
    na_status_t gettime(state &current);
    na_status_t read(u64 &expirations);

  private:
    struct shot;
    friend struct shot;

    static u64 clock_now_ns(u32 clock_id);
    static u64 monotonic_now_ns();
    void on_timer(u64 generation, u64 now_ns);
    void cancel_current(bool closing);

    u32 clock_id_;
    u32 flags_;
    mutable lock::spinlock_t lock_;
    task::wait_queue_t wait_queue_;
    u64 interval_ns_ = 0;
    u64 next_deadline_ns_ = 0;
    u64 expirations_ = 0;
    u64 generation_ = 0;
    bool armed_ = false;
    bool closing_ = false;
    timer::watcher_id watcher_ = timer::invalid_watcher_id;
    shot *shot_ = nullptr;
};
} // namespace dev
