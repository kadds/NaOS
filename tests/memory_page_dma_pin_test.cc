#include <catch2/catch_test_macros.hpp>

#include <atomic>
#include <thread>
#include <vector>

#include "kernel/mm/dma_metrics.hpp"
#include "kernel/mm/page.hpp"

TEST_CASE("DMA page pin state counts mapping references and marks first and last transitions", "[memory][dma]")
{
    memory::page page{};
    bool first = false;
    bool last = false;

    REQUIRE(page.pin_dma(first));
    CHECK(first);
    CHECK(page.dma_pin_count() == 1);
    REQUIRE(page.pin_dma(first));
    CHECK_FALSE(first);
    CHECK(page.dma_pin_count() == 2);

    REQUIRE(page.unpin_dma(last));
    CHECK_FALSE(last);
    CHECK(page.dma_pin_count() == 1);
    REQUIRE(page.unpin_dma(last));
    CHECK(last);
    CHECK(page.dma_pin_count() == 0);
    CHECK_FALSE(page.unpin_dma(last));
    CHECK(page.dma_pin_count() == 0);
}

TEST_CASE("DMA metrics count mappings and unique pinned pages through the final unmap", "[memory][dma]")
{
    memory::page page{};
    memory::dma_mapping_metrics metrics{};

    bool first_pin = false;
    REQUIRE(page.pin_dma(first_pin));
    metrics.record_mapping(first_pin);
    CHECK(metrics.mapped_pages() == 1);
    CHECK(metrics.unique_pinned_pages() == 1);

    REQUIRE(page.pin_dma(first_pin));
    metrics.record_mapping(first_pin);
    CHECK(metrics.mapped_pages() == 2);
    CHECK(metrics.unique_pinned_pages() == 1);

    bool last_pin = false;
    REQUIRE(page.unpin_dma(last_pin));
    REQUIRE(metrics.release_mapping(last_pin));
    CHECK(metrics.mapped_pages() == 1);
    CHECK(metrics.unique_pinned_pages() == 1);

    REQUIRE(page.unpin_dma(last_pin));
    REQUIRE(metrics.release_mapping(last_pin));
    CHECK(metrics.mapped_pages() == 0);
    CHECK(metrics.unique_pinned_pages() == 0);
}

TEST_CASE("concurrent DMA page pin and unpin operations balance first and last transitions", "[memory][dma]")
{
    memory::page page{};
    constexpr uint32_t worker_count = 8;
    constexpr uint32_t iterations = 10000;
    std::atomic_uint64_t first_transitions{0};
    std::atomic_uint64_t last_transitions{0};
    std::atomic_uint64_t operation_failures{0};
    std::vector<std::thread> workers;
    workers.reserve(worker_count);

    for (uint32_t worker = 0; worker < worker_count; ++worker)
    {
        workers.emplace_back([&]() {
            for (uint32_t index = 0; index < iterations; ++index)
            {
                bool first = false;
                bool last = false;
                if (!page.pin_dma(first))
                {
                    operation_failures.fetch_add(1, std::memory_order_relaxed);
                    continue;
                }
                if (first)
                    first_transitions.fetch_add(1, std::memory_order_relaxed);
                if (!page.unpin_dma(last))
                {
                    operation_failures.fetch_add(1, std::memory_order_relaxed);
                    continue;
                }
                if (last)
                    last_transitions.fetch_add(1, std::memory_order_relaxed);
            }
        });
    }
    for (auto &worker : workers)
        worker.join();

    CHECK(page.dma_pin_count() == 0);
    CHECK(operation_failures.load(std::memory_order_relaxed) == 0);
    CHECK(first_transitions.load(std::memory_order_relaxed) == last_transitions.load(std::memory_order_relaxed));
}
