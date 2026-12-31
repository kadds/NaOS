#include "kernel/common.hpp"
#include "kernel/log.hpp"
#include "kernel/mm/kasan.hpp"
#if defined(OS_KERNEL)
#include "kernel/static_key.hpp"
#endif

#include <cstdint>

KLOG_MODULE(kernel);

#if defined(OS_KERNEL)
namespace memory::primitives
{
DEFINE_STATIC_KEY_FALSE(erms_enabled_key);
DEFINE_STATIC_KEY_FALSE(fsrm_enabled_key);

void enable_cpu_features(bool has_erms, bool has_fsrm) noexcept
{
    if (has_erms)
        kernel::patch::static_key_enable(erms_enabled_key);
    if (has_fsrm)
        kernel::patch::static_key_enable(fsrm_enabled_key);
}
} // namespace memory::primitives
#endif

#if defined(NAOS_KASAN_SHADOW)
#define NAOS_KASAN_MEMORY_BOUNDARY NAOS_KASAN_NOSAN __attribute__((noinline))
#else
#define NAOS_KASAN_MEMORY_BOUNDARY NAOS_KASAN_NOSAN
#endif

#if defined(__GNUC__) && !defined(__clang__)
#define NAOS_MEMORY_ABI __attribute__((used, externally_visible, noinline, noipa))
#elif defined(__clang__)
#define NAOS_MEMORY_ABI __attribute__((used, noinline))
#else
#define NAOS_MEMORY_ABI
#endif

namespace
{
using alias_u64 = u64 __attribute__((__may_alias__, __aligned__(1)));
using alias_u32 = u32 __attribute__((__may_alias__, __aligned__(1)));
using alias_u16 = u16 __attribute__((__may_alias__, __aligned__(1)));

NAOS_KASAN_NOSAN void copy_forward(u8 *destination, const u8 *source, size_t size) noexcept
{
#if defined(OS_KERNEL)
    if (size >= 256 && kernel::patch::static_branch_likely(memory::primitives::erms_enabled_key))
    {
        __asm__ __volatile__("rep movsb" : "+D"(destination), "+S"(source), "+c"(size) : : "memory");
        return;
    }
    if (size >= 64 && kernel::patch::static_branch_unlikely(memory::primitives::fsrm_enabled_key))
    {
        __asm__ __volatile__("rep movsb" : "+D"(destination), "+S"(source), "+c"(size) : : "memory");
        return;
    }
#endif
    while (size >= 32)
    {
        const u64 a = *reinterpret_cast<const alias_u64 *>(source + 0);
        const u64 b = *reinterpret_cast<const alias_u64 *>(source + 8);
        const u64 c = *reinterpret_cast<const alias_u64 *>(source + 16);
        const u64 d = *reinterpret_cast<const alias_u64 *>(source + 24);
        *reinterpret_cast<alias_u64 *>(destination + 0) = a;
        *reinterpret_cast<alias_u64 *>(destination + 8) = b;
        *reinterpret_cast<alias_u64 *>(destination + 16) = c;
        *reinterpret_cast<alias_u64 *>(destination + 24) = d;
        source += 32;
        destination += 32;
        size -= 32;
    }
    while (size >= 8)
    {
        const u64 word = *reinterpret_cast<const alias_u64 *>(source);
        *reinterpret_cast<alias_u64 *>(destination) = word;
        source += 8;
        destination += 8;
        size -= 8;
    }
    if (size >= 4)
    {
        *reinterpret_cast<alias_u32 *>(destination) = *reinterpret_cast<const alias_u32 *>(source);
        source += 4;
        destination += 4;
        size -= 4;
    }
    if (size >= 2)
    {
        *reinterpret_cast<alias_u16 *>(destination) = *reinterpret_cast<const alias_u16 *>(source);
        source += 2;
        destination += 2;
        size -= 2;
    }
    while (size-- != 0)
        *destination++ = *source++;
}

NAOS_KASAN_NOSAN void *raw_memset(void *destination, int value, size_t size) noexcept
{
#if defined(OS_KERNEL)
    if (size >= 256 && kernel::patch::static_branch_likely(memory::primitives::erms_enabled_key))
    {
        auto *out_rep = static_cast<u8 *>(destination);
        size_t count = size;
        __asm__ __volatile__("rep stosb" : "+D"(out_rep), "+c"(count) : "a"(static_cast<u8>(value)) : "memory");
        return destination;
    }
#endif
    auto *out = static_cast<u8 *>(destination);
    const u8 byte = static_cast<u8>(value);
    const u64 pattern = static_cast<u64>(byte) * 0x0101'0101'0101'0101ULL;
    while (size >= 64)
    {
        *reinterpret_cast<alias_u64 *>(out + 0) = pattern;
        *reinterpret_cast<alias_u64 *>(out + 8) = pattern;
        *reinterpret_cast<alias_u64 *>(out + 16) = pattern;
        *reinterpret_cast<alias_u64 *>(out + 24) = pattern;
        *reinterpret_cast<alias_u64 *>(out + 32) = pattern;
        *reinterpret_cast<alias_u64 *>(out + 40) = pattern;
        *reinterpret_cast<alias_u64 *>(out + 48) = pattern;
        *reinterpret_cast<alias_u64 *>(out + 56) = pattern;
        out += 64;
        size -= 64;
    }
    while (size >= 8)
    {
        *reinterpret_cast<alias_u64 *>(out) = pattern;
        out += 8;
        size -= 8;
    }
    if (size >= 4)
    {
        *reinterpret_cast<alias_u32 *>(out) = static_cast<u32>(pattern);
        out += 4;
        size -= 4;
    }
    if (size >= 2)
    {
        *reinterpret_cast<alias_u16 *>(out) = static_cast<u16>(pattern);
        out += 2;
        size -= 2;
    }
    while (size-- != 0)
        *out++ = byte;
    return destination;
}
} // namespace

