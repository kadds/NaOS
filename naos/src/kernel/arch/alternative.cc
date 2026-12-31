#include "kernel/arch/alternative.hpp"

#include "kernel/arch/cpu_info.hpp"
#include "kernel/cmdline.hpp"
#include "kernel/log.hpp"
#include <cstdint>

KLOG_MODULE(arch);

extern "C" char __kernel_text_start[];
extern "C" char __kernel_text_end[];
extern "C" const arch::patch::alt_instr __alt_instructions_start[];
extern "C" const arch::patch::alt_instr __alt_instructions_end[];
extern "C" const u8 __alt_replacement_start[];
extern "C" const u8 __alt_replacement_end[];

namespace arch::patch
{
namespace
{
alternative_stats stats{};

constexpr u8 nop1[] = {0x90};
constexpr u8 nop2[] = {0x66, 0x90};
constexpr u8 nop3[] = {0x0f, 0x1f, 0x00};
constexpr u8 nop4[] = {0x0f, 0x1f, 0x40, 0x00};
constexpr u8 nop5[] = {0x0f, 0x1f, 0x44, 0x00, 0x00};
constexpr u8 nop6[] = {0x66, 0x0f, 0x1f, 0x44, 0x00, 0x00};
constexpr u8 nop7[] = {0x0f, 0x1f, 0x80, 0x00, 0x00, 0x00, 0x00};
constexpr u8 nop8[] = {0x0f, 0x1f, 0x84, 0x00, 0x00, 0x00, 0x00, 0x00};
constexpr u8 nop9[] = {0x66, 0x0f, 0x1f, 0x84, 0x00, 0x00, 0x00, 0x00, 0x00};

constexpr const u8 *canonical_nops[10] = {
    nullptr, nop1, nop2, nop3, nop4, nop5, nop6, nop7, nop8, nop9,
};

bool is_in_kernel_text(uintptr_t addr, size_t len) noexcept
{
    const auto text_start = reinterpret_cast<uintptr_t>(__kernel_text_start);
    const auto text_end = reinterpret_cast<uintptr_t>(__kernel_text_end);
    if (addr < text_start || addr > text_end)
        return false;
    return len <= text_end - addr;
}

#if NAOS_KERNEL_CODE_PATCHING_ENABLED
void relocate_relative_branch(u8 *buf, size_t len, uintptr_t repl_addr, uintptr_t instr_addr) noexcept
{
    if (len == 0)
        return;

    const i64 delta = static_cast<i64>(repl_addr) - static_cast<i64>(instr_addr);
    if ((buf[0] == 0xE8 || buf[0] == 0xE9) && len == 5)
    {
        i32 rel = 0;
        memcpy(&rel, buf + 1, sizeof(rel));
        const i64 adjusted = static_cast<i64>(rel) + delta;
        if (adjusted < INT32_MIN || adjusted > INT32_MAX)
            KLOG_PANIC("alternative rel32 relocation overflow at {} (delta={})", log::hex(instr_addr), delta);
        const auto new_rel = static_cast<i32>(adjusted);
        memcpy(buf + 1, &new_rel, sizeof(new_rel));
    }
    else if (buf[0] == 0xEB && len == 2)
    {
        i8 rel = 0;
        memcpy(&rel, buf + 1, sizeof(rel));
        const i64 adjusted = static_cast<i64>(rel) + delta;
        if (adjusted < INT8_MIN || adjusted > INT8_MAX)
            KLOG_PANIC("alternative rel8 relocation overflow at {} (delta={})", log::hex(instr_addr), delta);
        const auto new_rel = static_cast<i8>(adjusted);
        memcpy(buf + 1, &new_rel, sizeof(new_rel));
    }
    else if (buf[0] == 0x0F && len == 6 && buf[1] >= 0x80 && buf[1] <= 0x8F)
    {
        i32 rel = 0;
        memcpy(&rel, buf + 2, sizeof(rel));
        const i64 adjusted = static_cast<i64>(rel) + delta;
        if (adjusted < INT32_MIN || adjusted > INT32_MAX)
            KLOG_PANIC("alternative jcc rel32 relocation overflow at {} (delta={})", log::hex(instr_addr), delta);
        const auto new_rel = static_cast<i32>(adjusted);
        memcpy(buf + 2, &new_rel, sizeof(new_rel));
    }
}
#endif
} // namespace

void text_poke(void *addr, const void *bytes, size_t len) noexcept
{
    const auto target_addr = reinterpret_cast<uintptr_t>(addr);
    if (!is_in_kernel_text(target_addr, len))
        KLOG_PANIC("text_poke target {} len={} outside kernel .text [{}, {})", log::hex(target_addr), len,
                   log::hex(reinterpret_cast<uintptr_t>(__kernel_text_start)),
                   log::hex(reinterpret_cast<uintptr_t>(__kernel_text_end)));

    auto *dst = reinterpret_cast<volatile u8 *>(addr);
    const auto *src = static_cast<const u8 *>(bytes);
    for (size_t i = 0; i < len; ++i)
        dst[i] = src[i];
}

void fill_nops(u8 *dst, size_t len) noexcept
{
    size_t offset = 0;
    while (offset < len)
    {
        const size_t chunk = (len - offset > 9) ? 9 : (len - offset);
        const u8 *pattern = canonical_nops[chunk];
        for (size_t i = 0; i < chunk; ++i)
            dst[offset + i] = pattern[i];
        offset += chunk;
    }
}

void apply_alternatives() noexcept
{
    stats = alternative_stats{};
#if !NAOS_KERNEL_CODE_PATCHING_ENABLED
    return;
#else
    const auto count = static_cast<size_t>(__alt_instructions_end - __alt_instructions_start);
    stats.total = static_cast<u32>(count);
    if (count == 0)
        return;

    if (!cmdline::get_bool("alt_patch", true))
    {
        stats.skipped_by_cmdline = true;
        return;
    }

    const auto repl_section_start = reinterpret_cast<uintptr_t>(__alt_replacement_start);
    const auto repl_section_end = reinterpret_cast<uintptr_t>(__alt_replacement_end);

    for (size_t i = 0; i < count; ++i)
    {
        const auto &alt = __alt_instructions_start[i];
        const auto instr_addr = static_cast<uintptr_t>(
            static_cast<i64>(reinterpret_cast<uintptr_t>(&alt.instr_offset)) + static_cast<i64>(alt.instr_offset));
        const auto repl_addr = static_cast<uintptr_t>(static_cast<i64>(reinterpret_cast<uintptr_t>(&alt.repl_offset)) +
                                                      static_cast<i64>(alt.repl_offset));

        if (!is_in_kernel_text(instr_addr, alt.instrlen))
            KLOG_PANIC("alternative[{}] target {} len={} outside .text", i, log::hex(instr_addr), alt.instrlen);
        if (alt.replacementlen > alt.instrlen)
            KLOG_PANIC("alternative[{}] replacementlen={} exceeds instrlen={}", i, alt.replacementlen, alt.instrlen);
        if (repl_addr < repl_section_start || repl_addr > repl_section_end ||
            alt.replacementlen > repl_section_end - repl_addr)
            KLOG_PANIC("alternative[{}] replacement {} len={} outside .altinstr_replacement", i, log::hex(repl_addr),
                       alt.replacementlen);

        const auto feat = static_cast<arch::cpu_info::feature>(alt.feature);
        if (!arch::cpu_info::has_feature(feat))
            continue;

        u8 patch_buf[256]{};
        if (alt.replacementlen > 0)
        {
            memcpy(patch_buf, reinterpret_cast<const void *>(repl_addr), alt.replacementlen);
            relocate_relative_branch(patch_buf, alt.replacementlen, repl_addr, instr_addr);
        }
        if (alt.replacementlen < alt.instrlen)
            fill_nops(patch_buf + alt.replacementlen, alt.instrlen - alt.replacementlen);

        text_poke(reinterpret_cast<void *>(instr_addr), patch_buf, alt.instrlen);
        ++stats.applied;
    }

    if (stats.applied > 0)
        serialize_pipeline();
#endif
}

alternative_stats get_alternative_stats() noexcept { return stats; }

void verify_ap_features(u32 cpuid) noexcept
{
#if NAOS_KERNEL_CODE_PATCHING_ENABLED
    if (stats.applied > 0 && arch::cpu_info::has_feature(arch::cpu_info::feature::xsaveopt))
    {
        const auto leaf = arch::cpu_info::read_cpuid(0x0D, 1);
        if ((leaf.eax & 1u) == 0)
            KLOG_PANIC("AP {} lacks XSAVEOPT patched on BSP", cpuid);
    }
    if (arch::cpu_info::has_feature(arch::cpu_info::feature::pcid))
    {
        const auto leaf1 = arch::cpu_info::read_cpuid(1, 0);
        if ((leaf1.ecx & (1u << 17)) == 0)
            KLOG_PANIC("AP {} lacks PCID enabled on BSP", cpuid);
    }
    if (arch::cpu_info::has_feature(arch::cpu_info::feature::invpcid))
    {
        const auto leaf7 = arch::cpu_info::read_cpuid(7, 0);
        if ((leaf7.ebx & (1u << 10)) == 0)
            KLOG_PANIC("AP {} lacks INVPCID enabled on BSP", cpuid);
    }
#else
    (void)cpuid;
#endif
}
} // namespace arch::patch
