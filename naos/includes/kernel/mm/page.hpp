#pragma once

#include "kernel/common.hpp"
#if defined(OS_KERNEL)
#include "kernel/log.hpp"
#define NAOS_PAGE_ASSERT(exp, ...) kassert(exp, __VA_ARGS__)
#else
#include <cassert>
#define NAOS_PAGE_ASSERT(exp, ...) assert(exp)
#endif
#include <atomic>

namespace memory
{
class slab_cache;

enum class page_type : u8
{
    reserved = 0,        // Hole, firmware reserved, kernel image, non-allocatable (all-zero == reserved)
    free_buddy = 1,      // In buddy free list
    allocated_buddy = 2, // Allocated contiguous pages (kmalloc Tier 2, kernel stack, DMA buffer, etc.)
    slab = 3,            // Managed by a slab cache
    page_table = 4,      // Architecture page-table page
    user_page = 5,       // User anonymous / MemoryObject shared page
};

enum class physical_page_category : u8
{
    kernel_other = 0, // Default 0 so memset(0) zero-initializes vmemmap cleanly
    kernel_heap = 1,
    kernel_stack = 2,
    page_tables = 3,
    user_anonymous = 4,
    shared_memory = 5,
    count,
};

class alignas(16) page
{
  public:
    enum flag_bit : u16
    {
        flag_buddy_unavailable = 1u << 0,
        flag_buddy_merged = 1u << 1,
        flag_compound_tail = 1u << 2,
        flag_kmalloc_buddy = 1u << 3,
    };

    static constexpr u32 flags_mask = 0x0000FFFFu;
    static constexpr u32 type_shift = 16;
    static constexpr u32 type_mask = 0xFu << type_shift;
    static constexpr u32 order_shift = 20;
    static constexpr u32 order_mask = 0xFu << order_shift;
    static constexpr u32 category_shift = 24;
    static constexpr u32 category_mask = 0xFu << category_shift;
    static constexpr u32 zone_shift = 28;
    static constexpr u32 zone_mask = 0xFu << zone_shift;
    static constexpr u8 invalid_zone_id = 0xFu;

    page() noexcept
        : meta_(0)
        , ref_count_(0)
        , raw_payload(0)
    {
    }

    page(const page &) = delete;
    page(page &&) = delete;
    page &operator=(const page &) = delete;
    page &operator=(page &&) = delete;

    // --- Atomic packed metadata accessors ---
    u16 flags() const noexcept { return static_cast<u16>(meta_.load(std::memory_order_acquire) & flags_mask); }
    bool has_flag(u16 bit) const noexcept { return (flags() & bit) != 0; }
    void set_flags(u16 value) noexcept { update_meta_field(flags_mask, value); }
    void add_flags(u16 bits) noexcept { meta_.fetch_or(static_cast<u32>(bits), std::memory_order_acq_rel); }
    void remove_flags(u16 bits) noexcept { meta_.fetch_and(~static_cast<u32>(bits), std::memory_order_acq_rel); }

    page_type type() const noexcept
    {
        return static_cast<page_type>((meta_.load(std::memory_order_acquire) & type_mask) >> type_shift);
    }
    void set_type(page_type t) noexcept { update_meta_field(type_mask, static_cast<u32>(t) << type_shift); }

    int buddy_order() const noexcept
    {
        return static_cast<int>((meta_.load(std::memory_order_acquire) & order_mask) >> order_shift);
    }
    void set_buddy_order(int order) noexcept
    {
        update_meta_field(order_mask, (static_cast<u32>(order) & 0xFu) << order_shift);
    }

    physical_page_category category() const noexcept
    {
        return static_cast<physical_page_category>((meta_.load(std::memory_order_acquire) & category_mask) >>
                                                   category_shift);
    }
    void set_category(physical_page_category cat) noexcept
    {
        update_meta_field(category_mask, (static_cast<u32>(cat) & 0xFu) << category_shift);
    }

    u8 zone_id() const noexcept
    {
        return static_cast<u8>((meta_.load(std::memory_order_acquire) & zone_mask) >> zone_shift);
    }
    void set_zone_id(u8 id) noexcept { update_meta_field(zone_mask, (static_cast<u32>(id) & 0xFu) << zone_shift); }

    // --- Atomic reference counting (TOCTOU-free) ---
    u32 ref_count() const noexcept { return ref_count_.load(std::memory_order_acquire); }
    void init_ref(u32 count = 1) noexcept { ref_count_.store(count, std::memory_order_release); }

    /// Increment ref_count only if currently > 0; prevents 0 -> 1 resurrection races.
    bool try_get_ref() noexcept
    {
        u32 cur = ref_count_.load(std::memory_order_relaxed);
        while (cur != 0 && cur != ~u32{0})
        {
            if (ref_count_.compare_exchange_weak(cur, cur + 1, std::memory_order_acq_rel, std::memory_order_relaxed))
                return true;
        }
        return false;
    }

    /// Increment ref_count by `delta` only if currently > 0 (e.g. splitting a 2 MiB compound page).
    bool try_add_ref(u32 delta) noexcept
    {
        if (delta == 0)
            return ref_count() > 0;
        u32 cur = ref_count_.load(std::memory_order_relaxed);
        while (cur != 0 && cur <= ~u32{0} - delta)
        {
            if (ref_count_.compare_exchange_weak(cur, cur + delta, std::memory_order_acq_rel,
                                                 std::memory_order_relaxed))
                return true;
        }
        return false;
    }

    /// Decrement ref_count; returns true iff this caller dropped the last reference (1 -> 0).
    bool put_ref() noexcept
    {
        const u32 prev = ref_count_.fetch_sub(1, std::memory_order_acq_rel);
        NAOS_PAGE_ASSERT(prev > 0, "page::put_ref underflow");
        return prev == 1;
    }

