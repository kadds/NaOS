.section .text,"ax",@progbits
.global invoke_with_tp
.hidden invoke_with_tp
.type invoke_with_tp,@function
invoke_with_tp:
    /* Preserve callee-saved registers and keep the call-site stack aligned. */
    push %r12
    push %r13
    push %r14

    mov %rdi, %r10                /* requested TP; syscall preserves r10 */
    mov %rsi, %r13                /* callback */
    mov %rdx, %r14                /* callback argument */
    mov %fs:0, %r12               /* host TP, restored before returning */

    mov %r10, %rsi
    mov $0x1002, %edi             /* ARCH_SET_FS */
    mov $158, %eax                /* arch_prctl */
    syscall
    test %rax, %rax
    js .Lset_failed

    mov %r14, %rdi
    call *%r13
    mov %rax, %rdx                /* syscall below preserves rdx */

    mov %r12, %rsi
    mov $0x1002, %edi
    mov $158, %eax
    syscall
    test %rax, %rax
    js .Lfatal
    mov %rdx, %rax
    jmp .Lreturn

.Lset_failed:
    mov $-1, %rax
    jmp .Lreturn

.Lfatal:
    /* Returning with a corrupted FS base would break the host C runtime. */
    mov $60, %eax                 /* exit */
    mov $127, %edi
    syscall
    ud2

.Lreturn:
    pop %r14
    pop %r13
    pop %r12
    ret
.size invoke_with_tp, .-invoke_with_tp

.section .note.GNU-stack,"",@progbits
