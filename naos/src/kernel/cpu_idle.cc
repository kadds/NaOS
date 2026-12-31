#include "kernel/cpu_idle.hpp"

#include "kernel/cmdline.hpp"
#include "kernel/cpu.hpp"
#include "kernel/timer.hpp"

namespace cpu_idle
{
namespace
{
u64 configured_idle_spin_ns() noexcept
{
    static i64 cached_ns = -1;
    if (likely(cached_ns >= 0))
        return static_cast<u64>(cached_ns);
    u64 us = cmdline::get_uint("idle_spin_us", 0);
    if (us > 20)
        us = 20;
    cached_ns = static_cast<i64>(us * 1000ULL);
    return static_cast<u64>(cached_ns);
}
} // namespace

void idle_enter(u64 expected_idle_ns) noexcept
{
    // Nothing to do when the next timer deadline is already due; returning lets
    // the idle loop process scheduling/timer work instead of sleeping past it.
    if (expected_idle_ns == 0)
        return;

    const u64 spin_ns = configured_idle_spin_ns();
    if (spin_ns != 0 && cpu::current_is_initialized())
    {
        const u64 budget = expected_idle_ns < spin_ns ? expected_idle_ns : spin_ns;
        const u64 start_ns = timer::get_high_resolution_time_ns();
        const auto &metrics = cpu::current().get_metrics();
        while (timer::get_high_resolution_time_ns() - start_ns < budget)
        {
            if (metrics.runqueue_length.load(std::memory_order_acquire) != 0)
                return;
            __asm__ __volatile__("pause" ::: "memory");
        }
    }

    // STI delays interrupt recognition by one instruction so a pending IRQ is
    // taken after HLT has been entered, avoiding a lost wakeup.
    __asm__ __volatile__("sti\n\t hlt\n\t" : : : "memory");
}

void idle_exit() noexcept {}

} // namespace cpu_idle
