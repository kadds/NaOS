#pragma once
#include "kernel/common.hpp"
#include "tss.hpp"

namespace arch::gdt
{
struct descriptor
{
    u32 _0;
    u8 _1;
    u8 type : 3;
    u8 S : 1;
    u8 DPL : 2;
    u8 P : 1;
    u8 : 0;
    u8 _4 : 4;
    u8 L : 1;
    u8 DB : 1;
    u8 _3;
    descriptor(u64 gdte) { *((u64 *)this) = gdte; }
    descriptor() {}
} PackStruct;
static_assert(sizeof(descriptor) == 8);

struct ptr_t
{
    u16 limit;
    u64 addr;
} PackStruct;

enum class selector_type
{
    kernel_data2 = 0x2,
    kernel_code = 0x3,
    kernel_data = 0x4,

    user_data2 = 0x6,
    user_code = 0x7,
    user_data = 0x8
};

/// generate a GDT selector
u16 constexpr gen_selector(selector_type index, int dpl) { return (u16)index << 3 | (dpl & 0x3); }

void init_before_paging(bool is_bsp);
void init_after_paging();
void init_after_paging_bootstrap();

extern u64 gdt_after_init[];
extern ptr_t gdt_after_ptr;

descriptor &get_gdt_descriptor(int index);
::arch::tss::descriptor &get_tss_descriptor(int index);

int get_offset_of_tss();

} // namespace arch::gdt
