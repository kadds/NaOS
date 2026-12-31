#pragma once

#include "kernel/common.hpp"
#include "kernel/mm/kasan.hpp"
#include "kernel/patch.hpp"
#include <atomic>

namespace kernel::patch
{
struct jump_entry
{
    i32 code_offset;   // 5-byte placeholder in .text relative to &code_offset
    i32 target_offset; // l_yes label relative to &target_offset
    i32 key_offset;    // (key address | branch_bit) relative to &key_offset
};
static_assert(sizeof(jump_entry) == 12);

struct alignas(8) static_key_base
{
    std::atomic_bool state;
    bool has_slow_fallback;
    bool dirty;
    bool patched_state;

    constexpr explicit static_key_base(bool initial, bool slow_fallback = false) noexcept
        : state(initial)
        , has_slow_fallback(slow_fallback)
        , dirty(false)
        , patched_state(initial)
    {
    }

    static_key_base(const static_key_base &) = delete;
    static_key_base &operator=(const static_key_base &) = delete;

    NAOS_KASAN_NOSAN bool enabled() const noexcept { return state.load(std::memory_order_acquire); }
};

struct alignas(8) static_key_false : static_key_base
{
    constexpr explicit static_key_false(bool slow_fallback = false) noexcept
        : static_key_base(false, slow_fallback)
    {
    }
};

struct alignas(8) static_key_true : static_key_base
{
    constexpr explicit static_key_true(bool slow_fallback = false) noexcept
        : static_key_base(true, slow_fallback)
    {
    }
};

#define DEFINE_STATIC_KEY_FALSE(name)                                                                                  \
    alignas(8) __attribute__((used)) ::kernel::patch::static_key_false name { false }
#define DEFINE_STATIC_KEY_FALSE_FALLBACK(name)                                                                         \
    alignas(8) __attribute__((used)) ::kernel::patch::static_key_false name { true }
#define DEFINE_STATIC_KEY_TRUE(name)                                                                                   \
    alignas(8) __attribute__((used)) ::kernel::patch::static_key_true name { false }
#define DEFINE_STATIC_KEY_TRUE_FALLBACK(name)                                                                          \
    alignas(8) __attribute__((used)) ::kernel::patch::static_key_true name { true }

void static_key_enable(static_key_false &key) noexcept;
void static_key_disable(static_key_true &key) noexcept;

namespace detail
{
#if NAOS_CODE_PATCHING_ACTIVE
template <int BranchBit> [[gnu::always_inline]] inline bool arch_static_branch_nop(static_key_base &key) noexcept
{
    __asm__ goto("1:\n\t"
                 ".byte 0x0f, 0x1f, 0x44, 0x00, 0x00\n\t"
                 ".pushsection .jump_table, \"a\"\n\t"
                 ".balign 4\n\t"
                 ".long 1b - .\n\t"
                 ".long %l[l_yes] - .\n\t"
                 ".long %c[key_sym] + %c[branch] - .\n\t"
                 ".popsection\n\t"
                 :
                 : [key_sym] "i"(&key), [branch] "i"(BranchBit)
                 :
                 : l_yes);
    return false;
l_yes:
    return true;
}

template <int BranchBit> [[gnu::always_inline]] inline bool arch_static_branch_jmp(static_key_base &key) noexcept
{
    __asm__ goto("1:\n\t"
                 ".byte 0xe9\n\t"
                 ".long %l[l_yes] - (. + 4)\n\t"
                 ".pushsection .jump_table, \"a\"\n\t"
                 ".balign 4\n\t"
                 ".long 1b - .\n\t"
                 ".long %l[l_yes] - .\n\t"
                 ".long %c[key_sym] + %c[branch] - .\n\t"
                 ".popsection\n\t"
                 :
                 : [key_sym] "i"(&key), [branch] "i"(BranchBit)
                 :
                 : l_yes);
    return false;
l_yes:
    return true;
}
#endif
} // namespace detail

[[gnu::always_inline]] inline NAOS_KASAN_NOSAN bool static_branch_likely(static_key_false &key) noexcept
{
#if NAOS_CODE_PATCHING_ACTIVE
    return !detail::arch_static_branch_jmp<1>(key);
#else
    return likely(key.enabled());
#endif
}

[[gnu::always_inline]] inline NAOS_KASAN_NOSAN bool static_branch_unlikely(static_key_false &key) noexcept
{
#if NAOS_CODE_PATCHING_ACTIVE
    return detail::arch_static_branch_nop<0>(key);
#else
    return unlikely(key.enabled());
#endif
}

[[gnu::always_inline]] inline NAOS_KASAN_NOSAN bool static_branch_likely(static_key_true &key) noexcept
{
#if NAOS_CODE_PATCHING_ACTIVE
    return !detail::arch_static_branch_nop<1>(key);
#else
    return likely(key.enabled());
#endif
}

[[gnu::always_inline]] inline NAOS_KASAN_NOSAN bool static_branch_unlikely(static_key_true &key) noexcept
{
#if NAOS_CODE_PATCHING_ACTIVE
    return detail::arch_static_branch_jmp<0>(key);
#else
    return unlikely(key.enabled());
#endif
}
} // namespace kernel::patch
