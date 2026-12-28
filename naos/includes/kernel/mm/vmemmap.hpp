#pragma once

#include "kernel/arch/mm.hpp"
#include "kernel/common.hpp"
#include "kernel/mm/page.hpp"

namespace arch::paging
{
class page_table_t;
} // namespace arch::paging

namespace memory
{
using pfn_t = u64;

constexpr u64 pfn_shift = 12;
constexpr u64 section_shift = 29; // 512 MiB per section
constexpr u64 section_size = 1ULL << section_shift;
constexpr u64 pages_per_section = section_size >> pfn_shift;      // 131,072 pages
constexpr u64 max_sections = max_memory_support >> section_shift; // 2,048 sections for 1 TiB

struct vmemmap_mapped_range
{
    u64 virt_start = 0;
    u64 virt_end = 0;
    pfn_t start_pfn = 0;
    pfn_t end_pfn = 0;
    bool large_page = false;
};

namespace vmemmap
{
/// Map vmemmap backing pages for all memblock memory regions into the bootstrap
/// kernel page table. Must be called during paging::init() before load_bootstrap().
void init_bootstrap(arch::paging::page_table_t &paging) noexcept;

/// Visit every mapped vmemmap virtual range (for KASAN shadow mapping & diagnostics).
void visit_mapped_ranges(void (*callback)(const vmemmap_mapped_range &range, void *ctx), void *ctx) noexcept;

/// Total 4 KiB physical pages allocated as vmemmap backing storage.
u64 backing_pages() noexcept;

/// Total sections marked present.
u64 present_sections() noexcept;

/// Total sections mapped with 2 MiB large pages.
u64 large_page_sections() noexcept;

/// True after init_bootstrap() has populated the mapping metadata.
bool is_initialized() noexcept;
} // namespace vmemmap

bool pfn_valid(pfn_t pfn) noexcept;

NAOS_ALWAYS_INLINE page *vmemmap_base() noexcept { return reinterpret_cast<page *>(vmemmap_bottom_address); }

NAOS_ALWAYS_INLINE page *pfn_to_page(pfn_t pfn) noexcept { return vmemmap_base() + pfn; }

NAOS_ALWAYS_INLINE pfn_t page_to_pfn(const page *p) noexcept { return static_cast<pfn_t>(p - vmemmap_base()); }

NAOS_ALWAYS_INLINE phy_addr_t page_to_pa(const page *p) noexcept
{
    return phy_addr_t::from(page_to_pfn(p) << pfn_shift);
}

NAOS_ALWAYS_INLINE page *pa_to_page(phy_addr_t pa) noexcept
{
    const pfn_t pfn = reinterpret_cast<u64>(pa.get()) >> pfn_shift;
    if (unlikely(!pfn_valid(pfn)))
        return nullptr;
    return pfn_to_page(pfn);
}

NAOS_ALWAYS_INLINE page *va_to_page(const void *va) noexcept
{
    const u64 addr = reinterpret_cast<u64>(va);
    if (unlikely(addr < fixed_memory_bottom_address || addr >= fixed_memory_top_address))
        return nullptr;
    return pa_to_page(phy_addr_t::from(addr - linear_addr_offset));
}

} // namespace memory
