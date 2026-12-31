#include "kernel/static_key.hpp"

#include "kernel/arch/alternative.hpp"
#include "kernel/cmdline.hpp"
#include "kernel/log.hpp"
#include <cstdint>

KLOG_MODULE(kernel);

extern "C" char __kernel_text_start[];
extern "C" char __kernel_text_end[];
extern "C" const kernel::patch::jump_entry __jump_table_start[];
extern "C" const kernel::patch::jump_entry __jump_table_end[];

namespace kernel::patch
{
namespace
{
enum class patch_phase : u8
{
    boot_early = 0,
    smp_bringup = 1,
    frozen = 2,
};

std::atomic<patch_phase> current_phase{patch_phase::boot_early};
#if NAOS_KERNEL_CODE_PATCHING_ENABLED
bool allow_fallback_patching = true;
u32 jump_table_total = 0;
u32 early_patched_sites = 0;
u32 smp_patched_sites = 0;
#endif

#if NAOS_KERNEL_CODE_PATCHING_ENABLED
constexpr u8 nop5[5] = {0x0f, 0x1f, 0x44, 0x00, 0x00};

bool is_in_text(uintptr_t addr, size_t len) noexcept
{
    const auto text_start = reinterpret_cast<uintptr_t>(__kernel_text_start);
    const auto text_end = reinterpret_cast<uintptr_t>(__kernel_text_end);
    if (addr < text_start || addr > text_end)
        return false;
    return len <= text_end - addr;
}

uintptr_t entry_code_addr(const jump_entry &entry) noexcept
{
    return static_cast<uintptr_t>(static_cast<i64>(reinterpret_cast<uintptr_t>(&entry.code_offset)) +
                                  static_cast<i64>(entry.code_offset));
}

uintptr_t entry_target_addr(const jump_entry &entry) noexcept
{
    return static_cast<uintptr_t>(static_cast<i64>(reinterpret_cast<uintptr_t>(&entry.target_offset)) +
                                  static_cast<i64>(entry.target_offset));
}

static_key_base *entry_key_and_branch(const jump_entry &entry, bool &branch_bit) noexcept
{
    const auto raw = static_cast<uintptr_t>(static_cast<i64>(reinterpret_cast<uintptr_t>(&entry.key_offset)) +
                                            static_cast<i64>(entry.key_offset));
    branch_bit = (raw & 1u) != 0;
    return reinterpret_cast<static_key_base *>(raw & ~uintptr_t{1});
}

bool is_valid_placeholder(const u8 *code) noexcept
{
    if (code[0] == 0xe9)
        return true;
    for (size_t i = 0; i < 5; ++i)
    {
        if (code[i] != nop5[i])
            return false;
    }
    return true;
}

void validate_jump_table() noexcept
{
    const auto count = static_cast<size_t>(__jump_table_end - __jump_table_start);
    jump_table_total = static_cast<u32>(count);
    for (size_t i = 0; i < count; ++i)
    {
        const auto &entry = __jump_table_start[i];
        const auto code_addr = entry_code_addr(entry);
        const auto target_addr = entry_target_addr(entry);
        if (!is_in_text(code_addr, 5))
            KLOG_PANIC("jump_table[{}] code {} outside .text", i, log::hex(code_addr));
        if (!is_in_text(target_addr, 1))
            KLOG_PANIC("jump_table[{}] target {} outside .text", i, log::hex(target_addr));
        if (!is_valid_placeholder(reinterpret_cast<const u8 *>(code_addr)))
            KLOG_PANIC("jump_table[{}] code {} does not contain 5B NOP or JMP", i, log::hex(code_addr));
    }
}

u32 patch_dirty_entries() noexcept
{
    const auto count = static_cast<size_t>(__jump_table_end - __jump_table_start);
    u32 patched = 0;

    for (size_t i = 0; i < count; ++i)
    {
        const auto &entry = __jump_table_start[i];
        bool branch_bit = false;
        auto *key = entry_key_and_branch(entry, branch_bit);
        if (key == nullptr || !key->dirty)
            continue;
        if (!allow_fallback_patching && key->has_slow_fallback)
            continue;

        const bool enabled = key->state.load(std::memory_order_relaxed);
        if (enabled == key->patched_state)
            continue;

        const auto code_addr = entry_code_addr(entry);
        const auto target_addr = entry_target_addr(entry);
        const bool want_jump = (enabled != branch_bit);

        u8 insn[5];
        if (want_jump)
        {
            const i64 rel = static_cast<i64>(target_addr) - static_cast<i64>(code_addr + 5);
            const auto rel32 = static_cast<i32>(rel);
            insn[0] = 0xe9;
            memcpy(insn + 1, &rel32, sizeof(rel32));
        }
        else
        {
            memcpy(insn, nop5, sizeof(nop5));
        }

        arch::patch::text_poke(reinterpret_cast<void *>(code_addr), insn, sizeof(insn));
        ++patched;
    }

    for (size_t i = 0; i < count; ++i)
    {
        bool branch_bit = false;
        auto *key = entry_key_and_branch(__jump_table_start[i], branch_bit);
        if (key == nullptr || !key->dirty)
            continue;
        if (!allow_fallback_patching && key->has_slow_fallback)
            continue;
        key->patched_state = key->state.load(std::memory_order_relaxed);
        key->dirty = false;
    }

    return patched;
}
#endif
} // namespace

void static_key_enable(static_key_false &key) noexcept
{
    if (current_phase.load(std::memory_order_acquire) == patch_phase::frozen)
        KLOG_PANIC("static_key_enable called after static_key table was frozen");
    key.state.store(true, std::memory_order_release);
    key.dirty = true;
}

void static_key_disable(static_key_true &key) noexcept
{
    if (current_phase.load(std::memory_order_acquire) == patch_phase::frozen)
        KLOG_PANIC("static_key_disable called after static_key table was frozen");
    key.state.store(false, std::memory_order_release);
    key.dirty = true;
}

void init_early() noexcept
{
#if NAOS_KERNEL_CODE_PATCHING_ENABLED
    arch::patch::apply_alternatives();
    allow_fallback_patching = cmdline::get_bool("static_key_patch", true);
    validate_jump_table();
    early_patched_sites = patch_dirty_entries();
    if (early_patched_sites > 0)
        arch::patch::serialize_pipeline();
#endif
    current_phase.store(patch_phase::smp_bringup, std::memory_order_release);
}

void commit_smp_ready() noexcept
{
#if NAOS_KERNEL_CODE_PATCHING_ENABLED
    smp_patched_sites = patch_dirty_entries();
    arch::patch::serialize_pipeline();
#endif
    current_phase.store(patch_phase::frozen, std::memory_order_release);
}

void log_summary() noexcept
{
#if NAOS_KERNEL_CODE_PATCHING_ENABLED
    const auto alt = arch::patch::get_alternative_stats();
    KLOG_INFO("patch: alternatives={} applied={}{} static_keys total={} early={} smp={} fallback_patch={} frozen=yes",
              alt.total, alt.applied, alt.skipped_by_cmdline ? " (cmdline=off)" : "", jump_table_total,
              early_patched_sites, smp_patched_sites, allow_fallback_patching ? "on" : "off");
#elif defined(_DEBUG) || defined(NAOS_KASAN_SHADOW)
    KLOG_INFO("patch: disabled (debug/kasan build)");
#else
    KLOG_INFO("patch: disabled (build option off)");
#endif
}
} // namespace kernel::patch
