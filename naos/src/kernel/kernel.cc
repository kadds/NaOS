#include "kernel/kernel.hpp"
#include "kernel/arch/arch.hpp"
#include "kernel/arch/cpu.hpp"
#include "kernel/arch/klib.hpp"
#include "kernel/arch/paging.hpp"
#include "kernel/common.hpp"
#include "kernel/log.hpp"
#include "kernel/mm/kasan.hpp"

KLOG_MODULE(kernel);
kernel_start_args *kernel_args;

u64 build_version_timestamp = BUILD_VERSION_TS;

NoReturn __attribute__((noinline)) void kstart_bsp(kernel_start_args *args)
{
    auto *bss_begin = const_cast<char *>(__kernel_bss_vma_start);
    const u64 bss_size = reinterpret_cast<u64>(__kernel_bss_vma_end) - reinterpret_cast<u64>(bss_begin);
    u64 *bss_words = reinterpret_cast<u64 *>(bss_begin);
    u64 word_count = bss_size / sizeof(u64);
    __asm__ __volatile__("rep stosq" : "+D"(bss_words), "+c"(word_count) : "a"(u64{0}) : "memory");
    auto *bss_tail = reinterpret_cast<u8 *>(bss_words);
    for (u64 tail = 0; tail < (bss_size & (sizeof(u64) - 1)); ++tail)
        bss_tail[tail] = 0;
    kernel_args = args;
#if !defined(NAOS_KASAN_SHADOW)
    static_init();
#endif
    log::early_init();

    arch::early_init(args);

    KLOG_INFO("Build version {}", build_version_timestamp);

    arch::init(args);
    kernel::bsp_runtime_main();
}

NoReturn __attribute__((noinline)) void kstart_ap()
{
    arch::early_init(nullptr);

    arch::init(nullptr);
    kernel::ap_runtime_main();
}

// APs enter with temporary page tables that do not map KASAN shadow. Keep this
// dispatch shim out of sanitizer instrumentation until init_ap() loads the
// complete kernel page tables; the called BSP/AP entries own their own frames.
ExportC NoReturn NAOS_KASAN_NOSAN __attribute__((noinline)) void _kstart(kernel_start_args *args)
{
    if (args == 0) // ap
    {
        // APs arrive here on temporary page tables without KASAN shadow. Load
        // the initialized kernel page tables before entering instrumented C++.
        arch::paging::init_ap();
        // The AP has no GS base yet. KASAN callbacks run as soon as kstart_ap
        // is entered, so point GS at a safe slot until arch::init assigns its
        // real per-CPU state.
        arch::cpu::activate_current_data_bootstrap(0);
        kstart_ap();
    }
    else
    {
        kstart_bsp(args);
    }
}
