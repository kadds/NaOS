#include <catch2/catch_test_macros.hpp>

#include <array>
#include <cstddef>
#include <cstdint>
#include <string_view>
#include <sys/mman.h>
#include <unistd.h>

extern "C" void *memcpy(void *, const void *, std::size_t) noexcept;
extern "C" void *memmove(void *, const void *, std::size_t) noexcept;
extern "C" void *memset(void *, int, std::size_t) noexcept;
extern "C" int memcmp(const void *, const void *, std::size_t) noexcept;
extern "C" std::size_t strlen(const char *) noexcept;
extern "C" int strcmp(const char *, const char *) noexcept;
extern "C" char *strcpy(char *, const char *) noexcept;
extern "C" const char *kernel_strstr(const char *, const char *) noexcept __asm__("strstr");

namespace
{
constexpr std::size_t guard = 16;

class guarded_pages
{
  public:
    guarded_pages()
        : page_size_(static_cast<std::size_t>(::sysconf(_SC_PAGESIZE)))
        , mapping_(static_cast<std::uint8_t *>(
              ::mmap(nullptr, page_size_ * 4, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0)))
    {
        if (mapping_ != MAP_FAILED)
            valid_ = ::mprotect(mapping_ + page_size_, page_size_ * 2, PROT_READ | PROT_WRITE) == 0;
    }

    ~guarded_pages()
    {
        if (mapping_ != MAP_FAILED)
            ::munmap(mapping_, page_size_ * 4);
    }

    bool valid() const { return valid_; }
    std::uint8_t *begin() const { return mapping_ + page_size_; }
    std::uint8_t *end() const { return mapping_ + page_size_ * 3; }
    std::size_t size() const { return page_size_ * 2; }

  private:
    std::size_t page_size_;
    std::uint8_t *mapping_;
    bool valid_ = false;
};

void fill_pattern(std::uint8_t *bytes, std::size_t size, std::uint8_t seed)
{
    for (std::size_t i = 0; i < size; ++i)
        bytes[i] = static_cast<std::uint8_t>(seed + i * 37);
}

void fill_bytes(std::uint8_t *bytes, std::size_t size, std::uint8_t value)
{
    for (std::size_t i = 0; i < size; ++i)
        bytes[i] = value;
}

void copy_bytes(std::uint8_t *destination, const std::uint8_t *source, std::size_t size)
{
    for (std::size_t i = 0; i < size; ++i)
        destination[i] = source[i];
}

bool bytes_equal(const std::uint8_t *left, const std::uint8_t *right, std::size_t size)
{
    for (std::size_t i = 0; i < size; ++i)
        if (left[i] != right[i])
            return false;
    return true;
}

int reference_compare(const std::uint8_t *left, const std::uint8_t *right, std::size_t size)
{
    for (std::size_t i = 0; i < size; ++i)
    {
        if (left[i] != right[i])
            return left[i] < right[i] ? -1 : 1;
    }
    return 0;
}
} // namespace

TEST_CASE("kernel memcpy copies exact ranges for short and page-sized spans", "[memory_primitives]")
{
    for (std::size_t size = 0; size <= 256; ++size)
    {
        for (std::size_t source_offset = 0; source_offset < 8; ++source_offset)
        {
            for (std::size_t destination_offset = 0; destination_offset < 8; ++destination_offset)
            {
                std::array<std::uint8_t, 4352> source{};
                std::array<std::uint8_t, 4352> destination{};
                fill_pattern(source.data(), source.size(), 19);
                destination.fill(0xA5);
                auto *src = source.data() + guard + source_offset;
                auto *dst = destination.data() + guard + destination_offset;
                REQUIRE(memcpy(dst, src, size) == dst);
                CHECK(bytes_equal(dst, src, size));
                for (std::size_t i = 0; i < destination.size(); ++i)
                    if (i < guard + destination_offset || i >= guard + destination_offset + size)
                        CHECK(destination[i] == 0xA5);
            }
        }
    }

    for (const std::size_t size :
         {std::size_t{63}, std::size_t{64}, std::size_t{65}, std::size_t{4095}, std::size_t{4096}, std::size_t{4097}})
    {
        std::array<std::uint8_t, 4352> source{};
        std::array<std::uint8_t, 4352> destination{};
        fill_pattern(source.data(), source.size(), 7);
        destination.fill(0xCC);
        REQUIRE(memcpy(destination.data() + 32, source.data() + 24, size) == destination.data() + 32);
        CHECK(bytes_equal(destination.data() + 32, source.data() + 24, size));
        CHECK(destination[31] == 0xCC);
        CHECK(destination[32 + size] == 0xCC);
    }
}

