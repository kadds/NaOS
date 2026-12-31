#include "kernel/arch/acpi/acpi.hpp"
#include "kernel/arch/alternative.hpp"
#include "kernel/arch/apic.hpp"
#include "kernel/arch/arch.hpp"
#include "kernel/arch/cpu.hpp"
#include "kernel/arch/cpu_info.hpp"
#include "kernel/arch/dev/serial/8042.hpp"
#include "kernel/arch/gdt.hpp"
#include "kernel/arch/idt.hpp"
#include "kernel/arch/io_apic.hpp"
#include "kernel/arch/local_apic.hpp"
#include "kernel/arch/paging.hpp"
#include "kernel/arch/pmu.hpp"
#include "kernel/arch/task.hpp"
#include "kernel/arch/tss.hpp"
#include "kernel/cmdline.hpp"
#include "kernel/log.hpp"
#include "kernel/mm/memory.hpp"
#include "kernel/patch.hpp"
#include "kernel/syscall.hpp"
#include "kernel/terminal.hpp"

KLOG_MODULE(arch);

namespace arch
{
namespace
{
void finish_init(const kernel_start_args *args)
{
    if (args != nullptr)
    {
        log::init();
        idt::enable();

        if (cmdline::get_bool("acpi", false))
        {
            KLOG_INFO("ACPI init");
            ACPI::init();
        }

        KLOG_INFO("APIC init");
        APIC::local_init();
        APIC::io_init();
        pmu::init_cpu(0);

        // Boot Point A: BSP single-core patching (alternatives + early static keys).
        task::init_xsave_mask();
        memory::primitives::enable_cpu_features(cpu_info::has_feature(cpu_info::feature::erms),
                                                cpu_info::has_feature(cpu_info::feature::fsrm));
        cpu::mark_initialized();
        kernel::patch::init_early();

        if (cmdline::get_bool("pcid", true))
        {
            const bool enabled = paging::enable_pcid();
            KLOG_INFO("PCID: {} (INVPCID: {})", enabled ? "enabled" : "unsupported",
                      (enabled && cpu_info::has_feature(cpu_info::feature::invpcid)) ? "yes" : "no");
        }
        KLOG_INFO("Arch init done");
        return;
    }

    const auto cpuid = cpu::init_runtime();
    gdt::init_after_paging();
    cpu::activate_current_data(cpuid);
    tss::init_runtime(cpuid, phy_addr_t::from(0x0), memory::pa2va(phy_addr_t::from(0x10000)));
    cpu::init_data_runtime(cpuid);
    idt::init_after_paging();
    APIC::local_init();
    pmu::init_cpu(cpuid);
    arch::patch::verify_ap_features(cpuid);
    if (cmdline::get_bool("pcid", true))
    {
        (void)paging::enable_pcid();
    }
}
} // namespace

void runtime_init(const kernel_start_args *args)
{
    if (args != nullptr)
    {
        cpu_info::init();
        paging::initialize_non_available_aliases();
        paging::flush_caches_for_kernel_mapping_transition();
        KLOG_INFO("IDT init");
        idt::init_after_paging();
        term::early_init(const_cast<kernel_start_args *>(args));
        cmdline::init();
        term::reset_early_paging();
        naos::syscall::initialize();
    }
    finish_init(args);
}

void init2()
{
    if (cpu::current().is_bsp() && cmdline::get_bool("acpi", false))
        ACPI::enable();
}

void post_init()
{
    if (cpu::current().is_bsp() && cmdline::get_bool("acpi", false))
        ACPI::start_deferred_services();
}

void init_drivers()
{
    device::chip8042::init();
    (void)APIC::enable_interrupt_remapping_if_safe();
}
} // namespace arch
