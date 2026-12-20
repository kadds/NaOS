#pragma once
#include "kernel/common.hpp"
#include <atomic>

namespace memory
{
class slab_group;

enum class physical_page_category : u8
{
    kernel_heap,
    kernel_stack,
    page_tables,
    user_anonymous,
    shared_memory,
    kernel_other,
    count,
};

class page
{
  public:
    enum page_flag : u32
    {
        slab_set = 1,
        buddy_used = 2,
        buddy_unavailable = 4,
        buddy_merged = 8,
        dirty = 16,
    };

  public:
    page()
        : flags_(0)
        , ref_count_(0)
        , ref_slab(nullptr)
        , buddy_order(0)
        , category_(physical_page_category::kernel_other)
        , dma_pin_count_(0)
        , mapping_(nullptr)
    {
    }

    page(const page &) = delete;
    page(page &&) = delete;
    page &operator=(const page &) = delete;
    page &operator=(page &&) = delete;

    void set_buddy_next(u32 next) { buddy.next = next; }
    u32 get_buddy_next() const { return buddy.next; }

    void set_buddy_prev(u32 prev) { buddy.prev = prev; }
    u32 get_buddy_prev() const { return buddy.prev; }

    void set_ref_slab(slab_group *s) { ref_slab = s; }
    slab_group *get_ref_slab() const { return ref_slab; }

    void set_flags(u32 flags) { flags_ = flags; }
    void add_flags(u32 flags) { flags_ |= flags; }
    void remove_flags(u32 flags) { flags_ &= ~flags; }
    bool has_flags(u32 flags) const { return flags_ & flags; }

    u32 get_ref_count() const { return ref_count_.load(std::memory_order_acquire); }
    void clear_ref_count() { ref_count_.store(0, std::memory_order_relaxed); }
    void add_ref_count(u32 count = 1) { ref_count_.fetch_add(count, std::memory_order_relaxed); }
    void remove_ref_count() { ref_count_.fetch_sub(1, std::memory_order_acq_rel); }

    void set_buddy_order(int order) { buddy_order = order; }
    int get_buddy_order() const { return buddy_order; }
    void set_category(physical_page_category category) { category_ = category; }
    physical_page_category get_category() const { return category_; }
    u32 get_flags() const { return flags_; }
    u32 dma_pin_count() const { return dma_pin_count_.load(std::memory_order_relaxed); }

    bool pin_dma(bool &first)
    {
        u32 pins = dma_pin_count_.load(std::memory_order_relaxed);
        while (pins != ~u32{0})
        {
            if (dma_pin_count_.compare_exchange_weak(pins, pins + 1, std::memory_order_relaxed))
            {
                first = pins == 0;
                return true;
            }
        }
        return false;
    }

    bool unpin_dma(bool &last)
    {
        u32 pins = dma_pin_count_.load(std::memory_order_relaxed);
        while (pins != 0)
        {
            if (dma_pin_count_.compare_exchange_weak(pins, pins - 1, std::memory_order_relaxed))
            {
                last = pins == 1;
                return true;
            }
        }
        return false;
    }

    void add_page_table_counter() { page_table_next_entries_++; }
    void sub_page_table_counter() { page_table_next_entries_--; }
    u16 page_table_counter() const { return page_table_next_entries_; }
    void set_page_table_counter(u16 c) { page_table_next_entries_ = c; }

  private:
    u32 flags_;
    std::atomic<u32> ref_count_;
    union
    {
        slab_group *ref_slab;
        u16 page_table_next_entries_;
        struct
        {
            u32 next;
            u32 prev;
        } buddy;
    };

    u8 buddy_order;
    physical_page_category category_;
    std::atomic_uint32_t dma_pin_count_;
    void *mapping_;
};

void init_pages();
page *get_page(void *ptr);

} // namespace memory
