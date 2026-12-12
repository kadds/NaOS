#pragma once

#include <atomic>
#include <cstdint>

#include "naos/ipc_metrics.h"

namespace naos::ipc
{

struct latency_histogram_snapshot
{
    std::uint64_t buckets[NA_IPC_ENDPOINT_METRICS_HISTOGRAM_COUNT]{};
    std::uint64_t samples = 0;
    std::uint64_t total_ns = 0;
    std::uint64_t max_ns = 0;
};

constexpr std::uint32_t latency_histogram_bucket(std::uint64_t duration_ns)
{
    return duration_ns <= 128    ? 0
           : duration_ns <= 256  ? 1
           : duration_ns <= 512  ? 2
           : duration_ns <= 1000 ? 3
           : duration_ns <= 2000 ? 4
           : duration_ns <= 4000 ? 5
                                 : 6;
}

template <typename Clock> std::uint64_t latency_histogram_clock_if_enabled(bool enabled, Clock &&read_clock)
{
    if (!enabled)
        return 0;
    return static_cast<std::uint64_t>(read_clock());
}

class latency_histogram
{
  public:
    void record(std::uint64_t duration_ns)
    {
        buckets_[latency_histogram_bucket(duration_ns)].fetch_add(1, std::memory_order_relaxed);
        total_ns_.fetch_add(duration_ns, std::memory_order_relaxed);

        auto previous_max = max_ns_.load(std::memory_order_relaxed);
        while (previous_max < duration_ns &&
               !max_ns_.compare_exchange_weak(previous_max, duration_ns, std::memory_order_relaxed,
                                              std::memory_order_relaxed))
        {
        }
    }

    latency_histogram_snapshot snapshot() const
    {
        latency_histogram_snapshot result{};
        result.total_ns = total_ns_.load(std::memory_order_relaxed);
        result.max_ns = max_ns_.load(std::memory_order_relaxed);
        for (std::uint32_t bucket = 0; bucket < NA_IPC_ENDPOINT_METRICS_HISTOGRAM_COUNT; ++bucket)
        {
            result.buckets[bucket] = buckets_[bucket].load(std::memory_order_relaxed);
            result.samples += result.buckets[bucket];
        }
        return result;
    }

  private:
    std::atomic<std::uint64_t> buckets_[NA_IPC_ENDPOINT_METRICS_HISTOGRAM_COUNT]{};
    std::atomic<std::uint64_t> total_ns_{0};
    std::atomic<std::uint64_t> max_ns_{0};
};

} // namespace naos::ipc
