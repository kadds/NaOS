#include "kernel/arch/tsc.hpp"

#include "kernel/arch/cpu_info.hpp"
#include "kernel/arch/klib.hpp"
#include "kernel/mm/new.hpp"
#include "kernel/time/unsigned_math.hpp"

namespace arch::TSC
{
namespace
{
constexpr u64 calibration_duration_ns = 20'000'000;
constexpr u32 ns_shift = 32;
constexpr u32 tick_shift = 48;
conversion global_conversion{};

conversion make_conversion_unchecked(u64 frequency_hz) noexcept
{
    conversion result{};
    if (frequency_hz == 0)
        return result;
    result.frequency_hz = frequency_hz;

    const u64 ns_numerator = timeclock::nanoseconds_per_second * (u64{1} << ns_shift);
    const u64 rounded = ns_numerator + frequency_hz / 2;
    result.ns_mult = rounded / frequency_hz;

    u64 tick_mult = 0;
    if (!timeclock::unsigned_math::try_mul_div_ceil(frequency_hz, u64{1} << tick_shift,
                                                    timeclock::nanoseconds_per_second, tick_mult) ||
        tick_mult == 0)
    {
        result.ns_mult = 0;
        return result;
    }
    result.tick_mult = tick_mult;
    return result;
}
} // namespace

conversion make_conversion(u64 frequency_hz) noexcept { return make_conversion_unchecked(frequency_hz); }

u64 cycles_to_ns_with(const conversion &conv, u64 delta_cycles) noexcept
{
    if (!conv.valid())
        return 0;
    if (delta_cycles == 0)
        return 0;
    const u128 product = static_cast<u128>(delta_cycles) * conv.ns_mult;
    const u128 shifted = product >> ns_shift;
    if (shifted > static_cast<u128>(static_cast<u64>(-1)))
        return static_cast<u64>(-1);
    return static_cast<u64>(shifted);
}

u64 cycles_to_ns(u64 delta_cycles) noexcept { return cycles_to_ns_with(global_conversion, delta_cycles); }

u64 ns_to_ticks_ceil(u64 delta_ns) noexcept
{
    if (delta_ns == 0)
        return 1;
    if (!global_conversion.valid())
        return static_cast<u64>(-1);
    const u128 product = static_cast<u128>(delta_ns) * global_conversion.tick_mult;
    constexpr u128 fraction_mask = (static_cast<u128>(1) << tick_shift) - 1;
    const u128 shifted = product >> tick_shift;
    if (shifted > static_cast<u128>(static_cast<u64>(-1) - 1))
        return static_cast<u64>(-1);
    u64 ticks = static_cast<u64>(shifted);
    if ((product & fraction_mask) != 0)
        ++ticks;
    return ticks == 0 ? 1 : ticks;
}

void configure_frequency(u64 frequency_hz) noexcept
{
    if (frequency_hz == 0)
        return;
    if (global_conversion.frequency_hz == frequency_hz && global_conversion.valid())
        return;
    global_conversion = make_conversion_unchecked(frequency_hz);
}

u64 configured_frequency_hz() noexcept { return global_conversion.frequency_hz; }

conversion configured_conversion() noexcept { return global_conversion; }

u64 calibrate_frequency(timeclock::event_clock &reference) noexcept
{
    const u64 start_ns = reference.now_ns();
    const u64 start_tsc = read_tsc_ordered();
    u64 deadline = 0;
    if (!timeclock::try_add_nanoseconds(start_ns, calibration_duration_ns, deadline))
        return 0;
    while (reference.now_ns() < deadline)
        cpu_pause();

    const u64 elapsed_ns = reference.now_ns() - start_ns;
    const u64 elapsed_tsc = read_tsc_ordered() - start_tsc;
    if (elapsed_ns == 0 || elapsed_tsc == 0)
        return 0;
    u64 frequency = 0;
    if (!timeclock::unsigned_math::try_mul_div_floor(elapsed_tsc, timeclock::nanoseconds_per_second, elapsed_ns,
                                                     frequency) ||
        frequency == 0)
        return 0;
    return frequency;
}

bool clock::start_cpu() noexcept
{
    if (tsc_ticks_per_second_ == 0)
    {
        const auto info = cpu_info::get_tsc_cpuid15_info();
        if (info.has_frequency())
            tsc_ticks_per_second_ = info.frequency_hz();
    }
    if (tsc_ticks_per_second_ == 0)
        tsc_ticks_per_second_ = configured_frequency_hz();
    if (tsc_ticks_per_second_ == 0)
        return false;
    conversion_ = make_conversion_unchecked(tsc_ticks_per_second_);
    if (!conversion_.valid())
        return false;
    configure_frequency(tsc_ticks_per_second_);
    begin_tsc_ = read_tsc_ordered();
    cross_cpu_monotonic_ = cpu_info::has_feature(cpu_info::feature::nostop_tsc);
    return true;
}

timeclock::nanosecond_t clock::now_ns() noexcept
{
    if (!conversion_.valid())
        return 0;
    const u64 delta = read_tsc_ordered() - begin_tsc_;
    return cycles_to_ns_with(conversion_, delta);
}

bool clock::calibrate(timeclock::event_clock &reference) noexcept
{
    const u64 frequency = calibrate_frequency(reference);
    if (frequency == 0)
        return false;
    tsc_ticks_per_second_ = frequency;
    conversion_ = make_conversion_unchecked(frequency);
    if (!conversion_.valid())
        return false;
    configure_frequency(frequency);
    return true;
}

clock *make_event_clock(u64 known_frequency_hz) noexcept
{
    if (!cpu_info::has_feature(cpu_info::feature::constant_tsc))
        return nullptr;
    return memory::New<clock>(memory::KernelCommonAllocatorV, known_frequency_hz);
}

} // namespace arch::TSC
