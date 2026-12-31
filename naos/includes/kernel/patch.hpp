#pragma once

#include "kernel/common.hpp"
#include <cstddef>

#ifndef NAOS_KERNEL_CODE_PATCHING_ENABLED
#define NAOS_KERNEL_CODE_PATCHING_ENABLED 0
#endif

#if NAOS_KERNEL_CODE_PATCHING_ENABLED
#if defined(_DEBUG) || defined(NAOS_KASAN_SHADOW)
#error "Kernel code patching must be disabled in Debug and KASAN builds"
#endif
#endif

// Emit 32-bit PC-relative patching metadata only in kernel code model.
#if NAOS_KERNEL_CODE_PATCHING_ENABLED && !defined(__code_model_large__)
#define NAOS_CODE_PATCHING_ACTIVE 1
#else
#define NAOS_CODE_PATCHING_ACTIVE 0
#endif

namespace arch::patch
{
/// Write patched instruction bytes into kernel `.text`.
/// Phase 1/2 validates `.text` bounds and writes directly; Phase 3 will switch
/// to a temporary fixmap RW alias once `.text` is locked read-only (W^X).
void text_poke(void *addr, const void *bytes, size_t len) noexcept;

/// Execute a serializing `cpuid` instruction to synchronize the instruction
/// pipeline after modifying kernel `.text`.
inline void serialize_pipeline() noexcept
{
    u32 eax = 0;
    u32 ebx = 0;
    u32 ecx = 0;
    u32 edx = 0;
    __asm__ __volatile__("cpuid" : "+a"(eax), "=b"(ebx), "+c"(ecx), "=d"(edx) : : "memory");
}
} // namespace arch::patch

namespace kernel::patch
{
/// Boot Point A: BSP single-core (end of arch::runtime_init, before SMP::init).
void init_early() noexcept;

/// Boot Point B: called by BSP inside the SMP::init barrier while all APs spin.
/// Must not call any function containing static keys or logging.
void commit_smp_ready() noexcept;

/// Print the boot-time patching summary after the SMP barrier is released.
void log_summary() noexcept;
} // namespace kernel::patch

namespace memory::primitives
{
/// Enable boot-time ERMS/FSRM fast paths in `memcpy`/`memset` before Boot Point A.
void enable_cpu_features(bool has_erms, bool has_fsrm) noexcept;
} // namespace memory::primitives
