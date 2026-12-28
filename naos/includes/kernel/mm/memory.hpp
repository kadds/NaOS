#pragma once
#include "../kernel.hpp"
#include "freelibcxx/allocator.hpp"
#include "kernel/common.hpp"
#include "mm.hpp"
#include "zone.hpp"
#include <cstdint>
#include <utility>

namespace memory
{
/// Maximum number of disjoint RAM ranges accepted from the boot memory map.
constexpr u64 max_memory_range_support = 32;

namespace vm
{
class info_t;
} // namespace vm

extern vm::info_t *kernel_vm_info;

void init(kernel_start_args *args, u64 fix_memory_limit);
void init2();
void activate_kasan();
void paging();
struct allocator_status_t
{
    static constexpr u32 buddy_order_count = 12;
    static constexpr u32 buddy_failure_order_count = buddy_order_count + 1;
    static constexpr u32 physical_page_category_count = static_cast<u32>(physical_page_category::count);
    u64 physical_pages = 0;
    u64 usable_pages = 0;
    u64 reserved_pages = 0;
    u64 free_pages = 0;
    u64 available_pages = 0;
    u64 vmemmap_pages = 0;
    u64 dma32_free_pages = 0;
    u64 normal_free_pages = 0;
    u64 kmalloc_tier1_hits = 0;
    u64 kmalloc_tier2_hits = 0;
    u64 kmalloc_tier2_fallbacks = 0;
    u64 kmalloc_tier3_hits = 0;
    u64 reclaimd_wakeups = 0;
    u64 direct_reclaim_runs = 0;
    u64 reclaimed_pages = 0;
    u64 oom_kills = 0;
    u32 pressure_level = 0;
    u64 allocation_requests = 0;
    u64 allocation_failures = 0;
    u64 requested_pages = 0;
    bool physical_categories_valid = false;
    u64 buddy_free_blocks[buddy_order_count]{};
    u64 buddy_allocations[buddy_order_count]{};
    u64 buddy_frees[buddy_order_count]{};
    u64 allocation_failures_by_order[buddy_failure_order_count]{};
    u64 physical_category_pages[physical_page_category_count]{};
};

struct slab_cache_status_t
{
    char name[32]{};
    u64 object_size = 0;
    u64 active_objects = 0;
    u64 total_objects = 0;
    u64 empty_slabs = 0;
    u64 allocations = 0;
    u64 frees = 0;
    u64 allocation_failures = 0;
    u64 per_cpu_cache_objects = 0;
    u64 validity = 0;
};

struct vm_metrics_t
{
    u64 cow_faults = 0;
    u64 tlb_shootdowns = 0;
    u64 tlb_shootdown_cpus = 0;
    u64 dma_mapped_pages = 0;
    u64 dma_unique_pinned_pages = 0;
};

allocator_status_t allocator_status();
u32 visit_slab_cache_status(void (*callback)(const slab_cache_status_t &, void *), void *context, u32 capacity);
void record_cow_fault();
void record_tlb_shootdown(u64 remote_cpus);
void record_dma_mapping(u64 physical_address);
void release_dma_mapping(u64 physical_address);
vm_metrics_t vm_metrics();
u64 get_max_available_memory();
u64 get_max_maped_memory();

template <typename T> NAOS_ALWAYS_INLINE phy_addr_t va2pa(T virt_addr)
{
    return phy_addr_t::from(reinterpret_cast<byte *>(virt_addr) - linear_addr_offset);
}

template <typename T = void *> NAOS_ALWAYS_INLINE T pa2va(phy_addr_t phy_addr)
{
    return reinterpret_cast<T>((u64)phy_addr() + linear_addr_offset);
}

template <typename T> NAOS_ALWAYS_INLINE Unpaged_Text_Section phy_addr_t unpaged_va2pa(T virt_addr)
{
    return reinterpret_cast<T>(reinterpret_cast<byte *>(virt_addr) - linear_addr_offset);
}

template <typename T> NAOS_ALWAYS_INLINE Unpaged_Text_Section T unpaged_pa2va(phy_addr_t phy_addr)
{
    return reinterpret_cast<T>((u64)phy_addr() + linear_addr_offset);
}

NAOS_ALWAYS_INLINE phy_addr_t align_down(phy_addr_t v, u64 m)
{
    return phy_addr_t::from(reinterpret_cast<uintptr_t>(v()) & ~(m - 1));
}

NAOS_ALWAYS_INLINE phy_addr_t align_up(phy_addr_t v, u64 m)
{
    return phy_addr_t::from((reinterpret_cast<uintptr_t>(v()) + (m - 1)) & ~(m - 1));
}

template <typename T> NAOS_ALWAYS_INLINE T *align_down(T *v, u64 m)
{
    return reinterpret_cast<T *>(reinterpret_cast<uintptr_t>(v) & ~(m - 1));
}
template <typename T> NAOS_ALWAYS_INLINE T align_down(T v, u64 m)
{
    return static_cast<T>(static_cast<uintptr_t>(v) & ~(m - 1));
}
template <typename T> NAOS_ALWAYS_INLINE T *align_up(T *v, u64 m)
{
    return reinterpret_cast<T *>((reinterpret_cast<uintptr_t>(v) + (m - 1)) & ~(m - 1));
}
template <typename T> NAOS_ALWAYS_INLINE T align_up(T v, u64 m)
{
    return static_cast<T>((static_cast<uintptr_t>(v) + (m - 1)) & ~(m - 1));
}

void *try_kmalloc(u64 size, u64 align = 8) noexcept;
void *kmalloc(u64 size, u64 align = 8) noexcept;
void kfree(void *addr) noexcept;

void *try_vmalloc(u64 size, u64 align = page_size) noexcept;
void *vmalloc(u64 size, u64 align = page_size) noexcept;
void vfree(void *addr) noexcept;

void listen_page_fault();

u64 alloc_io_mmap_address(u64 bytes, u64 align);

} // namespace memory
