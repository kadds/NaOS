OUTPUT_FORMAT("elf64-x86-64")
OUTPUT_ARCH(i386:x86-64)
ENTRY(_start)
base_ap_phy_addr = 0x70000;
base_tmp_page_entries = 0x1000;
direct_map_base = 0xffff800000000000;
kernel_image_base = 0xffffffff80000000;
base_phy_addr = 0x100000;

SECTIONS
{
    . = base_phy_addr;

    .unpaged.final.text : 
    {
        KEEP(*(.start_multiboot2))
        KEEP(*(.start_kernel))
        KEEP(*(.unpaged.text))
    }
    . = ALIGN(8);
    .unpaged.final.data :
    {
        *(.unpaged.data.*)
    } 
    . = ALIGN(8); 
    .unpaged.final.bss : 
    {
        _bss_unpaged_start = .;
        *(.unpaged.bss)
        . = ALIGN(8);
        _bss_unpaged_end = .;
    }
    _unpaged_end = .;
    _unpaged_size = _unpaged_end - base_phy_addr;

    . = kernel_image_base;
    . = kernel_image_base + _unpaged_end;

    . = ALIGN(32);
    .text : AT(ADDR(.text) - kernel_image_base)
    {
        __kernel_text_start = .;
        *(.text*)
        *(.ltext*)
        __kernel_text_end = .;
    }

    .note.gnu.build-id : AT(ADDR(.note.gnu.build-id) - kernel_image_base)
    {
        __kernel_build_id_start = .;
        KEEP(*(.note.gnu.build-id))
        __kernel_build_id_end = .;
    }

    . = ALIGN(8);
    .data : AT(ADDR(.data) - kernel_image_base)
    {
        *(.data.*)
        *(.ldata*)
        *(.data .rodata* .lrodata* COMMON)
        . = ALIGN(8);
        __syscall_init_start = .;
        KEEP(*(.syscall_init))
        __syscall_init_end = .;
    }
    . = ALIGN(8);
    .altinstructions : AT(ADDR(.altinstructions) - kernel_image_base)
    {
        __alt_instructions_start = .;
        KEEP(*(.altinstructions))
        __alt_instructions_end = .;
    }

    . = ALIGN(8);
    .altinstr_replacement : AT(ADDR(.altinstr_replacement) - kernel_image_base)
    {
        __alt_replacement_start = .;
        KEEP(*(.altinstr_replacement))
        __alt_replacement_end = .;
    }

    . = ALIGN(8);
    .jump_table : AT(ADDR(.jump_table) - kernel_image_base)
    {
        __jump_table_start = .;
        KEEP(*(.jump_table))
        __jump_table_end = .;
    }

    . = ALIGN(8);
    .init_array : AT(ADDR(.init_array) - kernel_image_base)
    {
        __init_array_start = .;
        KEEP (*(.init_array*))
        KEEP (*(.linit_array*))
        __init_array_end = .;
    }
    _end_of_init_array = .;
    . = ALIGN(8);
    _end_kernel_data = . - kernel_image_base;
    
    _bss_start = . - kernel_image_base;
    . = ALIGN(8);
    .bss : AT(ADDR(.bss) - kernel_image_base)
    {
        _bss_start_addr = . - kernel_image_base;
        *(.bss*)
        *(.lbss*)
        . = ALIGN(8);
        _bss_end_addr = . - kernel_image_base;
    }
    . = ALIGN(8);
    _bss_end = . - kernel_image_base;
    __kernel_bss_vma_start = kernel_image_base + _bss_start;
    __kernel_bss_vma_end = kernel_image_base + _bss_end;

    _bss_len = _bss_end - _bss_start;
    __kernel_image_lma_start = _unpaged_end;
    __kernel_image_lma_end = _bss_end;
    __kernel_image_start = kernel_image_base + __kernel_image_lma_start;
    __kernel_image_end = kernel_image_base + __kernel_image_lma_end;
    ASSERT(_bss_end < 0x80000000, "kernel image exceeds -mcmodel=kernel address range")
     
    /DISCARD/ : 
    {
        *(.gnu.hash)
        *(.hash)
        *(.comment)
        *(.note.gnu.property)
        *(.eh_frame*)
    }
    .dynsym : 
    {
        *(.dynsym)
    }
    .dynstr : 
    {
        *(.dynstr)
    }
    .interp : 
    {
        *(.interp)
    }
    .dynamic : 
    {
        *(.dynamic)
    }

}
