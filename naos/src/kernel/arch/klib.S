
.section .text

.globl _check_sse
_check_sse:
    pushq %rbx
    pushq %rcx
    pushq %rdx
    movq %cr4, %rax
    orq $0x40000, %rax
    movq %rax, %cr4
    # Probe CPUID.01H:ECX[28] (AVX) and CPUID.0DH:EAX[2] (XCR0.AVX)
    movl $0x3, %esi
    movl $1, %eax
    xorl %ecx, %ecx
    cpuid
    testl $(1 << 28), %ecx
    jz 1f
    movl $0xD, %eax
    xorl %ecx, %ecx
    cpuid
    testl $(1 << 2), %eax
    jz 1f
    cmpl $4096, %ecx
    ja 1f
    movl $0x7, %esi
1:
    xorl %ecx, %ecx
    XGETBV
    orl %esi, %eax
    XSETBV
    popq %rdx
    popq %rcx
    popq %rbx
    ret

.globl _enable_sse
_enable_sse:
    movq %cr0, %rax
    andw $0xFFFB, %ax
    orw $0x2, %ax
    movq %rax, %cr0
    movq %cr4, %rax
    orw $0x300, %ax
    movq %rax, %cr4
    ret

.globl _reload_segment
_reload_segment:
    movq reload_seg_ptr_x(%rip), %rax
    sub $16, %rsp
    movq %rdi, 8(%rsp)
    movq %rax, (%rsp)
    retfq
reload_seg_ptr_x:
    .quad reload_seg_x
reload_seg_x:
    movq %rsi, %ds
    movq %rsi, %es
    movq %rsi, %gs
    movq %rsi, %ss
    ret

.globl _cpu_id
_cpu_id:
    pushq %rbx
    movq %rcx, %r9
    movq %rdx, %r8
    movl (%rdi), %eax
    movl (%rdx), %ecx
    clc
    
    cpuid
    movl %eax, (%rdi)
    movl %ebx, (%rsi)
    movl %ecx, (%r8)
    movl %edx, (%r9)
    popq %rbx
    ret
.globl _switch_task
_switch_task:
    pushf
    pushq %rbp # save registers callee saves
    pushq %rbx
    pushq %r12
    pushq %r13
    pushq %r14
    pushq %r15
    pushq %rax
    movq %rsp, 0x8(%rdi) # save rsp
    movq 0x8(%rsi), %rsp # new rsp
    leaq end_task(%rip), %rax 
    movq %rax, 0x0(%rdi) # prev rip
    pushq 0x0(%rsi) # push new rip
    retq
end_task:
    popq %rax
    popq %r15
    popq %r14
    popq %r13
    popq %r12
    popq %rbx
    popq %rbp
    popf
    retq

.globl _from_rip
_from_rip:
    leave
    retq

.globl _kernel_thread
_kernel_thread:
    # Finish the switch on the new stack before restoring its entry registers.
    movq %rsp, %r12
    andq $-16, %rsp
    callq scheduler_start_thread
    movq %r12, %rsp
    popq %r15
	popq %r14
	popq %r13
	popq %r12
	popq %r11
	popq %r10
	popq %r9
	popq %r8
	popq %rbx
	popq %rcx
	popq %rdx
	popq %rsi
    popq %rdi
	popq %rbp
	popq %rax
	movq %rax, %ds	
	popq %rax
	movq %rax, %es
	popq %rax
    addq $0x28, %rsp

    sti 
    callq *%rbx
    movq %rax, %rdi
    callq do_exit
    ret

// args -> rdi, rsi, rdx, r12, r8, r9
// r10: rsp
// r11: return eflags
// rcx: return address
.globl _sys_call
_sys_call:
    cli
    cld
    swapgs
    movq %gs:0x8, %rsp
    subq $0x8, %rsp # ss
    pushq %r10 # rsp
    subq $0x28, %rsp
    pushq %rax 
    subq $0x8, %rsp # func
	movq %es,	%rax
	pushq %rax
	movq %ds,	%rax
	pushq %rax
	pushq %rbp
	pushq %rdi
	pushq %rsi
	pushq %rdx
	pushq %rcx
	pushq %rbx
	pushq %r8
	pushq %r9
	pushq %r10
	pushq %r11
	pushq %r12
	pushq %r13
	pushq %r14
	pushq %r15

    movq $256, 0x90(%rsp) # mark the synthetic syscall register frame

    callq naos_record_syscall
