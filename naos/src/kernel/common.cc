#include "kernel/common.hpp"
#include "kernel/log.hpp"
#include "kernel/mm/kasan.hpp"
#include <cstdint>
#include <sys/types.h>

KLOG_MODULE(kernel);
#if defined(NAOS_KASAN_SHADOW)
#define NAOS_KASAN_MEMORY_BOUNDARY NAOS_KASAN_NOSAN __attribute__((noinline))
#else
#define NAOS_KASAN_MEMORY_BOUNDARY NAOS_KASAN_NOSAN
#endif

namespace
{
using alias_u32 = u32 __attribute__((__may_alias__));
using alias_u64 = u64 __attribute__((__may_alias__));

NAOS_KASAN_NOSAN NAOS_ALWAYS_INLINE void *raw_memset_impl(void *dst, int val, u64 size) noexcept
{
    auto *d = static_cast<u8 *>(dst);
    const u8 byte = static_cast<u8>(val);

    u64 pattern;
    if (byte == 0)
        pattern = 0;
    else if (byte == 0xFF)
        pattern = ~u64{0};
    else
        pattern = static_cast<u64>(byte) * 0x0101'0101'0101'0101ULL;

    while (size != 0 && (reinterpret_cast<uintptr_t>(d) & (alignof(alias_u64) - 1)) != 0)
    {
        *d++ = byte;
        --size;
    }

    auto *d64 = reinterpret_cast<alias_u64 *>(d);
    while (size >= sizeof(*d64))
    {
        *d64++ = pattern;
        size -= sizeof(*d64);
    }
    d = reinterpret_cast<u8 *>(d64);

    if (size >= sizeof(alias_u32))
    {
        *reinterpret_cast<alias_u32 *>(d) = static_cast<u32>(pattern);
        d += sizeof(alias_u32);
        size -= sizeof(alias_u32);
    }
    while (size != 0)
    {
        *d++ = byte;
        --size;
    }
    return dst;
}
} // namespace

extern "C" NAOS_KASAN_MEMORY_BOUNDARY void *naos_kasan_raw_memset(void *dst, int val, u64 size) noexcept
{
    return raw_memset_impl(dst, val, size);
}

extern "C" NAOS_KASAN_MEMORY_BOUNDARY void *memset(void *dst, int val, u64 size) noexcept
{
#if defined(NAOS_KASAN_SHADOW)
    memory::kasan::check_if_tracked(dst, size, true, reinterpret_cast<u64>(__builtin_return_address(0)));
#endif
    return raw_memset_impl(dst, val, size);
}

extern "C" NAOS_KASAN_MEMORY_BOUNDARY void *naos_kasan_raw_memcpy(void *__restrict dst, const void *__restrict src,
                                                                  size_t size) noexcept
{
    const char *s = reinterpret_cast<const char *>(src);
    char *d = reinterpret_cast<char *>(dst);
    uintptr_t dst_address = reinterpret_cast<uintptr_t>(dst);
    uintptr_t src_address = reinterpret_cast<uintptr_t>(src);
#ifdef _DEBUG
    if (unlikely(dst == src))
    {
        return dst;
    }
    if (dst_address > src_address && dst_address < src_address + size)
    {
        KLOG_PANIC("memcpy check fail");
    }
#endif
    if (unlikely((src_address & 0x7) == 0 && (dst_address & 0x7) == 0))
    {
        u64 *d64 = reinterpret_cast<u64 *>(dst);
        const u64 *s64 = reinterpret_cast<const u64 *>(src);
        u64 count = size / sizeof(u64);
        u64 rest = size % sizeof(u64);
        for (u64 i = 0; i < count; i++)
        {
            *d64++ = *s64++;
        }
        size = rest;
        d = reinterpret_cast<char *>(d64);
        s = reinterpret_cast<const char *>(s64);
    }
    for (uint64_t i = 0; i < size; i++)
    {
        *d++ = *s++;
    }
    return dst;
}

extern "C" NAOS_KASAN_MEMORY_BOUNDARY void *memcpy(void *__restrict dst, const void *__restrict src,
                                                   size_t size) noexcept
{
#if defined(NAOS_KASAN_SHADOW)
    const u64 access_pc = reinterpret_cast<u64>(__builtin_return_address(0));
    memory::kasan::check_if_tracked(src, size, false, access_pc);
    memory::kasan::check_if_tracked(dst, size, true, access_pc);
#endif
    return naos_kasan_raw_memcpy(dst, src, size);
}

