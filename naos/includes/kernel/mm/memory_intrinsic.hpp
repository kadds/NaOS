#pragma once

#include "kernel/common.hpp"

namespace memory::intrinsic
{
NAOS_ALWAYS_INLINE void *copy(void *destination, const void *source, size_t size) noexcept
{
#if defined(NAOS_KASAN_SHADOW) || defined(_DEBUG)
#if !defined(__STDC_HOSTED__) || __STDC_HOSTED__ == 0
    return ::memcpy(destination, source, size);
#else
    return __builtin_memcpy(destination, source, size);
#endif
#else
    return __builtin_memcpy(destination, source, size);
#endif
}

NAOS_ALWAYS_INLINE bool equal(const void *left, const void *right, size_t size) noexcept
{
#if defined(NAOS_KASAN_SHADOW) || defined(_DEBUG)
#if !defined(__STDC_HOSTED__) || __STDC_HOSTED__ == 0
    return ::memcmp(left, right, size) == 0;
#else
    return __builtin_memcmp(left, right, size) == 0;
#endif
#else
    if (size == sizeof(u32))
    {
        u32 left_word;
        u32 right_word;
        __builtin_memcpy(&left_word, left, sizeof(left_word));
        __builtin_memcpy(&right_word, right, sizeof(right_word));
        return left_word == right_word;
    }
    if (size == sizeof(u64))
    {
        u64 left_word;
        u64 right_word;
        __builtin_memcpy(&left_word, left, sizeof(left_word));
        __builtin_memcpy(&right_word, right, sizeof(right_word));
        return left_word == right_word;
    }
    if (size == 2 * sizeof(u64))
    {
        u64 left_first;
        u64 left_second;
        u64 right_first;
        u64 right_second;
        __builtin_memcpy(&left_first, left, sizeof(left_first));
        __builtin_memcpy(&left_second, static_cast<const u8 *>(left) + sizeof(left_first), sizeof(left_second));
        __builtin_memcpy(&right_first, right, sizeof(right_first));
        __builtin_memcpy(&right_second, static_cast<const u8 *>(right) + sizeof(right_first), sizeof(right_second));
        return left_first == right_first && left_second == right_second;
    }
    return __builtin_memcmp(left, right, size) == 0;
#endif
}
} // namespace memory::intrinsic
