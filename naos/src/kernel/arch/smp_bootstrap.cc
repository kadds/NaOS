#include "kernel/arch/cpu.hpp"
#include "kernel/arch/cpu_info.hpp"
#include "kernel/arch/klib.hpp"
#include "kernel/arch/local_apic.hpp"
#include "kernel/arch/smp.hpp"
#include "kernel/common.hpp"
#include "kernel/log.hpp"
#include "kernel/mm/kasan.hpp"
#include "kernel/mm/memory.hpp"
#include "kernel/mm/vm.hpp"
#include "kernel/smp.hpp"
#include "kernel/task.hpp"
#include "kernel/timer.hpp"
#include <atomic>

KLOG_MODULE(arch);
namespace arch::SMP
{
std::atomic_int counter;
volatile void *ap_stack;
volatile void *ap_stack_phy;

void init()
{
    if (!cpu::current().is_bsp())
    {
        counter.fetch_sub(1);
        KLOG_INFO("AP {} ready at {}us", cpu::current().get_id(), timer::get_high_resolution_time());
        volatile u64 *stack = (volatile u64 *)memory::pa2va<u64 *>(phy_addr_t::from((u64)_ap_stack));
        *stack = 0;
        while (counter.load() > 0)
        {
            if (::SMP::panic_stop_requested())
                for (;;)
                    cpu_pause();
            cpu_pause();
        }
        return;
    }
    phy_addr_t code_start = phy_addr_t::from((byte *)_ap_code_start), code_end = phy_addr_t::from((byte *)_ap_code_end);
    phy_addr_t ap_start = phy_addr_t::from((byte *)base_ap_phy_addr);
    memcpy(memory::pa2va(ap_start), memory::pa2va(code_start), code_end - code_start);

    volatile u64 *stack = (volatile u64 *)memory::pa2va<u64 *>(phy_addr_t::from((u64)_ap_stack));
    volatile u32 *startup_flag = (volatile u32 *)memory::pa2va<u32 *>(phy_addr_t::from((u64)_ap_startup_spin_flag));
    // volatile u32 *ap_count = (volatile u32 *)memory::pa2va<u32 *>(phy_addr_t::from((u64)_ap_count));
    *startup_flag = 1;
    _mfence();

    KLOG_DEBUG("Sending INIT-IPI");
    APIC::local_post_init_IPI();

    timer::busywait(1000 * 10); // 10ms

    KLOG_DEBUG("Sending StartUP-IPI");
    APIC::local_post_start_up((u64)base_ap_phy_addr);
    timer::busywait(200); // Allow the AP to accept the first SIPI before retrying.
    APIC::local_post_start_up((u64)base_ap_phy_addr);
    cpu_info::cpu_mesh mesh;
    cpu_info::load_cpu_mesh(mesh);

    KLOG_INFO("detect cpu logic count {} core count {}", mesh.logic_num, mesh.core_num);

    u32 count = mesh.logic_num;
    u32 idx = 1;
    if (count > cpu::max_cpu_support)
    {
        KLOG_WARN("max cpu support {} but current machine cpus {}", cpu::max_cpu_support, count);
        count = cpu::max_cpu_support;
    }
#if defined(NAOS_KASAN_SHADOW)
    memory::kasan::initialize_use_after_return(count);
#endif
    counter = count;
    int aps = count - 1;
    cpu::allocate_ap_stack(aps);
    KLOG_DEBUG("Waiting for APs {} startup", aps);

    while (idx < count)
    {
        void *virtual_ap_stack = cpu::get_kernel_stack_bottom(idx);
        ap_stack = virtual_ap_stack;
        ap_stack_phy = cpu::get_kernel_stack_bottom_phy(idx)();
        u64 cpu_stack = (u64)virtual_ap_stack;
        _mfence();
        *stack = cpu_stack + memory::kernel_stack_size;
        _mfence();
        *startup_flag = 0;
        _mfence();

        while (*stack != 0)
        {
            if (::SMP::panic_stop_requested())
                for (;;)
                    cpu_pause();
            cpu_pause();
        }
        KLOG_DEBUG("Ap {} done", idx - 1);
        idx++;
    }

    KLOG_DEBUG("Bsp is arrived entrypoint");
    KLOG_DEBUG("Waiting for all processors to arrive entrypoint");
    while (counter.load() > 1)
    {
        if (::SMP::panic_stop_requested())
            for (;;)
                cpu_pause();
        cpu_pause();
    }
#if defined(NAOS_KASAN_SHADOW)
    memory::kasan::enable_use_after_return();
#endif
    counter.fetch_sub(1);
}
} // namespace arch::SMP
