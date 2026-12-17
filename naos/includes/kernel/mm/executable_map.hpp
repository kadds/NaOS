#pragma once
#include <stdint.h>

namespace memory::vm
{
// Serialized by the VMA list lock. IDs belong to mapping instances, not
// addresses. Surviving fragments of a split still belong to that instance.
class executable_map
{
    uint64_t generation_ = 1;
    uint64_t last_id_ = 0;

  public:
    constexpr uint64_t generation() const { return generation_; }
    constexpr bool can_change() const { return generation_ != UINT64_MAX; }

    constexpr bool publish(uint64_t &id)
    {
        if (!can_change() || last_id_ == UINT64_MAX)
            return false;
        id = ++last_id_;
        ++generation_;
        return true;
    }

    constexpr bool invalidate()
    {
        if (!can_change())
            return false;
        ++generation_;
        return true;
    }

    // Fork has an independent generation and keeps the surviving VMAs' IDs.
    constexpr executable_map fork_child() const
    {
        executable_map child;
        child.last_id_ = last_id_;
        return child;
    }
};
} // namespace memory::vm
