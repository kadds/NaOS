#pragma once

#include "kernel/mm/kasan.hpp"

namespace memory::bootstrap
{
NAOS_KASAN_NOSAN void clear(void *destination, u64 size);
NAOS_KASAN_NOSAN void copy(void *destination, const void *source, u64 size);
NAOS_KASAN_NOSAN u64 length(const char *value);
} // namespace memory::bootstrap
