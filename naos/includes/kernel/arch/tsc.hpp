#pragma once

#include "../time/event_clock.hpp"
#include "kernel/common.hpp"

namespace arch::TSC
{

/// Fixed-point TSC conversion parameters.  `ns_mult` uses a 32-bit shift for
/// cycles->nanoseconds; `tick_mult` uses a 48-bit shift for nanoseconds->ticks.
struct conversion
{
    u64 frequency_hz = 0;
    u64 ns_mult = 0;
    u64 tick_mult = 0;

    constexpr bool valid() const noexcept { return frequency_hz != 0 && ns_mult != 0 && tick_mult != 0; }
};

conversion make_conversion(u64 frequency_hz) noexcept;
u64 cycles_to_ns_with(const conversion &conv, u64 delta_cycles) noexcept;
u64 cycles_to_ns(u64 delta_cycles) noexcept;
/// Convert a relative deadline in nanoseconds to raw TSC ticks, rounding up.
/// The result is at least one tick and saturates at UINT64_MAX.
u64 ns_to_ticks_ceil(u64 delta_ns) noexcept;
void configure_frequency(u64 frequency_hz) noexcept;
u64 configured_frequency_hz() noexcept;
conversion configured_conversion() noexcept;
u64 calibrate_frequency(timeclock::event_clock &reference) noexcept;

class clock final : public ::timeclock::event_clock
{
  public:
    explicit clock(u64 known_frequency_hz = 0) noexcept
        : tsc_ticks_per_second_(known_frequency_hz)
    {
    }
    ~clock() override = default;

    bool start_cpu() noexcept override;
    void stop_cpu() noexcept override {}
    timeclock::nanosecond_t now_ns() noexcept override;
    const char *name() const noexcept override { return "tsc"; }
    bool cross_cpu_monotonic() const noexcept override { return cross_cpu_monotonic_; }

    bool calibrate(timeclock::event_clock &reference) noexcept;
    u64 frequency_hz() const noexcept { return tsc_ticks_per_second_; }

  private:
    u64 tsc_ticks_per_second_ = 0;
    u64 begin_tsc_ = 0;
    conversion conversion_{};
    bool cross_cpu_monotonic_ = false;
};

clock *make_event_clock(u64 known_frequency_hz = 0) noexcept;

} // namespace arch::TSC
