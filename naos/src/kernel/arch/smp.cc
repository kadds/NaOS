#include "kernel/arch/smp.hpp"
#include "kernel/arch/cpu.hpp"
#include "kernel/arch/cpu_info.hpp"
#include "kernel/arch/klib.hpp"
#include "kernel/arch/local_apic.hpp"
#include "kernel/common.hpp"
#include "kernel/log.hpp"
#include "kernel/mm/kasan.hpp"
#include "kernel/mm/memory.hpp"
#include "kernel/mm/vm.hpp"
#include "kernel/smp.hpp"
#include "kernel/timer.hpp"
KLOG_MODULE(arch);
/**
 * ap startup memory:
 * 0x70000 ap startup code
 * 0x1000 ap startup page tables
 * kernel bsp stack -> 0x90000
 * ap stack -> 0x80000
 */

namespace arch::SMP
{
volatile bool tick = false;

void timer_tick(u64 pass, u64 user_data) { tick = true; }

} // namespace arch::SMP
