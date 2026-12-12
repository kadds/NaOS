#include <catch2/catch_test_macros.hpp>

#include <array>
#include <cstdint>
#include <thread>
#include <vector>

#include "kernel/ipc/latency_histogram.hpp"

TEST_CASE("IPC latency histogram uses the documented nanosecond bucket boundaries", "[ipc][metrics]")
{
    constexpr std::array<std::uint64_t, 14> samples{0,    128,  129,  256,  257,  512,  513,
                                                    1000, 1001, 2000, 2001, 4000, 4001, 5000};
    constexpr std::array<std::uint64_t, NA_IPC_ENDPOINT_METRICS_HISTOGRAM_COUNT> expected{2, 2, 2, 2, 2, 2, 2};
    naos::ipc::latency_histogram histogram;

    for (const auto duration : samples)
        histogram.record(duration);

    const auto result = histogram.snapshot();
    CHECK(result.samples == samples.size());
    CHECK(result.buckets[0] == expected[0]);
    CHECK(result.buckets[1] == expected[1]);
    CHECK(result.buckets[2] == expected[2]);
    CHECK(result.buckets[3] == expected[3]);
    CHECK(result.buckets[4] == expected[4]);
    CHECK(result.buckets[5] == expected[5]);
    CHECK(result.buckets[6] == expected[6]);
    CHECK(result.total_ns == 128 + 129 + 256 + 257 + 512 + 513 + 1000 + 1001 + 2000 + 2001 + 4000 + 4001 + 5000);
    CHECK(result.max_ns == 5000);
}

TEST_CASE("IPC latency histogram starts empty and snapshots recorded samples", "[ipc][metrics]")
{
    naos::ipc::latency_histogram histogram;
    const auto disabled_snapshot = histogram.snapshot();
    CHECK(disabled_snapshot.samples == 0);
    CHECK(disabled_snapshot.total_ns == 0);
    for (const auto bucket_count : disabled_snapshot.buckets)
        CHECK(bucket_count == 0);

    histogram.record(64);
    const auto enabled_snapshot = histogram.snapshot();
    CHECK(enabled_snapshot.samples == 1);
    CHECK(enabled_snapshot.buckets[0] == 1);
    CHECK(enabled_snapshot.total_ns == 64);
}

TEST_CASE("disabled IPC latency histogram sampling does not read the clock", "[ipc][metrics]")
{
    std::uint32_t clock_reads = 0;
    const auto disabled_timestamp = naos::ipc::latency_histogram_clock_if_enabled(false, [&]() {
        ++clock_reads;
        return 1234;
    });
    CHECK(disabled_timestamp == 0);
    CHECK(clock_reads == 0);

    const auto enabled_timestamp = naos::ipc::latency_histogram_clock_if_enabled(true, [&]() {
        ++clock_reads;
        return 5678;
    });
    CHECK(enabled_timestamp == 5678);
    CHECK(clock_reads == 1);
}

TEST_CASE("concurrent IPC latency histogram updates preserve aggregate sample counts", "[ipc][metrics]")
{
    naos::ipc::latency_histogram histogram;
    constexpr std::uint32_t worker_count = 8;
    constexpr std::uint32_t samples_per_worker = 10000;
    std::vector<std::thread> workers;
    workers.reserve(worker_count);

    for (std::uint32_t worker = 0; worker < worker_count; ++worker)
    {
        workers.emplace_back([&, worker]() {
            for (std::uint32_t sample = 0; sample < samples_per_worker; ++sample)
                histogram.record(100 + ((sample + worker) % 5000));
        });
    }
    for (auto &worker : workers)
        worker.join();

    const auto result = histogram.snapshot();
    std::uint64_t bucket_total = 0;
    for (const auto bucket_count : result.buckets)
        bucket_total += bucket_count;
    CHECK(result.samples == static_cast<std::uint64_t>(worker_count) * samples_per_worker);
    CHECK(bucket_total == result.samples);
    CHECK(result.total_ns > 0);
    CHECK(result.max_ns <= 5099);
}
