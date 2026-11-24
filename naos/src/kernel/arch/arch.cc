#include "kernel/arch/arch.hpp"
#include "kernel/arch/cpu.hpp"
#include "kernel/arch/gdt.hpp"
#include "kernel/arch/idt.hpp"
#include "kernel/arch/paging.hpp"
#include "kernel/arch/tss.hpp"
#include "kernel/common.hpp"
#include "kernel/log.hpp"
#include "kernel/mm/memory.hpp"
#include "kernel/mm/mm.hpp"
#include "kernel/mm/vm.hpp"
#include "kernel/terminal.hpp"
KLOG_MODULE(arch);
namespace arch
{
void early_init(kernel_start_args *args)
{
    if (args != nullptr) /// bsp
    {
        // init serial device for logger when video device is preparing.
        if (args->fb_type != 1)
        {
            while (true)
                ;
            // KLOG_WARN("fb type not support");
        }

        KLOG_INFO("NaOS: Nano Operating System (arch X86_64)");

        KLOG_INFO("{}x{}", (u32)args->fb_width, (u32)args->fb_height);

        KLOG_INFO("Boot loader is {}", (const char *)args->boot_loader_name);
        if (sizeof(kernel_start_args) != args->size_of_struct)
        {
            KLOG_PANIC("Kernel args is invalid");
        }

        KLOG_INFO("Arch init");

        KLOG_INFO("Memory init");
        memory::init(args, 0x0);
    }
}

void init(const kernel_start_args *args)
{
    if (args != nullptr) /// bsp
    {
        cpu::init_bootstrap();

        KLOG_INFO("Paging init");
        paging::init();

        cpu::allocate_bsp_stack();

        KLOG_INFO("GDT init");
        gdt::init_after_paging_bootstrap();

        KLOG_INFO("TSS init");
        tss::init_bootstrap(0, phy_addr_t::from(0x0), memory::pa2va(phy_addr_t::from(0x80000)));

        cpu::init_data_bootstrap(0);
#if defined(NAOS_KASAN_SHADOW)
        paging::map_early_kasan_stack_shadow(memory::kernel_vm_info->paging());
#endif
        memory::kernel_vm_info->paging().load_bootstrap();

        memory::init2();
        tss::initialize_kasan_shadow();
        memory::activate_kasan();
        runtime_init(args);
        return;
    }
    runtime_init(nullptr);
}

} // namespace arch
