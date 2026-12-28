#pragma once

#include "kernel/arch/mm.hpp"
#include "kernel/common.hpp"

namespace memory
{
struct memblock_region
{
    u64 base = 0;
    u64 size = 0;

    constexpr u64 end() const noexcept { return base + size; }
};

constexpr u32 memblock_max_regions = 128;
constexpr u64 memblock_dma32_limit = 0x1'0000'0000ULL;

/// Reset memblock tables during early bootstrap.
void memblock_init() noexcept;

/// Register a usable physical RAM range (clamped to [1 MiB, max_memory_support)).
bool memblock_add_memory(u64 base, u64 size) noexcept;

/// Register a reserved physical range (expanded to page boundaries).
bool memblock_add_reserved(u64 base, u64 size) noexcept;

/// Allocate a physical range [addr, addr + align_up(size, page_size)) from
/// (memory - reserved) with the requested power-of-two alignment and upper bound.
/// Returns 0 on failure.
u64 memblock_alloc_phys(u64 size, u64 align = page_size, u64 max_phys = memblock_dma32_limit) noexcept;

/// Convenience wrapper returning a direct-mapped virtual pointer (or nullptr).
void *memblock_alloc_virt(u64 size, u64 align = page_size, u64 max_phys = memblock_dma32_limit) noexcept;

/// Freeze memblock after handing free ranges over to the runtime buddy allocator.
void memblock_freeze() noexcept;
bool memblock_is_frozen() noexcept;

const memblock_region *memblock_memory_regions() noexcept;
u32 memblock_memory_count() noexcept;

const memblock_region *memblock_reserved_regions() noexcept;
u32 memblock_reserved_count() noexcept;

/// Total usable RAM registered in memblock_memory_regions (bytes).
u64 memblock_total_memory_bytes() noexcept;

/// Highest exclusive physical address present in memblock_memory_regions.
u64 memblock_max_phys_address() noexcept;

/// Iterate all free physical intervals in (memory - reserved).
void memblock_for_each_free_range(void (*callback)(u64 base, u64 size, void *ctx), void *ctx) noexcept;

} // namespace memory
