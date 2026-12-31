#pragma once
#include "freelibcxx/hash_map.hpp"
#include "freelibcxx/string.hpp"
#include "freelibcxx/tuple.hpp"
#include "freelibcxx/vector.hpp"
#include "kernel/common.hpp"
#include "kernel/mm/new.hpp"

namespace arch::cpu_info
{
enum class feature
{
    system_call_ret,
    pcid,
    invpcid,
    fpu,
    huge_page_1gb,
    apic,
    xapic,
    x2apic,
    msr,
    tsc,
    constant_tsc,
    nostop_tsc,
    tsc_deadline,
    arat,
    monitor_mwait,
    hypervisor,
    sse,
    sse2,
    sse3,
    ssse3,
    sse4_1,
    sse4_2,
    popcnt_i,
    max_phy_addr,
    max_virt_addr,
    htt,
    xsave,
    osxsave,
    xsaveopt,
    avx,
    avx2,
    erms,
    fsrm,
    rdseed,
    rdrand,
    nx,

    crystal_frequency,
    tsc_frequency,
    cpu_base_frequency,
    cpu_max_frequency,
    bus_frequency,
};

/// Convert CPUID.15H's ratio to an exact integer Hertz value without 32-bit
/// overflow. A zero result means that the leaf did not provide a usable ratio.
constexpr u64 tsc_frequency_from_cpuid15(u32 denominator, u32 numerator, u32 crystal_frequency_hz) noexcept
{
    if (denominator == 0 || numerator == 0 || crystal_frequency_hz == 0)
        return 0;
    return static_cast<u64>(crystal_frequency_hz) * numerator / denominator;
}

/// Raw CPUID.15H TSC/Crystal Clock Information.
struct tsc_cpuid15_info
{
    bool leaf_available = false;
    u32 denominator = 0;
    u32 numerator = 0;
    u32 crystal_frequency_hz = 0;

    constexpr bool has_frequency() const noexcept
    {
        return leaf_available && denominator != 0 && numerator != 0 && crystal_frequency_hz != 0;
    }

    constexpr u64 frequency_hz() const noexcept
    {
        return tsc_frequency_from_cpuid15(denominator, numerator, crystal_frequency_hz);
    }
};

void init();
/// check if has the feature
bool has_feature(feature f);
/// Returns the active XCR0 feature bitmask for XSAVE/XRSTOR (0x7 when AVX is enabled, else 0x3).
u32 xsave_mask();

struct cpuid_result
{
    u32 eax = 0;
    u32 ebx = 0;
    u32 ecx = 0;
    u32 edx = 0;
};

struct boot_cpu_cache_info
{
    u64 level = 0;
    u64 kind = 0;
    u64 line_bytes = 0;
    u64 total_bytes = 0;
    u64 ways = 0;
    u64 sets = 0;
    u64 shared_logical_processors = 0;
};

constexpr u32 local_cpu_cache_capacity = 8;

struct local_cpu_system_info
{
    bool valid = false;
    bool topology_valid = false;
    bool cache_truncated = false;
    u32 apic_id = 0;
    u32 logical_cpu_id = 0;
    u32 family = 0;
    u32 model = 0;
    u32 stepping = 0;
    u32 max_basic_leaf = 0;
    u32 max_extended_leaf = 0;
    u32 cpuid_1_ecx = 0;
    u32 cpuid_1_edx = 0;
    u32 cpuid_7_ebx = 0;
    u32 cpuid_ext_1_ecx = 0;
    u32 cpuid_ext_1_edx = 0;
    u32 package_id = ~u32(0);
    u32 core_id = ~u32(0);
    u32 thread_id = ~u32(0);
    char vendor[12]{};
    char brand[48]{};
    boot_cpu_cache_info caches[local_cpu_cache_capacity]{};
    u32 cache_count = 0;
};

/// Read a CPUID leaf through the architecture wrapper.  Keeping this small
/// value type public makes feature probes injectable in host-side tests.
cpuid_result read_cpuid(u32 leaf, u32 subleaf = 0) noexcept;
/// Return the CPUID identity leaves captured on the boot processor. Other
/// leaves return zero because they are not part of the stable snapshot.
cpuid_result read_boot_cpuid(u32 leaf) noexcept;
u32 boot_cpu_cache_count() noexcept;
bool boot_cpu_cache_truncated() noexcept;
bool read_boot_cpu_cache(u32 index, boot_cpu_cache_info &result) noexcept;
/// Capture CPUID, topology, and cache geometry on the current CPU after its
/// local APIC has been initialized.
void capture_current_cpu_system_info(u32 logical_cpu_id, u32 local_apic_id) noexcept;
const local_cpu_system_info *local_cpu_system_info_for(u32 logical_cpu_id) noexcept;

tsc_cpuid15_info get_tsc_cpuid15_info();

/// Try to read one hardware-random word. The functions return false when the
/// instruction is unavailable or its entropy source is temporarily empty.
bool try_rdseed(u64 &value);
bool try_rdrand(u64 &value);

/// get the feature value
u64 get_feature(feature f);

struct logic_core_id
{
    u8 numa_index = 0;
    u8 chip_index = 0;
    u8 core_index = 0;
    u8 logic_index = 0;
    size_t hash() const
    {
        u64 ret = numa_index;
        ret <<= 8;
        ret |= chip_index;
        ret <<= 8;
        ret |= core_index;
        ret <<= 8;
        ret |= logic_index;
        return ret;
    }
    bool operator==(const logic_core_id &rhs) const
    {
        return numa_index == rhs.numa_index && chip_index == rhs.chip_index && core_index == rhs.core_index &&
               logic_index == rhs.logic_index;
    }
    bool operator!=(const logic_core_id &rhs) const { return !operator==(rhs); }
};

struct logic_core
{
    int apic_id;
    int apic_process_id;
    bool enabled = false;
    bool exist = false;
};

struct core
{
    core()
        : logics(memory::KernelAllocatorV)
    {
    }
    freelibcxx::vector<logic_core> logics;
};

struct chip_node
{
    chip_node()
        : cores(memory::KernelAllocatorV)
    {
    }
    freelibcxx::vector<core> cores;
};

struct numa_node
{
    numa_node()
        : chip(memory::KernelAllocatorV)
    {
    }
    freelibcxx::vector<chip_node> chip;
};

struct cpu_mesh
{
    cpu_mesh()
        : numa(memory::KernelAllocatorV)
        , topology_map(memory::KernelAllocatorV, 10)
    {
    }
    freelibcxx::vector<numa_node> numa = memory::KernelAllocatorV;
    freelibcxx::hash_map<int, freelibcxx::tuple<logic_core_id, logic_core>> topology_map;

    int logic_num = 0;
    int core_num = 0;

    int enabled_logic_num = 0;
};

void load_cpu_mesh(cpu_mesh &mesh);

u64 max_basic_cpuid();
u64 max_extended_cpuid();

const char *get_cpu_manufacturer();
const char *get_cpu_brand_name();

} // namespace arch::cpu_info
