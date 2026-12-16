OUTPUT_FORMAT("elf64-x86-64")
OUTPUT_ARCH(i386:x86-64)
ENTRY(__naos_loader_start)

PHDRS
{
    text PT_LOAD FILEHDR PHDRS FLAGS(5);
    rodata PT_LOAD FLAGS(4);
    data PT_LOAD FLAGS(6);
    dynamic PT_DYNAMIC FLAGS(6);
    tls PT_TLS FLAGS(4);
    note PT_NOTE FLAGS(4);
    stack PT_GNU_STACK FLAGS(6);
}

SECTIONS
{
    . = 0x1000;

    .text :
    {
        HIDDEN(__naos_loader_base = . - 0x1000);
        KEEP(*(.text.loader_start))
        *(.text .text.*)
    } :text

    . = ALIGN(0x1000);
    .note.gnu.build-id : { *(.note.gnu.build-id) } :rodata :note
    .rodata : { *(.rodata .rodata.*) } :rodata
    .gnu.hash : { *(.gnu.hash) } :rodata
    .hash : { *(.hash) } :rodata
    .dynsym :
    {
        HIDDEN(__naos_dynsym_start = .);
        *(.dynsym)
        HIDDEN(__naos_dynsym_end = .);
    } :rodata
    .dynstr : { *(.dynstr) } :rodata
    .rela.dyn :
    {
        HIDDEN(__naos_rela_start = .);
        *(.rela .rela.*)
        HIDDEN(__naos_rela_end = .);
    } :rodata

    . = ALIGN(0x1000);
    .data :
    {
        HIDDEN(__naos_loader_rw_start = .);
        *(.data .data.*)
    } :data
    .dynamic : { *(.dynamic) } :data :dynamic
    .got : { *(.got .got.*) } :data
    .tdata :
    {
        /* Match the NaOS static runtime's contiguous Variant II template. */
        *(.tdata .tdata.*)
        *(.tbss .tbss.*)
    } :data :tls
    .bss :
    {
        *(.bss .bss.*)
        *(COMMON)
        HIDDEN(__naos_loader_rw_end = .);
    } :data

    /DISCARD/ :
    {
        *(.eh_frame .eh_frame.*)
        *(.gcc_except_table .gcc_except_table.*)
        *(.comment)
        *(.note .note.*)
    }
}

ASSERT(__naos_loader_base == 0, "ld-naos ELF header must have virtual address zero")
ASSERT((__naos_rela_end - __naos_rela_start) % 24 == 0, "invalid ld-naos Rela table size")
ASSERT((__naos_dynsym_end - __naos_dynsym_start) % 24 == 0, "invalid ld-naos dynamic symbol table size")
