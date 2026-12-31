#include "kernel/arch/pmu.hpp"
#include "kernel/arch/cpu.hpp"
#include "kernel/arch/klib.hpp"
#include "kernel/cpu.hpp"
#include "kernel/log.hpp"
#include <atomic>

KLOG_MODULE(arch);

namespace arch::pmu
{
namespace
{
constexpr u32 msr_ia32_fixed_ctr0 = 0x309;
constexpr u32 msr_ia32_fixed_ctr1 = 0x30A;
constexpr u32 msr_ia32_fixed_ctr2 = 0x30B;
constexpr u32 msr_ia32_fixed_ctr_ctrl = 0x38D;
constexpr u32 msr_ia32_perf_global_ctrl = 0x38F;

struct per_cpu_pmu
{
    std::atomic_bool enabled{false};
    u8 fixed_counters = 0;
    u64 counter_mask = ~0ull;
    std::atomic<u64> instructions_retired{0};
    std::atomic<u64> cpu_cycles{0};
    std::atomic<u64> ref_cycles{0};
};

per_cpu_pmu cpu_states[arch::cpu::max_cpu_support]{};

inline void cpuid_leaf(u32 leaf, u32 &eax, u32 &ebx, u32 &ecx, u32 &edx)
{
    __asm__ __volatile__("cpuid" : "=a"(eax), "=b"(ebx), "=c"(ecx), "=d"(edx) : "a"(leaf), "c"(0));
}
} // namespace

void init_cpu(u32 cpu_id)
{
    if (cpu_id >= arch::cpu::max_cpu_support)
        return;

    u32 max_leaf = 0, ebx = 0, ecx = 0, edx = 0;
    cpuid_leaf(0, max_leaf, ebx, ecx, edx);
    if (max_leaf < 0x0A)
        return;

    u32 eax = 0;
    cpuid_leaf(0x0A, eax, ebx, ecx, edx);
    const u8 version = static_cast<u8>(eax & 0xFFu);
    const u8 fixed_count = static_cast<u8>(edx & 0x1Fu);
    const u8 fixed_width = static_cast<u8>((edx >> 5) & 0xFFu);
    if (version < 2 || fixed_count < 2 || fixed_width < 32)
        return;

    const u8 active_fixed = fixed_count >= 3 ? 3 : 2;
    const u64 mask = fixed_width >= 64 ? ~0ull : ((1ull << fixed_width) - 1ull);

    u64 fixed_ctrl = 0;
    for (u8 i = 0; i < active_fixed; ++i)
        fixed_ctrl |= (0x3ull << (i * 4)); // OS + USR counting, no PMI
    _wrmsr(msr_ia32_fixed_ctr_ctrl, fixed_ctrl);

    const u64 global_fixed_bits = (active_fixed == 3 ? 0x7ull : 0x3ull) << 32;
    const u64 global_ctrl = _rdmsr(msr_ia32_perf_global_ctrl);
    _wrmsr(msr_ia32_perf_global_ctrl, global_ctrl | global_fixed_bits);

    auto &state = cpu_states[cpu_id];
    state.fixed_counters = active_fixed;
    state.counter_mask = mask;
    state.enabled.store(true, std::memory_order_release);
    sample_current_cpu();

    if (cpu_id == 0)
        KLOG_INFO("PMU: arch v{} enabled ({} fixed counters, {}-bit)", version, active_fixed, fixed_width);
}

bool is_enabled(u32 cpu_id)
{
    if (cpu_id >= arch::cpu::max_cpu_support)
        return false;
    return cpu_states[cpu_id].enabled.load(std::memory_order_acquire);
}

void sample_current_cpu()
{
    if (!::cpu::has_init())
        return;
    const u32 cpu_id = ::cpu::current().id();
    if (cpu_id >= arch::cpu::max_cpu_support)
        return;
    auto &state = cpu_states[cpu_id];
    if (!state.enabled.load(std::memory_order_acquire))
        return;

    const u64 mask = state.counter_mask;
    const u64 instr = _rdmsr(msr_ia32_fixed_ctr0) & mask;
    const u64 cycles = _rdmsr(msr_ia32_fixed_ctr1) & mask;
    const u64 ref = state.fixed_counters >= 3 ? (_rdmsr(msr_ia32_fixed_ctr2) & mask) : 0;

    state.instructions_retired.store(instr, std::memory_order_relaxed);
    state.cpu_cycles.store(cycles, std::memory_order_relaxed);
    state.ref_cycles.store(ref, std::memory_order_relaxed);
}

bool read_cpu_snapshot(u32 cpu_id, snapshot &out)
{
    out = {};
    if (cpu_id >= arch::cpu::max_cpu_support)
        return false;
    auto &state = cpu_states[cpu_id];
    if (!state.enabled.load(std::memory_order_acquire))
        return false;

    if (::cpu::has_init() && ::cpu::current().id() == cpu_id)
        sample_current_cpu();

    out.valid = true;
    out.instructions_retired = state.instructions_retired.load(std::memory_order_relaxed);
    out.cpu_cycles = state.cpu_cycles.load(std::memory_order_relaxed);
    out.ref_cycles = state.ref_cycles.load(std::memory_order_relaxed);
    return true;
}
} // namespace arch::pmu
