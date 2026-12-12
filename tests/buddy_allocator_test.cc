#include <catch2/catch_test_macros.hpp>

#include <algorithm>
#include <array>
#include <cstdint>
#include <tuple>

#include <freelibcxx/buddy.hpp>

namespace
{
struct buddy_node
{
    uint32_t previous = 0;
    uint32_t next = 0;
    int order = 0;
    bool used = false;
    bool merged = false;
};

struct buddy_operator
{
    buddy_node *nodes;

    void set(uint32_t index, uint32_t previous, uint32_t next, int order, bool used, bool merged)
    {
        nodes[index] = {previous, next, order, used, merged};
    }

    void set_next(uint32_t index, uint32_t next) { nodes[index].next = next; }
    void set_prev(uint32_t index, uint32_t previous) { nodes[index].previous = previous; }
    void set_order(uint32_t index, int order) { nodes[index].order = order; }
    void set_merged(uint32_t index) { nodes[index].merged = true; }
    void clear_merged(uint32_t index) { nodes[index].merged = false; }
    void set_used(uint32_t index) { nodes[index].used = true; }
    void clear_used(uint32_t index) { nodes[index].used = false; }

    uint32_t get_next(uint32_t index) const { return nodes[index].next; }
    uint32_t get_prev(uint32_t index) const { return nodes[index].previous; }
    int get_order(uint32_t index) const { return nodes[index].order; }
    bool get_merged(uint32_t index) const { return nodes[index].merged; }
    bool get_used(uint32_t index) const { return nodes[index].used; }

    std::tuple<uint32_t, uint32_t, int, bool, bool> get(uint32_t index) const
    {
        const auto &node = nodes[index];
        return {node.previous, node.next, node.order, node.used, node.merged};
    }
};

constexpr uint32_t page_count = 64;
using buddy_allocator = freelibcxx::buddy<buddy_operator, 6, uint32_t>;
} // namespace

TEST_CASE("buddy allocations round requests up to their order and coalesce on release", "[buddy][allocator]")
{
    std::array<buddy_node, page_count> nodes{};
    buddy_allocator allocator(page_count, buddy_operator{nodes.data()});

    const auto allocation = allocator.alloc(3);
    REQUIRE(allocation.has_value());
    const auto first_page = *allocation;
    CHECK(first_page % 4 == 0);
    CHECK(nodes[first_page].order == 2);
    CHECK(allocator.free_pages() == page_count - 4);
    CHECK(allocator.debug_free_pages() == page_count - 4);

    REQUIRE(allocator.free(first_page));
    CHECK(allocator.free_pages() == page_count);
    CHECK(allocator.free_blocks(6) == 1);
    CHECK(allocator.debug_free_pages() == page_count);
}

TEST_CASE("buddy free blocks distinguish fragmented pages from a large block", "[buddy][allocator]")
{
    std::array<buddy_node, page_count> nodes{};
    buddy_allocator allocator(page_count, buddy_operator{nodes.data()});
    std::array<uint32_t, page_count / 4> blocks{};

    for (auto &block : blocks)
    {
        const auto allocation = allocator.alloc(3);
        REQUIRE(allocation.has_value());
        block = *allocation;
        CHECK(nodes[block].order == 2);
    }
    CHECK(allocator.free_pages() == 0);

    std::sort(blocks.begin(), blocks.end());
    for (uint32_t index = 0; index < blocks.size(); ++index)
        CHECK(blocks[index] == index * 4);

    for (uint32_t index = 0; index < blocks.size(); index += 2)
        REQUIRE(allocator.free(blocks[index]));

    CHECK(allocator.free_pages() == page_count / 2);
    CHECK(allocator.free_blocks(2) == blocks.size() / 2);
    for (int order = 3; order <= 6; ++order)
        CHECK(allocator.free_blocks(order) == 0);
    CHECK(allocator.debug_free_pages() == page_count / 2);
    CHECK_FALSE(allocator.alloc(8).has_value());
    CHECK(allocator.free_pages() == page_count / 2);

    for (uint32_t index = 1; index < blocks.size(); index += 2)
        REQUIRE(allocator.free(blocks[index]));

    CHECK(allocator.free_pages() == page_count);
    CHECK(allocator.free_blocks(6) == 1);
    for (int order = 0; order < 6; ++order)
        CHECK(allocator.free_blocks(order) == 0);
    CHECK(allocator.debug_free_pages() == page_count);
}
