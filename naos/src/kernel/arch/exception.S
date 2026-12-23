.section .text
call_code:
    pushq %rax # func addr
	pushf
	pop %rax
	cli
	testb $3, 0x28(%rsp)
	je not_need_swaps
    swapgs
 not_need_swaps:
	test $0x200, %eax
	je not_need_enable
	sti
 not_need_enable:
	movq %es, %rax
	pushq %rax
	movq %ds, %rax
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
	movq %cs, %rax
    add $0x8, %rax
    movq %rax, %ds
    movq %rax, %es

    cld
	testb $3, 0xa8(%rsp)
	je no_sse_exc
	pushf
	cli
	callq save_sse_context
	popf
 no_sse_exc:
.globl naos_account_exception_enter_site
naos_account_exception_enter_site:
    callq naos_account_exception_enter
.globl naos_account_exception_enter_site_end
naos_account_exception_enter_site_end:
    movq %rsp, %rdi
	movq 0x80(%rsp), %rdx
    callq *%rdx
.globl naos_account_exception_exit_site
naos_account_exception_exit_site:
    callq naos_account_exception_exit
.globl naos_account_exception_exit_site_end
naos_account_exception_exit_site_end:
return_code:
	testb $3, 0xa8(%rsp)
	je need_preempt
    movq %rsp, %rdi
    callq userland_return
	cli
	callq load_sse_context
	jmp endjmp
 need_preempt:
	# Do not preempt on the way out of an exception that interrupted an
	# uninterruptible section (saved IF=0): scheduling there can re-enter the
	# same lock and deadlock. The pending schedule runs at the next
	# preemptible return.
	testb $2, 0xb1(%rsp)
	je endjmp
	callq kernel_return
endjmp:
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
	# Interrupts must stay disabled from the swapgs to the iretq. Re-enabling
	# them after swapgs lets a timer IRQ arrive in ring0 with the user GS base
	# loaded, so the IRQ entry (which only swaps GS on a user CS) would run
	# with a zero GS base. iretq restores RFLAGS/IF from the frame anyway.
	cli
	testb $3, 0x28(%rsp)
	je not_need_swaps2
    swapgs
 not_need_swaps2:
 	addq $0x8, %rsp # func addr
	popq %rax # rax
	addq $0x10, %rsp # error code & vector
	iretq

#define exception_entry_error_code(n, name)  \
.globl _##name##_wrapper ;\
_##name##_wrapper: \
	pushq $n ;\
    pushq %rax ;\
    leaq __do_exception(%rip), %rax ;\
    jmp call_code ;

#define exception_entry(n, name)  \
.globl _##name##_wrapper ;\
_##name##_wrapper: \
	pushq $0 ;\
	pushq $n ;\
    pushq %rax ;\
    leaq __do_exception(%rip), %rax ;\
    jmp call_code ;

.globl _nmi_wrapper
_nmi_wrapper:
	pushq $0
	pushq $2
    pushq %rax 
    leaq entry_nmi(%rip), %rax
	pushq %rax 
	movq %es, %rax
	pushq %rax
	movq %ds, %rax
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
	movq %cs, %rax
    add $0x8, %rax
    movq %rax, %ds
    movq %rax, %es

    cld
    callq naos_nmi_context_enter
    movq %rsp, %rdi
	movq 0x80(%rsp), %rdx
    callq *%rdx

	testb $3, 0xa8(%rsp)
	je need_preempt2
    callq schedule
	jmp endjmp2
 need_preempt2:
	callq yield_preempt_schedule
endjmp2:
	callq naos_nmi_context_leave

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
 	addq $0x8, %rsp # func addr
	popq %rax # rax
	addq $0x10, %rsp # error code & vector
	iretq

exception_entry(0, divide_error)

exception_entry(1, debug)

exception_entry(3, int3)

exception_entry(4, overflow)

exception_entry(5, bounds)

exception_entry(6, undefined_opcode)

exception_entry(7, dev_not_available)

exception_entry_error_code(8, double_fault)

exception_entry(9, coprocessor_segment_overrun)

exception_entry_error_code(10, invalid_TSS)

exception_entry_error_code(11, segment_not_present)

exception_entry_error_code(12, stack_segment_fault)

exception_entry_error_code(13, general_protection)

exception_entry_error_code(14, page_fault)

exception_entry(16, x87_FPU_error)

exception_entry_error_code(17, alignment_check)

exception_entry(18, machine_check)

exception_entry(19, SIMD_exception)

exception_entry(20, virtualization_exception)

