#pragma once

#include "kernel/common.hpp"
#include "kernel/patch.hpp"
#include <cstddef>

namespace arch::patch
{
struct alt_instr
{
    i32 instr_offset;  // Target .text address relative to &instr_offset
    i32 repl_offset;   // Replacement bytes relative to &repl_offset
    u16 feature;       // arch::cpu_info::feature enum value
    u8 instrlen;       // Reserved slot length in .text
    u8 replacementlen; // Actual replacement sequence length
};
static_assert(sizeof(alt_instr) == 12);

struct alternative_stats
{
    u32 total = 0;
    u32 applied = 0;
    bool skipped_by_cmdline = false;
};

/// Apply all boot-time CPU feature instruction alternatives on BSP.
void apply_alternatives() noexcept;

/// Query statistics recorded by `apply_alternatives()`.
alternative_stats get_alternative_stats() noexcept;

/// Verify that an AP exposes the same critical patched CPU features as BSP.
void verify_ap_features(u32 cpuid) noexcept;

/// Fill `dst[0..len)` with optimal x86-64 canonical multi-byte NOPs.
void fill_nops(u8 *dst, size_t len) noexcept;
} // namespace arch::patch

#if NAOS_CODE_PATCHING_ACTIVE
// Emit `oldinstr` into `.text` (padded to max(len(oldinstr), len(newinstr)))
// and record `newinstr` in `.altinstr_replacement` + `.altinstructions`.
#define NAOS_ALTERNATIVE_ASM(oldinstr, newinstr, feat_operand)                                                         \
    ".pushsection .altinstr_replacement, \"ax\"\n\t"                                                                   \
    "663:\n\t" newinstr "\n\t"                                                                                         \
    "664:\n\t"                                                                                                         \
    ".popsection\n\t"                                                                                                  \
    "661:\n\t" oldinstr "\n\t"                                                                                         \
    "662:\n\t"                                                                                                         \
    ".if (664b-663b) > (662b-661b)\n\t"                                                                                \
    ".skip (664b-663b) - (662b-661b), 0x90\n\t"                                                                        \
    ".endif\n\t"                                                                                                       \
    "665:\n\t"                                                                                                         \
    ".pushsection .altinstructions, \"a\"\n\t"                                                                         \
    ".long 661b - .\n\t"                                                                                               \
    ".long 663b - .\n\t"                                                                                               \
    ".word " feat_operand "\n\t"                                                                                       \
    ".byte 665b - 661b\n\t"                                                                                            \
    ".byte 664b - 663b\n\t"                                                                                            \
    ".popsection\n\t"
#endif
