#include "kernel/early_memory.hpp"

namespace memory::bootstrap
{
NAOS_KASAN_NOSAN void clear(void *destination, u64 size)
{
    auto *output = static_cast<u8 *>(destination);
    u64 count = size;
    __asm__ __volatile__("rep stosb" : "+D"(output), "+c"(count) : "a"(u8{0}) : "memory");
}

NAOS_KASAN_NOSAN void copy(void *destination, const void *source, u64 size)
{
    auto *output = static_cast<u8 *>(destination);
    auto *input = static_cast<const u8 *>(source);
    u64 count = size;
    __asm__ __volatile__("rep movsb" : "+D"(output), "+S"(input), "+c"(count) : : "memory");
}

NAOS_KASAN_NOSAN u64 length(const char *value)
{
    u64 size = 0;
    while (value[size] != 0)
        ++size;
    return size;
}
} // namespace memory::bootstrap
