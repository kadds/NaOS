#pragma once
#include "kernel/kobject.hpp"
#include "kernel/lock.hpp"
#include "kernel/wait.hpp"
#include "naos/abi.h"

namespace dev
{
class eventfd final : public kobject
{
  public:
    static constexpr type_e type_of() { return type_e::eventfd; }
    static constexpr u64 counter_max = UINT64_MAX - 1;

    eventfd(u64 initial, u32 flags);
    ~eventfd() override = default;

    u32 flags() const { return flags_; }
    na_signal_t capability_signals() const override;
    na_status_t read(u64 &value);
    na_status_t write(u64 value);

  private:
    bool can_read_locked() const { return count_ != 0; }
    bool can_write_locked(u64 value) const { return value <= counter_max - count_; }
    void publish_change();

    u32 flags_;
    mutable lock::spinlock_t lock_;
    u64 count_ = 0;
    task::wait_queue_t wait_queue_;
};
} // namespace dev
