#include "kernel/arch/task.hpp"
#include "kernel/arch/alternative.hpp"
#include "kernel/arch/cpu.hpp"
#include "kernel/arch/cpu_info.hpp"
#include "kernel/arch/gdt.hpp"
#include "kernel/arch/klib.hpp"
#include "kernel/arch/mm.hpp"
#include "kernel/arch/regs.hpp"
#include "kernel/log.hpp"
#include "kernel/mm/kasan.hpp"
#include "kernel/mm/memory.hpp"
#include "kernel/mm/memory_intrinsic.hpp"
#include "kernel/mm/new.hpp"
#include "kernel/mm/slab.hpp"
#include "kernel/task.hpp"
#include "kernel/ucontext.hpp"

KLOG_MODULE(arch);
namespace arch::task
{

void init(::task::thread_t *thd, register_info_t *register_info)
{
    u64 stack_low;
    __asm__ __volatile__("andq %%rsp,%0	\n\t" : "=r"(stack_low) : "0"(~(memory::kernel_stack_size - 1)));
    register_info->cr2 = 0;
    register_info->error_code = 0;
    register_info->rsp = (void *)(stack_low + memory::kernel_stack_size);
    register_info->trap_vector = 0;
    register_info->task = thd;

    thd->kernel_stack_top = (void *)register_info->rsp;

    _wrmsr(0xC0000080, _rdmsr(0xC0000080) | 1);
    constexpr u64 selector = ((u64)(gdt::gen_selector(arch::gdt::selector_type::kernel_code, 0)) << 32) |
                             ((u64)(gdt::gen_selector(arch::gdt::selector_type::user_code, 3) - 16) << 48);
    _wrmsr(0xC0000081, selector);
    _wrmsr(0xC0000082, (u64)&_sys_call);
    _wrmsr(0xC0000084, 0x200); // rFLAGS clean bits
}

ExportC void switch_task(register_info_t *prev, register_info_t *next) {}

ExportC void do_exit(u64 exit_code)
{
    KLOG_DEBUG("Thread exit unexpected!");
    while (1)
        ;
}

u64 create_thread(::task::thread_t *thd, void *function, u64 arg0, u64 arg1, u64 arg2, u64 arg3)
{
    regs_t regs;
    memset(&regs, 0, sizeof(regs));

    regs.rbx = (u64)function;
    regs.rdi = arg0;
    regs.rsi = arg1;
    regs.rdx = arg2;
    regs.rcx = arg3;

    regs.ds = gdt::gen_selector(gdt::selector_type::kernel_data, 0);
    regs.es = regs.ds;
    regs.cs = gdt::gen_selector(gdt::selector_type::kernel_code, 0);
    regs.ss = regs.ds;
    regs.rflags = (1 << 9); // enable IF
    regs.rip = (u64)_kernel_thread;
    auto &register_info = *thd->register_info;
    register_info.rip = (void *)regs.rip;
    register_info.rsp = (void *)((u64)thd->kernel_stack_top - sizeof(regs));
    register_info.task = thd;

    memory::intrinsic::copy((void *)((u64)thd->kernel_stack_top - sizeof(regs)), &regs, sizeof(regs_t));

    return 0;
}

u64 enter_userland(::task::thread_t *thd, u64 stack_offset, void *entry, u64 arg0, u64 arg1)
{
    regs_t regs;
    memset(&regs, 0, sizeof(regs));
    thd->register_info->rip = (void *)&_sys_ret;
    thd->register_info->task = thd;
    regs.rcx = (u64)entry;
    regs.r10 = (u64)(thd->user_stack_top) - stack_offset;
    regs.rsp = regs.r10;
    regs.r11 = (1 << 9); // rFLAGS: enable IF
    regs.ds = gdt::gen_selector(gdt::selector_type::user_data, 3);
    regs.es = regs.ds;
    regs.cs = gdt::gen_selector(gdt::selector_type::user_code, 3);
    regs.rdi = arg0;
    regs.rsi = arg1;

    uctx::UninterruptibleContext icu;
    // write fs
    update_fs(thd);

#if defined(NAOS_KASAN_SHADOW)
    if (!memory::kasan::reset_kernel_stack_shadow(thd->kernel_stack_top))
        KLOG_PANIC("KASAN could not reset the user kernel stack shadow");
#endif
    _call_sys_ret(&regs);
    return 1;
}

u64 enter_userland(::task::thread_t *thd, void *entry, u64 arg0, u64 arg1)
{
    regs_t regs;
    memset(&regs, 0, sizeof(regs));
    thd->register_info->rip = (void *)&_sys_ret;
    thd->register_info->task = thd;
    regs.rcx = (u64)entry;
    regs.r10 = (u64)thd->user_stack_top;
    regs.rsp = regs.r10;
    regs.r11 = (1 << 9); // rFLAGS: enable IF
    regs.ds = gdt::gen_selector(gdt::selector_type::user_data, 3);
    regs.es = regs.ds;
    regs.cs = gdt::gen_selector(gdt::selector_type::user_code, 3);
    regs.rdi = arg0;
    regs.rsi = arg1;

    uctx::UninterruptibleContext icu;
    // write fs
    update_fs(thd);

#if defined(NAOS_KASAN_SHADOW)
    if (!memory::kasan::reset_kernel_stack_shadow(thd->kernel_stack_top))
        KLOG_PANIC("KASAN could not reset the user kernel stack shadow");
#endif
    _call_sys_ret(&regs);
    return 1;
}

void enter_userland(::task::thread_t *thd, regs_t &regs)
{
    uctx::UninterruptibleContext icu;
    // write fs
    update_fs(thd);

#if defined(NAOS_KASAN_SHADOW)
    if (!memory::kasan::reset_kernel_stack_shadow(thd->kernel_stack_top))
        KLOG_PANIC("KASAN could not reset the user kernel stack shadow");
#endif
    _call_sys_ret(&regs);
}

void get_syscall_regs(regs_t &regs)
{
    uctx::UninterruptibleContext icu;
    auto thread = ::task::current();
    memory::intrinsic::copy(&regs, reinterpret_cast<byte *>(thread->kernel_stack_top) - sizeof(regs), sizeof(regs));
}

void update_fs(::task::thread_t *thd)
{
    u64 tcb = reinterpret_cast<u64>(thd->tcb);
    _wrmsr(0xC0000100, tcb);
#if defined(_DEBUG)
    const u64 observed_fs_base = _rdmsr(0xC0000100);
    kassert(observed_fs_base == tcb, "Unreadable fs base {} {}", log::hex(tcb), log::hex(observed_fs_base));
#endif
}

bool make_signal_context(void *stack, void *func, userland_code_context *context)
{
    u64 rsp;
    __asm__ __volatile__("movq %%rsp, %0\n\t" : "=g"(rsp) : :);
    regs_t *regs;
    auto &cpu = arch::cpu::current();
    if (cpu.is_in_exception_context((void *)rsp) || cpu.is_in_interrupt_context((void *)rsp))
    {
        if (cpu.is_in_exception_context((void *)rsp))
        {
            rsp = (u64)cpu.get_exception_rsp();
        }
        else
        {
            rsp = (u64)cpu.get_interrupt_rsp();
        }
        regs = (regs_t *)(rsp - sizeof(regs_t));
        rsp = regs->rsp;
        rsp = rsp & ~(7); // align

        if (rsp <= (u64)::task::current()->user_stack_bottom + 256)
        {
            // stack too small
            return false;
        }

        context->regs = *regs; // convent to syscall stack frame
        context->regs.rcx = regs->rip;

        regs->rip = (u64)func;
        context->data_stack_rsp = (u64)rsp;
        context->rsp = &regs->rsp;
        context->param[0] = &regs->rdi;
        context->param[1] = &regs->rsi;
        context->param[2] = &regs->rdx;
        context->param[3] = &regs->rcx;
    }
    else if (cpu.is_in_kernel_context((void *)rsp))
    {
        rsp = (u64)cpu.get_kernel_rsp();
        regs = (regs_t *)(rsp - sizeof(regs_t));
        rsp = regs->rsp - 128; // red zone
        rsp = rsp & ~(7);      // align
        if (rsp <= (u64)::task::current()->user_stack_bottom + 256)
        {
            // stack too small
            return false;
        }

        context->regs = *regs;
        regs->rcx = (u64)func;
        context->data_stack_rsp = (u64)rsp;
        context->rsp = &regs->rsp;
        context->param[0] = &regs->rdi;
        context->param[1] = &regs->rsi;
        context->param[2] = &regs->rdx;
        context->param[3] = &regs->r12;
    }
    else
    {
        KLOG_PANIC("Unknown rsp value");
    }
    return true;
}

u64 copy_signal_param(userland_code_context *context, const void *ptr, u64 size)
{
    size = (size + 7) & ~(7); // align
    context->data_stack_rsp -= size;
    memcpy((void *)context->data_stack_rsp, ptr, size);
    return context->data_stack_rsp;
}

void set_signal_param(userland_code_context *context, int index, u64 val) { *context->param[index] = val; }

void set_signal_context(userland_code_context *context) { *context->rsp = context->data_stack_rsp; }

void return_from_signal_context(userland_code_context *context)
{
    u64 rsp;
    __asm__ __volatile__("movq %%rsp, %0\n\t" : "=g"(rsp) : :);
    regs_t *regs;
    auto &cpu = arch::cpu::current();
    if (cpu.is_in_kernel_context((void *)rsp))
    {
        rsp = (u64)cpu.get_kernel_rsp();
        regs = (regs_t *)(rsp - sizeof(regs_t));
        *regs = context->regs;
    }
    else
    {
        KLOG_PANIC("Unknown rsp value");
    }
}

struct xsave_header_t
{
    u64 state_bv;
    u64 comp_bv;
    char pad[48];
};

static_assert(sizeof(xsave_header_t) == 64, "");

register_info_t *new_register(bool init_sse)
{
    auto info = memory::KernelAllocatorV->New<register_info_t>();
    memset(info, 0, sizeof(register_info_t));
    if (init_sse)
    {
        info->sse_context = memory::alloc_pages(0);
        memset(info->sse_context, 0, 4096);
        auto ptr = reinterpret_cast<char *>(info->sse_context);
        auto header = reinterpret_cast<xsave_header_t *>(ptr + 512);
        // Initialize the legacy x87/SSE header fields (FCW=0x037F at offset 0,
        // MXCSR=0x1F80 at offset 24 — XRSTOR always loads MXCSR from offset 24
        // whenever RFBM[1]==1, even if state_bv[1]==0) and mark sse_saved=true
        // so the first return to userland cleanly zeroes XMM0-XMM15 without
        // leaking the previously scheduled thread's SIMD state.
        *reinterpret_cast<u16 *>(ptr + 0) = 0x037Fu;
        *reinterpret_cast<u32 *>(ptr + 24) = 0x1F80u;
        header->state_bv = 0x3;
        header->comp_bv = 0;
        info->sse_saved = true;
    }
    return info;
}

void delete_register(register_info_t *info)
{
    if (info->sse_context)
    {
        memory::free_pages(info->sse_context);
    }
    memory::KernelAllocatorV->Delete(info);
}
} // namespace arch::task

