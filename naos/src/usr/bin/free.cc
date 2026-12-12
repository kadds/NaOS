#include <naos/service_directory.hpp>
#include <naos/syscall.h>
#include <naos/system_status.h>

#include <cerrno>
#include <cstdint>
#include <cstdio>
#include <cstring>
#include <memory>
#include <stdlib.h>

[[gnu::weak]] void *__dso_handle;

#ifdef __GNUC__
extern char __executable_start[];
[[gnu::weak]] void *__ehdr_start = __executable_start;
#endif

namespace
{
enum class unit_mode
{
    bytes,
    kibibytes,
    mebibytes,
    gibibytes,
    human,
};

struct options
{
    unit_mode unit = unit_mode::kibibytes;
    bool wide = false;
    bool all = false;
    bool total = false;
};

uint64_t pages_to_bytes(uint64_t pages, uint64_t page_size)
{
    if (page_size != 0 && pages > UINT64_MAX / page_size)
        return UINT64_MAX;
    return pages * page_size;
}

void format_amount(char *buffer, size_t size, uint64_t bytes, unit_mode mode)
{
    if (mode != unit_mode::human)
    {
        uint64_t divisor = 1;
        switch (mode)
        {
            case unit_mode::bytes:
                break;
            case unit_mode::kibibytes:
                divisor = 1ull << 10;
                break;
            case unit_mode::mebibytes:
                divisor = 1ull << 20;
                break;
            case unit_mode::gibibytes:
                divisor = 1ull << 30;
                break;
            case unit_mode::human:
                break;
        }
        std::snprintf(buffer, size, "%llu", static_cast<unsigned long long>(bytes / divisor));
        return;
    }

    static constexpr const char *suffixes[] = {"B", "KiB", "MiB", "GiB", "TiB", "PiB", "EiB"};
    uint64_t unit = 1;
    size_t suffix = 0;
    while (suffix + 1 < sizeof(suffixes) / sizeof(suffixes[0]) && bytes >= unit * 1024 && unit <= UINT64_MAX / 1024)
    {
        unit *= 1024;
        ++suffix;
    }
    if (unit == 1)
    {
        std::snprintf(buffer, size, "%llu%s", static_cast<unsigned long long>(bytes), suffixes[suffix]);
        return;
    }
    const uint64_t whole = bytes / unit;
    const uint64_t decimal = (bytes % unit) * 10 / unit;
    std::snprintf(buffer, size, "%llu.%llu%s", static_cast<unsigned long long>(whole),
                  static_cast<unsigned long long>(decimal), suffixes[suffix]);
}

const char *unit_label(unit_mode mode)
{
    switch (mode)
    {
        case unit_mode::bytes:
            return "bytes";
        case unit_mode::kibibytes:
            return "KiB";
        case unit_mode::mebibytes:
            return "MiB";
        case unit_mode::gibibytes:
            return "GiB";
        case unit_mode::human:
            return "human-readable";
    }
    return "KiB";
}

void usage(const char *name)
{
    std::printf("Usage: %s [-b|-k|-m|-g|-h] [-w] [-a] [-t]\n", name);
    std::printf("  -b, --bytes       show values in bytes\n");
    std::printf("  -k, --kibi        show values in KiB (default)\n");
    std::printf("  -m, --mebi        show values in MiB\n");
    std::printf("  -g, --gibi        show values in GiB\n");
    std::printf("  -h, --human       scale values with B/KiB/MiB/GiB suffixes\n");
    std::printf("  -w, --wide        include shared, cache, and available columns\n");
    std::printf("  -a, --all         include allocator and VM diagnostics\n");
    std::printf("  -t, --total       include a total row\n");
    std::printf("      --help        show this help\n");
}

int parse_options(int argc, char **argv, options &result)
{
    for (int index = 1; index < argc; ++index)
    {
        const char *argument = argv[index];
        if (std::strcmp(argument, "--help") == 0)
            return 1;
        if (std::strcmp(argument, "--bytes") == 0)
        {
            result.unit = unit_mode::bytes;
            continue;
        }
        if (std::strcmp(argument, "--kibi") == 0)
        {
            result.unit = unit_mode::kibibytes;
            continue;
        }
        if (std::strcmp(argument, "--mebi") == 0)
        {
            result.unit = unit_mode::mebibytes;
            continue;
        }
        if (std::strcmp(argument, "--gibi") == 0)
        {
            result.unit = unit_mode::gibibytes;
            continue;
        }
        if (std::strcmp(argument, "--human") == 0)
        {
            result.unit = unit_mode::human;
            continue;
        }
        if (std::strcmp(argument, "--wide") == 0)
        {
            result.wide = true;
            continue;
        }
        if (std::strcmp(argument, "--all") == 0)
        {
            result.all = true;
            result.wide = true;
            continue;
        }
        if (std::strcmp(argument, "--total") == 0)
        {
            result.total = true;
            continue;
        }
        if (argument[0] != '-' || argument[1] == '\0')
            return -1;

        for (const char *option = argument + 1; *option != '\0'; ++option)
        {
            switch (*option)
            {
                case 'b':
                    result.unit = unit_mode::bytes;
                    break;
                case 'k':
                    result.unit = unit_mode::kibibytes;
                    break;
                case 'm':
                    result.unit = unit_mode::mebibytes;
                    break;
                case 'g':
                    result.unit = unit_mode::gibibytes;
                    break;
                case 'h':
                    result.unit = unit_mode::human;
                    break;
                case 'w':
                    result.wide = true;
                    break;
                case 'a':
                    result.all = true;
                    result.wide = true;
                    break;
                case 't':
                    result.total = true;
                    break;
                default:
                    return -1;
            }
        }
    }
    return 0;
}

void format_pages(char *buffer, size_t size, uint64_t pages, uint64_t page_size, unit_mode mode)
{
    format_amount(buffer, size, pages_to_bytes(pages, page_size), mode);
}

void print_memory_row(const char *label, const char *columns[], size_t count)
{
    std::printf("%-8s", label);
    for (size_t index = 0; index < count; ++index)
        std::printf(" %14s", columns[index]);
    std::printf("\n");
}

void print_diagnostics(const na_system_status_t &status, const options &selected)
{
    if ((status.flags & NA_SYSTEM_STATUS_FLAG_HAS_KERNEL_PAGE_ESTIMATE) != 0)
    {
        char kernel_kib[32];
        format_pages(kernel_kib, sizeof(kernel_kib), status.kernel_pages, status.page_size, unit_mode::kibibytes);
        std::printf("Kernel pages (estimate): %s KiB\n", kernel_kib);
    }

    if ((status.flags & NA_SYSTEM_STATUS_FLAG_HAS_PHYSICAL_PAGE_CATEGORIES) != 0)
    {
        char heap[32], stack[32], tables[32], anonymous[32], shared[32], other[32];
        format_pages(heap, sizeof(heap), status.kernel_heap_pages, status.page_size, selected.unit);
        format_pages(stack, sizeof(stack), status.kernel_stack_owned_pages, status.page_size, selected.unit);
        format_pages(tables, sizeof(tables), status.page_table_pages, status.page_size, selected.unit);
        format_pages(anonymous, sizeof(anonymous), status.user_anonymous_owned_pages, status.page_size, selected.unit);
        format_pages(shared, sizeof(shared), status.shared_memory_owned_pages, status.page_size, selected.unit);
        format_pages(other, sizeof(other), status.kernel_other_pages, status.page_size, selected.unit);
        std::printf("Buddy-owned pages (%s): heap=%s stack=%s page-tables=%s user-anon=%s shared=%s other=%s\n",
                    unit_label(selected.unit), heap, stack, tables, anonymous, shared, other);
    }
    else if (selected.all)
        std::printf("Buddy-owned page categories: unavailable for this snapshot\n");

    if ((status.flags & NA_SYSTEM_STATUS_FLAG_HAS_BUDDY_STATS) != 0)
    {
        std::printf("Buddy allocator: requests=%llu failures=%llu requested=%llu pages\n",
                    static_cast<unsigned long long>(status.allocation_requests),
                    static_cast<unsigned long long>(status.allocation_failures),
                    static_cast<unsigned long long>(status.requested_pages));
        std::printf(" order  free blocks  allocations  frees\n");
        for (uint64_t order = 0; order <= status.buddy_max_order && order < NA_SYSTEM_BUDDY_ORDER_COUNT; ++order)
            std::printf(" %5llu %12llu %12llu %8llu\n", static_cast<unsigned long long>(order),
                        static_cast<unsigned long long>(status.buddy_free_blocks[order]),
                        static_cast<unsigned long long>(status.buddy_allocations[order]),
                        static_cast<unsigned long long>(status.buddy_frees[order]));
    }

    if ((status.flags & NA_SYSTEM_STATUS_FLAG_HAS_VM_COUNTERS) != 0)
    {
        char stack_kib[32];
        format_pages(stack_kib, sizeof(stack_kib), status.kernel_stack_pages, status.page_size, unit_mode::kibibytes);
        std::printf("VM: COW faults=%llu TLB shootdowns=%llu remote CPUs=%llu DMA mappings=%llu kernel stacks=%s KiB\n",
                    static_cast<unsigned long long>(status.cow_faults),
                    static_cast<unsigned long long>(status.tlb_shootdowns),
                    static_cast<unsigned long long>(status.tlb_shootdown_cpus),
                    static_cast<unsigned long long>(status.dma_mapped_pages), stack_kib);
    }

    if ((status.flags & NA_SYSTEM_STATUS_FLAG_HAS_DMA_PINNED_PAGES) != 0)
        std::printf("DMA unique pinned frames: %llu\n",
                    static_cast<unsigned long long>(status.dma_unique_pinned_pages));

    if ((status.flags & NA_SYSTEM_STATUS_FLAG_HAS_ALLOCATION_FAILURE_ORDERS) != 0)
    {
        std::printf("Allocation failures by requested order:");
        for (uint64_t order = 0; order < NA_SYSTEM_BUDDY_FAILURE_ORDER_COUNT; ++order)
        {
            char label[8];
            if (order == NA_SYSTEM_BUDDY_ORDER_COUNT)
                std::snprintf(label, sizeof(label), "12+");
            else
                std::snprintf(label, sizeof(label), "%llu", static_cast<unsigned long long>(order));
            std::printf(" %s:%llu", label, static_cast<unsigned long long>(status.allocation_failures_by_order[order]));
        }
        std::printf("\n");
    }

    if ((status.flags & NA_SYSTEM_STATUS_FLAG_HAS_SLAB_STATS) != 0)
    {
        std::printf("Slab caches: name object-size active/total empty allocations frees failures per-cpu-cache\n");
        for (uint64_t index = 0; index < status.slab_cache_count && index < NA_SYSTEM_SLAB_CACHE_CAPACITY; ++index)
        {
            const auto &cache = status.slab_caches[index];
            char failures[24];
            if ((cache.validity & NA_SLAB_STATUS_VALIDITY_HAS_ALLOCATION_FAILURES) != 0)
                std::snprintf(failures, sizeof(failures), "%llu",
                              static_cast<unsigned long long>(cache.allocation_failures));
            else
                std::snprintf(failures, sizeof(failures), "?");
            char per_cpu_cache[24];
            if ((cache.validity & NA_SLAB_STATUS_VALIDITY_HAS_PER_CPU_CACHE_OCCUPANCY) != 0)
                std::snprintf(per_cpu_cache, sizeof(per_cpu_cache), "%llu",
                              static_cast<unsigned long long>(cache.per_cpu_cache_objects));
            else
                std::snprintf(per_cpu_cache, sizeof(per_cpu_cache), "?");
            std::printf(" %-24s %11llu %llu/%llu %5llu %10llu %10llu %10s %14s\n", cache.name,
                        static_cast<unsigned long long>(cache.object_size),
                        static_cast<unsigned long long>(cache.active_objects),
                        static_cast<unsigned long long>(cache.total_objects),
                        static_cast<unsigned long long>(cache.empty_slabs),
                        static_cast<unsigned long long>(cache.allocations),
                        static_cast<unsigned long long>(cache.frees), failures, per_cpu_cache);
        }
    }

    if (selected.all)
        std::printf(
            "Counters: processes=%llu threads=%llu VMAs=%llu page-faults=%llu IPC-calls=%llu\n",
            static_cast<unsigned long long>(status.process_count), static_cast<unsigned long long>(status.thread_count),
            static_cast<unsigned long long>(status.vma_count), static_cast<unsigned long long>(status.page_faults),
            static_cast<unsigned long long>(status.ipc_calls));
}

int fail(const char *operation, int error)
{
    std::fprintf(stderr, "free: %s failed (error %d)\n", operation, error);
    return 1;
}
} // namespace

