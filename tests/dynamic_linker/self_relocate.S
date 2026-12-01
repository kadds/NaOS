.section .text,"ax",@progbits
.global _start
.type _start,@function
_start:
    /* The pointer's file initializer is the target's link-time VA. */
    lea relocation_target(%rip), %r12
    mov relocated_pointer(%rip), %rax
    sub %rax, %r12                 /* load bias */

    /* Walk DT_RELA and apply only symbol-free R_X86_64_RELATIVE entries. */
    lea _DYNAMIC(%rip), %rsi
    xor %r8d, %r8d                 /* rela virtual address */
    xor %r9d, %r9d                 /* rela byte size */
    xor %r10d, %r10d              /* rela entry size */
.Ldynamic:
    mov (%rsi), %rax
    test %rax, %rax                /* DT_NULL */
    jz .Lrelocate
    cmp $7, %rax                   /* DT_RELA */
    jne .Lcheck_relasz
    mov 8(%rsi), %r8
    jmp .Lnext_dynamic
.Lcheck_relasz:
    cmp $8, %rax                   /* DT_RELASZ */
    je .Lset_relasz
    cmp $9, %rax                   /* DT_RELAENT */
    jne .Lnext_dynamic
    mov 8(%rsi), %r10
    jmp .Lnext_dynamic
.Lset_relasz:
    mov 8(%rsi), %r9
.Lnext_dynamic:
    add $16, %rsi
    jmp .Ldynamic

.Lrelocate:
    test %r8, %r8
    jz .Lfail
    test %r9, %r9
    jz .Lfail
    cmp $24, %r10
    jne .Lfail
    mov %r9, %rax
    xor %edx, %edx
    mov $24, %ecx
    div %rcx
    test %rdx, %rdx
    jnz .Lfail
    lea (%r12,%r8), %rsi
    lea (%rsi,%r9), %rdi
.Lrelocation:
    cmp %rdi, %rsi
    jae .Lcheck_result
    mov 8(%rsi), %rax              /* r_info */
    cmp $8, %eax                   /* R_X86_64_RELATIVE */
    jne .Lfail
    shr $32, %rax                  /* symbol index must be zero */
    test %rax, %rax
    jnz .Lfail
    mov 0(%rsi), %rax              /* r_offset */
    add %r12, %rax
    mov 16(%rsi), %rdx             /* r_addend */
    add %r12, %rdx
    mov %rdx, (%rax)
    add $24, %rsi
    jmp .Lrelocation

.Lcheck_result:
    lea relocation_target(%rip), %rax
    cmp %rax, relocated_pointer(%rip)
    jne .Lfail
    /* Keep separate loader/app TP blocks and switch only in this syscall-only path. */
    call .Linstall_tls
    test %eax, %eax
    jnz .Lfail
    mov %fs:0, %rax
    mov %rax, loader_tp(%rip)

    call .Linstall_tls
    test %eax, %eax
    jnz .Lfail
    mov %fs:0, %rax
    mov %rax, app_tp(%rip)
    call tls_probe
    test %eax, %eax
    jnz .Lfail
    mov $0x2222, %edi
    call tls_probe_set

    mov loader_tp(%rip), %rdi
    call .Lset_tp
    test %eax, %eax
    jnz .Lfail
    xor %edi, %edi
    call tls_probe_expect
    test %eax, %eax
    jnz .Lfail
    mov $0x1111, %edi
    call tls_probe_set

    mov app_tp(%rip), %rdi
    call .Lset_tp
    test %eax, %eax
    jnz .Lfail
    mov $0x2222, %edi
    call tls_probe_expect
    test %eax, %eax
    jnz .Lfail

    mov loader_tp(%rip), %rdi
    call .Lset_tp
    test %eax, %eax
    jnz .Lfail
    mov $0x1111, %edi
    call tls_probe_expect
    test %eax, %eax
    jnz .Lfail

    mov app_tp(%rip), %rdi
    call .Lset_tp
    test %eax, %eax
    jnz .Lfail
    mov $0x2222, %edi
    call tls_probe_expect
    test %eax, %eax
    jnz .Lfail
    lea .Lok_message(%rip), %rsi
    mov $.Lok_message_end-.Lok_message, %edx
    mov $1, %edi                   /* stdout */
    mov $1, %eax                   /* write */
    syscall
    cmp %rdx, %rax                 /* fail if the PASS result was not written */
    jne .Lfail
    xor %edi, %edi
    jmp .Lexit

.Linstall_tls:
    /* Build one loader/app TP block from the linker's single TLS template. */
    lea __naos_tls_start(%rip), %r12
    lea __naos_tls_file_end(%rip), %r13
    sub %r12, %r13                 /* initialized bytes */
    lea __naos_tls_memory_end(%rip), %r14
    sub %r12, %r14                 /* total image bytes */
    mov $4, %r15                   /* this probe's PT_TLS p_align is 4 */
    test %r15, %r15
    jz .Ltls_fail
    mov %r14, %rax
    add %r15, %rax
    dec %rax
    neg %r15
    and %r15, %rax                 /* round TLS image end up to p_align */
    mov %rax, %r15
    add $8, %rax                   /* room for a self-pointer TCB prefix */

    /* mmap(NULL, size, PROT_READ|WRITE, MAP_PRIVATE|ANONYMOUS, -1, 0) */
    mov %rax, %rsi
    xor %edi, %edi
    mov $3, %edx
    mov $0x22, %r10d
    mov $-1, %r8d
    xor %r9d, %r9d
    mov $9, %eax
    syscall
    test %rax, %rax
    js .Ltls_fail
    mov %rax, %rbx

    /* Copy .tdata, clear .tbss/alignment padding, install FS:0 = TP. */
    mov %r12, %rsi
    mov %rbx, %rdi
    mov %r13, %rcx
    rep movsb
    mov %r14, %rcx
    sub %r13, %rcx
    xor %eax, %eax
    rep stosb
    lea (%rbx,%r15), %rsi
    mov %rsi, (%rsi)
    mov $158, %eax                 /* arch_prctl(ARCH_SET_FS, TP) */
    mov $0x1002, %edi
    syscall
    test %rax, %rax
    js .Ltls_fail
    xor %eax, %eax
    ret

.Lset_tp:
    /* arch_prctl(ARCH_SET_FS, TP), called only from TLS-free assembly. */
    mov %rdi, %rsi
    mov $158, %eax
    mov $0x1002, %edi
    syscall
    test %rax, %rax
    js .Ltls_fail
    xor %eax, %eax
    ret

.Ltls_fail:
    mov $1, %eax
    ret

.Lfail:
    lea .Lfail_message(%rip), %rsi
    mov $.Lfail_message_end-.Lfail_message, %edx
    mov $1, %edi
    mov $1, %eax
    syscall
    mov $1, %edi
.Lexit:
    mov $60, %eax                  /* exit */
    syscall
    ud2
.size _start, .-_start

.section .rodata,"a",@progbits
.Lok_message:
    .ascii "ET_DYN relocation + dual local-exec TP contexts: PASS\n"
.Lok_message_end:
.Lfail_message:
    .ascii "self-relocation: FAIL\n"
.Lfail_message_end:

.section .data,"aw",@progbits
.align 8
.global relocated_pointer
relocated_pointer:
    .quad relocation_target

.section .data,"aw",@progbits
.align 8
.global relocation_target
relocation_target:
    .quad 0x4e414f53

.section .bss,"aw",@nobits
.align 8
loader_tp:
    .quad 0
app_tp:
    .quad 0

.section .note.GNU-stack,"",@progbits