.globl naos_account_syscall_enter_site
naos_account_syscall_enter_site:
    callq naos_account_syscall_enter
.globl naos_account_syscall_enter_site_end
naos_account_syscall_enter_site_end:

	movq 0x88(%rsp), %rax
    movq 0x60(%rsp), %rdi
    movq 0x58(%rsp), %rsi
    movq 0x50(%rsp), %rdx
    movq 0x48(%rsp), %rcx
    movq 0x38(%rsp), %r8
    movq 0x30(%rsp), %r9
    movq 0x28(%rsp), %r10
    movq 0x20(%rsp), %r11

    cmp $256, %rax
    ja sys_call_setlabel
    jmp sys_call_label
sys_call_setlabel:
    movq $0, %rax
sys_call_label:
	leaq system_call_table(%rip), %rbx
    movq (%rbx,%rax,8), %r15
    cmp $0, %r15
    jnz sys_call_label2
    movq $0, %rax
sys_call_label2:
    movq %r12, %rcx 
    sti
	callq *(%rbx,%rax,8)
    movq %rax, 0x88(%rsp) # return value

    movq %rsp, %rdi
    callq userland_return

    cli
	callq load_sse_context

.globl _sys_ret
_sys_ret:
.globl naos_account_syscall_exit_site
naos_account_syscall_exit_site:
    callq naos_account_syscall_exit
.globl naos_account_syscall_exit_site_end
naos_account_syscall_exit_site_end:
    cmpq $257, 0x90(%rsp) # sigreturn to an interrupted user register frame
    je _sys_iret_ret
    # Keep interrupts disabled across popq %rsp, swapgs, and sysretq: an IRQ
    # after popq %rsp would run in ring0 on the user stack, and after swapgs
    # with the user GS base. sysretq reloads RFLAGS (including IF) from %r11.
    cli
    popq %r15
	popq %r14
	popq %r13
	popq %r12
	popq %r11
	popq %r10
	popq %r9
	popq %r8
	popq %rbx
	popq %rcx
	popq %rdx
	popq %rsi
    popq %rdi
	popq %rbp
	popq %rax
	movq %rax, %ds	
	popq %rax
	movq %rax, %es
    addq $0x8, %rsp # func
    popq %rax
    addq $0x28, %rsp
    popq %rsp
    swapgs
    sysretq

_sys_iret_ret:
    cli
    popq %r15
	popq %r14
	popq %r13
	popq %r12
	popq %r11
	popq %r10
	popq %r9
	popq %r8
	popq %rbx
	popq %rcx
	popq %rdx
	popq %rsi
    popq %rdi
	popq %rbp
	popq %rax
	movq %rax, %ds
	popq %rax
	movq %rax, %es
    addq $0x8, %rsp # func
    popq %rax
    addq $0x10, %rsp # skip rax/vector/error fields and land on RIP
    swapgs
    iretq


// rdi: reg pointer
.globl _call_sys_ret
_call_sys_ret:
    movq %rdi, %rsp
    jmp _sys_ret

/// rdi param1
/// rsi param2
/// rdx param3
/// rcx param4
/// r8 func
/// r9 new_stack
.globl _switch_stack
_switch_stack:
    pushq %rbp
    movq  %rsp, %rbp
    pushq %r15
    movq %rsp, %r15
    movq %r9, %rsp
    call *%r8
    movq %r15, %rsp
    popq %r15
    popq %rbp
    retq
# ======================================================
.section .unpaged.text

.globl _unpaged_reload_segment
_unpaged_reload_segment:
    movq reload_unpaged_seg_ptr_x(%rip), %rax
    sub $16, %rsp
    movq %rdi, 8(%rsp)
    movq %rax, (%rsp)
    retfq
reload_unpaged_seg_ptr_x:
    .quad reload_unpaged_seg_x
reload_unpaged_seg_x:
    movq %rsi, %ds
    movq %rsi, %es
    movq %rsi, %gs
    movq %rsi, %ss
    ret
