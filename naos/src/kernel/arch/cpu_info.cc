#include "kernel/arch/cpu_info.hpp"
#include "freelibcxx/algorithm.hpp"
#include "freelibcxx/optional.hpp"
#include "freelibcxx/tuple.hpp"
#include "freelibcxx/utils.hpp"
#include "kernel/arch/acpi/acpi.hpp"
#include "kernel/arch/klib.hpp"
#include "kernel/cmdline.hpp"
#include "kernel/log.hpp"
#include "kernel/mm/kasan.hpp"

KLOG_MODULE(arch);
#define CPUID_VENDOR_AMD "AuthenticAMD"
#define CPUID_VENDOR_INTEL "GenuineIntel"

void cpu_id(u32 fn, u32 p, u32 &eax, u32 &ebx, u32 &ecx, u32 &edx)
{
    eax = fn;
    ecx = p;
    _cpu_id(&eax, &ebx, &ecx, &edx);
}

#define ret_cpu_feature(number, reg, bit)                                                                              \
    do                                                                                                                 \
    {                                                                                                                  \
        if ((number > max_basic_number && number < 0x80000000) || number > max_extend_number)                          \
        {                                                                                                              \
            KLOG_INFO("cpu feature not found number: {}", number);                                                     \
            return false;                                                                                              \
        }                                                                                                              \
        cpu_id(number, 0, eax, ebx, ecx, edx);                                                                         \
        return (reg & 1ul << bit);                                                                                     \
    } while (0)

#define bits(number, start, end) ((number) >> (start) & ((1 << (end - start + 1)) - 1))

