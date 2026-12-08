// Host A/B benchmark for the kernel memory primitives.
//
// Build from the repository root with:
//   c++ -O3 -std=c++20 -fno-builtin -fno-lto -I naos/includes -I naos/include \
//     -I naos/freelibcxx/include \
//     util/bench_kernel_memory_primitives.cc naos/src/kernel/memory_primitives.cc \
//     -o /tmp/naos-memory-bench
// Run with: /tmp/naos-memory-bench [samples=101]
//
// `baseline_*` below intentionally models the pre-PRD common.cc implementation;
// it is a local comparison reference, not another production implementation.
#include <algorithm>
#include <array>
#include <chrono>
#include <cpuid.h>
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <filesystem>
#include <fstream>
#include <sched.h>
#include <string>
#include <vector>

extern "C" void *memcpy(void *, const void *, size_t) noexcept;
extern "C" void *memmove(void *, const void *, size_t) noexcept;
extern "C" void *memset(void *, int, size_t) noexcept;
extern "C" int memcmp(const void *, const void *, size_t) noexcept;

namespace
{
using clock_type = std::chrono::steady_clock;
std::uint64_t sink;

inline void preserve_repeated_memory_observation()
{
    // Hosted declarations can mark memcmp pure; this compiler-only barrier
    // prevents identical calls from being folded into one result times N.
    __asm__ __volatile__("" ::: "memory");
}

__attribute__((noinline)) void *baseline_memcpy(void *destination, const void *source, size_t size)
{
    auto *d = static_cast<unsigned char *>(destination);
    auto *s = static_cast<const unsigned char *>(source);
    if (((reinterpret_cast<std::uintptr_t>(d) | reinterpret_cast<std::uintptr_t>(s)) & 7) == 0)
    {
        auto *d64 = reinterpret_cast<std::uint64_t *>(d);
        auto *s64 = reinterpret_cast<const std::uint64_t *>(s);
        for (size_t i = 0; i < size / 8; ++i)
            d64[i] = s64[i];
        d += size & ~size_t{7};
        s += size & ~size_t{7};
        size &= 7;
    }
    for (size_t i = 0; i < size; ++i)
        d[i] = s[i];
    return destination;
}

__attribute__((noinline)) void *baseline_memmove(void *destination, const void *source, size_t size)
{
    auto *d = static_cast<unsigned char *>(destination);
    auto *s = static_cast<const unsigned char *>(source);
    if (d == s || size == 0)
        return destination;
    const auto destination_address = reinterpret_cast<std::uintptr_t>(d);
    const auto source_address = reinterpret_cast<std::uintptr_t>(s);
    if (destination_address < source_address || destination_address - source_address >= size)
        return baseline_memcpy(destination, source, size);
    if (((destination_address | source_address) & 7) == 0 && (size & 7) == 0)
    {
        auto *d64 = reinterpret_cast<std::uint64_t *>(d + size);
        auto *s64 = reinterpret_cast<const std::uint64_t *>(s + size);
        for (size_t count = size / 8; count != 0; --count)
            *--d64 = *--s64;
        return destination;
    }
    for (size_t i = size; i != 0; --i)
        d[i - 1] = s[i - 1];
    return destination;
}

__attribute__((noinline)) void *baseline_memset(void *destination, int value, size_t size)
{
    auto *d = static_cast<unsigned char *>(destination);
    const auto byte = static_cast<unsigned char>(value);
    const std::uint64_t pattern = static_cast<std::uint64_t>(byte) * 0x0101010101010101ULL;
    while (size != 0 && (reinterpret_cast<std::uintptr_t>(d) & 7) != 0)
    {
        *d++ = byte;
        --size;
    }
    using alias_u64 = std::uint64_t __attribute__((__may_alias__));
    using alias_u32 = std::uint32_t __attribute__((__may_alias__));
    auto *d64 = reinterpret_cast<alias_u64 *>(d);
    while (size >= sizeof(*d64))
    {
        *d64++ = pattern;
        size -= sizeof(*d64);
    }
    d = reinterpret_cast<unsigned char *>(d64);
    if (size >= sizeof(alias_u32))
    {
        *reinterpret_cast<alias_u32 *>(d) = static_cast<std::uint32_t>(pattern);
        d += sizeof(alias_u32);
        size -= sizeof(alias_u32);
    }
    while (size-- != 0)
        *d++ = byte;
    return destination;
}

__attribute__((noinline)) int baseline_memcmp(const void *left, const void *right, size_t size)
{
    auto *l = static_cast<const signed char *>(left);
    auto *r = static_cast<const signed char *>(right);
    for (size_t i = 0; i < size; ++i)
        if (l[i] != r[i])
            return l[i] > r[i] ? 1 : -1;
    return 0;
}

struct percentile_pair
{
    double p50;
    double p95;
};

template <typename Baseline, typename Candidate>
std::pair<percentile_pair, percentile_pair> measure_pair(Baseline baseline, Candidate candidate, unsigned samples,
                                                         size_t repetitions)
{
    std::vector<double> baseline_timings;
    std::vector<double> candidate_timings;
    baseline_timings.reserve(samples);
    candidate_timings.reserve(samples);
    for (unsigned sample = 0; sample < samples; ++sample)
    {
        const auto run = [&](auto &operation) {
            const auto start = clock_type::now();
            operation(repetitions);
            const auto end = clock_type::now();
            return std::chrono::duration<double, std::nano>(end - start).count() / repetitions;
        };
        if ((sample & 1) == 0)
        {
            baseline_timings.push_back(run(baseline));
            candidate_timings.push_back(run(candidate));
        }
        else
        {
            candidate_timings.push_back(run(candidate));
            baseline_timings.push_back(run(baseline));
        }
    }
    const auto summarize = [](std::vector<double> &timings) {
        std::sort(timings.begin(), timings.end());
        return percentile_pair{timings[(timings.size() - 1) / 2], timings[(timings.size() - 1) * 95 / 100]};
    };
    return {summarize(baseline_timings), summarize(candidate_timings)};
}

template <typename Baseline, typename Candidate>
void report(const char *name, Baseline baseline, Candidate candidate, size_t bytes, unsigned samples,
            size_t repetitions, size_t traffic_bytes = 0)
{
    const auto [baseline_ns, candidate_ns] =
        measure_pair([&](size_t n) { baseline(n); }, [&](size_t n) { candidate(n); }, samples, repetitions);
    const size_t reported_bytes = traffic_bytes == 0 ? bytes : traffic_bytes;
    const double throughput = candidate_ns.p50 == 0 ? 0 : static_cast<double>(reported_bytes) / candidate_ns.p50;
    std::printf("op=%s bytes=%zu p50_ns baseline=%.2f candidate=%.2f p95_ns baseline=%.2f candidate=%.2f "
                "ratio=%.3f candidate_GB_s=%.3f\n",
                name, bytes, baseline_ns.p50, candidate_ns.p50, baseline_ns.p95, candidate_ns.p95,
                candidate_ns.p50 / baseline_ns.p50, throughput);
}

std::string cpu_model()
{
    std::ifstream input("/proc/cpuinfo");
    std::string line;
    while (std::getline(input, line))
        if (line.rfind("model name", 0) == 0)
            return line.substr(line.find(':') + 2);
    return "unknown";
}

size_t last_level_cache_bytes()
{
    size_t llc_bytes = 0;
    unsigned llc_level = 0;
    const std::filesystem::path root("/sys/devices/system/cpu/cpu0/cache");
    std::error_code error;
    for (const auto &entry : std::filesystem::directory_iterator(root, error))
    {
        const auto name = entry.path().filename().string();
        if (name.rfind("index", 0) != 0)
            continue;
        std::ifstream level_file(entry.path() / "level");
        std::ifstream type_file(entry.path() / "type");
        std::ifstream size_file(entry.path() / "size");
        unsigned level = 0;
        std::string type, value;
        if (!(level_file >> level) || !(type_file >> type) || !(size_file >> value) ||
            (type != "Unified" && type != "Data"))
            continue;
        const char suffix = value.back();
        value.pop_back();
        const size_t amount = std::strtoull(value.c_str(), nullptr, 10);
        if (level > llc_level)
        {
            llc_level = level;
            llc_bytes = amount * (suffix == 'M' ? 1024 * 1024 : suffix == 'K' ? 1024 : 1);
        }
    }
    return llc_bytes == 0 ? 32 * 1024 * 1024 : llc_bytes;
}
} // namespace