TEST_CASE("kernel memcpy handles representative cache-line offsets", "[memory_primitives]")
{
    constexpr std::array<std::size_t, 5> offsets{0, 1, 7, 31, 63};
    constexpr std::array<std::size_t, 15> sizes{7, 8, 9, 31, 32, 33, 63, 64, 65, 127, 128, 129, 255, 256, 257};

    for (const std::size_t size : sizes)
    {
        for (const std::size_t source_offset : offsets)
        {
            for (const std::size_t destination_offset : offsets)
            {
                alignas(64) std::array<std::uint8_t, 512> source{};
                alignas(64) std::array<std::uint8_t, 512> destination{};
                fill_pattern(source.data(), source.size(), 43);
                fill_bytes(destination.data(), destination.size(), 0xD3);
                const auto *src = source.data() + 64 + source_offset;
                auto *dst = destination.data() + 64 + destination_offset;
                std::array<std::uint8_t, 257> expected{};
                copy_bytes(expected.data(), src, size);

                REQUIRE(memcpy(dst, src, size) == dst);
                CHECK(bytes_equal(dst, expected.data(), size));
                CHECK(dst[-1] == 0xD3);
                CHECK(dst[size] == 0xD3);
            }
        }
    }
}

TEST_CASE("kernel memory primitives respect protected page boundaries", "[memory_primitives]")
{
    guarded_pages source;
    guarded_pages destination;
    REQUIRE(source.valid());
    REQUIRE(destination.valid());
    fill_pattern(source.begin(), source.size(), 23);
    fill_bytes(destination.begin(), destination.size(), 0xA5);

    constexpr std::size_t span = 17;
    auto *source_at_end = source.end() - span;
    auto *destination_at_end = destination.end() - span;
    REQUIRE(memcpy(destination_at_end, source_at_end, span) == destination_at_end);
    CHECK(bytes_equal(destination_at_end, source_at_end, span));
    CHECK(memcmp(source.end(), destination.end(), 0) == 0);

    auto *source_at_start = source.begin();
    auto *destination_at_start = destination.begin();
    REQUIRE(memcpy(destination_at_start, source_at_start, span) == destination_at_start);
    CHECK(bytes_equal(destination_at_start, source_at_start, span));

    auto *source_crossing = source.begin() + source.size() / 2 - 5;
    auto *destination_crossing = destination.begin() + destination.size() / 2 - 5;
    REQUIRE(memcpy(destination_crossing, source_crossing, 12) == destination_crossing);
    CHECK(bytes_equal(destination_crossing, source_crossing, 12));

    std::array<std::uint8_t, 32> expected{};
    copy_bytes(expected.data(), source_crossing, expected.size());
    REQUIRE(memmove(source_crossing + 3, source_crossing, 20) == source_crossing + 3);
    CHECK(bytes_equal(source_crossing, expected.data(), 3));
    CHECK(bytes_equal(source_crossing + 3, expected.data(), 20));

    source_at_end[span - 1] = 0x00;
    destination_at_end[span - 1] = 0xFF;
    CHECK(memcmp(source_at_end, destination_at_end, span) < 0);
    REQUIRE(memset(destination.end() - 8, 0x1234, 8) == destination.end() - 8);
    for (std::size_t i = 8; i != 0; --i)
        CHECK(destination.end()[-static_cast<std::ptrdiff_t>(i)] == 0x34);

    auto *last_string = reinterpret_cast<char *>(source.end() - source.size() / 2);
    fill_bytes(reinterpret_cast<std::uint8_t *>(last_string), source.size() / 2 - 1, 'x');
    last_string[source.size() / 2 - 1] = '\0';
    CHECK(strlen(last_string) == source.size() / 2 - 1);
    auto *other_last_string = reinterpret_cast<char *>(destination.end() - destination.size() / 2);
    fill_bytes(reinterpret_cast<std::uint8_t *>(other_last_string), destination.size() / 2 - 1, 'x');
    other_last_string[destination.size() / 2 - 1] = '\0';
    CHECK(strcmp(last_string, other_last_string) == 0);
}