extern "C" NAOS_MEMORY_ABI NAOS_KASAN_MEMORY_BOUNDARY void *naos_kasan_raw_memset(void *dst, int val, u64 size) noexcept
{
    return raw_memset(dst, val, size);
}

extern "C" NAOS_MEMORY_ABI NAOS_KASAN_MEMORY_BOUNDARY void *memset(void *dst, int val, size_t size) noexcept
{
    if (size == 0)
        return dst;
#if defined(NAOS_KASAN_SHADOW)
    memory::kasan::check_if_tracked(dst, size, true, reinterpret_cast<u64>(__builtin_return_address(0)));
#endif
    return raw_memset(dst, val, size);
}

extern "C" NAOS_MEMORY_ABI NAOS_KASAN_MEMORY_BOUNDARY void *
naos_kasan_raw_memcpy(void *__restrict dst, const void *__restrict src, size_t size) noexcept
{
#ifdef _DEBUG
    const uintptr_t d = reinterpret_cast<uintptr_t>(dst);
    const uintptr_t s = reinterpret_cast<uintptr_t>(src);
    if (dst == src)
        return dst;
    if ((d < s && s - d < size) || (s < d && d - s < size))
        KLOG_PANIC("memcpy check fail");
#endif
    if (size == 0)
        return dst;
    if (size <= 8)
    {
        auto *destination = static_cast<u8 *>(dst);
        const auto *source = static_cast<const u8 *>(src);
        if (size == 8)
        {
            const u64 word = *reinterpret_cast<const alias_u64 *>(source);
            *reinterpret_cast<alias_u64 *>(destination) = word;
            return dst;
        }

        u32 first_word = 0;
        u16 second_half = 0;
        u8 last_byte = 0;
        size_t offset = 0;
        if (size >= sizeof(first_word))
        {
            first_word = *reinterpret_cast<const alias_u32 *>(source);
            offset = sizeof(first_word);
        }
        if (size - offset >= sizeof(second_half))
        {
            second_half = *reinterpret_cast<const alias_u16 *>(source + offset);
            offset += sizeof(second_half);
        }
        if (size != offset)
            last_byte = source[offset];

        offset = 0;
        if (size >= sizeof(first_word))
        {
            *reinterpret_cast<alias_u32 *>(destination) = first_word;
            offset = sizeof(first_word);
        }
        if (size - offset >= sizeof(second_half))
        {
            *reinterpret_cast<alias_u16 *>(destination + offset) = second_half;
            offset += sizeof(second_half);
        }
        if (size != offset)
            destination[offset] = last_byte;
        return dst;
    }
    copy_forward(static_cast<u8 *>(dst), static_cast<const u8 *>(src), size);
    return dst;
}

