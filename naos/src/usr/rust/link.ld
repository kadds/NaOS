OUTPUT_FORMAT("elf64-x86-64")
OUTPUT_ARCH(i386:x86-64)
ENTRY(_start)

PHDRS
{
    interp PT_INTERP FLAGS(4);
    text PT_LOAD FILEHDR PHDRS FLAGS(5);
    rodata PT_LOAD FLAGS(4);
    data PT_LOAD FLAGS(6);
    dynamic PT_DYNAMIC FLAGS(6);
    tls PT_TLS FLAGS(6);
    eh_frame PT_GNU_EH_FRAME FLAGS(4);
    stack PT_GNU_STACK FLAGS(6);
}

SECTIONS
{
    . = SIZEOF_HEADERS;

    .interp :
    {
        *(.interp)
    } :text :interp

    .text :
    {
        KEEP(*(.text._start))
        *(.plt .plt.* .iplt)
        *(.text .text.*)
    } :text

    . = ALIGN(0x1000);
    /* Keep ELF dynamic sections separate so their section types stay valid. */
    .hash :
    {
        *(.hash)
    } :rodata

    .gnu.hash :
    {
        *(.gnu.hash)
    } :rodata

    .dynsym :
    {
        *(.dynsym)
    } :rodata

    .dynstr :
    {
        *(.dynstr)
    } :rodata

    .gnu.version :
    {
        *(.gnu.version .gnu.version.*)
    } :rodata

    .rela.dyn :
    {
        *(.rela.dyn .rela.plt .rela.*)
    } :rodata

    .rodata :
    {
        *(.rodata .rodata.*)
    } :rodata

    .note.gnu.build-id :
    {
        KEEP(*(.note.gnu.build-id))
    } :rodata

    .eh_frame_hdr :
    {
        *(.eh_frame_hdr .eh_frame_entry .eh_frame_entry.*)
    } :rodata :eh_frame

    .eh_frame :
    {
        KEEP(*(.eh_frame .eh_frame.*))
    } :rodata

    .gcc_except_table :
    {
        *(.gcc_except_table .gcc_except_table.*)
    } :rodata

    . = ALIGN(0x1000);
    .data :
    {
        *(.data.rel.ro .data.rel.ro.*)
        *(.data .data.*)
    } :data

    .dynamic :
    {
        *(.dynamic)
    } :data :dynamic

    .got :
    {
        *(.got .got.* .got.plt)
    } :data

    .preinit_array :
    {
        KEEP(*(.preinit_array))
    } :data

    .init_array :
    {
        KEEP(*(SORT_BY_INIT_PRIORITY(.init_array.*)))
        KEEP(*(.init_array))
    } :data

    .fini_array :
    {
        KEEP(*(SORT_BY_INIT_PRIORITY(.fini_array.*)))
        KEEP(*(.fini_array))
    } :data

    .tdata :
    {
        *(.tdata .tdata.*)
        /* Keep the static TLS image contiguous and file-backed.  LLVM's
         * local-exec relocations for the NaOS target use the end of this
         * output section as TP; folding zero-initialized TLS into the same
         * section makes PT_TLS.p_filesz == PT_TLS.p_memsz and keeps the
         * runtime's TCB immediately after the complete image. */
        *(.tbss .tbss.*)
    } :data :tls

    .bss :
    {
        *(.bss .bss.*)
        *(COMMON)
    } :data

    /* Keep a real writable PT_LOAD even for a binary without mutable statics.
     * The NaOS ELF loader treats a zero-sized load segment as invalid. */
    .naos_data_marker :
    {
        BYTE(0)
    } :data

    /DISCARD/ :
    {
        *(.comment)
        *(.note .note.*)
    }
}
