#include "cpu_internal.hpp"
#include "kernel/arch/klib.hpp"
#include "kernel/arch/mm.hpp"
#include "kernel/arch/paging.hpp"
#include "kernel/arch/tss.hpp"
#include "kernel/early_memory.hpp"
#include "kernel/log.hpp"
#include "kernel/mm/memblock.hpp"
#include "kernel/mm/memory.hpp"
#include "kernel/mm/vm.hpp"

KLOG_MODULE(arch);

namespace arch::cpu
{
u64 allocate_base = memory::kernel_cpu_stack_bottom_address;

cpuid_t init_bootstrap()
{
    (void)paging::enable_nx();
    const int reserved_cpuid = next_cpuid.fetch_add(1, std::memory_order_relaxed);
    if (reserved_cpuid < 0 || reserved_cpuid >= static_cast<int>(max_cpu_support))
        KLOG_PANIC("CPU startup exceeds supported count {}", max_cpu_support);
    const auto cpuid = static_cast<cpuid_t>(reserved_cpuid);
    auto &cur_data = per_cpu_data[cpuid];

    _wrmsr(0xC0000102, reinterpret_cast<u64>(&per_cpu_data[cpuid]));
    _wrmsr(0xC0000101, 0);
    _wrmsr(0xC0000100, 0);
    __asm__("swapgs\n\t" ::: "memory");

    cur_data.reset();
    cur_data.id = cpuid;
    last_cpuid.fetch_add(1, std::memory_order_release);
    return cpuid;
}

void activate_current_data_bootstrap(cpuid_t cpuid)
{
    if (cpuid < max_cpu_support)
        _wrmsr(0xC0000101, reinterpret_cast<u64>(&per_cpu_data[cpuid]));
}

namespace
{
u64 cpu_stack_stride()
{
    return memory::kernel_stack_size + memory::exception_stack_size + memory::interrupt_stack_size +
           memory::exception_nmi_stack_size + memory::page_size * 4;
}

byte *stack_bottom(cpuid_t cpuid, u64 offset)
{
    return reinterpret_cast<byte *>(memory::kernel_cpu_stack_bottom_address + cpu_stack_stride() * cpuid + offset);
}

void map_bsp_stack(u64 &base, u64 pages, bool preserve_boot_stack = false)
{
    const u64 size = pages * memory::page_size;
    base += memory::page_size;
    void *const backing = memory::memblock_alloc_virt(size, memory::page_size, memory::memblock_dma32_limit);
    if (backing == nullptr)
        KLOG_PANIC("bootstrap BSP stack allocation failed size={}", size);
    if (preserve_boot_stack)
    {
        const phy_addr_t old_stack = phy_addr_t::from(0x90000 - size);
        memory::bootstrap::copy(backing, memory::pa2va(old_stack), size);
    }
    memory::kernel_vm_info->paging().bootstrap_map_to(reinterpret_cast<void *>(base), pages, memory::va2pa(backing),
                                                      paging::flags::writable, 0);
    base += size;
}
} // namespace

void init_data_bootstrap(cpuid_t cpuid)
{
    _wrmsr(0xC0000101, reinterpret_cast<u64>(&per_cpu_data[cpuid]));
    auto &data = per_cpu_data[cpuid];
    const u64 cpu_base = memory::kernel_cpu_stack_bottom_address + cpu_stack_stride() * cpuid;
    data.kernel_rsp = stack_bottom(cpuid, memory::page_size) + memory::kernel_stack_size;
    data.exception_rsp = reinterpret_cast<byte *>(cpu_base + 2 * memory::page_size + memory::kernel_stack_size) +
                         memory::exception_stack_size;
    data.interrupt_rsp = reinterpret_cast<byte *>(cpu_base + 3 * memory::page_size + memory::kernel_stack_size +
                                                  memory::exception_stack_size) +
                         memory::interrupt_stack_size;
    data.exception_nmi_rsp = reinterpret_cast<byte *>(cpu_base + 4 * memory::page_size + memory::kernel_stack_size +
                                                      memory::exception_stack_size + memory::interrupt_stack_size) +
                             memory::exception_nmi_stack_size;

    tss::set_stacks_bootstrap(cpuid, data.kernel_rsp, data.interrupt_rsp, data.exception_rsp, data.exception_nmi_rsp);
    _check_sse();
    _enable_sse();
}

void allocate_bsp_stack()
{
    map_bsp_stack(allocate_base, memory::kernel_stack_page_count, true);
    map_bsp_stack(allocate_base, memory::exception_stack_page_count);
    map_bsp_stack(allocate_base, memory::interrupt_stack_page_count);
    map_bsp_stack(allocate_base, memory::exception_nmi_stack_page_count);
}
} // namespace arch::cpu
