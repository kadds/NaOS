#include "kernel/arch/arch.hpp"
#include "kernel/arch/klib.hpp"
#include "kernel/common.hpp"
#include "kernel/kernel.hpp"

ExportC Unpaged_Text_Section void bss_init(void *start, void *end)
{
    u64 s = reinterpret_cast<u64>(start);
    u64 e = reinterpret_cast<u64>(end);
    if (unlikely(s > e))
        return;

    const u64 block_size = sizeof(u64);
    u64 num = (e - s) / block_size;
    u64 rest = (e - s) % block_size;

    u64 *data = reinterpret_cast<u64 *>(start);
    while (num--)
        *data++ = 0;
    char *p = reinterpret_cast<char *>(data);
    while (rest--)
        *p++ = 0;
}

ExportC Unpaged_Text_Section void _init_unpaged(const kernel_start_args *args)
{
    if (args != nullptr)
        bss_init(const_cast<char *>(_bss_unpaged_start), const_cast<char *>(_bss_unpaged_end));
    arch::temp_init(args);
}
