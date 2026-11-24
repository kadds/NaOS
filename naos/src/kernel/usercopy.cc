#include "kernel/usercopy.hpp"

#include "kernel/log.hpp"
#include "kernel/mm/kasan.hpp"
#include "kernel/task.hpp"

KLOG_MODULE(kernel);

namespace naos::usercopy
{
namespace
{
void validate_kernel_buffer(const void *address, u64 size)
{
    const u64 begin = reinterpret_cast<u64>(address);
    if (address == nullptr || !is_kernel_space_pointer(address) || size - 1 > memory::maximum_kernel_addr - begin)
        KLOG_PANIC("usercopy kernel buffer is outside kernel address space address={} size={}", log::hex(begin), size);
}

na_status_t copy_bytes(void *destination, const void *source, u64 size, u64 user_address)
{
    if (size == 0)
        return NA_STATUS_OK;
    auto *thread = task::current();
    if (thread == nullptr)
        return NA_STATUS_FAULT;

    u64 remaining = size;
    auto *dst = static_cast<byte *>(destination);
    auto *src = static_cast<const byte *>(source);

    // `rep movsb` is deliberately in this function rather than delegated to
    // libc memcpy: its faulting instruction has this function's stack frame,
    // so the exception path can safely continue at copy_fault without having
    // to unwind an implementation-dependent memcpy frame.
    thread->usercopy_resume = reinterpret_cast<u64>(&&copy_fault);
    thread->usercopy_instruction = 0;
    thread->usercopy_user_begin = user_address;
    thread->usercopy_user_end = user_address + size;
    thread->usercopy_active = true;
    asm volatile("cld\n\t"
                 "leaq 1f(%%rip), %%r8\n\t"
                 "movq %%r8, %3\n\t"
                 "1: rep movsb"
                 : "+D"(dst), "+S"(src), "+c"(remaining), "=m"(thread->usercopy_instruction)
                 :
                 : "cc", "r8", "memory");
    thread->usercopy_active = false;
    thread->usercopy_resume = 0;
    thread->usercopy_instruction = 0;
    thread->usercopy_user_begin = 0;
    thread->usercopy_user_end = 0;
    return NA_STATUS_OK;

copy_fault:
    thread->usercopy_active = false;
    thread->usercopy_resume = 0;
    thread->usercopy_instruction = 0;
    thread->usercopy_user_begin = 0;
    thread->usercopy_user_end = 0;
    return NA_STATUS_FAULT;
}
} // namespace

na_status_t copy_from(void *destination, u64 source, u64 size)
{
    if (size == 0)
        return NA_STATUS_OK;
    if (!is_user_space_range(reinterpret_cast<const void *>(source), size))
        return NA_STATUS_FAULT;
    validate_kernel_buffer(destination, size);
#if defined(NAOS_KASAN_SHADOW)
    memory::kasan::check_if_tracked(destination, size, true);
#endif
    return copy_bytes(destination, reinterpret_cast<const void *>(source), size, source);
}

na_status_t copy_to(u64 destination, const void *source, u64 size)
{
    if (size == 0)
        return NA_STATUS_OK;
    if (!is_user_space_range(reinterpret_cast<void *>(destination), size))
        return NA_STATUS_FAULT;
    validate_kernel_buffer(source, size);
#if defined(NAOS_KASAN_SHADOW)
    memory::kasan::check_if_tracked(source, size, false);
#endif
    return copy_bytes(reinterpret_cast<void *>(destination), source, size, destination);
}

bool recover_page_fault(regs_t *regs, u64 fault_address)
{
    auto *thread = task::current();
    if (thread == nullptr || regs == nullptr || !thread->usercopy_active || thread->usercopy_resume == 0 ||
        thread->usercopy_instruction == 0)
        return false;

    // Recover only a fault from REP MOVSB whose linear address belongs to the
    // user operand.  IRQ-time faults, KASAN shadow faults, and faults on the
    // kernel buffer must continue through the normal kernel fault path.
    if ((regs->cs & 0x3) != 0 || regs->rip != thread->usercopy_instruction ||
        fault_address < thread->usercopy_user_begin || fault_address >= thread->usercopy_user_end)
        return false;
    regs->rip = thread->usercopy_resume;
    return true;
}

} // namespace naos::usercopy
