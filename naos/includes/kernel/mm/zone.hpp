#pragma once

#include "kernel/common.hpp"
#include "kernel/lock.hpp"
#include "kernel/mm/page.hpp"
#include "kernel/mm/vmemmap.hpp"
#include "kernel/types.hpp"
#include <atomic>

namespace memory
{

enum class zone_type : u8
{
    dma32 = 0,  // Physical RAM strictly below 4 GiB
    normal = 1, // Physical RAM at or above 4 GiB
};

enum class alloc_flags : u32
{
    none = 0,
    zero = 1u << 0,      // Zero allocated pages before returning
    dma32 = 1u << 1,     // Restrict allocation strictly to < 4 GiB physical RAM
    emergency = 1u << 2, // Allow dipping below WMARK_MIN (reclaim/critical paths only)
    no_fail = 1u << 3,   // Panic if allocation still fails after reclaim
};

NAOS_ALWAYS_INLINE constexpr alloc_flags operator|(alloc_flags a, alloc_flags b) noexcept
{
    return static_cast<alloc_flags>(static_cast<u32>(a) | static_cast<u32>(b));
}

NAOS_ALWAYS_INLINE constexpr alloc_flags operator&(alloc_flags a, alloc_flags b) noexcept
{
    return static_cast<alloc_flags>(static_cast<u32>(a) & static_cast<u32>(b));
}

NAOS_ALWAYS_INLINE constexpr bool has_alloc_flag(alloc_flags flags, alloc_flags bit) noexcept
{
    return (static_cast<u32>(flags) & static_cast<u32>(bit)) != 0;
}

class zone
{
  public:
    zone() noexcept = default;
    void init(u8 id, zone_type type, pfn_t start_pfn, pfn_t end_pfn) noexcept;
    void initialize_runtime_allocator() noexcept;

    u8 id() const noexcept { return id_; }
    zone_type type() const noexcept { return type_; }

    pfn_t start_pfn() const noexcept { return start_pfn_; }
    pfn_t end_pfn() const noexcept { return end_pfn_; }

    phy_addr_t range_beg() const noexcept { return phy_addr_t::from(start_pfn_ << pfn_shift); }
    phy_addr_t range_end() const noexcept { return phy_addr_t::from(end_pfn_ << pfn_shift); }

    u64 total_pages() const noexcept { return page_count_; }
    u64 reserved_pages() const noexcept { return reserved_page_count_; }
    u64 usable_pages() const noexcept
    {
        return page_count_ > reserved_page_count_ ? page_count_ - reserved_page_count_ : 0;
    }
    u64 free_pages() const noexcept;
    u64 free_blocks(int order) noexcept;

    u64 watermark_min() const noexcept { return wmark_min_; }
    u64 watermark_low() const noexcept { return wmark_low_; }
    u64 watermark_high() const noexcept { return wmark_high_; }

    void compute_watermarks() noexcept;

    phy_addr_t malloc_order(u32 order, u64 requested_bytes, alloc_flags flags) noexcept;
    bool free(phy_addr_t ptr) noexcept;

  private:
    u8 id_ = page::invalid_zone_id;
    zone_type type_ = zone_type::dma32;
    pfn_t start_pfn_ = 0;
    pfn_t end_pfn_ = 0;
    u64 page_count_ = 0;
    u64 reserved_page_count_ = 0;

    u64 wmark_min_ = 0;
    u64 wmark_low_ = 0;
    u64 wmark_high_ = 0;

    void *impl_ = nullptr;
    lock::spinlock_t spin_{};
    alignas(8) u64 impl_ptr_[64 / sizeof(u64)]{};
};

class zones
{
  public:
    static constexpr int buddy_max_order = 11;
    static constexpr u32 buddy_order_count = buddy_max_order + 1;
    static constexpr u32 buddy_failure_order_count = buddy_max_order + 2;
    static constexpr u32 max_logical_zones = 15; // Stored in 4-bit page::zone_id (15 == invalid)

    zones() noexcept = default;
    zones(const zones &) = delete;
    zones(zones &&) = delete;
    zones &operator=(const zones &) = delete;
    zones &operator=(zones &&) = delete;

    void build_from_memblock() noexcept;
    void initialize_runtime_allocators() noexcept;

    zone *at(int idx) noexcept { return &zone_array_[idx]; }
    const zone *at(int idx) const noexcept { return &zone_array_[idx]; }
    int zone_count() const noexcept { return count_; }
    int active_zones() const noexcept { return count_; }

    zone *zone_for_page(const page *p) noexcept;

    void *try_alloc_pages_sized(u32 order, u64 requested_bytes, alloc_flags flags,
                                physical_page_category category) noexcept;
    void *alloc_pages_sized(u32 order, u64 requested_bytes, alloc_flags flags,
                            physical_page_category category) noexcept;
    void free_pages(void *va) noexcept;

    void page_add_reference(void *ptr) noexcept;
    page *get_page(void *ptr) noexcept;
    u32 get_page_reference(void *ptr) noexcept;

    u64 total_pages() const noexcept;
    u64 free_pages() const noexcept;
    u64 free_pages_by_type(zone_type type) const noexcept;
    u64 total_pages_by_type(zone_type type) const noexcept;
    u64 reserved_pages() const noexcept;
    u64 free_blocks(int order) noexcept;

    void record_allocation_request(u64 requested_pages) noexcept;
    void record_allocation_order(int order) noexcept;
    void record_free(int order) noexcept;
    void record_allocation_failure(int order) noexcept;
    void record_physical_category_pages(physical_page_category category, i64 delta_pages) noexcept;
    void copy_allocation_counters(u64 &requests, u64 &failures, u64 &requested_pages, u64 *allocations, u64 *frees,
                                  u64 *failures_by_order) const noexcept;
    bool copy_physical_category_pages(u64 *categories) const noexcept;

  private:
    int count_ = 0;
    std::atomic_uint64_t early_allocation_requests_{0};
    std::atomic_uint64_t early_allocation_failures_{0};
    std::atomic_uint64_t early_requested_pages_{0};
    std::atomic_uint64_t early_allocations_by_order_[buddy_max_order + 1]{};
    std::atomic_uint64_t early_frees_by_order_[buddy_max_order + 1]{};
    std::atomic_uint64_t early_allocation_failures_by_order_[buddy_failure_order_count]{};
    std::atomic_int64_t early_physical_category_pages_[static_cast<u32>(physical_page_category::count)]{};
    zone zone_array_[max_logical_zones]{};
};

extern zones *global_zones;

/// Primary contiguous physical page allocation API (order 0..11, i.e. 4 KiB..8 MiB).
void *try_alloc_pages(u32 order, alloc_flags flags = alloc_flags::none,
                      physical_page_category category = physical_page_category::kernel_other) noexcept;
void *try_alloc_pages_sized(u32 order, u64 requested_bytes, alloc_flags flags = alloc_flags::none,
                            physical_page_category category = physical_page_category::kernel_other) noexcept;
void *alloc_pages(u32 order, alloc_flags flags = alloc_flags::no_fail,
                  physical_page_category category = physical_page_category::kernel_other) noexcept;
void free_pages(void *va) noexcept;
u32 pages_to_order(u64 pages) noexcept;

} // namespace memory