extern "C" NAOS_MEMORY_ABI NAOS_KASAN_MEMORY_BOUNDARY void *memcpy(void *__restrict dst, const void *__restrict src,
                                                                   size_t size) noexcept
{
    if (size == 0)
        return dst;
#if defined(NAOS_KASAN_SHADOW)
    const u64 pc = reinterpret_cast<u64>(__builtin_return_address(0));
    memory::kasan::check_if_tracked(src, size, false, pc);
    memory::kasan::check_if_tracked(dst, size, true, pc);
#endif
    return naos_kasan_raw_memcpy(dst, src, size);
}

extern "C" NAOS_MEMORY_ABI int memcmp(const void *lhs, const void *rhs, size_t size) noexcept
{
    if (size == 0)
        return 0;
    const auto *left = static_cast<const u8 *>(lhs);
    const auto *right = static_cast<const u8 *>(rhs);
#if defined(NAOS_KASAN_SHADOW)
    for (size_t i = 0; i < size; ++i)
    {
        if (left[i] != right[i])
            return left[i] < right[i] ? -1 : 1;
    }
#else
    size_t i = 0;
    while (size - i >= sizeof(u64))
    {
        const u64 left_word = *reinterpret_cast<const alias_u64 *>(left + i);
        const u64 right_word = *reinterpret_cast<const alias_u64 *>(right + i);
        if (left_word != right_word)
        {
            for (size_t byte = 0; byte < sizeof(u64); ++byte)
            {
                if (left[i + byte] != right[i + byte])
                    return left[i + byte] < right[i + byte] ? -1 : 1;
            }
        }
        i += sizeof(u64);
    }
    for (; i < size; ++i)
    {
        if (left[i] != right[i])
            return left[i] < right[i] ? -1 : 1;
    }
#endif
    return 0;
}

