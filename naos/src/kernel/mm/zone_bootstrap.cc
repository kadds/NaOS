#include "kernel/arch/mm.hpp"
#include "kernel/common.hpp"
#include "kernel/log.hpp"
#include "kernel/mm/kasan.hpp"
#include "kernel/mm/memory.hpp"
#include "kernel/mm/zone.hpp"

namespace memory
{
KLOG_MODULE(mm);

zone::zone(phy_addr_t start, phy_addr_t end, phy_addr_t danger_beg, phy_addr_t danger_end)
    : start(start)
    , end(end)
{
    page_count = (end - start) / (page_size + sizeof(page));
    page_count--;

    const u64 page_bytes = sizeof(page) * page_count;
    const phy_addr_t page_address = align_down(end - page_bytes, page_size);
    page_array = memory::pa2va<page *>(end - page_bytes);
    for (u64 index = 0; index < page_count; ++index)
        new (&page_array[index]) page();

    allocate_end = start + static_cast<ptrdiff_t>(page_count * page_size);
    impl = nullptr;

    if (page_address >= danger_beg && page_address < danger_end)
        KLOG_PANIC("Zone page/buddy allocate failed at {}-{}, required {}{}", log::hex(start()), log::hex(end()),
                   page_bytes, '.');
}

void zones::tag_alloc(phy_addr_t start, phy_addr_t end)
{
    kassert(start <= end, "address check fail");

    for (int index = 0; index < active_zones(); ++index)
    {
        auto &candidate = zone_array_[index];
        const phy_addr_t begin = start > candidate.range_beg() ? start : candidate.range_beg();
        const phy_addr_t finish = end < candidate.range_end() ? end : candidate.range_end();
        if (begin < finish)
            candidate.tag_alloc(begin, finish);
    }
}

void zone::tag_alloc(phy_addr_t begin, phy_addr_t end)
{
    kassert(begin <= end, "address check fail");
    const u64 zone_begin = reinterpret_cast<u64>(start.get());
    const u64 zone_end = reinterpret_cast<u64>(allocate_end.get());
    const u64 range_begin =
        reinterpret_cast<u64>(begin.get()) > zone_begin ? reinterpret_cast<u64>(begin.get()) : zone_begin;
    const u64 range_end = reinterpret_cast<u64>(end.get()) < zone_end ? reinterpret_cast<u64>(end.get()) : zone_end;
    if (range_begin >= range_end)
        return;

    const u64 first = (range_begin - zone_begin) / memory::page_size;
    const u64 last = (range_end - zone_begin + memory::page_size - 1) / memory::page_size;
    for (u64 index = first; index < last; ++index)
    {
        if (!page_array[index].has_flags(page::buddy_unavailable))
        {
            page_array[index].add_flags(page::buddy_unavailable);
            ++reserved_page_count;
        }
    }
}

phy_addr_t zone::bootstrap_malloc(u64 pages, u64 align)
{
    if (pages == 0 || align == 0 || (align & (align - 1)) != 0)
        return nullptr;

    const u64 base = reinterpret_cast<u64>(start.get());
    const auto align_index = [base, align](u64 index) {
        const u64 address = base + index * memory::page_size;
        const u64 aligned = (address + align - 1) & ~(align - 1);
        return (aligned - base) / memory::page_size;
    };

    for (u64 pass = 0; pass < 2; ++pass)
    {
        const u64 limit = pass == 0 ? page_count : bootstrap_next_page;
        u64 index = align_index(pass == 0 ? bootstrap_next_page : 0);
        while (index < limit && pages <= limit - index)
        {
            u64 conflict = index + pages;
            for (u64 scan = index; scan < index + pages; ++scan)
            {
                if (page_array[scan].has_flags(page::buddy_unavailable))
                {
                    conflict = scan;
                    break;
                }
            }
            if (conflict != index + pages)
            {
                index = align_index(conflict + 1);
                continue;
            }

            for (u64 allocated = index; allocated < index + pages; ++allocated)
            {
                page_array[allocated].add_flags(page::buddy_unavailable);
                page_array[allocated].add_ref_count();
            }
            reserved_page_count += pages;
            bootstrap_next_page = index + pages;
            return start + static_cast<ptrdiff_t>(index * memory::page_size);
        }
    }
    return nullptr;
}

void zone::bootstrap_free(phy_addr_t address)
{
    const i64 offset = address - start;
    if (offset < 0 || static_cast<u64>(offset) >= page_count * page_size ||
        (static_cast<u64>(offset) & (page_size - 1)) != 0)
        KLOG_PANIC("bootstrap buddy free address is outside zone address={}", log::hex(address.get()));

    page *const allocated_page = page_array + static_cast<u64>(offset) / page_size;
    if (allocated_page->get_ref_count() == 0)
        KLOG_PANIC("bootstrap buddy free has no reference address={}", log::hex(address.get()));
    allocated_page->remove_ref_count();
    if (allocated_page->get_ref_count() != 0)
        return;

    allocated_page->remove_flags(page::buddy_unavailable);
    if (reserved_page_count == 0)
        KLOG_PANIC("bootstrap reserved page counter underflow address={}", log::hex(address.get()));
    --reserved_page_count;
    const u64 index = static_cast<u64>(allocated_page - page_array);
    if (index < bootstrap_next_page)
        bootstrap_next_page = index;
}

page *zone::bootstrap_address_to_page(phy_addr_t address) const
{
    const i64 offset = address - start;
    if (unlikely(offset < 0 || static_cast<u64>(offset) >= page_count * page_size))
        KLOG_PANIC("bootstrap physical address is outside zone ptr={} zone_start={} offset={} pages={}",
                   log::hex(address.get()), log::hex(start.get()), offset, page_count);
    return page_array + static_cast<u64>(offset) / page_size;
}

void *zones::bootstrap_allocate(size_t size, size_t align) noexcept
{
    if (size == 0 || align == 0 || (align & (align - 1)) != 0 || size > ~size_t{0} - (page_size - 1))
        KLOG_PANIC("invalid bootstrap buddy allocation size={} alignment={}", size, align);

    const u64 pages = align_up(size, page_size) / page_size;
    for (int index = 0; index < active_zones(); ++index)
    {
        zone &candidate = zone_array_[index];
        const phy_addr_t physical = candidate.bootstrap_malloc(pages, align);
        if (physical == nullptr)
            continue;
        return reinterpret_cast<void *>(reinterpret_cast<u64>(physical.get()) + linear_addr_offset);
    }
    KLOG_PANIC("bootstrap buddy allocation failed pages={} alignment={}", pages, align);
    return nullptr;
}

void *zones::bootstrap_try_allocate(size_t size, size_t align) noexcept
{
    if (size == 0 || align == 0 || (align & (align - 1)) != 0 || size > ~size_t{0} - (page_size - 1))
        return nullptr;

    const u64 pages = align_up(size, page_size) / page_size;
    for (int index = 0; index < active_zones(); ++index)
    {
        zone &candidate = zone_array_[index];
        const phy_addr_t physical = candidate.bootstrap_malloc(pages, align);
        if (physical == nullptr)
            continue;
        return reinterpret_cast<void *>(reinterpret_cast<u64>(physical.get()) + linear_addr_offset);
    }
    return nullptr;
}

page *zones::bootstrap_get_page(void *ptr)
{
    const phy_addr_t physical = va2pa(ptr);
    int left = 0;
    int right = active_zones();
    while (left < right)
    {
        const int middle = left + (right - left) / 2;
        zone &candidate = zone_array_[middle];
        if (physical >= candidate.range_beg() && physical < candidate.range_end())
            return candidate.bootstrap_address_to_page(physical);
        if (physical < candidate.range_beg())
            right = middle;
        else
            left = middle + 1;
    }
    return nullptr;
}
} // namespace memory
