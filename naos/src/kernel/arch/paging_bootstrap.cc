#include "kernel/arch/klib.hpp"
#include "kernel/arch/mm.hpp"
#include "kernel/arch/paging.hpp"
#include "kernel/arch/smp.hpp"
#include "kernel/common.hpp"
#include "kernel/mm/kasan.hpp"
#include "kernel/mm/memory.hpp"

namespace arch::paging
{
namespace
{
#if defined(NAOS_KASAN_SHADOW)
constexpr u64 kasan_shadow_offset = 0xdfffe00000000000UL;
// The BSP IDT is enabled before memory::init2() maps normal stack shadow.
// Pre-map its complete stack cluster so an early NMI or exception can enter
// on the dedicated stack without faulting in the compiler-generated prologue.
constexpr u64 early_bsp_stack_begin = memory::kernel_cpu_stack_bottom_address + memory::page_size;
constexpr u64 early_bsp_stack_end = memory::kernel_cpu_stack_bottom_address + memory::page_size * 4 +
                                    memory::kernel_stack_size + memory::exception_stack_size +
                                    memory::interrupt_stack_size + memory::exception_nmi_stack_size;
constexpr u64 early_shadow_begin_raw = kasan_shadow_offset + (early_bsp_stack_begin >> 3);
constexpr u64 early_shadow_end_raw = kasan_shadow_offset + ((early_bsp_stack_end - 1) >> 3) + 1;
constexpr u64 early_shadow_page_begin = early_shadow_begin_raw & ~(memory::page_size - 1);
constexpr u64 early_shadow_page_end = (early_shadow_end_raw + memory::page_size - 1) & ~(memory::page_size - 1);
constexpr u64 early_shadow_page_count = (early_shadow_page_end - early_shadow_page_begin) / memory::page_size;
alignas(memory::page_size)
    Unpaged_Bss_Section byte early_kasan_stack_shadow_pages[early_shadow_page_count * memory::page_size];
#endif

} // namespace

Unpaged_Text_Section u64 get_bits_unpaged(u64 addr, u8 start_bit, u8 bit_count)
{
    return (addr >> start_bit) & ((1 << (bit_count + 1)) - 1);
}

Unpaged_Text_Section void set_zero(void *p)
{
    u64 *page_entries = (u64 *)p;
    for (int i = 0; i < 512; i++)
    {
        page_entries[i] = 0;
    }
}

Unpaged_Data_Section(1) static u64 page_alloc_position;

const u64 tmp_base_flags = flags::present | flags::writable;

Unpaged_Text_Section void fill_stack_page_table(u64 base_virtual_addr, u64 phy_addr,
                                                u64 page_count = memory::kernel_stack_page_count)
{
    u64 *page_entries = (u64 *)base_tmp_page_entries;
    for (u64 i = 0; i < page_count; i++)
    {
        u64 pml4e_index = get_bits_unpaged(base_virtual_addr, 39, 8);
        u64 pdpe_index = get_bits_unpaged(base_virtual_addr, 30, 8);
        u64 pde_index = get_bits_unpaged(base_virtual_addr, 21, 8);
        u64 pte_index = get_bits_unpaged(base_virtual_addr, 12, 8);

        u64 *page_pdp_entries = (u64 *)(page_entries[pml4e_index] & 0xF'FFFF'FFFF'F000UL);

        if (page_pdp_entries == 0)
        {
            page_alloc_position += 0x1000;
            page_pdp_entries = (u64 *)page_alloc_position;
            set_zero(page_pdp_entries);
            page_entries[pml4e_index] = page_alloc_position | tmp_base_flags;
        }

        u64 *page_pd_entries = (u64 *)(page_pdp_entries[pdpe_index] & 0xF'FFFF'FFFF'F000UL);
        if (page_pd_entries == 0)
        {
            page_alloc_position += 0x1000;
            page_pd_entries = (u64 *)page_alloc_position;
            set_zero(page_pd_entries);
            page_pdp_entries[pdpe_index] = page_alloc_position | tmp_base_flags;
        }

        u64 *page_pt_entries = (u64 *)(page_pd_entries[pde_index] & 0xF'FFFF'FFFF'F000UL);
        if (page_pt_entries == 0)
        {
            page_alloc_position += 0x1000;
            page_pt_entries = (u64 *)page_alloc_position;
            set_zero(page_pt_entries);
            page_pd_entries[pde_index] = page_alloc_position | tmp_base_flags;
        }

        page_pt_entries[pte_index] = phy_addr | tmp_base_flags | flags::big_page;

        base_virtual_addr += memory::page_size;
        phy_addr += memory::page_size;
    }
}

Unpaged_Text_Section void temp_init(bool is_bsp)
{
    // map 0x0 -> 4GB
    // map 0xFFFF800000000000 -> 4GB
    // also map cpu_stack_bottom_address[0] -> 0x8XFFF-0x90000

    void *temp_pml4_addr = (void *)base_tmp_page_entries;
    if (is_bsp)
    {
        page_alloc_position = reinterpret_cast<u64>(&base_tmp_page_entries);
        u64 *page_entries = (u64 *)page_alloc_position;
        set_zero(page_entries);
        u64 target_phy = tmp_base_flags | flags::big_page;

        page_alloc_position += 0x1000;
        page_entries[0] = page_alloc_position + 3;
        page_entries[256] = page_alloc_position + 3;
        u64 *page_pdp_entries = (u64 *)page_alloc_position;
        set_zero(page_pdp_entries);

        for (int i = 0; i < 4; i++)
        {
            page_alloc_position += 0x1000;
            page_pdp_entries[i] = page_alloc_position + 3;

            u64 *page_pd_entries = (u64 *)page_alloc_position;
            for (int k = 0; k < 512; k++)
            {
                page_pd_entries[k] = target_phy;
                target_phy += 0x200000;
            }
        }

        __asm__ __volatile__("movq %0, %%cr3	\n\t" : : "r"(temp_pml4_addr) : "memory");

        // The temporary direct-map alias is used for physical pointers, while
        // kernel code is linked into the top 2 GiB for -mcmodel=kernel.
        // Make the exact linked image VMA executable before the BSP/AP entry
        // stubs transfer control to _kstart.
        const u64 image_begin = memory::align_down(reinterpret_cast<u64>(__kernel_image_start), memory::page_size);
        const u64 image_end = memory::align_up(reinterpret_cast<u64>(__kernel_image_end), memory::page_size);
        const u64 image_physical_begin = image_begin - memory::kernel_image_base;
        fill_stack_page_table(image_begin, image_physical_begin, (image_end - image_begin) / memory::page_size);

        u64 base = memory::kernel_cpu_stack_bottom_address + memory::page_size;
        fill_stack_page_table(base, 0x90000 - memory::page_size * memory::kernel_stack_page_count);
#if defined(NAOS_KASAN_SHADOW)
        fill_stack_page_table(early_shadow_page_begin, reinterpret_cast<u64>(early_kasan_stack_shadow_pages),
                              early_shadow_page_count);
#endif

        __asm__ __volatile__("movq %0, %%cr3	\n\t" : : "r"(temp_pml4_addr) : "memory");
    }
    else
    {
        __asm__ __volatile__("movq %0, %%cr3	\n\t" : : "r"(temp_pml4_addr) : "memory");
        auto phy = arch::SMP::ap_stack_phy;
        auto base = arch::SMP::ap_stack;
        fill_stack_page_table((u64)base, (u64)phy);
        __asm__ __volatile__("movq %0, %%cr3	\n\t" : : "r"(temp_pml4_addr) : "memory");
    }
}

void temp_update_uncached(void *virt, u64 pages)
{
    u64 base_virtual_addr = (u64)virt;
    u64 *page_entries = (u64 *)base_tmp_page_entries;
    for (u64 i = 0; i < pages; i++)
    {
        u64 pml4e_index = get_bits_unpaged(base_virtual_addr, 39, 8);
        u64 pdpe_index = get_bits_unpaged(base_virtual_addr, 30, 8);
        u64 pde_index = get_bits_unpaged(base_virtual_addr, 21, 8);
        u64 pte_index = get_bits_unpaged(base_virtual_addr, 12, 8);

        u64 *page_pdp_entries = (u64 *)(page_entries[pml4e_index] & 0xF'FFFF'FFFF'F000UL);

        u64 *page_pd_entries = (u64 *)(page_pdp_entries[pdpe_index] & 0xF'FFFF'FFFF'F000UL);

        u64 *page_pt_entries = (u64 *)(page_pd_entries[pde_index] & 0xF'FFFF'FFFF'F000UL);

        page_pt_entries[pte_index] |= flags::cache_disable | flags::write_through;

        base_virtual_addr += memory::page_size;
    }
    void *temp_pml4_addr = (void *)base_tmp_page_entries;
    __asm__ __volatile__("movq %0, %%cr3	\n\t" : : "r"(temp_pml4_addr) : "memory");
}

#if defined(NAOS_KASAN_SHADOW)
NAOS_KASAN_NOSAN u64 early_kasan_stack_shadow_page_address() { return early_shadow_page_begin; }

NAOS_KASAN_NOSAN u64 early_kasan_stack_shadow_page_count() { return early_shadow_page_count; }

NAOS_KASAN_NOSAN void map_early_kasan_stack_shadow(page_table_t &paging)
{
    const u64 shadow_page = early_kasan_stack_shadow_page_address();
    paging.bootstrap_map_to(reinterpret_cast<void *>(shadow_page), early_kasan_stack_shadow_page_count(),
                            phy_addr_t::from(reinterpret_cast<u64>(early_kasan_stack_shadow_pages)),
                            flags::writable | flags::no_execute, action_flags::shared_kernel);
}
#endif

} // namespace arch::paging