TEST_CASE("kernel memmove handles every short overlap direction", "[memory_primitives]")
{
    for (std::size_t size = 0; size <= 64; ++size)
    {
        for (std::size_t source = 8; source < 40; ++source)
        {
            for (std::size_t destination = 8; destination < 40; ++destination)
            {
                std::array<std::uint8_t, 64> actual{};
                auto expected = actual;
                fill_pattern(actual.data(), actual.size(), 91);
                expected = actual;
                if (source + size > actual.size() || destination + size > actual.size())
                    continue;
                for (std::size_t i = 0; i < size; ++i)
                    expected[destination + i] = actual[source + i];
                REQUIRE(memmove(actual.data() + destination, actual.data() + source, size) ==
                        actual.data() + destination);
                CHECK(actual == expected);
            }
        }
    }
}

TEST_CASE("kernel memcmp orders bytes as unsigned values", "[memory_primitives]")
{
    const std::array<std::uint8_t, 4> low{0, 0x7F, 0x00, 0xFF};
    const std::array<std::uint8_t, 4> high{0, 0x80, 0xFF, 0x00};
    CHECK(memcmp(low.data(), high.data(), 0) == 0);
    CHECK(memcmp(low.data(), high.data(), 4) < 0);
    CHECK(memcmp(high.data(), low.data(), 4) > 0);
    for (std::size_t size = 0; size <= low.size(); ++size)
        CHECK(memcmp(low.data(), high.data(), size) == reference_compare(low.data(), high.data(), size));

    std::array<std::uint8_t, 16> left{};
    std::array<std::uint8_t, 16> right{};
    for (const std::size_t position : {std::size_t{0}, std::size_t{8}, std::size_t{15}})
    {
        left.fill(0x44);
        right = left;
        right[position] = 0x45;
        CHECK(memcmp(left.data(), right.data(), left.size()) < 0);
        CHECK(memcmp(right.data(), left.data(), left.size()) > 0);
    }
}

TEST_CASE("kernel memset narrows the value and returns its destination", "[memory_primitives]")
{
    for (const int value : {0, 0xFF, -1, 0x1234, -0x1234})
    {
        std::array<std::uint8_t, 32> bytes{};
        bytes.fill(0xA5);
        REQUIRE(memset(bytes.data() + 3, value, 17) == bytes.data() + 3);
        for (std::size_t i = 0; i < bytes.size(); ++i)
            CHECK(bytes[i] == (i >= 3 && i < 20 ? static_cast<std::uint8_t>(value) : 0xA5));
    }
}

TEST_CASE("kernel string primitives preserve edge semantics", "[memory_primitives]")
{
    const char empty[] = "";
    const char kernel[] = "kernel";
    CHECK(strlen(nullptr) == 0);
    CHECK(strlen("") == 0);
    CHECK(strlen("naos") == 4);
    CHECK(strcmp("", "") == 0);
    CHECK(strcmp("\x7f", "\x80") < 0);
    CHECK(strcmp("\x80", "\x7f") > 0);
    CHECK(kernel_strstr(empty, "") == empty);
    CHECK(kernel_strstr(kernel, "") == kernel);
    CHECK(kernel_strstr(kernel, "nel") == kernel + 3);
    CHECK(kernel_strstr("kernel", "missing") == nullptr);

    std::array<char, 8> output{};
    output.fill('!');
    CHECK(strcpy(output.data(), "naos") == output.data());
    const char expected[] = "naos\0";
    for (std::size_t i = 0; i < sizeof(expected) - 1; ++i)
        CHECK(output[i] == expected[i]);
    CHECK(output[5] == '!');
}
