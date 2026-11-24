#include "kernel/arch/gdt.hpp"
#include "kernel/arch/klib.hpp"
#include "kernel/kernel.hpp"
namespace arch::gdt
{
Unpaged_Data_Section(3) Aligned(8) descriptor temp_gdt_init[3];
Unpaged_Data_Section(4) ptr_t gdt_before_ptr = {sizeof(temp_gdt_init) - 1, (u64)temp_gdt_init};

#pragma GCC diagnostic push
#pragma GCC diagnostic ignored "-Waddress-of-packed-member"
Unpaged_Text_Section void init_before_paging(bool is_bsp)
{
    if (is_bsp)
    {
        auto *temp_gdt = (u64 *)temp_gdt_init;
        temp_gdt[0] = 0;
        temp_gdt[1] = 0x0020980000000000;
        temp_gdt[2] = 0x0000920000000000;
        __asm__ __volatile__("lgdt	(%0)\n\t" : : "r"(&gdt_before_ptr) : "memory");
        _unpaged_reload_segment(0x08, 0x10);
    }
}
#pragma GCC diagnostic pop

void init_after_paging_bootstrap()
{
    __asm__ __volatile__("lgdt	(%0)\n\t" : : "r"(&gdt_after_ptr) : "memory");
    _reload_segment(gen_selector(selector_type::kernel_code, 0), gen_selector(selector_type::kernel_data, 0));
}
} // namespace arch::gdt
