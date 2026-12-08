#include "freelibcxx/hash.hpp"
#include <array>
#include <catch2/catch_test_macros.hpp>
#include <cstddef>
#include <cstdint>

TEST_CASE("Murmur block loads preserve hashes for every byte alignment", "[hash]")
{
    std::array<std::uint8_t, 64> payload{};
    for (std::size_t i = 0; i < payload.size(); ++i)
        payload[i] = static_cast<std::uint8_t>(i * 37 + 11);

    constexpr std::array<std::size_t, 8> lengths{8, 15, 16, 31, 32, 33, 47, 48};
    for (const auto length : lengths)
    {
        std::array<std::uint64_t, 2> expected_hash3{};
        const auto expected_hash2 = freelibcxx::detail::murmur_hash2_64(payload.data(), length, 0x12345678);
        freelibcxx::detail::murmur_hash3_128(payload.data(), length, 0x12345678, expected_hash3.data());

        for (std::size_t offset = 0; offset < 16; ++offset)
        {
            std::array<std::uint8_t, 80> storage{};
            for (std::size_t i = 0; i < length; ++i)
                storage[offset + i] = payload[i];

            CHECK(freelibcxx::detail::murmur_hash2_64(storage.data() + offset, length, 0x12345678) == expected_hash2);

            std::array<std::uint64_t, 2> actual_hash3{};
            freelibcxx::detail::murmur_hash3_128(storage.data() + offset, length, 0x12345678, actual_hash3.data());
            CHECK(actual_hash3 == expected_hash3);
        }
    }
}