    void reset_payload() noexcept { raw_payload = 0; }

  private:
    friend class buddy_page_view;
    friend class slab_page_view;
    friend class pt_page_view;
    friend class dma_page_view;

    void update_meta_field(u32 mask, u32 shifted_value) noexcept
    {
        u32 cur = meta_.load(std::memory_order_relaxed);
        while (!meta_.compare_exchange_weak(cur, (cur & ~mask) | (shifted_value & mask), std::memory_order_acq_rel,
                                            std::memory_order_relaxed))
        {
        }
    }

    // Offset 0x00..0x03 (4 B): packed atomic metadata
    std::atomic<u32> meta_{0};

    // Offset 0x04..0x07 (4 B): atomic reference count
    std::atomic<u32> ref_count_{0};

    // Offset 0x08..0x0F (8 B): strictly mutually-exclusive payload per page_type
    union
    {
        slab_cache *slab_owner;
        u16 page_table_entries;
        struct
        {
            u32 next;
            u32 prev;
        } buddy;
        std::atomic<u32> dma_pin_count;
        u64 raw_payload;
    };
};

static_assert(sizeof(page) == 16);
static_assert(alignof(page) == 16);

// --- Strongly-typed page views (Debug-asserted against page::type()) ---

class buddy_page_view
{
  public:
    explicit buddy_page_view(page *p) noexcept
        : p_(p)
    {
        NAOS_PAGE_ASSERT(p_ != nullptr, "buddy_page_view null page");
    }

    u32 next() const noexcept { return p_->buddy.next; }
    u32 prev() const noexcept { return p_->buddy.prev; }
    void set_next(u32 n) noexcept { p_->buddy.next = n; }
    void set_prev(u32 pr) noexcept { p_->buddy.prev = pr; }

  private:
    page *p_;
};

class slab_page_view
{
  public:
    explicit slab_page_view(page *p) noexcept
        : p_(p)
    {
        NAOS_PAGE_ASSERT(p_ != nullptr, "slab_page_view null page");
    }

    slab_cache *owner() const noexcept
    {
        NAOS_PAGE_ASSERT(p_->type() == page_type::slab, "slab_page_view::owner on non-slab page");
        return p_->slab_owner;
    }

    void bind(slab_cache *owner) noexcept
    {
        p_->set_type(page_type::slab);
        p_->slab_owner = owner;
    }

    void unbind() noexcept
    {
        NAOS_PAGE_ASSERT(p_->type() == page_type::slab, "slab_page_view::unbind on non-slab page");
        p_->raw_payload = 0;
        p_->set_type(page_type::allocated_buddy);
    }

  private:
    page *p_;
};

class pt_page_view
{
  public:
    explicit pt_page_view(page *p) noexcept
        : p_(p)
    {
        NAOS_PAGE_ASSERT(p_ != nullptr, "pt_page_view null page");
    }

    void init(u16 entries = 0) noexcept
    {
        p_->raw_payload = 0;
        p_->set_type(page_type::page_table);
        p_->page_table_entries = entries;
    }

    void release() noexcept
    {
        p_->raw_payload = 0;
        p_->set_type(page_type::allocated_buddy);
    }

    u16 entries() const noexcept
    {
        NAOS_PAGE_ASSERT(p_->type() == page_type::page_table, "pt_page_view::entries on non-page-table page");
        return p_->page_table_entries;
    }

    void set_entries(u16 c) noexcept
    {
        NAOS_PAGE_ASSERT(p_->type() == page_type::page_table, "pt_page_view::set_entries on non-page-table page");
        p_->page_table_entries = c;
    }

    void inc_entries() noexcept
    {
        NAOS_PAGE_ASSERT(p_->type() == page_type::page_table, "pt_page_view::inc_entries on non-page-table page");
        ++p_->page_table_entries;
    }

    void dec_entries() noexcept
    {
        NAOS_PAGE_ASSERT(p_->type() == page_type::page_table, "pt_page_view::dec_entries on non-page-table page");
        NAOS_PAGE_ASSERT(p_->page_table_entries > 0, "pt_page_view::dec_entries underflow");
        --p_->page_table_entries;
    }

  private:
    page *p_;
};

class dma_page_view
{
  public:
    explicit dma_page_view(page *p) noexcept
        : p_(p)
    {
        NAOS_PAGE_ASSERT(p_ != nullptr, "dma_page_view null page");
        NAOS_PAGE_ASSERT(p_->type() == page_type::allocated_buddy || p_->type() == page_type::user_page,
                         "DMA pin forbidden on non-buddy/user page (type={})", static_cast<u32>(p_->type()));
    }

    u32 pin_count() const noexcept { return p_->dma_pin_count.load(std::memory_order_relaxed); }

    bool pin(bool &first) noexcept
    {
        u32 pins = p_->dma_pin_count.load(std::memory_order_relaxed);
        while (pins != ~u32{0})
        {
            if (p_->dma_pin_count.compare_exchange_weak(pins, pins + 1, std::memory_order_relaxed))
            {
                first = (pins == 0);
                return true;
            }
        }
        return false;
    }

    bool unpin(bool &last) noexcept
    {
        u32 pins = p_->dma_pin_count.load(std::memory_order_relaxed);
        while (pins != 0)
        {
            if (p_->dma_pin_count.compare_exchange_weak(pins, pins - 1, std::memory_order_relaxed))
            {
                last = (pins == 1);
                return true;
            }
        }
        return false;
    }

  private:
    page *p_;
};

} // namespace memory