namespace arch::cpu_info
{
char family_name[13];
char brand_name[64];
u32 max_basic_number;
u32 max_extend_number;
bool intel_cpu = false;
cpuid_result boot_cpuid_leaf_1{};
cpuid_result boot_cpuid_leaf_7{};
cpuid_result boot_cpuid_leaf_ext_1{};
constexpr u32 boot_cpu_cache_capacity = 8;
boot_cpu_cache_info boot_cpu_caches[boot_cpu_cache_capacity]{};
u32 boot_cpu_caches_count = 0;
bool boot_cpu_caches_truncated = false;
constexpr u32 local_cpu_capacity = 32;
local_cpu_system_info local_cpu_infos[local_cpu_capacity]{};

bool multiply_cache_size(u64 lhs, u64 rhs, u64 &result)
{
    if (lhs != 0 && rhs > ~u64(0) / lhs)
        return false;
    result = lhs * rhs;
    return true;
}

void capture_boot_cpu_caches()
{
    boot_cpu_caches_count = 0;
    boot_cpu_caches_truncated = false;
    const u32 leaf = intel_cpu ? (max_basic_number >= 4 ? 4 : 0) : (max_extend_number >= 0x8000001d ? 0x8000001d : 0);
    if (leaf == 0)
        return;

    for (u32 subleaf = 0; subleaf < 32; ++subleaf)
    {
        const auto value = read_cpuid(leaf, subleaf);
        const u32 kind = value.eax & 0x1f;
        if (kind == 0)
            break;
        if (kind > 3)
            continue;

        const u64 line_bytes = (value.ebx & 0xfff) + 1;
        const u64 partitions = ((value.ebx >> 12) & 0x3ff) + 1;
        const u64 ways = ((value.ebx >> 22) & 0x3ff) + 1;
        const u64 sets = static_cast<u64>(value.ecx) + 1;
        u64 size = 0;
        if (!multiply_cache_size(line_bytes, partitions, size) || !multiply_cache_size(size, ways, size) ||
            !multiply_cache_size(size, sets, size))
            continue;

        if (boot_cpu_caches_count == boot_cpu_cache_capacity)
        {
            boot_cpu_caches_truncated = true;
            continue;
        }
        boot_cpu_caches[boot_cpu_caches_count++] = {
            .level = (value.eax >> 5) & 0x7,
            .kind = kind,
            .line_bytes = line_bytes,
            .total_bytes = size,
            .ways = ways,
            .sets = sets,
            .shared_logical_processors = ((value.eax >> 14) & 0xfff) + 1,
        };
    }
}

bool vendor_matches(const char *expected)
{
    for (u32 index = 0; index < sizeof(family_name) - 1; ++index)
    {
        if (family_name[index] != expected[index])
            return false;
    }
    return expected[sizeof(family_name) - 1] == '\0';
}

void trace_debug_info();
u64 max_basic_cpuid() { return max_basic_number; }
u64 max_extended_cpuid() { return max_extend_number; }

cpuid_result read_cpuid(u32 leaf, u32 subleaf) noexcept
{
    cpuid_result result;
    cpu_id(leaf, subleaf, result.eax, result.ebx, result.ecx, result.edx);
    return result;
}

cpuid_result read_boot_cpuid(u32 leaf) noexcept
{
    switch (leaf)
    {
        case 1:
            return boot_cpuid_leaf_1;
        case 7:
            return boot_cpuid_leaf_7;
        case 0x80000001:
            return boot_cpuid_leaf_ext_1;
        default:
            return {};
    }
}

u32 boot_cpu_cache_count() noexcept { return boot_cpu_caches_count; }
bool boot_cpu_cache_truncated() noexcept { return boot_cpu_caches_truncated; }

bool read_boot_cpu_cache(u32 index, boot_cpu_cache_info &result) noexcept
{
    if (index >= boot_cpu_caches_count)
        return false;
    result = boot_cpu_caches[index];
    return true;
}

namespace
{
bool vendor_is_intel(const char vendor[12])
{
    constexpr char intel_vendor[] = "GenuineIntel";
    return memcmp(vendor, intel_vendor, sizeof(intel_vendor) - 1) == 0;
}

void capture_local_cpu_caches(local_cpu_system_info &info, bool intel)
{
    const u32 leaf =
        intel ? (info.max_basic_leaf >= 4 ? 4 : 0) : (info.max_extended_leaf >= 0x8000001d ? 0x8000001d : 0);
    if (leaf == 0)
        return;

    for (u32 subleaf = 0; subleaf < 32; ++subleaf)
    {
        const auto value = read_cpuid(leaf, subleaf);
        const u32 kind = value.eax & 0x1f;
        if (kind == 0)
            break;
        if (kind > 3)
            continue;

        const u64 line_bytes = (value.ebx & 0xfff) + 1;
        const u64 partitions = ((value.ebx >> 12) & 0x3ff) + 1;
        const u64 ways = ((value.ebx >> 22) & 0x3ff) + 1;
        const u64 sets = static_cast<u64>(value.ecx) + 1;
        u64 size = 0;
        if (!multiply_cache_size(line_bytes, partitions, size) || !multiply_cache_size(size, ways, size) ||
            !multiply_cache_size(size, sets, size))
            continue;

        if (info.cache_count == local_cpu_cache_capacity)
        {
            info.cache_truncated = true;
            continue;
        }
        info.caches[info.cache_count++] = {
            .level = (value.eax >> 5) & 0x7,
            .kind = kind,
            .line_bytes = line_bytes,
            .total_bytes = size,
            .ways = ways,
            .sets = sets,
            .shared_logical_processors = ((value.eax >> 14) & 0xfff) + 1,
        };
    }
}

bool capture_x86_topology(local_cpu_system_info &info)
{
    const u32 leaves[] = {0x1f, 0x0b};
    for (const u32 leaf : leaves)
    {
        if (info.max_basic_leaf < leaf)
            continue;
        u32 smt_shift = 0;
        u32 core_shift = 0;
        u32 topology_apic_id = info.apic_id;
        bool has_core_level = false;
        for (u32 subleaf = 0; subleaf < 8; ++subleaf)
        {
            const auto value = read_cpuid(leaf, subleaf);
            const u32 level_type = (value.ecx >> 8) & 0xff;
            const u32 logical_count = value.ebx & 0xffff;
            if (level_type == 0 || logical_count == 0)
                break;
            const u32 shift = value.eax & 0x1f;
            topology_apic_id = value.edx;
            if (level_type == 1)
                smt_shift = shift;
            else if (level_type == 2)
            {
                core_shift = shift;
                has_core_level = true;
            }
            else if (shift > core_shift)
                core_shift = shift;
        }
        if (!has_core_level || core_shift < smt_shift)
            continue;

        const u32 thread_mask = smt_shift == 0 ? 0 : (1u << smt_shift) - 1;
        const u32 core_width = core_shift - smt_shift;
        const u32 core_mask = core_width == 0 ? 0 : (core_width >= 32 ? ~u32(0) : (1u << core_width) - 1);
        info.thread_id = topology_apic_id & thread_mask;
        info.core_id = (topology_apic_id >> smt_shift) & core_mask;
        info.package_id = topology_apic_id >> core_shift;
        return true;
    }

    if (info.max_extended_leaf < 0x8000001e)
        return false;
    const auto topology = read_cpuid(0x8000001e);
    const auto core_counts = read_cpuid(0x80000008);
    const u32 threads_per_core = ((topology.ebx >> 8) & 0xff) + 1;
    const u32 cores_per_package = (core_counts.ecx & 0xff) + 1;
    if (threads_per_core == 0 || cores_per_package == 0)
        return false;
    const u32 topology_apic_id = topology.eax;
    const u64 logical_per_package = static_cast<u64>(threads_per_core) * cores_per_package;
    if (logical_per_package == 0 || logical_per_package > ~u32(0))
        return false;
    info.thread_id = topology_apic_id % threads_per_core;
    info.core_id = topology.ebx & 0xff;
    info.package_id = topology_apic_id / static_cast<u32>(logical_per_package);
    return true;
}
} // namespace

void capture_current_cpu_system_info(u32 logical_cpu_id, u32 local_apic_id) noexcept
{
    if (logical_cpu_id >= local_cpu_capacity)
        return;
    auto &info = local_cpu_infos[logical_cpu_id];
    info = {};
    info.logical_cpu_id = logical_cpu_id;
    info.apic_id = local_apic_id;

    const auto basic = read_cpuid(0);
    const auto extended = read_cpuid(0x80000000);
    info.max_basic_leaf = basic.eax;
    info.max_extended_leaf = extended.eax;
    const u32 vendor_words[] = {basic.ebx, basic.edx, basic.ecx};
    memcpy(info.vendor, vendor_words, sizeof(info.vendor));
    const bool intel = vendor_is_intel(info.vendor);

    if (info.max_basic_leaf >= 1)
    {
        const auto leaf1 = read_cpuid(1);
        const u32 base_family = (leaf1.eax >> 8) & 0x0f;
        const u32 extended_family = (leaf1.eax >> 20) & 0xff;
        const u32 base_model = (leaf1.eax >> 4) & 0x0f;
        const u32 extended_model = (leaf1.eax >> 16) & 0x0f;
        info.family = base_family == 0x0f ? base_family + extended_family : base_family;
        info.model = (base_family == 0x06 || base_family == 0x0f) ? (extended_model << 4) | base_model : base_model;
        info.stepping = leaf1.eax & 0x0f;
        info.cpuid_1_ecx = leaf1.ecx;
        info.cpuid_1_edx = leaf1.edx;
    }
    if (info.max_basic_leaf >= 7)
        info.cpuid_7_ebx = read_cpuid(7).ebx;
    if (info.max_extended_leaf >= 0x80000001)
    {
        const auto extended1 = read_cpuid(0x80000001);
        info.cpuid_ext_1_ecx = extended1.ecx;
        info.cpuid_ext_1_edx = extended1.edx;
    }
    if (info.max_extended_leaf >= 0x80000004)
    {
        for (u32 leaf = 0; leaf < 3; ++leaf)
        {
            const auto value = read_cpuid(0x80000002 + leaf);
            const u32 words[] = {value.eax, value.ebx, value.ecx, value.edx};
            memcpy(info.brand + leaf * sizeof(words), words, sizeof(words));
        }
    }
    capture_local_cpu_caches(info, intel);
    info.topology_valid = capture_x86_topology(info);
    info.valid = true;
}

const local_cpu_system_info *local_cpu_system_info_for(u32 logical_cpu_id) noexcept
{
    if (logical_cpu_id >= local_cpu_capacity || !local_cpu_infos[logical_cpu_id].valid)
        return nullptr;
    return &local_cpu_infos[logical_cpu_id];
}

void load_brand_name()
{
    u32 a, b, c, d;
    cpu_id(0x80000002, 0, a, b, c, d);
    *(u32 *)brand_name = a;
    *((u32 *)brand_name + 1) = b;
    *((u32 *)brand_name + 2) = c;
    *((u32 *)brand_name + 3) = d;
    cpu_id(0x80000003, 0, a, b, c, d);
    *((u32 *)brand_name + 4) = a;
    *((u32 *)brand_name + 5) = b;
    *((u32 *)brand_name + 6) = c;
    *((u32 *)brand_name + 7) = d;
    cpu_id(0x80000004, 0, a, b, c, d);
    *((u32 *)brand_name + 8) = a;
    *((u32 *)brand_name + 9) = b;
    *((u32 *)brand_name + 10) = c;
    *((u32 *)brand_name + 11) = d;
}

NAOS_KASAN_NOSAN void init()
{
    u32 a, b, c, d;
    cpu_id(0, 0, a, b, c, d);
    *(u32 *)family_name = b;
    *((u32 *)family_name + 1) = d;
    *((u32 *)family_name + 2) = c;
    family_name[12] = '\0';
    max_basic_number = a;
    load_brand_name();

    cpu_id(0x80000000, 0, a, b, c, d);
    max_extend_number = a;
    boot_cpuid_leaf_1 = read_cpuid(1);
    if (max_basic_number >= 7)
        boot_cpuid_leaf_7 = read_cpuid(7);
    if (max_extend_number >= 0x80000001)
        boot_cpuid_leaf_ext_1 = read_cpuid(0x80000001);
    intel_cpu = vendor_matches(CPUID_VENDOR_INTEL);
    capture_boot_cpu_caches();
    trace_debug_info();
    feature required_feature[] = {
        feature::system_call_ret,
        feature::msr,
        feature::tsc,
        feature::apic,
    };
    for (auto feat : required_feature)
    {
        if (!has_feature(feat))
        {
            KLOG_PANIC("Unsupported feature {}", (int)feat);
        }
    }
}

void trace_debug_info()
{
    KLOG_INFO("Cpu family: {}. Cpu name: {}.\n    Maximum basic functional number: {}. Maximum extend functional "
              "number: {}.\n"
              "    Maximum virtual address bits {}. Maximum physical address bits {}",
              family_name, brand_name, log::hex(max_basic_number), log::hex(max_extend_number),
              log::hex(get_feature(feature::max_virt_addr)), log::hex(get_feature(feature::max_phy_addr)));

    const bool erms = max_basic_number >= 0x7 && has_feature(feature::erms);
    const bool fsrm = max_basic_number >= 0x7 && has_feature(feature::fsrm);
    KLOG_INFO("CPU string operations: ERMS {} FSRM {}", erms ? "present" : "absent", fsrm ? "present" : "absent");

    const auto tsc_info = get_tsc_cpuid15_info();
    if (tsc_info.has_frequency())
    {
        KLOG_INFO("TSC CPUID.15H ratio {}/{} crystal {}MHz frequency {}MHz", tsc_info.numerator, tsc_info.denominator,
                  tsc_info.crystal_frequency_hz / 1'000'000UL, tsc_info.frequency_hz() / 1'000'000UL);
    }
    else if (tsc_info.leaf_available)
    {
        KLOG_INFO("TSC CPUID.15H incomplete denominator {} numerator {} crystal {}Hz", tsc_info.denominator,
                  tsc_info.numerator, tsc_info.crystal_frequency_hz);
    }
    else
    {
        KLOG_INFO("TSC CPUID.15H unavailable (max basic leaf {})", log::hex(max_basic_number));
    }
    KLOG_INFO("TSC invariant {} constant {} nonstop {} tsc-deadline {} arat {} monitor-mwait {} hypervisor {}",
              (has_feature(feature::constant_tsc) && has_feature(feature::nostop_tsc)) ? "yes" : "no",
              has_feature(feature::constant_tsc) ? "yes" : "no", has_feature(feature::nostop_tsc) ? "yes" : "no",
              has_feature(feature::tsc_deadline) ? "yes" : "no", has_feature(feature::arat) ? "yes" : "no",
              has_feature(feature::monitor_mwait) ? "yes" : "no", has_feature(feature::hypervisor) ? "yes" : "no");

    if (max_basic_number >= 0x16)
    {
        KLOG_INFO("cpu base frequency {}MHZ max frequency {}MHZ bus frequency {}MHZ",
                  get_feature(feature::cpu_base_frequency), get_feature(feature::cpu_max_frequency),
                  get_feature(feature::bus_frequency));
    }
}

tsc_cpuid15_info get_tsc_cpuid15_info()
{
    tsc_cpuid15_info info;
    if (max_basic_number < 0x15)
        return info;

    u32 eax, ebx, ecx, edx;
    cpu_id(0x15, 0, eax, ebx, ecx, edx);
    info.leaf_available = true;
    info.denominator = eax;
    info.numerator = ebx;
    info.crystal_frequency_hz = ecx;
    return info;
}

bool has_feature(feature f)
{
    u32 eax, ebx, ecx, edx;
    switch (f)
    {
        case feature::system_call_ret:
            ret_cpu_feature(0x80000001, edx, 11);
        case feature::pcid:
            ret_cpu_feature(0x1, ecx, 17);
        case feature::invpcid:
            if (max_basic_number < 0x7)
                return false;
            ret_cpu_feature(0x7, ebx, 10);
        case feature::fpu:
            ret_cpu_feature(0x1, edx, 0);
        case feature::huge_page_1gb:
            ret_cpu_feature(0x80000001, edx, 26);
        case feature::apic:
            ret_cpu_feature(0x1, edx, 9);
        case feature::xapic:
            ret_cpu_feature(0x1, edx, 9);
        case feature::x2apic:
            ret_cpu_feature(0x1, ecx, 21);
        case feature::msr:
            ret_cpu_feature(0x1, edx, 5);
        case feature::tsc:
            ret_cpu_feature(0x1, edx, 4);
        case feature::constant_tsc:
            if (max_extend_number >= 0x80000007)
            {
                cpu_id(0x80000007, 0, eax, ebx, ecx, edx);
                if (edx & (1u << 8))
                    return true;
            }
            // Intel P4 (family 0x0F, model >= 0x03) and Core+ (family 0x06, model >= 0x0E)
            // guarantee a constant-rate TSC even when CPUID.80000007H:EDX[8] is absent.
            if (intel_cpu)
            {
                cpu_id(0x1, 0, eax, ebx, ecx, edx);
                const u32 base_family = (eax >> 8) & 0xF;
                const u32 ext_family = (eax >> 20) & 0xFF;
                const u32 family = base_family == 0xF ? base_family + ext_family : base_family;
                const u32 base_model = (eax >> 4) & 0xF;
                const u32 ext_model = (eax >> 16) & 0xF;
                const u32 model =
                    (base_family == 0x6 || base_family == 0xF) ? ((ext_model << 4) | base_model) : base_model;
                if ((family == 0x0F && model >= 0x03) || (family == 0x06 && model >= 0x0E))
                    return true;
            }
            return false;
        case feature::nostop_tsc:
            ret_cpu_feature(0x80000007, edx, 8);
        case feature::tsc_deadline:
            ret_cpu_feature(0x1, ecx, 24);
        case feature::arat:
            ret_cpu_feature(0x6, eax, 2);
        case feature::monitor_mwait:
            ret_cpu_feature(0x1, ecx, 3);
        case feature::hypervisor:
            ret_cpu_feature(0x1, ecx, 31);
        case feature::sse:
            ret_cpu_feature(0x1, edx, 25);
        case feature::sse2:
            ret_cpu_feature(0x1, edx, 26);
        case feature::sse3:
            ret_cpu_feature(0x1, ecx, 0);
        case feature::ssse3:
            ret_cpu_feature(0x1, ecx, 9);
        case feature::sse4_1:
            ret_cpu_feature(0x1, ecx, 19);
        case feature::sse4_2:
            ret_cpu_feature(0x1, ecx, 20);
        case feature::popcnt_i:
            ret_cpu_feature(0x1, ecx, 23);
        case feature::htt:
            ret_cpu_feature(0x1, edx, 28);
        case feature::xsave:
            ret_cpu_feature(0x1, ecx, 26);
        case feature::osxsave:
            ret_cpu_feature(0x1, ecx, 27);
        case feature::xsaveopt:
            if (max_basic_number < 0xD)
                return false;
            cpu_id(0xD, 1, eax, ebx, ecx, edx);
            return (eax & 1u) != 0;
        case feature::avx:
            ret_cpu_feature(0x1, ecx, 28);
        case feature::avx2:
            ret_cpu_feature(0x7, ebx, 5);
        case feature::erms:
            ret_cpu_feature(0x7, ebx, 9);
        case feature::fsrm:
            ret_cpu_feature(0x7, edx, 4);
        case feature::rdseed:
            ret_cpu_feature(0x7, ebx, 18);
        case feature::rdrand:
            ret_cpu_feature(0x1, ecx, 30);
        case feature::nx:
            ret_cpu_feature(0x80000001, edx, 20);
        default:
            KLOG_PANIC("Unknown feature");
    }
}

u32 xsave_mask()
{
    if (has_feature(feature::avx) && max_basic_number >= 0xD)
    {
        u32 eax = 0, ebx = 0, ecx = 0, edx = 0;
        cpu_id(0xD, 0, eax, ebx, ecx, edx);
        if ((eax & (1u << 2)) != 0 && ecx <= 4096u)
            return 0x7u;
    }
    return 0x3u;
}

namespace
{
constexpr u32 hardware_random_attempts = 8;
}

bool try_rdseed(u64 &value)
{
    if (!has_feature(feature::rdseed))
        return false;

    unsigned char valid = 0;
    for (u32 attempt = 0; attempt < hardware_random_attempts; attempt++)
    {
        __asm__ __volatile__("rdseed %0; setc %1" : "=r"(value), "=qm"(valid) : : "cc");
        if (valid != 0)
            return true;
        cpu_pause();
    }
    return false;
}

bool try_rdrand(u64 &value)
{
    if (!has_feature(feature::rdrand))
        return false;

    unsigned char valid = 0;
    for (u32 attempt = 0; attempt < hardware_random_attempts; attempt++)
    {
        __asm__ __volatile__("rdrand %0; setc %1" : "=r"(value), "=qm"(valid) : : "cc");
        if (valid != 0)
            return true;
        cpu_pause();
    }
    return false;
}

u64 get_feature(feature f)
{
    u32 eax, ebx, ecx, edx;
    switch (f)
    {
        case feature::max_phy_addr:
            cpu_id(0x80000008, 0, eax, ebx, ecx, edx);
            return bits(eax, 0, 7);
        case feature::max_virt_addr:
            cpu_id(0x80000008, 0, eax, ebx, ecx, edx);
            return bits(eax, 8, 15);
        case feature::crystal_frequency:
            return get_tsc_cpuid15_info().crystal_frequency_hz;
        case feature::tsc_frequency:
            return get_tsc_cpuid15_info().frequency_hz();
        case feature::cpu_base_frequency:
            cpu_id(0x16, 0, eax, ebx, ecx, edx);
            return eax & 0xFFFF; // mhz
        case feature::cpu_max_frequency:
            cpu_id(0x16, 0, eax, ebx, ecx, edx);
            return ebx & 0xFFFF; // mhz
        case feature::bus_frequency:
            cpu_id(0x16, 0, eax, ebx, ecx, edx);
            return ecx & 0xFFFF; // mhz
        default:
            KLOG_PANIC("Unknown feature");
    }
}

int apic_id()
{
    u32 eax, ebx, ecx, edx;
    cpu_id(0x1, 0, eax, ebx, ecx, edx);
    return bits(ebx, 24, 31);
}

int logic_counter()
{
    u32 eax, ebx, ecx, edx;
    cpu_id(0x1, 0, eax, ebx, ecx, edx);
    return bits(ebx, 16, 23);
}

int apic_width(u32 count)
{
    int width = 0;
    for (u32 mask = count > 0 ? count - 1 : 0; mask != 0; mask >>= 1)
        ++width;
    return width;
}

freelibcxx::tuple<int, int> get_apic_bits()
{
    // CPUID topology subleaves report shifts directly, including package
    // levels beyond the core (die/module). Prefer the newer leaf when valid.
    for (u32 leaf : {0x1fu, 0x0bu})
    {
        if (max_basic_number < leaf)
            continue;
        int smt = 0, package = 0;
        bool has_core = false;
        for (u32 subleaf = 0; subleaf < 8; ++subleaf)
        {
            const auto value = read_cpuid(leaf, subleaf);
            const u32 type = (value.ecx >> 8) & 0xff;
            if (type == 0 || (value.ebx & 0xffff) == 0)
                break;
            const int shift = value.eax & 0x1f;
            if (type == 1)
                smt = shift;
            if (type == 2)
                has_core = true;
            if (shift > package)
                package = shift;
        }
        if (has_core && package >= smt)
            return freelibcxx::make_tuple(package - smt, smt);
    }
    const u32 logical = has_feature(feature::htt) ? logic_counter() : 1;
    u32 cores = logical ? logical : 1;
    if (intel_cpu && max_basic_number >= 4)
        cores = ((read_cpuid(4).eax >> 26) & 0x3f) + 1;
    else if (!intel_cpu && max_extend_number >= 0x80000008)
    {
        const auto value = read_cpuid(0x80000008);
        cores = (value.ecx & 0xff) + 1;
        if (max_extend_number >= 0x8000001e)
        {
            const u32 threads = ((read_cpuid(0x8000001e).ebx >> 8) & 0xff) + 1;
            const int smt = apic_width(threads);
            const int reported = (value.ecx >> 12) & 0xf;
            const int width = reported ? reported : apic_width(cores) + smt;
            if (width >= smt)
                return freelibcxx::make_tuple(width - smt, smt);
        }
    }
    const u32 threads = logical > cores ? (logical + cores - 1) / cores : 1;
    return freelibcxx::make_tuple(apic_width(cores), apic_width(threads));
}

const char *get_cpu_manufacturer() { return family_name; }
const char *get_cpu_brand_name() { return brand_name; }

void load_cpu_mesh(cpu_mesh &mesh)
{
    int config_cpu_count = cmdline::get_int("cpu_num", 0);
    auto [core_bits, logic_bits] = get_apic_bits();
    int chip_bits = core_bits + logic_bits;
    KLOG_DEBUG("cpu core bits {} logic bits {}", core_bits, logic_bits);

    if (ACPI::has_init())
    {
        auto list = ACPI::get_local_apic_list();
        auto numa_map = ACPI::get_numa_info();
        for (auto &lapic_info : list)
        {
            if (!lapic_info.enabled)
            {
                KLOG_INFO("cpu {} disabled", lapic_info.apic_id);
            }
            auto numa_info = numa_map.get(lapic_info.apic_id);
            logic_core_id id;
            if (numa_info.has_value())
            {
                auto &numa = *numa_info;
                if (numa.enabled)
                {
                    id.chip_index = lapic_info.apic_id >> chip_bits;
                    id.numa_index = numa.domain;
                }
                else
                {
                    continue;
                }
            }
            else
            {
                id.chip_index = lapic_info.apic_id >> chip_bits;
            }
            id.logic_index = lapic_info.apic_id & ((1u << logic_bits) - 1);
            id.core_index = (lapic_info.apic_id >> logic_bits) & ((1u << core_bits) - 1);
            logic_core logic;
            logic.enabled = lapic_info.enabled;
            logic.apic_id = lapic_info.apic_id;
            logic.apic_process_id = lapic_info.processor_id;
            logic.exist = true;

            mesh.topology_map.insert(lapic_info.apic_id, freelibcxx::make_tuple(id, logic));
        }
    }
    else
    {
        // configure core nums
        if (config_cpu_count <= 0)
        {
            config_cpu_count = 1;
        }
        for (int i = 0; i < config_cpu_count; i++)
        {
            logic_core_id id;
            id.core_index = i;

            logic_core logic;
            logic.apic_id = i;
            logic.apic_process_id = i;
            logic.enabled = true;
            logic.exist = true;
            mesh.topology_map.insert(i, freelibcxx::make_tuple(id, logic));
        }
    }

    // build mesh

    for (auto &item : mesh.topology_map)
    {
        auto [id, logic_core_info] = item.value;
        if (mesh.numa.size() <= id.numa_index)
        {
            mesh.numa.resize(id.numa_index + 1, numa_node());
        }
        auto &numa = mesh.numa[id.numa_index];
        if (numa.chip.size() <= id.chip_index)
        {
            numa.chip.resize(id.chip_index + 1, chip_node());
        }
        auto &chip = numa.chip[id.chip_index];
        if (chip.cores.size() <= id.core_index)
        {
            chip.cores.resize(id.core_index + 1, core());
        }
        auto &core = chip.cores[id.core_index];
        if (core.logics.size() <= id.logic_index)
        {
            core.logics.resize(id.logic_index + 1, logic_core());
        }
        auto &logic = core.logics[id.logic_index];
        logic = logic_core_info;
    }

    // calculate cores
    for (auto &numa : mesh.numa)
    {
        for (auto &chip : numa.chip)
        {
            for (auto &core : chip.cores)
            {
                bool core_enabled = false;
                for (auto &logic : core.logics)
                {
                    if (logic.enabled && logic.exist)
                    {
                        if (config_cpu_count > 0 && mesh.logic_num >= config_cpu_count)
                        {
                            logic.enabled = false;
                            break;
                        }
                        mesh.logic_num++;
                        core_enabled = true;
                    }
                }
                if (core_enabled)
                {
                    mesh.core_num++;
                }
            }
        }
    }
}

} // namespace arch::cpu_info