namespace arch::task
{
void init_xsave_mask() noexcept;
} // namespace arch::task

namespace
{
u32 active_xsave_mask = 0x3u;
#if !NAOS_CODE_PATCHING_ACTIVE
bool cpu_has_xsaveopt()
{
    static int cached = -1;
    if (likely(cached >= 0))
        return cached != 0;
    cached = arch::cpu_info::has_feature(arch::cpu_info::feature::xsaveopt) ? 1 : 0;
    return cached != 0;
}
#endif
} // namespace

namespace arch::task
{
void init_xsave_mask() noexcept { active_xsave_mask = arch::cpu_info::xsave_mask(); }
} // namespace arch::task

ExportC void save_sse_context()
{
    auto current = task::current();
    if (unlikely(current == nullptr || current->register_info == nullptr))
        return;
    auto reg = current->register_info;
    if (reg->sse_context && !reg->sse_saved)
    {
        void *save_to = reg->sse_context;
        const u32 mask = active_xsave_mask;
#if NAOS_CODE_PATCHING_ACTIVE
        __asm__ __volatile__(NAOS_ALTERNATIVE_ASM("xsave (%[buf])", "xsaveopt (%[buf])", "%c[feat]")
                             :
                             : [buf] "r"(save_to), "a"(mask),
                               "d"(0u), [feat] "i"(static_cast<u16>(arch::cpu_info::feature::xsaveopt))
                             : "memory");
#else
        if (cpu_has_xsaveopt())
        {
            __asm__ __volatile__("xsaveopt (%0)\n\t" : : "r"(save_to), "a"(mask), "d"(0u) : "memory");
        }
        else
        {
            __asm__ __volatile__("xsave (%0)\n\t" : : "r"(save_to), "a"(mask), "d"(0u) : "memory");
        }
#endif
        reg->sse_saved = true;
        if (cpu::current_is_initialized())
            cpu::current().edit_metrics().fpu_xsave_count.fetch_add(1, std::memory_order_relaxed);
    }
}

ExportC void load_sse_context()
{
    auto current = task::current();
    if (unlikely(current == nullptr || current->register_info == nullptr))
        return;
    auto reg = current->register_info;
    if (unlikely(reg->sse_context && reg->sse_saved))
    {
        void *restore_from = reg->sse_context;
        const u32 mask = active_xsave_mask;
        __asm__ __volatile__("xrstor (%0)\n\t" : : "r"(restore_from), "a"(mask), "d"(0u) : "memory");
        reg->sse_saved = false;
    }
}
