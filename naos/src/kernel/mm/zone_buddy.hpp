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
    explicit buddy_operator(page *ptr)
        : ptr_(ptr)
    {
    }

    void set(u32 index, u32 prev, u32 next, int order, bool used, bool merged)
    {
        ptr_[index].set_buddy_prev(prev);
        ptr_[index].set_buddy_next(next);
        ptr_[index].set_buddy_order(order);
        auto flags = ptr_[index].get_flags();
        flags &= ~(page::buddy_merged | page::buddy_used);
        if (used)
            flags |= page::buddy_used;
        if (merged)
            flags |= page::buddy_merged;
        ptr_[index].set_flags(flags);
    }

    void set_next(u32 index, u32 next) { ptr_[index].set_buddy_next(next); }
    void set_prev(u32 index, u32 prev) { ptr_[index].set_buddy_prev(prev); }
    void set_order(u32 index, int order) { ptr_[index].set_buddy_order(order); }
    void set_merged(u32 index) { ptr_[index].add_flags(page::buddy_merged); }
    void clear_merged(u32 index) { ptr_[index].remove_flags(page::buddy_merged); }
    void set_used(u32 index) { ptr_[index].add_flags(page::buddy_used); }
    void clear_used(u32 index) { ptr_[index].remove_flags(page::buddy_used); }

    u32 get_next(u32 index) const { return ptr_[index].get_buddy_next(); }
    u32 get_prev(u32 index) const { return ptr_[index].get_buddy_prev(); }
    int get_order(u32 index) const { return ptr_[index].get_buddy_order(); }
    bool get_merged(u32 index) const { return ptr_[index].has_flags(page::buddy_merged); }
    bool get_used(u32 index) const { return ptr_[index].has_flags(page::buddy_used); }

    buddy_entry_t get(size_t index) const
    {
        auto &p = ptr_[index];
        return {p.get_buddy_prev(), p.get_buddy_next(), p.get_buddy_order(), p.has_flags(page::buddy_used),
                p.has_flags(page::buddy_merged)};
    }

  private:
    page *ptr_;
};

constexpr int max_buddy_order = 11;
using buddy_t = freelibcxx::buddy<buddy_operator, max_buddy_order, u32>;
static_assert(sizeof(buddy_t) == 64);
} // namespace memory::detail
