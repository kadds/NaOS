#pragma once
#include "handle.hpp"
#include "kernel/kobject.hpp"
#include "kernel/lock.hpp"
#include "naos/abi.h"

namespace task
{
struct process_t;
class process_object;
} // namespace task

namespace dev
{
class signalfd_object final : public kobject
{
  public:
    static constexpr type_e type_of() { return type_e::signalfd; }

    signalfd_object(task::process_t *process, handle_t<task::process_object> process_ref, u64 mask, u32 flags);
    ~signalfd_object() override;

    u32 flags() const { return flags_; }
    na_signal_t capability_signals() const override;
    void update_mask(u64 mask);
    na_status_t read(na_siginfo_t &info);

  protected:
    const kobject &readiness_source() const noexcept override;

  private:
    task::process_t *process_;
    handle_t<task::process_object> process_ref_;
    mutable lock::spinlock_t lock_;
    u64 mask_;
    u32 flags_;
};
} // namespace dev
