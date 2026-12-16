.section .text.loader_start, "ax", @progbits
.globl __naos_loader_start
.hidden __naos_loader_start
.type __naos_loader_start, @function
__naos_loader_start:
    /* The linker places the ELF header at virtual address zero. Until the
       relocation pass finishes, use only RIP-relative addresses and registers. */
    movq %rdi, %r12
    leaq __naos_loader_base(%rip), %rsi
    leaq __naos_rela_start(%rip), %r8
    leaq __naos_rela_end(%rip), %r9
    leaq __naos_loader_rw_start(%rip), %r10
    leaq __naos_loader_rw_end(%rip), %r11
    subq $8, %r11
    movq %r8, %rcx
.Lvalidate:
    cmpq %r9, %rcx
    je .Lapply
    movq 8(%rcx), %rax
    movl %eax, %edx
    shrq $32, %rax
    cmpq $8, %rdx                    /* R_X86_64_RELATIVE */
    je .Lvalidate_relative
    cmpq $16, %rdx                   /* R_X86_64_DTPMOD64 */
    je .Lvalidate_tls_module
    cmpq $17, %rdx                   /* R_X86_64_DTPOFF64 */
    jne .Lfail
.Lvalidate_tls_symbol:
    testq %rax, %rax
    jz .Lfail
    imulq $24, %rax, %rax            /* sizeof(Elf64_Sym) */
    leaq __naos_dynsym_start(%rip), %rdi
    addq %rdi, %rax
    jc .Lfail
    leaq __naos_dynsym_end(%rip), %rdi
    cmpq %rdi, %rax
    jae .Lfail
    movzbl 4(%rax), %edi             /* st_info */
    andl $15, %edi
    cmpl $6, %edi                    /* STT_TLS */
    jne .Lfail
    jmp .Lvalidate_target
.Lvalidate_tls_module:
    testq %rax, %rax
    jnz .Lvalidate_tls_symbol
    jmp .Lvalidate_target
.Lvalidate_relative:
    testq %rax, %rax                 /* RELATIVE must have symbol index zero */
    jnz .Lfail
.Lvalidate_target:
    movq (%rcx), %rax
    addq %rsi, %rax
    jc .Lfail
    cmpq %r10, %rax
    jb .Lfail
    cmpq %r11, %rax
    ja .Lfail
    addq $24, %rcx
    jmp .Lvalidate
.Lapply:
    cmpq %r9, %r8
    je .Lruntime
    movq 8(%r8), %rax
    movl %eax, %edx
    cmpq $8, %rdx
    je .Lapply_relative
    cmpq $16, %rdx
    je .Lapply_tls_module
    cmpq $17, %rdx
    je .Lapply_tls_offset
    jmp .Lfail
.Lapply_relative:
    movq (%r8), %rax
    addq %rsi, %rax
    jc .Lfail
    movq 16(%r8), %rdx
    addq %rsi, %rdx
    jc .Lfail
    movq %rdx, (%rax)
    jmp .Lnext_relocation
.Lapply_tls_module:
    movq (%r8), %rax
    addq %rsi, %rax
    jc .Lfail
    movq $1, (%rax)                  /* Reserved internal loader TLS module ID. */
    jmp .Lnext_relocation
.Lapply_tls_offset:
    movq 8(%r8), %rax
    shrq $32, %rax
    imulq $24, %rax, %rax
    leaq __naos_dynsym_start(%rip), %rdx
    addq %rax, %rdx
    movq 8(%rdx), %rdx               /* STT_TLS st_value is its module offset. */
    addq 16(%r8), %rdx
    jc .Lfail
    movq (%r8), %rax
    addq %rsi, %rax
    jc .Lfail
    movq %rdx, (%rax)
.Lnext_relocation:
    addq $24, %r8
    jmp .Lapply
.Lruntime:
    xorq %rbp, %rbp
    testq %r12, %r12
    jnz .Lprocess_start
    movq %rsp, %rdi
    callq __naos_runtime_start
    ud2
.Lprocess_start:
    movq %r12, %rdi
    callq __naos_loader_process_start
    ud2
.Lfail:
    movl $1, %edi
    callq _s_exit
    ud2
.size __naos_loader_start, .-__naos_loader_start

.section .note.GNU-stack, "", @progbits
