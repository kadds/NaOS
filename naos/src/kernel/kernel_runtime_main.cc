#include "kernel/arch/arch.hpp"
#include "kernel/clock.hpp"
#include "kernel/common.hpp"
#include "kernel/cpu.hpp"
#include "kernel/dev/device.hpp"
#include "kernel/handle.hpp"
#include "kernel/io/io_manager.hpp"
#include "kernel/irq.hpp"
#include "kernel/kernel.hpp"
#include "kernel/log.hpp"
#include "kernel/mm/memory.hpp"
#include "kernel/smp.hpp"
#include "kernel/task.hpp"
#include "kernel/terminal.hpp"
#include "kernel/timer.hpp"

KLOG_MODULE(kernel);

namespace kernel
{
#if defined(NAOS_TEST_KASAN_MEMORY)
void run_kasan_memory_negative_test();
#endif

NoReturn void bsp_runtime_main()
{
    KLOG_INFO("BSP runtime main entry");
#if defined(NAOS_TEST_KASAN_MEMORY)
    run_kasan_memory_negative_test();
#endif
    cpu::init();
    irq::init();
    memory::listen_page_fault();

    arch::init2();
    timer::init();
    SMP::init();

    // Filesystem namespaces and boot archive parsing belong to userland
    // services. The kernel only keeps the MemoryObject/ELF loading path.
    term::init();
    io::init();
    dev::init();

    task::init();
    arch::init_drivers();
    KLOG_INFO("Bsp kernel main is running");
    arch::post_init();
    task::start_task_idle();
    KLOG_PANIC("Unreachable control flow in _kstart");
}

NoReturn void ap_runtime_main()
{
    cpu::init();
    irq::init();
    timer::init();
    SMP::init();
    task::init();
    task::start_task_idle();
    KLOG_PANIC("Unreachable control flow in _kstart");
}
} // namespace kernel
