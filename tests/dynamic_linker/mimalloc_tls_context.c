#define _GNU_SOURCE

#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/mman.h>

extern char __naos_tls_start[];
extern char __naos_tls_file_end[];
extern char __naos_tls_memory_end[];
extern __thread void *_mi_heap_default __attribute__((visibility("hidden")));

extern uintptr_t invoke_with_tp(void *tp, uintptr_t (*callback)(uintptr_t), uintptr_t argument);

static uintptr_t set_heap_default(uintptr_t value)
{
    _mi_heap_default = (void *)value;
    return (uintptr_t)_mi_heap_default;
}

static uintptr_t get_heap_default(uintptr_t unused)
{
    (void)unused;
    return (uintptr_t)_mi_heap_default;
}

static void *make_tp(void)
{
    const uintptr_t tls_start = (uintptr_t)__naos_tls_start;
    const size_t file_size = (size_t)((uintptr_t)__naos_tls_file_end - tls_start);
    const size_t memory_size = (size_t)((uintptr_t)__naos_tls_memory_end - tls_start);
    const size_t alignment = 8;
    const size_t aligned_size = (memory_size + alignment - 1) & ~(alignment - 1);
    const size_t allocation_size = aligned_size + sizeof(void *);
    char *block = mmap(NULL, allocation_size, PROT_READ | PROT_WRITE,
                       MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (block == MAP_FAILED)
        return NULL;

    memcpy(block, __naos_tls_start, file_size);
    memset(block + file_size, 0, allocation_size - file_size);
    void *tp = block + aligned_size;
    *(void **)tp = tp;
    return tp;
}

int main(void)
{
    void *loader_tp = make_tp();
    void *app_tp = make_tp();
    if (loader_tp == NULL || app_tp == NULL)
    {
        fputs("mimalloc TLS probe: mmap failed\n", stderr);
        return 1;
    }

    const uintptr_t loader_value = UINT64_C(0x1111222233334444);
    const uintptr_t app_value = UINT64_C(0xaaaabbbbccccdddd);
    if (invoke_with_tp(loader_tp, set_heap_default, loader_value) != loader_value ||
        invoke_with_tp(app_tp, set_heap_default, app_value) != app_value ||
        invoke_with_tp(loader_tp, get_heap_default, 0) != loader_value ||
        invoke_with_tp(app_tp, get_heap_default, 0) != app_value)
    {
        fputs("mimalloc TLS contexts were not isolated\n", stderr);
        return 1;
    }

    puts("pinned mimalloc TLS-symbol isolation: PASS");
    return 0;
}
