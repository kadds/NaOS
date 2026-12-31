#pragma once
#include "freelibcxx/delegate.hpp"
#include "kernel/common.hpp"
#include "kernel/static_key.hpp"
#include "kernel/types.hpp"
struct regs_t;

namespace cpu
{
class cpu_data_t;
}

namespace timer
{

using timer_handler = freelibcxx::delegate<void(timeclock::microsecond_t) noexcept>;
using watcher_id = u64;
constexpr watcher_id invalid_watcher_id = 0;

enum class nohz_mode : u8
{
    off,
    idle,
    full,
};

enum class tick_restart_reason : u8
{
    wakeup = 0,
    migrate_in = 1,
    rt_ready = 2,
    affinity = 3,
    housekeeping = 4,
    mode = 5,
    count = 6,
};

struct diagnostics_snapshot
{
    u64 late_deadlines = 0;
    u64 ap_registration_failures = 0;
    u64 stale_interrupts = 0;
    u64 source_arm_failures = 0;
    u64 timer_irqs = 0;
    u64 timer_irqs_spurious = 0;
    u64 early_fires = 0;
    u64 rearm_skipped = 0;
    u64 callbacks_run = 0;
    u64 tick_stops = 0;
    u64 tick_restarts = 0;
    u64 housekeeping_ticks = 0;
    u64 arm_count = 0;
    u64 arm_skipped = 0;
    u64 apic_reg_reads = 0;
    u64 apic_reg_writes = 0;
    u64 tsc_deadline_writes = 0;
    u64 sampler_hits = 0;
    u64 acct_boundary_events = 0;
    u64 nohz_idle_ns = 0;
    u64 nohz_busy_ns = 0;
    u64 tick_restart_reasons[static_cast<u64>(tick_restart_reason::count)]{};
};

void init();

///
/// \brief get current time
///
/// \note the time of each CPU is not synchronized
timeclock::microsecond_t get_high_resolution_time();
timeclock::nanosecond_t get_high_resolution_time_ns() noexcept;
bool high_resolution_time_is_cross_cpu_monotonic() noexcept;

diagnostics_snapshot diagnostics() noexcept;
/// Format one periodic diagnostics summary record (called from a log worker).
void emit_diagnostics_log();

extern kernel::patch::static_key_false full_nohz_key;
nohz_mode get_nohz_mode() noexcept;
const char *nohz_mode_name(nohz_mode mode) noexcept;
[[gnu::always_inline]] inline bool full_nohz_enabled() noexcept
{
    return kernel::patch::static_branch_unlikely(full_nohz_key);
}

///
/// Per-CPU scheduler tick / housekeeping integration.
///
void start_scheduler_tick_cpu() noexcept;
void request_tick_restart(cpu::cpu_data_t &owner, tick_restart_reason reason) noexcept;
/// Called by schedule() with the owning rq_lock held.  Transitions the CPU
/// tick state before committing the next thread.
void restore_tick_locked(cpu::cpu_data_t &owner, bool next_is_idle, bool can_busy_stop, u64 now_ns,
                         bool next_is_user) noexcept;
void resume_tick_for_housekeeping_locked(cpu::cpu_data_t &owner, u64 now_ns) noexcept;

/// Per-CPU profile sampling deadline slot (R4.1) and deadline query (R6.2).
void set_profile_deadline(timeclock::nanosecond_t deadline_ns, bool active) noexcept;
void note_sampler_hit() noexcept;
timeclock::nanosecond_t next_deadline_ns() noexcept;

void handle_due_fast(const regs_t *regs) noexcept;
void note_spurious_timer_irq() noexcept;

void busywait(timeclock::microsecond_t duration);

[[nodiscard]] watcher_id schedule_after(timeclock::microsecond_t duration, timer_handler handler);
[[nodiscard]] watcher_id schedule_at(timeclock::microsecond_t deadline, timer_handler handler);
bool cancel(watcher_id id);

} // namespace timer
