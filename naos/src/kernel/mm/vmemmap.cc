#include "kernel/mm/vmemmap.hpp"
#include "kernel/arch/mm.hpp"
#include "kernel/arch/paging.hpp"
#include "kernel/early_memory.hpp"
#include "kernel/log.hpp"
#include "kernel/mm/memblock.hpp"
#include "kernel/mm/memory.hpp"

KLOG_MODULE(mm);

namespace memory
{
namespace
{
static_assert((sizeof(page) & (sizeof(page) - 1)) == 0, "memory::page size must be a power of two");
static_assert(page_size % sizeof(page) == 0, "memory::page size must divide page_size");
static_assert((pages_per_section * sizeof(page)) % large_page_size == 0,
              "section vmemmap size must be a multiple of 2 MiB");

constexpr u64 section_bitmap_words = max_sections / 64;
constexpr u32 max_vmemmap_ranges = 256;

constinit u64 section_present_bitmap[section_bitmap_words]{};
constinit u64 section_full_bitmap[section_bitmap_words]{};
constinit vmemmap_mapped_range mapped_ranges[max_vmemmap_ranges]{};
constinit u32 mapped_range_count = 0;

// Subset of mapped_ranges belonging to partial (non-full) sections, sorted by start_pfn.
constinit vmemmap_mapped_range partial_ranges[max_vmemmap_ranges]{};
constinit u32 partial_range_count = 0;

constinit u64 total_backing_pages = 0;
constinit u64 total_present_sections = 0;
constinit u64 total_large_page_sections = 0;
constinit bool initialized = false;

void set_bitmap_bit(u64 *bitmap, u64 bit) noexcept { bitmap[bit >> 6] |= (1ULL << (bit & 63)); }

bool test_bitmap_bit(const u64 *bitmap, u64 bit) noexcept { return (bitmap[bit >> 6] & (1ULL << (bit & 63))) != 0; }

void record_mapped_range(u64 virt_start, u64 virt_end, pfn_t start_pfn, pfn_t end_pfn, bool large_page,
                         bool is_partial) noexcept
{
    if (mapped_range_count >= max_vmemmap_ranges)
        KLOG_PANIC("vmemmap mapped range table overflow");
    mapped_ranges[mapped_range_count++] = {virt_start, virt_end, start_pfn, end_pfn, large_page};
    if (is_partial)
    {
        if (partial_range_count >= max_vmemmap_ranges)
            KLOG_PANIC("vmemmap partial range table overflow");
        partial_ranges[partial_range_count++] = {virt_start, virt_end, start_pfn, end_pfn, large_page};
    }
}
} // namespace

bool pfn_valid(pfn_t pfn) noexcept
{
    const u64 sec = pfn >> (section_shift - pfn_shift);
    if (unlikely(sec >= max_sections))
        return false;
    if (unlikely(!test_bitmap_bit(section_present_bitmap, sec)))
        return false;
    if (likely(test_bitmap_bit(section_full_bitmap, sec)))
        return true;

    for (u32 i = 0; i < partial_range_count; ++i)
    {
        if (pfn < partial_ranges[i].start_pfn)
            return false;
        if (pfn < partial_ranges[i].end_pfn)
            return true;
    }
    return false;
}

namespace vmemmap
{
void init_bootstrap(arch::paging::page_table_t &paging) noexcept
{
    for (u64 i = 0; i < section_bitmap_words; ++i)
    {
        section_present_bitmap[i] = 0;
        section_full_bitmap[i] = 0;
    }
    mapped_range_count = 0;
    partial_range_count = 0;
    total_backing_pages = 0;
    total_present_sections = 0;
    total_large_page_sections = 0;

    const auto *regions = memblock_memory_regions();
    const u32 region_count = memblock_memory_count();
    if (region_count == 0)
        KLOG_PANIC("vmemmap::init_bootstrap called with empty memblock");

    constexpr u64 section_vmem_bytes = pages_per_section * sizeof(page);
    const u64 max_phys = memblock_max_phys_address();
    const u64 last_section = (max_phys + section_size - 1) >> section_shift;
    if (last_section > max_sections)
        KLOG_PANIC("vmemmap physical address exceeds max_memory_support max_phys={}", log::hex(max_phys));

    for (u64 sec = 0; sec < last_section; ++sec)
    {
        const u64 sec_phys_start = sec << section_shift;
        const u64 sec_phys_end = sec_phys_start + section_size;

        // Collect all 4 KiB-aligned vmemmap spans covering memblock regions in this section.
        struct span
        {
            u64 vstart;
            u64 vend;
        };
        span spans[memblock_max_regions]{};
        u32 span_count = 0;
        u64 covered_ram_bytes = 0;

        for (u32 r = 0; r < region_count; ++r)
        {
            const u64 r_start = regions[r].base;
            const u64 r_end = regions[r].end();
            if (r_end <= sec_phys_start || r_start >= sec_phys_end)
                continue;
            const u64 c_start = r_start > sec_phys_start ? r_start : sec_phys_start;
            const u64 c_end = r_end < sec_phys_end ? r_end : sec_phys_end;
            covered_ram_bytes += (c_end - c_start);

            const pfn_t pfn_start = c_start >> pfn_shift;
            const pfn_t pfn_end = c_end >> pfn_shift;
            const u64 v_start = align_down(vmemmap_bottom_address + pfn_start * sizeof(page), page_size);
            const u64 v_end = align_up(vmemmap_bottom_address + pfn_end * sizeof(page), page_size);

            if (span_count != 0 && v_start <= spans[span_count - 1].vend)
            {
                if (v_end > spans[span_count - 1].vend)
                    spans[span_count - 1].vend = v_end;
            }
            else
            {
                spans[span_count++] = {v_start, v_end};
            }
        }

        if (span_count == 0)
            continue;

        set_bitmap_bit(section_present_bitmap, sec);
        ++total_present_sections;

        // Prefer 2 MiB large-page mapping when the section has >= 256 MiB of usable RAM
        // (i.e. at least half of the 512 MiB section is populated).
        bool mapped_large = false;
        if (covered_ram_bytes >= section_size / 2)
        {
            const u64 backing_phys = memblock_alloc_phys(section_vmem_bytes, large_page_size, memblock_dma32_limit);
            if (backing_phys != 0)
            {
                bootstrap::clear(pa2va<void *>(phy_addr_t::from(backing_phys)), section_vmem_bytes);
                const u64 sec_vmem_start = vmemmap_bottom_address + (sec * pages_per_section) * sizeof(page);
                paging.bootstrap_big_page_map_to(reinterpret_cast<void *>(sec_vmem_start),
                                                 section_vmem_bytes / page_size, phy_addr_t::from(backing_phys),
                                                 arch::paging::flags::writable | arch::paging::flags::no_execute, 0);
                set_bitmap_bit(section_full_bitmap, sec);
                record_mapped_range(sec_vmem_start, sec_vmem_start + section_vmem_bytes, sec * pages_per_section,
                                    (sec + 1) * pages_per_section, true, false);
                total_backing_pages += section_vmem_bytes / page_size;
                ++total_large_page_sections;
                mapped_large = true;
            }
        }

        if (!mapped_large)
        {
            for (u32 s = 0; s < span_count; ++s)
            {
                const u64 bytes = spans[s].vend - spans[s].vstart;
                const u64 backing_phys = memblock_alloc_phys(bytes, page_size, memblock_dma32_limit);
                if (backing_phys == 0)
                    KLOG_PANIC("vmemmap 4KB backing allocation failed section={} bytes={}", sec, bytes);
                bootstrap::clear(pa2va<void *>(phy_addr_t::from(backing_phys)), bytes);
                paging.bootstrap_map_to(reinterpret_cast<void *>(spans[s].vstart), bytes / page_size,
                                        phy_addr_t::from(backing_phys),
                                        arch::paging::flags::writable | arch::paging::flags::no_execute, 0);
                const pfn_t start_pfn = (spans[s].vstart - vmemmap_bottom_address) / sizeof(page);
                const pfn_t end_pfn = (spans[s].vend - vmemmap_bottom_address) / sizeof(page);
                record_mapped_range(spans[s].vstart, spans[s].vend, start_pfn, end_pfn, false, true);
                total_backing_pages += bytes / page_size;
            }
        }
    }

    initialized = true;
    KLOG_INFO("vmemmap initialized sections={} large_sections={} backing_pages={} ({} KiB) page_size_bytes={}",
              total_present_sections, total_large_page_sections, total_backing_pages, total_backing_pages * 4,
              sizeof(page));
}

void visit_mapped_ranges(void (*callback)(const vmemmap_mapped_range &range, void *ctx), void *ctx) noexcept
{
    if (callback == nullptr)
        return;
    for (u32 i = 0; i < mapped_range_count; ++i)
        callback(mapped_ranges[i], ctx);
}

u64 backing_pages() noexcept { return total_backing_pages; }
u64 present_sections() noexcept { return total_present_sections; }
u64 large_page_sections() noexcept { return total_large_page_sections; }
bool is_initialized() noexcept { return initialized; }

} // namespace vmemmap
} // namespace memory
