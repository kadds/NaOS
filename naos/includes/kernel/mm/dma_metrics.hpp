#pragma once

#include "kernel/common.hpp"
#include <atomic>

namespace memory
{
/// Counts active DMA mappings separately from managed frames held by one or more mappings.
class dma_mapping_metrics
{
  public:
    void record_mapping(bool first_pin) noexcept
    {
        mapped_pages_.fetch_add(1, std::memory_order_relaxed);
        if (first_pin)
            unique_pinned_pages_.fetch_add(1, std::memory_order_relaxed);
    }

    bool release_mapping(bool last_pin) noexcept
    {
        if (last_pin)
        {
            const auto previous = unique_pinned_pages_.fetch_sub(1, std::memory_order_relaxed);
            if (previous == 0)
            {
                unique_pinned_pages_.fetch_add(1, std::memory_order_relaxed);
                return false;
            }
        }

        const auto previous = mapped_pages_.fetch_sub(1, std::memory_order_relaxed);
        if (previous == 0)
        {
            mapped_pages_.fetch_add(1, std::memory_order_relaxed);
            if (last_pin)
                unique_pinned_pages_.fetch_add(1, std::memory_order_relaxed);
            return false;
        }
        return true;
    }

    u64 mapped_pages() const noexcept { return mapped_pages_.load(std::memory_order_relaxed); }
    u64 unique_pinned_pages() const noexcept { return unique_pinned_pages_.load(std::memory_order_relaxed); }

  private:
    std::atomic_uint64_t mapped_pages_{0};
    std::atomic_uint64_t unique_pinned_pages_{0};
};
} // namespace memory
