#include <catch2/catch_test_macros.hpp>

#include <array>
#include <cstddef>
#include <cstdint>

#include "kernel/framebuffer.hpp"

namespace
{
class test_font final : public font::pixel_font
{
  public:
    font::glyph get_glyph(char32_t) override { return {}; }
    freelibcxx::tuple<u32, u32> get_size() override { return freelibcxx::make_tuple(u32{1}, u32{1}); }
};
} // namespace

TEST_CASE("framebuffer byte writes preserve clipping and exact offsets", "[framebuffer][memory_primitives]")
{
    std::array<std::uint8_t, 8> device{0, 1, 2, 3, 4, 5, 6, 7};
    fb::framebuffer_t framebuffer{device.data(), nullptr, 4, 4, 2, 32};
    test_font font;
    fb::framebuffer_backend backend(framebuffer, &font);
    const std::array<byte, 6> input{static_cast<byte>(10), static_cast<byte>(11), static_cast<byte>(12),
                                    static_cast<byte>(13), static_cast<byte>(14), static_cast<byte>(15)};

    i64 offset = 2;
    CHECK(backend.write_bytes(offset, input.data(), input.size()) == input.size());
    CHECK(offset == 8);
    const std::array<std::uint8_t, 8> expected{0, 1, 10, 11, 12, 13, 14, 15};
    CHECK(device == expected);

    offset = 7;
    CHECK(backend.write_bytes(offset, input.data(), input.size()) == 1);
    CHECK(offset == 8);
    CHECK(device[7] == 10);

    offset = -1;
    CHECK(backend.write_bytes(offset, input.data(), input.size()) == 0);
    CHECK(offset == -1);
    offset = 8;
    CHECK(backend.write_bytes(offset, input.data(), input.size()) == 0);
    CHECK(offset == 8);
    offset = 0;
    CHECK(backend.write_bytes(offset, input.data(), 0) == 0);
    CHECK(offset == 0);
}