extern "C" NAOS_MEMORY_ABI NAOS_KASAN_MEMORY_BOUNDARY void *naos_kasan_raw_memmove(void *dst, const void *src,
                                                                                   size_t size) noexcept
{
    if (dst == src || size == 0)
        return dst;
    if (size <= 8)
    {
        auto *destination = static_cast<u8 *>(dst);
        const auto *source = static_cast<const u8 *>(src);
        if (size == 8)
        {
            const u64 word = *reinterpret_cast<const alias_u64 *>(source);
            *reinterpret_cast<alias_u64 *>(destination) = word;
            return dst;
        }

        u32 first_word = 0;
        u16 second_half = 0;
        u8 last_byte = 0;
        size_t offset = 0;
        if (size >= sizeof(first_word))
        {
            first_word = *reinterpret_cast<const alias_u32 *>(source);
            offset = sizeof(first_word);
        }
        if (size - offset >= sizeof(second_half))
        {
            second_half = *reinterpret_cast<const alias_u16 *>(source + offset);
            offset += sizeof(second_half);
        }
        if (size != offset)
            last_byte = source[offset];

        offset = 0;
        if (size >= sizeof(first_word))
        {
            *reinterpret_cast<alias_u32 *>(destination) = first_word;
            offset = sizeof(first_word);
        }
        if (size - offset >= sizeof(second_half))
        {
            *reinterpret_cast<alias_u16 *>(destination + offset) = second_half;
            offset += sizeof(second_half);
        }
        if (size != offset)
            destination[offset] = last_byte;
        return dst;
    }
    auto *d = static_cast<u8 *>(dst);
    const auto *s = static_cast<const u8 *>(src);
    const uintptr_t da = reinterpret_cast<uintptr_t>(dst);
    const uintptr_t sa = reinterpret_cast<uintptr_t>(src);
    if (da < sa || da - sa >= size)
    {
        copy_forward(d, s, size);
        return dst;
    }

    d += size;
    s += size;
    const uintptr_t distance = da - sa;
    if (distance < 8)
    {
        while (size-- != 0)
            *--d = *--s;
        return dst;
    }
    while (size >= 32 && distance >= 32)
    {
        d -= 32;
        s -= 32;
        const u64 a = *reinterpret_cast<const alias_u64 *>(s + 24);
        const u64 b = *reinterpret_cast<const alias_u64 *>(s + 16);
        const u64 c = *reinterpret_cast<const alias_u64 *>(s + 8);
        const u64 e = *reinterpret_cast<const alias_u64 *>(s + 0);
        *reinterpret_cast<alias_u64 *>(d + 24) = a;
        *reinterpret_cast<alias_u64 *>(d + 16) = b;
        *reinterpret_cast<alias_u64 *>(d + 8) = c;
        *reinterpret_cast<alias_u64 *>(d + 0) = e;
        size -= 32;
    }
    while (size >= 8)
    {
        d -= 8;
        s -= 8;
        const u64 word = *reinterpret_cast<const alias_u64 *>(s);
        *reinterpret_cast<alias_u64 *>(d) = word;
        size -= 8;
    }
    while (size-- != 0)
        *--d = *--s;
    return dst;
}

extern "C" NAOS_MEMORY_ABI NAOS_KASAN_MEMORY_BOUNDARY void *memmove(void *dst, const void *src, size_t size) noexcept
{
    if (size == 0)
        return dst;
#if defined(NAOS_KASAN_SHADOW)
    const u64 pc = reinterpret_cast<u64>(__builtin_return_address(0));
    memory::kasan::check_if_tracked(src, size, false, pc);
    memory::kasan::check_if_tracked(dst, size, true, pc);
#endif
    return naos_kasan_raw_memmove(dst, src, size);
}

extern "C" NAOS_MEMORY_ABI size_t strlen(const char *s) noexcept
{
    if (s == nullptr)
        return 0;
    size_t length = 0;
    while (*s != '\0')
    {
        ++s;
        ++length;
    }
    return length;
}

extern "C" NAOS_MEMORY_ABI char *strcpy(char *destination, const char *source) noexcept
{
    if (source == nullptr || destination == nullptr)
        return destination;
    char *const original = destination;
    while ((*destination++ = *source++) != '\0')
        ;
    return original;
}

extern "C" NAOS_MEMORY_ABI const char *strstr(const char *haystack, const char *needle) noexcept
{
    if (haystack == nullptr || needle == nullptr)
        return nullptr;
    if (*needle == '\0')
        return haystack;
    for (const char *candidate = haystack; *candidate != '\0'; ++candidate)
    {
        const char *h = candidate;
        const char *n = needle;
        while (*h != '\0' && *n != '\0' && *h == *n)
        {
            ++h;
            ++n;
        }
        if (*n == '\0')
            return candidate;
    }
    return nullptr;
}

extern "C" NAOS_MEMORY_ABI int strcmp(const char *lhs, const char *rhs) noexcept
{
    while (static_cast<u8>(*lhs) == static_cast<u8>(*rhs))
    {
        if (*lhs == '\0')
            return 0;
        ++lhs;
        ++rhs;
    }
    return static_cast<u8>(*lhs) < static_cast<u8>(*rhs) ? -1 : 1;
}
