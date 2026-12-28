#pragma once

#include "kernel/common.hpp"

namespace memory
{
class slab_cache;

struct kmalloc_t
{
    u64 size;
    const char *name;
    slab_cache *cache;
};

constexpr u64 kmalloc_fixed_slab_count = 25;
extern kmalloc_t kmalloc_fixed_slab_size[kmalloc_fixed_slab_count];
extern u64 max_memory_available;
extern u64 max_memory_maped;
} // namespace memory
