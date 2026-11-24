#pragma once
#include "freelibcxx/allocator.hpp"
#include "kernel/common.hpp"
#include "kernel/lock.hpp"
#include "kernel/mm/page.hpp"
#include "kernel/types.hpp"
#include "ucontext.h"

namespace memory
{

class zone
{
  public:
    /// phy addr
    zone(phy_addr_t start, phy_addr_t end, phy_addr_t danger_beg, phy_addr_t danger_end);
    /// tell buddy system memory needs to be reserved
    void tag_alloc(phy_addr_t start, phy_addr_t end);
    /// Construct the normal buddy allocator after its shadow is mapped.
    void initialize_runtime_allocator();

    u64 free_pages() const;
    u64 reserved_pages() const { return reserved_page_count; }
    u64 total_pages() const { return page_count; }

    phy_addr_t range_beg() const { return start; }
    phy_addr_t range_end() const { return end; }

    phy_addr_t allocate_range_beg() const { return start; }
    phy_addr_t allocate_range_end() const { return allocate_end; }

    page *page_beg() const { return address_to_page(start); }
    page *page_end() const;

    phy_addr_t malloc(u64 pages, u64 requested_bytes);
    void page_add_reference(phy_addr_t ptr);
    void free(phy_addr_t ptr);

    page *address_to_page(phy_addr_t ptr) const;
    phy_addr_t page_to_address(page *p) const;

    /// Allocator entry points used only before KASAN shadow is published.
    phy_addr_t bootstrap_malloc(u64 pages, u64 align);
    void bootstrap_free(phy_addr_t ptr);
    page *bootstrap_address_to_page(phy_addr_t ptr) const;

  private:
    phy_addr_t start;
    phy_addr_t allocate_end;
    phy_addr_t end;

    u64 page_count;
    u64 reserved_page_count = 0;
    u64 bootstrap_next_page = 0;
    page *page_array;
    void *impl;

    lock::spinlock_t spin;

    u64 impl_ptr_[64 / sizeof(u64)];
};

class zones : public freelibcxx::Allocator
{
  public:
    zones(int count, int high_memory_index);
    zones(const zones &) = delete;
    zones(zones &&) = delete;
    zones &operator=(const zones &) = delete;
    zones &operator=(zones &&) = delete;

    zone *at(int idx) { return &zone_array_[idx]; }

    int zone_count() const { return count_; }

    zone *which(phy_addr_t ptr);

    void tag_alloc(phy_addr_t start, phy_addr_t end);
    void initialize_runtime_allocators();

    // virtual address
    void *allocate(size_t size, size_t align) noexcept override;
    /// Non-panicking contiguous allocation for hardware tables whose
    /// admission path must fail closed when physical memory is unavailable.
    void *try_allocate(size_t size, size_t align) noexcept;
    // virtual address
    void deallocate(void *ptr) noexcept override;

    /// Bootstrap allocations avoid instrumented runtime allocator entry points.
    void *bootstrap_allocate(size_t size, size_t align) noexcept;
    void *bootstrap_try_allocate(size_t size, size_t align) noexcept;
    page *bootstrap_get_page(void *ptr);

    void page_add_reference(void *ptr);

    page *get_page(void *ptr);
    u32 get_page_reference(void *ptr);

    u64 total_pages() const;

    u64 free_pages() const;
    u64 reserved_pages() const;

    int high_memory_index() const { return high_memory_index_; }

    bool high_memory_init() const { return high_memory_init_; }

    void set_high_memory_init() { high_memory_init_ = true; }

    int active_zones() const
    {
        int n = high_memory_index_;
        if (likely(high_memory_init_))
        {
            n = count_;
        }
        return n;
    };

  private:
    bool high_memory_init_ = false;
    int high_memory_index_;

    /// zone element count
    int count_;
    /// zones array
    zone zone_array_[0];
};

extern zones *global_zones;
} // namespace memory
