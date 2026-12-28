#pragma once

#include "freelibcxx/buddy.hpp"
#include "kernel/mm/page.hpp"

namespace memory::detail
{
struct buddy_entry_t
{
    u32 prev;
    u32 next;
    int order;
    bool used;
    bool merged;
};

struct buddy_operator
{
    explicit buddy_operator(page *ptr) noexcept
        : ptr_(ptr)
    {
    }

    void set(u32 index, u32 prev, u32 next, int order, bool used, bool merged) noexcept
    {
        auto &p = ptr_[index];
        buddy_page_view(&p).set_prev(prev);
        buddy_page_view(&p).set_next(next);
        p.set_buddy_order(order);
        p.set_type(used ? page_type::allocated_buddy : page_type::free_buddy);
        if (merged)
            p.add_flags(page::flag_buddy_merged);
        else
            p.remove_flags(page::flag_buddy_merged);
    }

    void set_next(u32 index, u32 next) noexcept { buddy_page_view(&ptr_[index]).set_next(next); }
    void set_prev(u32 index, u32 prev) noexcept { buddy_page_view(&ptr_[index]).set_prev(prev); }
    void set_order(u32 index, int order) noexcept { ptr_[index].set_buddy_order(order); }
    void set_merged(u32 index) noexcept { ptr_[index].add_flags(page::flag_buddy_merged); }
    void clear_merged(u32 index) noexcept { ptr_[index].remove_flags(page::flag_buddy_merged); }
    void set_used(u32 index) noexcept
    {
        if (ptr_[index].type() == page_type::free_buddy)
            ptr_[index].set_type(page_type::allocated_buddy);
    }
    void clear_used(u32 index) noexcept { ptr_[index].set_type(page_type::free_buddy); }

    u32 get_next(u32 index) const noexcept { return buddy_page_view(&ptr_[index]).next(); }
    u32 get_prev(u32 index) const noexcept { return buddy_page_view(&ptr_[index]).prev(); }
    int get_order(u32 index) const noexcept { return ptr_[index].buddy_order(); }
    bool get_merged(u32 index) const noexcept { return ptr_[index].has_flag(page::flag_buddy_merged); }
    bool get_used(u32 index) const noexcept { return ptr_[index].type() != page_type::free_buddy; }

    buddy_entry_t get(size_t index) const noexcept
    {
        auto &p = ptr_[index];
        buddy_page_view v(&p);
        return {v.prev(), v.next(), p.buddy_order(), p.type() != page_type::free_buddy,
                p.has_flag(page::flag_buddy_merged)};
    }

  private:
    page *ptr_;
};

constexpr int max_buddy_order = 11;
using buddy_t = freelibcxx::buddy<buddy_operator, max_buddy_order, u32>;
static_assert(sizeof(buddy_t) == 64);
} // namespace memory::detail