int main(int argc, char **argv)
{
    const unsigned samples = argc > 1 ? static_cast<unsigned>(std::strtoul(argv[1], nullptr, 10)) : 101;
    if (argc > 2)
    {
        cpu_set_t selected;
        CPU_ZERO(&selected);
        CPU_SET(static_cast<unsigned>(std::strtoul(argv[2], nullptr, 10)), &selected);
        if (sched_setaffinity(0, sizeof(selected), &selected) != 0)
            std::perror("sched_setaffinity");
    }
    cpu_set_t affinity;
    CPU_ZERO(&affinity);
    sched_getaffinity(0, sizeof(affinity), &affinity);
    std::printf("affinity_cpus=");
    bool first_cpu = true;
    for (unsigned cpu = 0; cpu < CPU_SETSIZE; ++cpu)
        if (CPU_ISSET(cpu, &affinity))
        {
            std::printf("%s%u", first_cpu ? "" : ",", cpu);
            first_cpu = false;
        }
    std::printf("\n");
    unsigned eax = 0, ebx = 0, ecx = 0, edx = 0;
    __get_cpuid(1, &eax, &ebx, &ecx, &edx);
    const bool hypervisor = (ecx & (1u << 31)) != 0;
    const bool leaf7 = __get_cpuid_count(7, 0, &eax, &ebx, &ecx, &edx) != 0;
    const bool erms = leaf7 && (ebx & (1u << 9)) != 0;
    const bool fsrm = leaf7 && (edx & (1u << 4)) != 0;
    std::printf("kernel_memory_bench cpu=\"%s\" samples=%u timer=steady_clock compiler=%s\n", cpu_model().c_str(),
                samples, __VERSION__);
    std::printf("environment: hypervisor=%s erms=%s fsrm=%s; record affinity and host load separately\n",
                hypervisor ? "yes" : "no", erms ? "yes" : "no", fsrm ? "yes" : "no");

    constexpr std::array<size_t, 18> sizes{0,  1,  2,  3,   4,    5,    6,     7,       8,
                                           16, 32, 64, 256, 1024, 4096, 65536, 1048576, 2097152};
    const size_t working_set = std::max<size_t>(64 * 1024 * 1024, last_level_cache_bytes() * 2);
    std::printf("rotating_working_set_bytes=%zu detected_llc_bytes=%zu\n", working_set, last_level_cache_bytes());
    std::vector<unsigned char> source(working_set + 128);
    std::vector<unsigned char> destination(source.size());
    for (size_t i = 0; i < source.size(); ++i)
        source[i] = static_cast<unsigned char>(i * 37 + 13);

    for (size_t size : sizes)
    {
        for (size_t source_offset : {size_t{0}, size_t{1}, size_t{3}, size_t{7}})
        {
            for (size_t destination_offset : {size_t{0}, size_t{1}, size_t{3}, size_t{7}})
            {
                const size_t reps =
                    std::max<size_t>(1, std::min<size_t>(4096, (8 * 1024 * 1024) / std::max<size_t>(1, size)));
                const std::string memcpy_case = (size == 0 ? "memcpy_zero_call_overhead" : "memcpy") +
                                                std::string("_src") + std::to_string(source_offset) + "_dst" +
                                                std::to_string(destination_offset);
                report(
                    memcpy_case.c_str(),
                    [&](size_t n) {
                        std::uint64_t checksum = 0;
                        for (size_t i = 0; i < n; ++i)
                        {
                            auto *result = static_cast<unsigned char *>(baseline_memcpy(
                                destination.data() + destination_offset, source.data() + source_offset, size));
                            if (size != 0)
                                checksum += result[size - 1];
                        }
                        sink += checksum;
                    },
                    [&](size_t n) {
                        std::uint64_t checksum = 0;
                        for (size_t i = 0; i < n; ++i)
                        {
                            auto *result = static_cast<unsigned char *>(
                                memcpy(destination.data() + destination_offset, source.data() + source_offset, size));
                            if (size != 0)
                                checksum += result[size - 1];
                        }
                        sink += checksum;
                    },
                    size, samples, reps);
            }
        }
        if (size > 0)
        {
            const size_t reps = std::max<size_t>(1, std::min<size_t>(4096, (8 * 1024 * 1024) / size));
            for (bool backward : {false, true})
            {
                const size_t delta = std::max<size_t>(1, size / 2);
                auto *base = destination.data() + 16;
                auto *dst = base + (backward ? 0 : delta);
                auto *src = base + (backward ? delta : 0);
                report(
                    backward ? "memmove_dest_before_source_overlap" : "memmove_dest_after_source_overlap",
                    [&](size_t n) {
                        std::uint64_t checksum = 0;
                        for (size_t i = 0; i < n; ++i)
                            checksum += static_cast<unsigned char *>(baseline_memmove(dst, src, size))[0];
                        sink += checksum;
                    },
                    [&](size_t n) {
                        std::uint64_t checksum = 0;
                        for (size_t i = 0; i < n; ++i)
                            checksum += static_cast<unsigned char *>(memmove(dst, src, size))[0];
                        sink += checksum;
                    },
                    size, samples, reps);
            }
            report(
                "memset",
                [&](size_t n) {
                    std::uint64_t checksum = 0;
                    for (size_t i = 0; i < n; ++i)
                        checksum +=
                            static_cast<unsigned char *>(baseline_memset(destination.data(), 0xa5, size))[size - 1];
                    sink += checksum;
                },
                [&](size_t n) {
                    std::uint64_t checksum = 0;
                    for (size_t i = 0; i < n; ++i)
                        checksum += static_cast<unsigned char *>(memset(destination.data(), 0xa5, size))[size - 1];
                    sink += checksum;
                },
                size, samples, reps);
            baseline_memcpy(destination.data(), source.data(), size);
            report(
                "memcmp_equal",
                [&](size_t n) {
                    std::uint64_t checksum = 0;
                    for (size_t i = 0; i < n; ++i)
                    {
                        checksum += baseline_memcmp(source.data(), destination.data(), size);
                        preserve_repeated_memory_observation();
                    }
                    sink += checksum;
                },
                [&](size_t n) {
                    std::uint64_t checksum = 0;
                    for (size_t i = 0; i < n; ++i)
                    {
                        checksum += memcmp(source.data(), destination.data(), size);
                        preserve_repeated_memory_observation();
                    }
                    sink += checksum;
                },
                size, samples, reps);
            const std::array<std::pair<size_t, const char *>, 3> positions{
                {{0, "early"}, {size / 2, "middle"}, {size - 1, "late"}}};
            for (const auto &[position, label] : positions)
            {
                destination[position] ^= 0x80;
                report(
                    label == std::string("early")    ? "memcmp_early_difference"
                    : label == std::string("middle") ? "memcmp_middle_difference"
                                                     : "memcmp_late_difference",
                    [&](size_t n) {
                        std::uint64_t checksum = 0;
                        for (size_t i = 0; i < n; ++i)
                        {
                            checksum += baseline_memcmp(source.data(), destination.data(), size);
                            preserve_repeated_memory_observation();
                        }
                        sink += checksum;
                    },
                    [&](size_t n) {
                        std::uint64_t checksum = 0;
                        for (size_t i = 0; i < n; ++i)
                        {
                            checksum += memcmp(source.data(), destination.data(), size);
                            preserve_repeated_memory_observation();
                        }
                        sink += checksum;
                    },
                    size, samples, reps);
                destination[position] ^= 0x80;
            }
        }
    }

    std::printf("zero-byte cases measure call/loop overhead; interpret as overhead, not copy throughput.\n");

    // Rotating data set is at least twice the detected LLC. Buffers are allocated
    // and touched before timing; each timed batch sweeps the complete data set.
    for (size_t size : {size_t{4096}, size_t{65536}, size_t{1048576}, size_t{2097152}})
    {
        const size_t reps = working_set / size;
        auto rotating_copy = [&](auto operation) {
            std::uint64_t checksum = 0;
            for (size_t i = 0; i < reps; ++i)
            {
                const size_t offset = i * size;
                checksum += static_cast<unsigned char *>(
                    operation(destination.data() + offset, source.data() + offset, size))[size - 1];
            }
            sink += checksum;
        };
        report(
            "memcpy_rotating_gt_llc", [&](size_t) { rotating_copy(baseline_memcpy); },
            [&](size_t) { rotating_copy(memcpy); }, size, samples, 1, working_set);

        for (bool backward : {false, true})
        {
            auto rotating_move = [&](auto operation) {
                std::uint64_t checksum = 0;
                for (size_t i = 0; i < reps; ++i)
                {
                    auto *base = destination.data() + i * size + 8;
                    auto *dst = base + (backward ? 0 : 1);
                    auto *src = base + (backward ? 1 : 0);
                    checksum += static_cast<unsigned char *>(operation(dst, src, size))[0];
                }
                sink += checksum;
            };
            report(
                backward ? "memmove_dest_before_source_rotating_gt_llc" : "memmove_dest_after_source_rotating_gt_llc",
                [&](size_t) { rotating_move(baseline_memmove); }, [&](size_t) { rotating_move(memmove); }, size,
                samples, 1, working_set);
        }

        auto rotating_set = [&](auto operation) {
            std::uint64_t checksum = 0;
            for (size_t i = 0; i < reps; ++i)
                checksum +=
                    static_cast<unsigned char *>(operation(destination.data() + i * size, 0xa5, size))[size - 1];
            sink += checksum;
        };
        report(
            "memset_rotating_gt_llc", [&](size_t) { rotating_set(baseline_memset); },
            [&](size_t) { rotating_set(memset); }, size, samples, 1, working_set);

        for (size_t position : {size_t{0}, size / 2, size - 1})
        {
            for (size_t i = 0; i < reps; ++i)
            {
                baseline_memcpy(destination.data() + i * size, source.data() + i * size, size);
                destination[i * size + position] ^= 0x80;
            }
            auto rotating_compare = [&](auto operation) {
                std::uint64_t checksum = 0;
                for (size_t i = 0; i < reps; ++i)
                    checksum += operation(source.data() + i * size, destination.data() + i * size, size);
                sink += checksum;
            };
            report(
                "memcmp_rotating_gt_llc", [&](size_t) { rotating_compare(baseline_memcmp); },
                [&](size_t) { rotating_compare(memcmp); }, size, samples, 1, working_set);
        }
    }
    std::printf("sink=%llu\n", static_cast<unsigned long long>(sink));
}
