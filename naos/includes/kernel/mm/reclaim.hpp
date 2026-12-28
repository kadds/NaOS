#pragma once

#include "kernel/common.hpp"
#include "kernel/kobject.hpp"
#include <atomic>

namespace memory
{

enum class memory_pressure_level : u32
{
    normal = 0,
    low = 1,
    critical = 2,
};

/// Read-only kobject exposed at `naos://kernel/memory/pressure` using the standard
/// Stream protocol + epoll readiness.
class memory_pressure_stream final : public kobject
{
  public:
    static constexpr kobject::type_e type_of() { return kobject::type_e::memory_pressure_stream; }

    memory_pressure_stream() noexcept;

    bool capability_is_unique() const override { return false; }
    na_signal_t capability_signals() const override;

    i64 read(byte *data, u64 size) noexcept;
    i64 write(const byte *data, u64 size) noexcept;

    void on_pressure_change(memory_pressure_level level) noexcept;

  private:
    std::atomic<u64> generation_{0};
};

struct shrinker
{
    const char *name = nullptr;
    u32 priority = 0; // Smaller number runs earlier
    u64 (*count_reclaimable)(void *ctx) noexcept = nullptr;
    u64 (*reclaim)(void *ctx, u64 target_pages) noexcept = nullptr;
    void *ctx = nullptr;
    shrinker *next = nullptr;
};

struct reclaim_stats_t
{
    u64 reclaimd_wakeups = 0;
    u64 direct_reclaim_runs = 0;
    u64 reclaimed_pages = 0;
    u64 oom_kills = 0;
    u32 pressure_level = 0;
};

namespace reclaim
{
/// Register a kernel shrinker in priority order (lower priority value runs first).
void register_shrinker(shrinker *s) noexcept;

/// Register built-in slab/magazine/KASAN shrinkers and spawn mm_reclaimd.
void init() noexcept;

/// Called from zone allocation path when free pages drop below WMARK_LOW / WMARK_MIN.
void notify_low_watermark(bool critical) noexcept;

/// Called from zone free path to transition pressure back to NORMAL when above WMARK_HIGH.
void check_pressure_recovery() noexcept;

/// Run all registered shrinkers in priority order; returns pages reclaimed.
u64 run_shrinkers(u64 target_pages) noexcept;

/// Reentrancy- and context-safe synchronous direct reclaim for sleepable paths.
u64 direct_reclaim(u64 target_pages) noexcept;

/// Invoke the kernel fallback OOM killer to terminate the highest-scoring killable user process.
/// Returns true if a victim was selected and signalled with SIGKILL.
bool try_oom_kill() noexcept;

memory_pressure_level current_pressure_level() noexcept;
reclaim_stats_t stats() noexcept;

/// Register a callback invoked on pressure level edge transitions (used by naos://kernel/memory/pressure).
void set_pressure_observer(void (*callback)(memory_pressure_level level) noexcept) noexcept;

} // namespace reclaim
} // namespace memory
