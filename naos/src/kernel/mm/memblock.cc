#include "kernel/mm/memblock.hpp"
#include "kernel/arch/mm.hpp"
#include "kernel/log.hpp"
#include "kernel/mm/memory.hpp"

KLOG_MODULE(mm);

namespace memory
{
namespace
{
struct memblock_table
{
    memblock_region regions[memblock_max_regions]{};
    u32 count = 0;

    void reset() noexcept { count = 0; }

    bool add(u64 base, u64 size) noexcept
    {
        if (size == 0)
            return true;
        if (base > ~u64{0} - size)
            size = ~u64{0} - base;
        if (size == 0)
            return true;

        const u64 new_end = base + size;
        u32 insert_pos = 0;
        while (insert_pos < count && regions[insert_pos].end() < base)
            ++insert_pos;

        // Merge with any overlapping or adjacent regions starting at insert_pos.
        u64 merged_base = base;
        u64 merged_end = new_end;
        u32 merge_end = insert_pos;
        while (merge_end < count && regions[merge_end].base <= merged_end)
        {
            if (regions[merge_end].base < merged_base)
                merged_base = regions[merge_end].base;
            if (regions[merge_end].end() > merged_end)
                merged_end = regions[merge_end].end();
            ++merge_end;
        }

        const u32 removed = merge_end - insert_pos;
        if (removed == 0)
        {
            if (count >= memblock_max_regions)
                return false;
            for (u32 i = count; i > insert_pos; --i)
                regions[i] = regions[i - 1];
            ++count;
        }
        else if (removed > 1)
        {
            const u32 shift = removed - 1;
            for (u32 i = merge_end; i < count; ++i)
                regions[i - shift] = regions[i];
            count -= shift;
        }

        regions[insert_pos] = {merged_base, merged_end - merged_base};
        return true;
    }
};

constinit memblock_table memory_table{};
constinit memblock_table reserved_table{};
constinit bool frozen = false;

constexpr u64 min_usable_phys = 0x100000ULL; // Keep low 1 MiB reserved.

bool is_power_of_two(u64 v) noexcept { return v != 0 && (v & (v - 1)) == 0; }
} // namespace

void memblock_init() noexcept
{
    memory_table.reset();
    reserved_table.reset();
    frozen = false;
}

bool memblock_add_memory(u64 base, u64 size) noexcept
{
    if (frozen || size == 0)
        return false;
    u64 end = base > ~u64{0} - size ? ~u64{0} : base + size;
    if (base < min_usable_phys)
        base = min_usable_phys;
    if (end > max_memory_support)
        end = max_memory_support;
    base = align_up(base, page_size);
    end = align_down(end, page_size);
    if (base >= end)
        return true;
    return memory_table.add(base, end - base);
}

bool memblock_add_reserved(u64 base, u64 size) noexcept
{
    if (frozen || size == 0)
        return false;
    const u64 start = align_down(base, page_size);
    const u64 raw_end = base > ~u64{0} - size ? ~u64{0} : base + size;
    const u64 end = raw_end > ~u64{0} - (page_size - 1) ? align_down(~u64{0}, page_size) : align_up(raw_end, page_size);
    if (start >= end)
        return true;
    return reserved_table.add(start, end - start);
}

void memblock_for_each_free_range(void (*callback)(u64 base, u64 size, void *ctx), void *ctx) noexcept
{
    if (callback == nullptr)
        return;

    u32 r_idx = 0;
    for (u32 m_idx = 0; m_idx < memory_table.count; ++m_idx)
    {
        u64 cur = memory_table.regions[m_idx].base;
        const u64 m_end = memory_table.regions[m_idx].end();

        while (r_idx < reserved_table.count && reserved_table.regions[r_idx].end() <= cur)
            ++r_idx;

        u32 scan = r_idx;
        while (cur < m_end && scan < reserved_table.count)
        {
            const u64 r_base = reserved_table.regions[scan].base;
            const u64 r_end = reserved_table.regions[scan].end();
            if (r_base >= m_end)
                break;
            if (r_base > cur)
                callback(cur, r_base - cur, ctx);
            if (r_end > cur)
                cur = r_end;
            ++scan;
        }
        if (cur < m_end)
            callback(cur, m_end - cur, ctx);
    }
}

u64 memblock_alloc_phys(u64 size, u64 align, u64 max_phys) noexcept
{
    if (frozen || size == 0)
        return 0;
    if (align == 0)
        align = page_size;
    if (align < page_size)
        align = page_size;
    if (!is_power_of_two(align))
        return 0;
    if (size > ~u64{0} - (page_size - 1))
        return 0;

    const u64 alloc_size = align_up(size, page_size);
    if (max_phys > max_memory_support)
        max_phys = max_memory_support;

    // Top-down search across free intervals (memory - reserved) below max_phys.
    struct search_ctx
    {
        u64 alloc_size;
        u64 align;
        u64 max_phys;
        u64 best_addr;
    } ctx{alloc_size, align, max_phys, 0};

    memblock_for_each_free_range(
        [](u64 base, u64 len, void *raw) {
            auto *c = static_cast<search_ctx *>(raw);
            u64 end = base + len;
            if (base >= c->max_phys)
                return;
            if (end > c->max_phys)
                end = c->max_phys;
            if (end < base || end - base < c->alloc_size)
                return;
            const u64 cand = align_down(end - c->alloc_size, c->align);
            if (cand >= base && cand > c->best_addr)
                c->best_addr = cand;
        },
        &ctx);

    if (ctx.best_addr == 0)
        return 0;

    if (!memblock_add_reserved(ctx.best_addr, alloc_size))
        KLOG_PANIC("memblock reserved table overflow during allocation");
    return ctx.best_addr;
}

void *memblock_alloc_virt(u64 size, u64 align, u64 max_phys) noexcept
{
    const u64 phys = memblock_alloc_phys(size, align, max_phys);
    if (phys == 0)
        return nullptr;
    return pa2va<void *>(phy_addr_t::from(phys));
}

void memblock_freeze() noexcept { frozen = true; }
bool memblock_is_frozen() noexcept { return frozen; }

const memblock_region *memblock_memory_regions() noexcept { return memory_table.regions; }
u32 memblock_memory_count() noexcept { return memory_table.count; }

const memblock_region *memblock_reserved_regions() noexcept { return reserved_table.regions; }
u32 memblock_reserved_count() noexcept { return reserved_table.count; }

u64 memblock_total_memory_bytes() noexcept
{
    u64 total = 0;
    for (u32 i = 0; i < memory_table.count; ++i)
        total += memory_table.regions[i].size;
    return total;
}

u64 memblock_max_phys_address() noexcept
{
    if (memory_table.count == 0)
        return 0;
    return memory_table.regions[memory_table.count - 1].end();
}

} // namespace memory
