#include <dlfcn.h>
#include <initializer_list>
#include <link.h>
#include <naos/syscall.h>
#include <stdio.h>
#include <string.h>
#include <time.h>

namespace
{
struct pages
{
    uintptr_t code;
    uintptr_t rodata;
    uintptr_t data;
};

int find_pages(dl_phdr_info *info, size_t, void *opaque)
{
    if (strcmp(info->dlpi_name, "libnaos_symbols.so"))
        return 0;
    auto &sample = *static_cast<pages *>(opaque);
    for (size_t i = 0; i < info->dlpi_phnum; ++i)
    {
        const auto &ph = info->dlpi_phdr[i];
        if (ph.p_type != PT_LOAD || !(ph.p_flags & PF_R))
            continue;
        auto first = (ph.p_vaddr + 4095) & ~uintptr_t(4095);
        auto end = ph.p_vaddr + ph.p_filesz;
        if (first + 4096 > end)
            continue;
        if (ph.p_flags & PF_W)
            sample.data = info->dlpi_addr + ((end - 4096) & ~uintptr_t(4095));
        else if (ph.p_flags & PF_X)
            sample.code = info->dlpi_addr + first;
        else if (first)
            sample.rodata = info->dlpi_addr + first;
    }
    for (size_t i = 0; i < info->dlpi_phnum; ++i)
    {
        const auto &ph = info->dlpi_phdr[i];
        if (ph.p_type != PT_GNU_RELRO)
            continue;
        auto start = info->dlpi_addr + ph.p_vaddr;
        if (sample.data < start + ph.p_memsz && start < sample.data + 4096)
            sample.data = 0;
    }
    return 1;
}

void observe(const pages &sample)
{
    // Fault in each selected page before the host freezes the VM.
    for (auto address : {sample.code, sample.rodata, sample.data})
        (void)*reinterpret_cast<volatile const unsigned char *>(address);
#ifdef NAOS_PERF
    constexpr uint64_t tag = 0x4e414f5350455246;
    constexpr char message[] = "dlopen smoke: perf pages ready\n";
#else
    constexpr uint64_t tag = 0x4e414f5342504621;
    constexpr char message[] = "dlopen smoke: bpf pages ready\n";
#endif
    _s_log(message);
    fputs(message, stdout);
    fflush(stdout);
    timespec start{}, now{};
    if (clock_gettime(CLOCK_MONOTONIC, &start))
        return;
    do
    {
        // Supply the three guest virtual addresses in registers to HMP.
        asm volatile("mov %1, %%r13; mov %2, %%r14; mov %3, %%r15; mov %0, %%r12;"
                     "mov $4096, %%ecx; 1: pause; dec %%ecx; jnz 1b; xor %%r12, %%r12"
                     :
                     : "r"(tag), "r"(sample.code), "r"(sample.rodata), "r"(sample.data)
                     : "r12", "r13", "r14", "r15", "rcx", "cc");
    } while (!clock_gettime(CLOCK_MONOTONIC, &now) && now.tv_sec - start.tv_sec < 3);
    _s_log("dlopen smoke: pages done\n");
    fputs("dlopen smoke: pages done\n", stdout);
    fflush(stdout);
}
} // namespace

extern "C" int __real_dlclose(void *);
extern "C" int __wrap_dlclose(void *handle)
{
    pages sample{};
    if (dl_iterate_phdr(find_pages, &sample) == 1 && sample.code && sample.rodata && sample.data)
        observe(sample);
    return __real_dlclose(handle);
}