int main(int argc, char **argv)
{
    options selected;
    const int parse_result = parse_options(argc, argv, selected);
    if (parse_result > 0)
    {
        usage(argc > 0 ? argv[0] : "free");
        return 0;
    }
    if (parse_result < 0)
    {
        usage(argc > 0 ? argv[0] : "free");
        return 2;
    }

    na_handle_t handle = NA_HANDLE_INVALID;
    int error = naos_system_status_open(&handle);
    if (error != 0)
        return fail("open system status", error);

    std::unique_ptr<na_system_status_t, decltype(&free)> status_storage(
        static_cast<na_system_status_t *>(calloc(1, sizeof(na_system_status_t))), &free);
    if (!status_storage)
    {
        (void)naos_handle_close(handle);
        return fail("allocate system status", ENOMEM);
    }
    auto &status = *status_storage;
    status.struct_size = sizeof(status);
    status.version = NA_SYSTEM_STATUS_API_VERSION;
    error = naos_system_status_get(handle, &status);
    (void)naos_handle_close(handle);
    if (error != 0)
        return fail("read system status", error);
    if (status.page_size == 0)
        return fail("read page size", EINVAL);

    const uint64_t total_pages = status.usable_pages;
    const uint64_t free_pages = status.free_pages;
    const uint64_t cache_pages =
        (status.flags & NA_SYSTEM_STATUS_FLAG_HAS_PAGE_CACHE) != 0 ? status.file_cache_pages : 0;
    const uint64_t non_free_pages = total_pages > free_pages ? total_pages - free_pages : 0;
    const uint64_t used_pages = non_free_pages > cache_pages ? non_free_pages - cache_pages : 0;

    char total[32], used[32], free[32], shared[32], cache[32], available[32];
    format_pages(total, sizeof(total), total_pages, status.page_size, selected.unit);
    format_pages(used, sizeof(used), used_pages, status.page_size, selected.unit);
    format_pages(free, sizeof(free), free_pages, status.page_size, selected.unit);
    format_pages(shared, sizeof(shared), status.shared_pages, status.page_size, selected.unit);
    if ((status.flags & NA_SYSTEM_STATUS_FLAG_HAS_PAGE_CACHE) != 0)
        format_pages(cache, sizeof(cache), cache_pages, status.page_size, selected.unit);
    else
        std::snprintf(cache, sizeof(cache), "n/a");
    format_pages(available, sizeof(available), status.available_pages, status.page_size, selected.unit);

    std::printf("Memory: %s\n", unit_label(selected.unit));
    std::printf("             total           used           free");
    if (selected.wide)
        std::printf("         shared           cache      available");
    std::printf("\n");
    if (selected.wide)
    {
        const char *columns[] = {total, used, free, shared, cache, available};
        print_memory_row("Mem:", columns, sizeof(columns) / sizeof(columns[0]));
    }
    else
    {
        const char *columns[] = {total, used, free};
        print_memory_row("Mem:", columns, sizeof(columns) / sizeof(columns[0]));
    }

    if ((status.flags & NA_SYSTEM_STATUS_FLAG_HAS_SWAP) != 0)
    {
        char swap_total[32], swap_used[32], swap_free[32];
        format_pages(swap_total, sizeof(swap_total), status.swap_total_pages, status.page_size, selected.unit);
        format_pages(swap_used, sizeof(swap_used), status.swap_used_pages, status.page_size, selected.unit);
        format_pages(swap_free, sizeof(swap_free), status.swap_free_pages, status.page_size, selected.unit);
        const char *columns[] = {swap_total, swap_used, swap_free};
        print_memory_row("Swap:", columns, sizeof(columns) / sizeof(columns[0]));
    }
    else
        std::printf("Swap: not supported\n");

    if (selected.total)
        std::printf("Total: %s\n", total);
    if (selected.all)
        print_diagnostics(status, selected);
    return 0;
}
