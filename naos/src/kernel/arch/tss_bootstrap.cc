#include "kernel/arch/cpu.hpp"
#include "kernel/arch/gdt.hpp"
#include "kernel/arch/tss.hpp"
#include "kernel/log.hpp"
#include "kernel/mm/kasan.hpp"
#include "kernel/mm/memblock.hpp"
#include "kernel/mm/memory.hpp"
#include "kernel/mm/new.hpp"
#include <cstddef>

namespace arch::tss
{
KLOG_MODULE(arch);

tss_storage *tss;
u64 tss_allocation_size;

namespace
{
constexpr u32 tss_gdt_index = 10;
constexpr u32 tss_descriptor_type = 0b1001;
constexpr u32 tss_descriptor_limit = sizeof(tss_t) + io_bitmap_bytes;
constexpr u16 denied_io_map_base = tss_descriptor_limit + io_bitmap_guard_bytes;

void store_u16(u8 *destination, u16 value)
{
    destination[0] = static_cast<u8>(value);
    destination[1] = static_cast<u8>(value >> 8);
}

void store_u32(u8 *destination, u32 value)
{
    destination[0] = static_cast<u8>(value);
    destination[1] = static_cast<u8>(value >> 8);
    destination[2] = static_cast<u8>(value >> 16);
    destination[3] = static_cast<u8>(value >> 24);
}

void set_stack_pointer(tss_t &state, u32 field_offset, u32 index, void *stack)
{
    const u64 value = reinterpret_cast<u64>(stack);
    auto *const field = reinterpret_cast<u8 *>(&state) + field_offset + index * sizeof(u64);
    store_u32(field, static_cast<u32>(value));
    store_u32(field + sizeof(u32), static_cast<u32>(value >> 32));
}
} // namespace

void init_bootstrap(int core_index, phy_addr_t base_addr, void *ist)
{
    if (core_index == 0)
    {
        const u64 storage_size = sizeof(tss_storage) * cpu::max_cpu_support;
        tss_allocation_size = memory::align_up(storage_size, memory::page_size);
        tss = static_cast<tss_storage *>(
            memory::memblock_alloc_virt(storage_size, memory::page_size, memory::memblock_dma32_limit));
        if (tss == nullptr)
            KLOG_PANIC("bootstrap TSS allocation failed size={}", storage_size);
        for (u32 index = 0; index < cpu::max_cpu_support; ++index)
            new (&tss[index]) tss_storage{};
    }

    const u64 tss_base = reinterpret_cast<u64>(&tss[core_index].tss);
    auto *const descriptor =
        reinterpret_cast<u8 *>(&gdt::gdt_after_init[tss_gdt_index + static_cast<u32>(core_index) * 2]);
    store_u16(descriptor, static_cast<u16>(tss_descriptor_limit));
    store_u16(descriptor + 2, static_cast<u16>(tss_base));
    descriptor[4] = static_cast<u8>(tss_base >> 16);
    descriptor[5] = static_cast<u8>(0x80 | tss_descriptor_type);
    descriptor[6] = static_cast<u8>((tss_descriptor_limit >> 16) & 0x0f);
    descriptor[7] = static_cast<u8>(tss_base >> 24);
    store_u32(descriptor + 8, static_cast<u32>(tss_base >> 32));
    store_u32(descriptor + 12, 0);

    const u16 selector = static_cast<u16>(tss_gdt_index * sizeof(u64) + core_index * sizeof(u64) * 2);
    __asm__ __volatile__("ltr %0\n\t" : : "r"(selector) : "memory");

    tss_t &state = tss[core_index].tss;
    for (u32 index = 0; index < 3; ++index)
        set_stack_pointer(state, offsetof(tss_t, rsp0_low), index, base_addr());
    for (u32 index = 0; index < 7; ++index)
        set_stack_pointer(state, offsetof(tss_t, ist1_low), index, ist);

    tss[core_index].io_bitmap[io_bitmap_bytes] = 0xff;
    state.io_address = denied_io_map_base;
    tss[core_index].cached_io_range_count = 0;
}

void set_stacks_bootstrap(int core_index, void *kernel_rsp, void *interrupt_rsp, void *exception_rsp, void *nmi_rsp)
{
    tss_t &state = tss[core_index].tss;
    set_stack_pointer(state, offsetof(tss_t, rsp0_low), 0, kernel_rsp);
    set_stack_pointer(state, offsetof(tss_t, ist1_low), 0, interrupt_rsp);
    set_stack_pointer(state, offsetof(tss_t, ist1_low), 2, exception_rsp);
    set_stack_pointer(state, offsetof(tss_t, ist1_low), 3, nmi_rsp);
}

void initialize_kasan_shadow()
{
#if defined(NAOS_KASAN_SHADOW)
    if (tss == nullptr || !memory::kasan::is_shadow_mapped())
        KLOG_PANIC("KASAN TSS shadow initialization is out of order");

    constexpr u64 requested_size = sizeof(tss_storage) * cpu::max_cpu_support;
    const u64 allocated_size = tss_allocation_size;
    if (requested_size > allocated_size || !memory::kasan::unpoison(tss, requested_size))
        KLOG_PANIC("KASAN TSS allocation range is invalid requested={} allocated={}", requested_size, allocated_size);

    const u64 redzone_begin = memory::align_up(requested_size, 1UL << memory::kasan::shadow_scale);
    if (redzone_begin < allocated_size &&
        !memory::kasan::poison(reinterpret_cast<byte *>(tss) + redzone_begin, allocated_size - redzone_begin,
                               memory::kasan::poison_reason::redzone))
        KLOG_PANIC("KASAN failed to poison TSS allocation tail requested={} allocated={}", requested_size,
                   allocated_size);
#endif
}
} // namespace arch::tss
