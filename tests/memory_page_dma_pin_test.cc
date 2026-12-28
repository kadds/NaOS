#include <catch2/catch_test_macros.hpp>

#include <atomic>
#include <thread>
#include <vector>

#include "kernel/mm/dma_metrics.hpp"
#include "kernel/mm/page.hpp"

TEST_CASE("memory::page is 16 bytes with atomic TOCTOU-free refcount", "[memory][page]")
{
    static_assert(sizeof(memory::page) == 16);
    static_assert(alignof(memory::page) == 16);

    memory::page page{};
    CHECK(page.type() == memory::page_type::reserved);
    CHECK(page.category() == memory::physical_page_category::kernel_other);
    CHECK(page.ref_count() == 0);
    CHECK_FALSE(page.try_get_ref());

    page.init_ref(1);
    REQUIRE(page.try_get_ref());
    CHECK(page.ref_count() == 2);
    REQUIRE(page.try_add_ref(3));
    CHECK(page.ref_count() == 5);
    for (int i = 0; i < 4; ++i)
        CHECK_FALSE(page.put_ref());
    CHECK(page.put_ref());
    CHECK(page.ref_count() == 0);
    CHECK_FALSE(page.try_get_ref());
}

TEST_CASE("DMA page pin state counts mapping references and marks first and last transitions", "[memory][dma]")
{
    memory::page page{};
    page.set_type(memory::page_type::allocated_buddy);
    memory::dma_page_view dma(&page);
    bool first = false;
    bool last = false;

    REQUIRE(dma.pin(first));
    CHECK(first);
    CHECK(dma.pin_count() == 1);
    REQUIRE(dma.pin(first));
    CHECK_FALSE(first);
    CHECK(dma.pin_count() == 2);

    REQUIRE(dma.unpin(last));
    CHECK_FALSE(last);
    CHECK(dma.pin_count() == 1);
    REQUIRE(dma.unpin(last));
    CHECK(last);
    CHECK(dma.pin_count() == 0);
    CHECK_FALSE(dma.unpin(last));
    CHECK(dma.pin_count() == 0);
}

TEST_CASE("DMA metrics count mappings and unique pinned pages through the final unmap", "[memory][dma]")
{
    memory::page page{};
    page.set_type(memory::page_type::user_page);
    memory::dma_page_view dma(&page);
    memory::dma_mapping_metrics metrics{};

    bool first_pin = false;
    REQUIRE(dma.pin(first_pin));
    metrics.record_mapping(first_pin);
    CHECK(metrics.mapped_pages() == 1);
    CHECK(metrics.unique_pinned_pages() == 1);

    REQUIRE(dma.pin(first_pin));
    metrics.record_mapping(first_pin);
    CHECK(metrics.mapped_pages() == 2);
    CHECK(metrics.unique_pinned_pages() == 1);

    bool last_pin = false;
    REQUIRE(dma.unpin(last_pin));
    REQUIRE(metrics.release_mapping(last_pin));
    CHECK(metrics.mapped_pages() == 1);
    CHECK(metrics.unique_pinned_pages() == 1);

    REQUIRE(dma.unpin(last_pin));
    REQUIRE(metrics.release_mapping(last_pin));
    CHECK(metrics.mapped_pages() == 0);
    CHECK(metrics.unique_pinned_pages() == 0);
}

TEST_CASE("concurrent DMA page pin and unpin operations balance first and last transitions", "[memory][dma]")
{
    memory::page page{};
    page.set_type(memory::page_type::allocated_buddy);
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
            memory::dma_page_view dma(&page);
            for (uint32_t index = 0; index < iterations; ++index)
            {
                bool first = false;
                bool last = false;
                if (!dma.pin(first))
                {
                    operation_failures.fetch_add(1, std::memory_order_relaxed);
                    continue;
                }
                if (first)
                    first_transitions.fetch_add(1, std::memory_order_relaxed);
                if (!dma.unpin(last))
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

    CHECK(memory::dma_page_view(&page).pin_count() == 0);
    CHECK(operation_failures.load(std::memory_order_relaxed) == 0);
    CHECK(first_transitions.load(std::memory_order_relaxed) == last_transitions.load(std::memory_order_relaxed));
}
