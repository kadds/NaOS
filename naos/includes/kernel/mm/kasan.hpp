#pragma once
#include "kernel/common.hpp"

#if defined(__clang__)
#define NAOS_KASAN_NOSAN __attribute__((no_sanitize("address")))
#elif defined(__GNUC__)
#define NAOS_KASAN_NOSAN __attribute__((no_sanitize_address))
#else
#define NAOS_KASAN_NOSAN
#endif

namespace memory::kasan
{
#ifndef NAOS_KASAN_SHADOW_OFFSET
#define NAOS_KASAN_SHADOW_OFFSET 0xDFFF'E000'0000'0000UL
#endif

constexpr u64 shadow_scale = 3;
constexpr u64 shadow_offset = NAOS_KASAN_SHADOW_OFFSET;
constexpr u64 shadow_bottom = 0xFFFF'D000'0000'0000UL;
constexpr u64 shadow_top = 0xFFFF'E000'0000'0000UL;

constexpr bool is_shadow_address(u64 address) { return address >= shadow_bottom && address < shadow_top; }

enum class poison_reason : u8
{
    redzone = 0xF1,
    stack_right_redzone = 0xF3,
    freed = 0xFD,
    stack_after_return = 0xF5,
    use_after_scope = 0xF8,
    dynamic_stack_left_redzone = 0xCA,
    dynamic_stack_right_redzone = 0xCB,
};

enum class access_error : u8
{
    none,
    not_initialized,
    overflow,
    unsupported_address,
    poisoned,
};

struct access_result
{
    access_error error = access_error::none;
    u64 address = 0;
    u64 size = 0;
    u8 shadow = 0;
    u64 first_bad_address = 0;
};

struct quarantine_stats
{
    u64 budget_bytes = 0;
    u64 held_bytes = 0;
    u64 held_slots = 0;
    u64 bypassed_slots = 0;
    u64 drained_slots = 0;
};

/// Map supported shadow and publish tracked ranges; outline checks remain disabled.
NAOS_KASAN_NOSAN void initialize_shadow();

/// Poison registered global redzones after C++ dynamic initialization completes.
NAOS_KASAN_NOSAN void finalize_global_initialization();

/// True after all supported shadow backing is mapped, while access checks remain disabled.
NAOS_KASAN_NOSAN bool is_shadow_mapped();

/// Enable outline checks after shadow, global redzones, and existing slab metadata are initialized.
NAOS_KASAN_NOSAN void activate();

/// Prepare per-CPU fake stacks before AP startup, then enable compiler UAR checks at the SMP barrier.
NAOS_KASAN_NOSAN void initialize_use_after_return(u32 cpu_count);
NAOS_KASAN_NOSAN void enable_use_after_return();
NAOS_KASAN_NOSAN void release_thread_fake_stack(void *stack_top);
/// Preserve the outgoing stack owner while a context switch updates the CPU's current thread.
NAOS_KASAN_NOSAN void set_thread_switch_stack_top(void *stack_top);

/// True only after outline checks and allocator lifetime tracking are active.
NAOS_KASAN_NOSAN bool is_ready();

/// Mark a granule-aligned allocation range inaccessible.
NAOS_KASAN_NOSAN bool poison(void *address, u64 size, poison_reason reason);

/// Permit an allocation's exact byte range. The start address must be granule-aligned.
NAOS_KASAN_NOSAN bool unpoison(void *address, u64 size);

/// Clear stale frame poison before abandoning a kernel stack for user mode.
NAOS_KASAN_NOSAN bool reset_kernel_stack_shadow(void *stack_top);

NAOS_KASAN_NOSAN access_result check(const void *address, u64 size);

/// Report a kernel fault while reading or writing KASAN shadow memory.
#if defined(NAOS_KASAN_SHADOW)
NoReturn NAOS_KASAN_NOSAN void report_shadow_fault(u64 address, u64 access_pc, u64 error_code);
#endif

/// Return bounded per-CPU slab quarantine accounting.
NAOS_KASAN_NOSAN quarantine_stats get_quarantine_stats();

/// Fatal if an ordinary memory allocator is entered from NMI context.
#if defined(NAOS_KASAN_SHADOW)
NAOS_KASAN_NOSAN void reject_nmi_allocator_use(const char *message, u64 length);
#endif

/// Back shadow pages for an aligned vmalloc extent and expose its exact payload.
NAOS_KASAN_NOSAN bool prepare_vmalloc_shadow(void *address, u64 mapped_size, u64 requested_size);

/// Poison a vmalloc view before its PTEs are removed.
NAOS_KASAN_NOSAN bool release_vmalloc_shadow(void *address, u64 mapped_size);

/// Check supported kernel buffers used by raw helpers such as usercopy.
/// Untracked VM ranges remain outside the current coverage stage.
NAOS_KASAN_NOSAN void check_if_tracked(const void *address, u64 size, bool write_access, u64 access_pc = ~u64{0});

} // namespace memory::kasan
