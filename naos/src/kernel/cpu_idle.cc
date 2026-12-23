#include "kernel/cpu_idle.hpp"

namespace cpu_idle
{

void idle_enter(u64 expected_idle_ns) noexcept
{
    // Nothing to do when the next timer deadline is already due; returning lets
    // the idle loop process scheduling/timer work instead of sleeping past it.
    if (expected_idle_ns == 0)
        return;
    // STI delays interrupt recognition by one instruction so a pending IRQ is
    // taken after HLT has been entered, avoiding a lost wakeup.
    __asm__ __volatile__("sti\n\t hlt\n\t" : : : "memory");
}

void idle_exit() noexcept {}

} // namespace cpu_idle
