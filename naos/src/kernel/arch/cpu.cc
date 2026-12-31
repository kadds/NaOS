#include "kernel/arch/cpu.hpp"
#include "cpu_internal.hpp"
#include "kernel/arch/cpu_info.hpp"
#include "kernel/arch/klib.hpp"
#include "kernel/arch/mm.hpp"
#include "kernel/arch/paging.hpp"
#include "kernel/arch/task.hpp"
#include "kernel/arch/tss.hpp"
#include "kernel/common.hpp"
#include "kernel/early_memory.hpp"
#include "kernel/log.hpp"
#include "kernel/mm/kasan.hpp"
#include "kernel/mm/memory.hpp"
#include "kernel/mm/mm.hpp"
#include "kernel/mm/vm.hpp"
#include "kernel/task.hpp"
#include "kernel/ucontext.hpp"

KLOG_MODULE(arch);

namespace arch::cpu
{
cpu_t per_cpu_data[max_cpu_support];
// Reserve unique logical IDs independently from last_cpuid, which reports the
// number of CPUs whose per-CPU state is fully initialized.
std::atomic_int next_cpuid = 0;
std::atomic_int last_cpuid = 0;
DEFINE_STATIC_KEY_FALSE_FALLBACK(arch_cpu_initialized_key);

void *get_rsp()
{
    void *stack;
    __asm__ __volatile__("movq %%rsp,%0	\n\t" : "=r"(stack) : :);
    return stack;
}

// switch task
void cpu_t::set_context(void *stack)
{
    kernel_rsp = static_cast<byte *>(stack);
    tss::set_rsp(cpu::current().get_id(), 0, stack);
}

bool cpu_t::is_in_exception_context() { return is_in_exception_context(get_rsp()); }

bool cpu_t::is_in_kernel_context() { return is_in_kernel_context(get_rsp()); }

bool cpu_t::is_in_interrupt_context() { return is_in_interrupt_context(get_rsp()); }

bool cpu_t::is_in_exception_context(void *rsp)
{
    byte *t_rsp = get_exception_rsp();
    byte *b_rsp = t_rsp - memory::exception_stack_size;
    byte *s_rsp = static_cast<byte *>(rsp);

    return s_rsp <= t_rsp && s_rsp >= b_rsp;
}

bool cpu_t::is_in_interrupt_context(void *rsp)
{
    byte *t_rsp = get_interrupt_rsp();
    byte *b_rsp = t_rsp - memory::interrupt_stack_size;
    byte *s_rsp = static_cast<byte *>(rsp);

    return s_rsp <= t_rsp && s_rsp >= b_rsp;
}

bool cpu_t::is_in_kernel_context(void *rsp)
{
    byte *t_rsp = get_kernel_rsp();
    byte *b_rsp = t_rsp - memory::kernel_stack_size;
    byte *s_rsp = static_cast<byte *>(rsp);

    return s_rsp <= t_rsp && s_rsp >= b_rsp;
}

cpuid_t init_runtime()
{
    (void)paging::enable_nx();
    const int reserved_cpuid = next_cpuid.fetch_add(1, std::memory_order_relaxed);
    if (reserved_cpuid < 0 || reserved_cpuid >= static_cast<int>(max_cpu_support))
        KLOG_PANIC("CPU startup exceeds supported count {}", max_cpu_support);
    const auto cpuid = static_cast<cpuid_t>(reserved_cpuid);
    auto &cur_data = per_cpu_data[cpuid];
    /// gs kernel base
    _wrmsr(0xC0000102, (u64)&per_cpu_data[cpuid]);
#if defined(_DEBUG)
    const u64 observed_kernel_gs_base = _rdmsr(0xC0000102);
    kassert(observed_kernel_gs_base == reinterpret_cast<u64>(&per_cpu_data[cpuid]), "Unable to write kernel gs_base");
#endif
    /// gs user base
    _wrmsr(0xC0000101, 0);
    /// fs base
    _wrmsr(0xC0000100, 0);
    __asm__("swapgs \n\t" ::: "memory");
#if defined(_DEBUG)
    const u64 observed_gs_base = _rdmsr(0xC0000101);
    kassert(observed_gs_base == reinterpret_cast<u64>(&per_cpu_data[cpuid]), "Unable to swap kernel gs register");
#endif
    cur_data.reset();
    cur_data.id = cpuid;
    last_cpuid.fetch_add(1, std::memory_order_release);

    return cpuid;
}

bool has_init_slow() noexcept { return last_cpuid.load(std::memory_order_acquire) >= 1; }

void mark_initialized() noexcept { kernel::patch::static_key_enable(arch_cpu_initialized_key); }

NAOS_KASAN_NOSAN __attribute__((noinline)) cpuid_t current_kasan_id()
{
    if (last_cpuid.load(std::memory_order_relaxed) < 1)
        return 0;

    u64 id = 0;
    __asm__ __volatile__("movq %%gs:0, %0" : "=r"(id) : : "memory");
    return id < max_cpu_support ? static_cast<cpuid_t>(id) : 0;
}

void activate_current_data(cpuid_t cpuid)
{
    if (cpuid < max_cpu_support)
        _wrmsr(0xC0000101, reinterpret_cast<u64>(&per_cpu_data[cpuid]));
}

void init_data_runtime(cpuid_t cpuid)
{
    _wrmsr(0xC0000101, (u64)&per_cpu_data[cpuid]);

    auto &data = cpu::current();
    data.interrupt_rsp = get_interrupt_stack_bottom(cpuid) + memory::interrupt_stack_size;
    data.exception_rsp = get_exception_stack_bottom(cpuid) + memory::exception_stack_size;
    data.exception_nmi_rsp = get_exception_nmi_stack_bottom(cpuid) + memory::exception_nmi_stack_size;

    data.kernel_rsp = get_kernel_stack_bottom(cpuid) + memory::kernel_stack_size;

    tss::set_rsp(cpuid, 0, data.kernel_rsp);
    tss::set_ist(cpuid, 1, data.interrupt_rsp);
    tss::set_ist(cpuid, 3, data.exception_rsp);
    tss::set_ist(cpuid, 4, data.exception_nmi_rsp);

    _check_sse();
    _enable_sse();
}

bool cpu_t::is_bsp() { return id == 0; }

cpu_t &get(cpuid_t cpuid) { return per_cpu_data[cpuid]; }

cpu_t &current()
{
    if (!has_init())
    {
        // TODO: report error
        return per_cpu_data[0];
    }
    u64 cpuid;
#ifdef _DEBUG
    // A zero GS base means ring0 code runs with the user GS base active (for
    // example an interrupt taken between swapgs and iretq/sysretq). Do not
    // assert through the formatter: build_record() calls current() again, so
    // the assert recursion overflows the exception stack instead of reporting.
    // Use the emergency sink, which neither allocates nor looks up the CPU.
    if (unlikely(_rdmsr(0xC0000101) == 0))
    {
        static constexpr char message[] = "kernel entered with user gs base active (swapgs window)\n";
        log::detail::kasan_panic(message, sizeof(message) - 1);
    }
    kassert(_rdmsr(0xC0000101) != 0, "Unreadable gs base");
    kassert(_rdmsr(0xC0000102) == 0, "Unreadable kernel gs base");
#endif
    __asm__("movq %%gs:0x0, %0\n\t" : "=r"(cpuid) : :);
    return per_cpu_data[cpuid];
}
cpu_t &fast_current()
{
    u64 cpuid;
    __asm__("movq %%gs:0x0, %0\n\t" : "=r"(cpuid) : :);
    return per_cpu_data[cpuid];
}

void *current_user_data()
{
    u64 u;
    __asm__("movq %%gs:0x10, %0\n\t" : "=r"(u) : :);
    return (void *)u;
}

u64 count() { return last_cpuid; }

cpuid_t id() { return current().get_id(); }

void map(u64 &base, u64 pg, bool preserve_boot_stack = false)
{
    u64 size = pg * memory::page_size;
    base += memory::page_size;
    void *const backing =
        memory::alloc_pages(memory::pages_to_order(memory::align_up(size, memory::page_size) / memory::page_size),
                            memory::alloc_flags::no_fail, memory::physical_page_category::kernel_stack);
    if (preserve_boot_stack)
    {
        const phy_addr_t old_stack = phy_addr_t::from(0x90000 - size);
        memory::bootstrap::copy(backing, memory::pa2va(old_stack), size);
    }
    const phy_addr_t ks = memory::va2pa(backing);
    auto &paging = memory::kernel_vm_info->paging();

    paging.map_to(reinterpret_cast<void *>(base), pg, ks, paging::flags::writable, 0);
    paging::page_table_t::flush_pending_tlb();

    base += size;
}

void allocate_ap_stack(int num)
{
    for (int i = 0; i < num; i++)
    {
        map(allocate_base, memory::kernel_stack_page_count);
        map(allocate_base, memory::exception_stack_page_count);
        map(allocate_base, memory::interrupt_stack_page_count);
        map(allocate_base, memory::exception_nmi_stack_page_count);
    }
}

phy_addr_t get_kernel_stack_bottom_phy(cpuid_t id)
{
    void *vir = get_kernel_stack_bottom(id);
    auto addr = memory::kernel_vm_info->paging().get_map(vir);
    if (!addr.has_value())
        KLOG_PANIC("kernel stack mapping missing cpu={} address={}", id, log::hex(vir));
    return *addr;
}

phy_addr_t get_exception_stack_bottom_phy(cpuid_t id)
{
    void *vir = get_exception_stack_bottom(id);
    auto addr = memory::kernel_vm_info->paging().get_map(vir);
    if (!addr.has_value())
        KLOG_PANIC("exception stack mapping missing cpu={} address={}", id, log::hex(vir));
    return *addr;
}

phy_addr_t get_interrupt_stack_bottom_phy(cpuid_t id)
{
    void *vir = get_interrupt_stack_bottom(id);
    auto addr = memory::kernel_vm_info->paging().get_map(vir);
    if (!addr.has_value())
        KLOG_PANIC("interrupt stack mapping missing cpu={} address={}", id, log::hex(vir));
    return *addr;
}

phy_addr_t get_exception_nmi_stack_bottom_phy(cpuid_t id)
{
    void *vir = get_exception_nmi_stack_bottom(id);
    auto addr = memory::kernel_vm_info->paging().get_map(vir);
    if (!addr.has_value())
        KLOG_PANIC("exception NMI stack mapping missing cpu={} address={}", id, log::hex(vir));
    return *addr;
}

byte *get_kernel_stack_bottom(cpuid_t id)
{
    u64 base = memory::kernel_cpu_stack_bottom_address;
    u64 each_of_cpu_size = memory::kernel_stack_size + memory::exception_stack_size + memory::interrupt_stack_size +
                           memory::exception_nmi_stack_size;

    each_of_cpu_size += memory::page_size * 4; // guard pages

    return reinterpret_cast<byte *>(base + each_of_cpu_size * id + memory::page_size);
}

byte *get_exception_stack_bottom(cpuid_t id)
{
    u64 base = memory::kernel_cpu_stack_bottom_address;
    u64 each_of_cpu_size = memory::kernel_stack_size + memory::exception_stack_size + memory::interrupt_stack_size +
                           memory::exception_nmi_stack_size;

    each_of_cpu_size += memory::page_size * 4; // guard pages

    return reinterpret_cast<byte *>(base + each_of_cpu_size * id + memory::page_size * 2 + memory::kernel_stack_size);
}

byte *get_interrupt_stack_bottom(cpuid_t id)
{
    u64 base = memory::kernel_cpu_stack_bottom_address;
    u64 each_of_cpu_size = memory::kernel_stack_size + memory::exception_stack_size + memory::interrupt_stack_size +
                           memory::exception_nmi_stack_size;

    each_of_cpu_size += memory::page_size * 4; // guard pages

    return reinterpret_cast<byte *>(base + each_of_cpu_size * id + memory::page_size * 3 + memory::kernel_stack_size +
                                    memory::exception_stack_size);
}

byte *get_exception_nmi_stack_bottom(cpuid_t id)
{
    u64 base = memory::kernel_cpu_stack_bottom_address;
    u64 each_of_cpu_size = memory::kernel_stack_size + memory::exception_stack_size + memory::interrupt_stack_size +
                           memory::exception_nmi_stack_size;

    each_of_cpu_size += memory::page_size * 4; // guard pages

    return reinterpret_cast<byte *>(base + each_of_cpu_size * id + memory::page_size * 4 + memory::kernel_stack_size +
                                    memory::exception_stack_size + memory::interrupt_stack_size);
}

} // namespace arch::cpu
