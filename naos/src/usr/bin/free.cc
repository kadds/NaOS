#include <naos/service_directory.hpp>
#include <naos/syscall.h>
#include <naos/system_status.h>

#include <cerrno>
#include <cstdint>
#include <cstdio>

namespace
{
uint64_t pages_to_kib(uint64_t pages, uint64_t page_size)
{
    if (page_size % 1024 == 0)
    {
        const uint64_t kib_per_page = page_size / 1024;
        if (kib_per_page != 0 && pages > UINT64_MAX / kib_per_page)
            return UINT64_MAX;
        return pages * kib_per_page;
    }
    if (page_size != 0 && pages > UINT64_MAX / page_size)
        return UINT64_MAX;
    return pages * page_size / 1024;
}

int fail(const char *operation, int error)
{
    std::fprintf(stderr, "free: %s failed (error %d)\n", operation, error);
    return 1;
}
} // namespace

int free_command(int, char **)
{
    na_handle_t handle = NA_HANDLE_INVALID;
    int error = naos_system_status_open(&handle);
    if (error != 0)
        return fail("open system status", error);

    na_system_status_t status = {
        .struct_size = sizeof(status),
        .version = NA_SYSTEM_STATUS_API_VERSION,
    };
    error = naos_system_status_get(handle, &status);
    (void)naos_handle_close(handle);
    if (error != 0)
        return fail("read system status", error);
    if (status.page_size == 0)
        return fail("read page size", EINVAL);

    const uint64_t total = status.usable_pages;
    const uint64_t free_pages = status.free_pages;
    const uint64_t cache_pages = status.file_cache_pages + status.reclaimable_pages;
    const uint64_t used_pages = total > free_pages + cache_pages ? total - free_pages - cache_pages : 0;

    std::printf("              total         used         free       shared  buff/cache    available\n");
    std::printf("Mem:   %12llu%12llu%12llu%12llu%12llu%12llu\n",
                static_cast<unsigned long long>(pages_to_kib(total, status.page_size)),
                static_cast<unsigned long long>(pages_to_kib(used_pages, status.page_size)),
                static_cast<unsigned long long>(pages_to_kib(free_pages, status.page_size)),
                static_cast<unsigned long long>(pages_to_kib(status.shared_pages, status.page_size)),
                static_cast<unsigned long long>(pages_to_kib(cache_pages, status.page_size)),
                static_cast<unsigned long long>(pages_to_kib(status.available_pages, status.page_size)));
    std::printf("Swap:  %12llu%12llu%12llu\n",
                static_cast<unsigned long long>(pages_to_kib(status.swap_total_pages, status.page_size)),
                static_cast<unsigned long long>(pages_to_kib(status.swap_used_pages, status.page_size)),
                static_cast<unsigned long long>(pages_to_kib(status.swap_free_pages, status.page_size)));
    return 0;
}
