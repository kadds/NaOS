.section .text.loader_start, "ax", @progbits
.globl __naos_loader_start
.hidden __naos_loader_start
.type __naos_loader_start, @function
__naos_loader_start:
    /* The linker places the ELF header at virtual address zero. Until the
       relocation pass finishes, use only RIP-relative addresses and registers. */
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
    /* The link script guarantees the table is a whole number of Elf64_Rela. */
    cmpq $8, 8(%rcx)                 /* R_X86_64_RELATIVE, symbol index zero */
    jne .Lfail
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
    movq (%r8), %rax
    movq 16(%r8), %rdx
    addq %rsi, %rdx
    movq %rdx, (%rax,%rsi)
    addq $24, %r8
    jmp .Lapply
.Lruntime:
    xorq %rbp, %rbp
    testq %rdi, %rdi
    jnz .Lprocess_start
    movq %rsp, %rdi
    callq __naos_runtime_start
    ud2
.Lprocess_start:
    callq __naos_loader_process_start
    ud2
.Lfail:
    leaq .Lfailure_message(%rip), %rdi
    callq _s_log
    movl $1, %edi
    callq _s_exit
    ud2
.size __naos_loader_start, .-__naos_loader_start

.section .rodata.loader_start, "a", @progbits
.Lfailure_message:
    .asciz "ld-naos: invalid self-relocation\n"

.section .note.GNU-stack, "", @progbits
