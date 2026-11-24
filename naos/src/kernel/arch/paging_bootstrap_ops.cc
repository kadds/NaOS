#include "kernel/arch/klib.hpp"
#include "kernel/arch/mm.hpp"
#include "kernel/arch/paging.hpp"
#include "kernel/common.hpp"
#include "kernel/kernel.hpp"
#include "kernel/log.hpp"
#include "kernel/mm/kasan.hpp"
#include "kernel/mm/memory.hpp"
#include "kernel/mm/vm.hpp"
#include "kernel/mm/zone.hpp"
#include <new>

namespace arch::paging
{
KLOG_MODULE(arch);

namespace
{
constexpr u64 address_mask = 0xF'FFFF'FFFF'F000UL;
constexpr u64 present_writable = flags::present | flags::writable;

template <typename Table> NAOS_KASAN_NOSAN Table *allocate_table()
{
    void *const storage = memory::global_zones->bootstrap_try_allocate(sizeof(Table), memory::page_size);
    if (storage == nullptr)
        KLOG_PANIC("bootstrap page-table allocation failed bytes={}", sizeof(Table));

    auto *const table = new (storage) Table(bootstrap_tag);
    auto *const metadata = memory::global_zones->bootstrap_get_page(table);
    if (metadata == nullptr)
        KLOG_PANIC("bootstrap page table is outside managed memory address={}", log::hex(table));
    metadata->set_page_table_counter(0);
    return table;
}

NAOS_KASAN_NOSAN void count_child_table(void *table)
{
    auto *const metadata = memory::global_zones->bootstrap_get_page(table);
    if (metadata == nullptr)
        KLOG_PANIC("bootstrap page-table parent is outside managed memory address={}", log::hex(table));
    metadata->add_page_table_counter();
}

NAOS_KASAN_NOSAN pdpt *ensure_pdpt(pml4t *root, int pml4_index)
{
    auto &entry = (*root)[pml4_index];
    if (entry.is_present())
        return memory::pa2va<pdpt *>(phy_addr_t::from(entry.data & address_mask));

    auto *const next = allocate_table<pdpt>();
    count_child_table(root);
    entry.data = (reinterpret_cast<u64>(memory::va2pa(next)()) & address_mask) | present_writable;
    return next;
}

NAOS_KASAN_NOSAN pdt *ensure_pdt(pdpt *parent, int pml4_index, int pdpt_index)
{
    auto &entry = (*parent)[pdpt_index];
    if (entry.is_present() && !entry.is_big_page())
        return memory::pa2va<pdt *>(phy_addr_t::from(entry.data & address_mask));
    if (entry.is_present())
        KLOG_PANIC("bootstrap page-table mapping collides with a 1GB page pml4={} pdpt={}", pml4_index, pdpt_index);

    auto *const next = allocate_table<pdt>();
    count_child_table(parent);
    entry.data = (reinterpret_cast<u64>(memory::va2pa(next)()) & address_mask) | present_writable;
    return next;
}

NAOS_KASAN_NOSAN pt *ensure_pt(pdpt *parent, pdt *directory, int pdpt_index, int pde_index)
{
    auto &entry = (*directory)[pde_index];
    if (entry.is_present() && !entry.is_big_page())
        return memory::pa2va<pt *>(phy_addr_t::from(entry.data & address_mask));
    if (entry.is_present())
        KLOG_PANIC("bootstrap page-table mapping collides with a 2MB page pdpt={} pde={}", pdpt_index, pde_index);

    auto *const next = allocate_table<pt>();
    count_child_table(directory);
    entry.data = (reinterpret_cast<u64>(memory::va2pa(next)()) & address_mask) | present_writable;
    return next;
}

NAOS_KASAN_NOSAN void split_address(u64 address, int &pml4_index, int &pdpt_index, int &pde_index, int &pte_index)
{
    pml4_index = static_cast<int>((address >> 39) & 0x1ff);
    pdpt_index = static_cast<int>((address >> 30) & 0x1ff);
    pde_index = static_cast<int>((address >> 21) & 0x1ff);
    pte_index = static_cast<int>((address >> 12) & 0x1ff);
}

NAOS_KASAN_NOSAN void count_leaf_table(void *table)
{
    auto *const metadata = memory::global_zones->bootstrap_get_page(table);
    if (metadata == nullptr)
        KLOG_PANIC("bootstrap leaf table is outside managed memory address={}", log::hex(table));
    metadata->add_page_table_counter();
}
} // namespace

NAOS_KASAN_NOSAN bool enable_nx()
{
    u32 eax = 0x80000000;
    u32 ebx = 0;
    u32 ecx = 0;
    u32 edx = 0;
    __asm__ __volatile__("cpuid" : "+a"(eax), "=b"(ebx), "=c"(ecx), "=d"(edx));
    if (eax < 0x80000001)
        return false;

    eax = 0x80000001;
    __asm__ __volatile__("cpuid" : "+a"(eax), "=b"(ebx), "=c"(ecx), "=d"(edx));
    constexpr u32 nx_feature_bit = 1u << 20;
    if ((edx & nx_feature_bit) == 0)
        return false;

    constexpr u32 efer_msr = 0xC0000080;
    constexpr u64 efer_nxe = 1ull << 11;
    const u64 efer = _rdmsr(efer_msr);
    if ((efer & efer_nxe) == 0)
        _wrmsr(efer_msr, efer | efer_nxe);
    return true;
}

NAOS_KASAN_NOSAN page_table_t::page_table_t(bootstrap_tag_t)
    : base_(allocate_table<pml4t>())
    , self_(true)
{
}

NAOS_KASAN_NOSAN void page_table_t::bootstrap_prepare_kernel_space()
{
    for (int pml4_index = 256; pml4_index < 512; ++pml4_index)
        (void)ensure_pdpt(base_, pml4_index);
}

NAOS_KASAN_NOSAN void page_table_t::bootstrap_map_to(void *virt_start, size_t pages, phy_addr_t phy_start,
                                                     u64 map_flags, u64 actions)
{
    (void)actions;
    u64 address = reinterpret_cast<u64>(virt_start);
    if ((address & (frame_size::size_4kb - 1)) != 0 ||
        (reinterpret_cast<u64>(phy_start()) & (frame_size::size_4kb - 1)) != 0)
        KLOG_PANIC("bootstrap 4KB mapping is unaligned virtual={} physical={}", log::hex(address),
                   log::hex(phy_start.get()));

    map_flags |= flags::present;
    while (pages != 0)
    {
        int pml4_index = 0, pdpt_index = 0, pde_index = 0, pte_index = 0;
        split_address(address, pml4_index, pdpt_index, pde_index, pte_index);
        auto *const pdpt_table = ensure_pdpt(base_, pml4_index);
        auto *const directory = ensure_pdt(pdpt_table, pml4_index, pdpt_index);
        auto *const table = ensure_pt(pdpt_table, directory, pdpt_index, pde_index);
        auto &entry = (*table)[pte_index];
        if (!entry.is_present())
            count_leaf_table(table);
        entry.data = (reinterpret_cast<u64>(phy_start()) & address_mask) | (map_flags & 0x8000'0000'0000'01ffUL);

        address += frame_size::size_4kb;
        phy_start += frame_size::size_4kb;
        --pages;
    }
}

NAOS_KASAN_NOSAN void page_table_t::bootstrap_big_page_map_to(void *virt_start, size_t pages, phy_addr_t phy_start,
                                                              u64 map_flags, u64 actions)
{
    (void)actions;
    u64 address = reinterpret_cast<u64>(virt_start);
    if ((address & (frame_size::size_2mb - 1)) != 0 || (pages & (big_pages - 1)) != 0 ||
        (reinterpret_cast<u64>(phy_start()) & (frame_size::size_2mb - 1)) != 0)
        KLOG_PANIC("bootstrap 2MB mapping is unaligned virtual={} physical={} pages={}", log::hex(address),
                   log::hex(phy_start.get()), pages);

    map_flags |= flags::present | flags::big_page;
    while (pages != 0)
    {
        int pml4_index = 0, pdpt_index = 0, pde_index = 0, pte_index = 0;
        split_address(address, pml4_index, pdpt_index, pde_index, pte_index);
        auto *const pdpt_table = ensure_pdpt(base_, pml4_index);
        auto *const directory = ensure_pdt(pdpt_table, pml4_index, pdpt_index);
        auto &entry = (*directory)[pde_index];
        if (!entry.is_present())
            count_leaf_table(directory);
        entry.data = (reinterpret_cast<u64>(phy_start()) & address_mask) | (map_flags & 0x8000'0000'0000'01ffUL);

        address += frame_size::size_2mb;
        phy_start += frame_size::size_2mb;
        pages -= big_pages;
    }
}

NAOS_KASAN_NOSAN void page_table_t::bootstrap_huge_page_map_to(void *virt_start, size_t pages, phy_addr_t phy_start,
                                                               u64 map_flags, u64 actions)
{
    (void)actions;
    u64 address = reinterpret_cast<u64>(virt_start);
    if ((address & (frame_size::size_1gb - 1)) != 0 || (pages & (huge_pages - 1)) != 0 ||
        (reinterpret_cast<u64>(phy_start()) & (frame_size::size_1gb - 1)) != 0)
        KLOG_PANIC("bootstrap 1GB mapping is unaligned virtual={} physical={} pages={}", log::hex(address),
                   log::hex(phy_start.get()), pages);

    map_flags |= flags::present | flags::huge_page;
    while (pages != 0)
    {
        int pml4_index = 0, pdpt_index = 0, pde_index = 0, pte_index = 0;
        split_address(address, pml4_index, pdpt_index, pde_index, pte_index);
        auto *const pdpt_table = ensure_pdpt(base_, pml4_index);
        auto &entry = (*pdpt_table)[pdpt_index];
        if (!entry.is_present())
            count_leaf_table(pdpt_table);
        entry.data = (reinterpret_cast<u64>(phy_start()) & address_mask) | (map_flags & 0x8000'0000'0000'01ffUL);

        address += frame_size::size_1gb;
        phy_start += frame_size::size_1gb;
        pages -= huge_pages;
    }
}

NAOS_KASAN_NOSAN bool page_table_t::bootstrap_has_flags(void *virt_start, u64 requested_flags)
{
    const u64 address = reinterpret_cast<u64>(virt_start) & ~(frame_size::size_4kb - 1);
    int pml4_index = 0, pdpt_index = 0, pde_index = 0, pte_index = 0;
    split_address(address, pml4_index, pdpt_index, pde_index, pte_index);
    requested_flags |= flags::present;

    const auto &pml4e = (*base_)[pml4_index];
    if ((pml4e.flags() & requested_flags) != requested_flags)
        return false;
    auto *const pdpt_table = memory::pa2va<pdpt *>(phy_addr_t::from(pml4e.data & address_mask));
    auto &pdpe = (*pdpt_table)[pdpt_index];
    if ((pdpe.flags() & requested_flags) != requested_flags)
        return false;
    if (pdpe.is_big_page())
        return true;
    auto *const directory = memory::pa2va<pdt *>(phy_addr_t::from(pdpe.data & address_mask));
    auto &pde = (*directory)[pde_index];
    if ((pde.flags() & requested_flags) != requested_flags)
        return false;
    if (pde.is_big_page())
        return true;
    auto *const table = memory::pa2va<pt *>(phy_addr_t::from(pde.data & address_mask));
    return ((*table)[pte_index].flags() & requested_flags) == requested_flags;
}

NAOS_KASAN_NOSAN void init()
{
    (void)enable_nx();
    auto &kernel_paging = memory::kernel_vm_info->paging();
    kernel_paging.bootstrap_prepare_kernel_space();

    u64 mapped_bytes = memory::get_max_maped_memory();
    if (mapped_bytes > memory::max_memory_support)
        KLOG_PANIC("Not support such a large memory. Current maximum memory detected {}. Maximum memory supported {}.",
                   mapped_bytes, memory::max_memory_support);

    const auto virt_start = reinterpret_cast<void *>(memory::minimum_kernel_addr);
    mapped_bytes = memory::align_up(mapped_bytes, frame_size::size_2mb);
    kernel_paging.bootstrap_big_page_map_to(virt_start, mapped_bytes / memory::page_size, phy_addr_t::from(0),
                                            flags::writable, 0);
    KLOG_DEBUG("Paging at 2MB granularity");

    const u64 image_begin = memory::align_down(reinterpret_cast<u64>(__kernel_image_start), memory::page_size);
    const u64 image_end = memory::align_up(reinterpret_cast<u64>(__kernel_image_end), memory::page_size);
    const u64 image_physical_begin = image_begin - memory::kernel_image_base;
    kernel_paging.bootstrap_map_to(reinterpret_cast<void *>(image_begin), (image_end - image_begin) / memory::page_size,
                                   phy_addr_t::from(image_physical_begin), flags::writable, 0);
    KLOG_DEBUG("Map address {}-{} -> {}-{}", log::hex(0), log::hex(mapped_bytes), virt_start,
               log::hex(memory::minimum_kernel_addr + mapped_bytes));
}

NAOS_KASAN_NOSAN void init_ap()
{
    (void)enable_nx();
    auto &kernel_paging = memory::kernel_vm_info->paging();
    __asm__ __volatile__("mfence\n\twbinvd\n\tmfence" : : : "memory");
    kernel_paging.load_bootstrap();
}

NAOS_KASAN_NOSAN void page_table_t::load_bootstrap()
{
    const u64 physical_base = reinterpret_cast<u64>(base_) - memory::linear_addr_offset;
    __asm__ __volatile__("movq %0, %%cr3\t\n\t" : : "r"(physical_base) : "memory");
}
} // namespace arch::paging
