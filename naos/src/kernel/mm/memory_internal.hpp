#pragma once

#include "kernel/common.hpp"

namespace memory
{
class slab_group;

struct kmalloc_t
{
    u64 size;
    const char *name;
    slab_group *group;
};

constexpr u64 kmalloc_fixed_slab_count = 27;
extern kmalloc_t kmalloc_fixed_slab_size[kmalloc_fixed_slab_count];
extern u64 max_memory_available;
extern u64 max_memory_maped;
} // namespace memory
