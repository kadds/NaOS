
.section .start_kernel
_text_start_addr:
    .quad 0xEEFFFFEE00FFFF00 # magic number
    .quad _start - _text_start_addr
    .quad _bss_len
    .quad 0xAA5555AAAA0000AA # magic number
.globl _start
_start: 
    cli
    movl $0x8000, %esp
    push %rdi
    movabsq $_init_unpaged, %rax
    call *%rax
    pop %rdi
    # The kernel body is linked in the top 2 GiB; enter through its image
    # mapping. The bootstrap stack and Multiboot arguments still use direct map.
    movabsq $_kstart, %rax
    sub $16, %rsp
    movq %cs, %rdx
    movq %rdx, 8(%rsp)
    movabs $direct_map_base, %rdx
    movq %rax, (%rsp)
    addq %rdx, %rsp
    addq %rdx, %rdi
    retfq
loop:
    pause
    jmp loop