extern "C" int memcmp(const void *lhs, const void *rhs, size_t size) noexcept
{
    if (lhs == rhs)
    {
        return 0;
    }
    auto l = (char *)lhs;
    auto r = (char *)rhs;
    for (u64 i = 0; i < size; i++, l++, r++)
    {
        if (*l > *r)
            return 1;
        else if (*l < *r)
            return -1;
    }
    return 0;
}

extern "C" NAOS_KASAN_MEMORY_BOUNDARY void *naos_kasan_raw_memmove(void *dst, const void *src, size_t size) noexcept
{
    if (unlikely(dst == src))
    {
        return dst;
    }
    const char *s = reinterpret_cast<const char *>(src);
    char *d = reinterpret_cast<char *>(dst);
    uintptr_t dst_address = reinterpret_cast<uintptr_t>(dst);
    uintptr_t src_address = reinterpret_cast<uintptr_t>(src);
    if (unlikely(dst_address > src_address && dst_address < src_address + size))
    {
        if (unlikely((src_address & 0x7) == 0 && (dst_address & 0x7) == 0))
        {
            u64 *d64 = reinterpret_cast<u64 *>(dst_address + size);
            const u64 *s64 = reinterpret_cast<const u64 *>(src_address + size);
            u64 count = size / sizeof(u64);
            u64 rest = size % sizeof(u64);
            for (u64 i = 0; i < count; i++)
            {
                *--d64 = *--s64;
            }
            size = rest;
            d = reinterpret_cast<char *>(d64);
            s = reinterpret_cast<const char *>(s64);
        }
        else
        {
            s += size;
            d += size;
        }
        for (uint64_t i = 0; i < size; i++)
        {
            *--d = *--s;
        }
    }
    else
    {
        return naos_kasan_raw_memcpy(dst, src, size);
    }
    return dst;
}

extern "C" NAOS_KASAN_MEMORY_BOUNDARY void *memmove(void *dst, const void *src, size_t size) noexcept
{
#if defined(NAOS_KASAN_SHADOW)
    const u64 access_pc = reinterpret_cast<u64>(__builtin_return_address(0));
    memory::kasan::check_if_tracked(src, size, false, access_pc);
    memory::kasan::check_if_tracked(dst, size, true, access_pc);
#endif
    return naos_kasan_raw_memmove(dst, src, size);
}

#undef NAOS_KASAN_MEMORY_BOUNDARY

extern "C" size_t strlen(const char *s) noexcept
{
    if (s == nullptr)
    {
        return 0;
    }
    int i = 0;
    while (*s++ != 0)
        i++;
    return i++;
}

extern "C" char *strcpy(char *dest, const char *src) noexcept
{
    if (src == nullptr || dest == nullptr) [[unlikely]]
    {
        return dest;
    }

    char *d = dest;
    while (*src != 0)
    {
        *dest++ = *src++;
    }
    *dest = 0;
    return d;
}

extern "C" const char *strstr(const char *haystack, const char *needle) noexcept
{
    for (size_t i = 0; haystack[i]; i++)
    {
        bool found = true;
        for (size_t j = 0; needle[j]; j++)
        {
            if (!needle[j] || haystack[i + j] == needle[j])
            {
                continue;
            }

            found = false;
            break;
        }

        if (found) [[unlikely]]
        {
            return const_cast<char *>(haystack + i);
        }
    }

    return nullptr;
}

extern "C" int strcmp(const char *str1, const char *str2) noexcept
{
    while (1)
    {
        char s1, s2;
        s1 = *str1++;
        s2 = *str2++;
        if (s1 != s2)
            return s1 < s2 ? -1 : 1;
        if (!s1)
            break;
    }
    return 0;
}

extern "C" void abort() { KLOG_PANIC("abort"); }

extern "C" void __cxa_pure_virtual()
{
    while (1)
        ;
}

void operator delete(void *p, size_t size) // or delete(void *, std::size_t)
{
    KLOG_INFO("delete {} size {}", log::hex(p), size);
}

void operator delete(void *p) { KLOG_INFO("delete {}", log::hex(p)); }
