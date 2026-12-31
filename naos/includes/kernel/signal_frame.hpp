#pragma once

#include "arch/regs.hpp"
#include "kernel/common.hpp"

namespace task::signal_frame
{
struct siginfo_t
{
    i32 signo;
    i32 error;
    i32 code;
    u8 payload[116];
};

struct stack_t
{
    u64 pointer;
    i32 flags;
    u32 padding;
    u64 size;
};

struct mcontext_t
{
    u64 gregs[23];
    u64 fpregs;
    u64 reserved[8];
};

struct ucontext_t
{
    u64 flags;
    u64 link;
    stack_t stack;
    mcontext_t machine;
    u64 signal_mask;
};

struct frame_t
{
    u64 restorer;
    siginfo_t info;
    ucontext_t context;
    // 512B legacy x87/SSE + 64B XSAVE header + 256B AVX/AVX2 YMM_Hi128.
    u8 fpstate[832];
};

inline constexpr u32 reg_r8 = 0;
inline constexpr u32 reg_r9 = 1;
inline constexpr u32 reg_r10 = 2;
inline constexpr u32 reg_r11 = 3;
inline constexpr u32 reg_r12 = 4;
inline constexpr u32 reg_r13 = 5;
inline constexpr u32 reg_r14 = 6;
inline constexpr u32 reg_r15 = 7;
inline constexpr u32 reg_rdi = 8;
inline constexpr u32 reg_rsi = 9;
inline constexpr u32 reg_rbp = 10;
inline constexpr u32 reg_rbx = 11;
inline constexpr u32 reg_rdx = 12;
inline constexpr u32 reg_rax = 13;
inline constexpr u32 reg_rcx = 14;
inline constexpr u32 reg_rsp = 15;
inline constexpr u32 reg_rip = 16;
inline constexpr u32 reg_efl = 17;
inline constexpr u32 reg_csgsfs = 18;
inline constexpr u32 reg_err = 19;
inline constexpr u32 reg_trapno = 20;
inline constexpr u32 reg_oldmask = 21;
inline constexpr u32 reg_cr2 = 22;

static_assert(sizeof(siginfo_t) == 128);
static_assert(sizeof(stack_t) == 24);
static_assert(sizeof(mcontext_t) == 256);
static_assert(sizeof(ucontext_t) == 304);
static_assert(sizeof(frame_t) == 1272);

inline void capture(ucontext_t &context, const regs_t &regs, bool syscall_origin, u64 signal_mask, u64 stack_bottom,
                    u64 stack_top)
{
    context = {};
    context.stack.pointer = stack_bottom;
    context.stack.size = stack_top > stack_bottom ? stack_top - stack_bottom : 0;
    auto *g = context.machine.gregs;
    g[reg_r8] = regs.r8;
    g[reg_r9] = regs.r9;
    g[reg_r10] = regs.r10;
    g[reg_r11] = regs.r11;
    g[reg_r12] = regs.r12;
    g[reg_r13] = regs.r13;
    g[reg_r14] = regs.r14;
    g[reg_r15] = regs.r15;
    g[reg_rdi] = regs.rdi;
    g[reg_rsi] = regs.rsi;
    g[reg_rbp] = regs.rbp;
    g[reg_rbx] = regs.rbx;
    g[reg_rdx] = regs.rdx;
    g[reg_rax] = regs.rax;
    g[reg_rcx] = regs.rcx;
    g[reg_rsp] = regs.rsp;
    g[reg_rip] = syscall_origin ? regs.rcx : regs.rip;
    g[reg_efl] = syscall_origin ? regs.r11 : regs.rflags;
    g[reg_csgsfs] = (regs.cs & 0xffff) | ((regs.ds & 0xffff) << 16) | ((regs.es & 0xffff) << 32);
    g[reg_err] = regs.error_code;
    g[reg_trapno] = regs.vector;
    g[reg_oldmask] = signal_mask >> 1;
    g[reg_cr2] = 0;
    context.signal_mask = signal_mask >> 1;
}

inline bool restore(const ucontext_t &context, regs_t &regs, bool syscall_origin)
{
    const auto *g = context.machine.gregs;
    if (g[reg_rip] == 0 || g[reg_rsp] == 0 || (g[reg_rip] >> 47) != 0 || (g[reg_rsp] >> 47) != 0)
        return false;
    regs.r8 = g[reg_r8];
    regs.r9 = g[reg_r9];
    regs.r10 = g[reg_r10];
    regs.r11 = g[reg_r11];
    regs.r12 = g[reg_r12];
    regs.r13 = g[reg_r13];
    regs.r14 = g[reg_r14];
    regs.r15 = g[reg_r15];
    regs.rdi = g[reg_rdi];
    regs.rsi = g[reg_rsi];
    regs.rbp = g[reg_rbp];
    regs.rbx = g[reg_rbx];
    regs.rdx = g[reg_rdx];
    regs.rax = g[reg_rax];
    if (syscall_origin)
    {
        regs.rcx = g[reg_rip];
        regs.r11 = (g[reg_efl] & 0x0000000000240fd7ULL) | 0x202ULL;
    }
    else
    {
        regs.rcx = g[reg_rcx];
        regs.rip = g[reg_rip];
        regs.rflags = (g[reg_efl] & 0x0000000000240fd7ULL) | 0x202ULL;
    }
    regs.rsp = g[reg_rsp];
    return true;
}
} // namespace task::signal_frame
