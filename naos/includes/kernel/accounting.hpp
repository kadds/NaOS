#pragma once

#include "kernel/cpu.hpp"
#include "kernel/static_key.hpp"

namespace task
{
struct thread_t;
}

namespace accounting
{

/// Select the CPU-time accounting path.  `full_enabled` installs the runtime
/// boundary accounting path; otherwise the assembly boundary call sites are
/// patched to NOPs so off/idle syscall and interrupt paths pay no overhead.
extern kernel::patch::static_key_false full_boundary_key;

void configure(bool full_enabled) noexcept;
[[gnu::always_inline]] inline NAOS_KASAN_NOSAN bool full_boundary_enabled() noexcept
{
    return kernel::patch::static_branch_unlikely(full_boundary_key);
}

/// Initialize the current CPU's state machine once its clock is selected.
void init_cpu() noexcept;

/// Tick-mode accounting: credit `now_ns - stamp` to the previous state minus
/// completed IRQ time, then move to `new_state`.
void account_tick(cpu::cpu_data_t &owner, cpu::account_state new_state, u64 now_ns) noexcept;

using thread_switch_fn = void (*)(const task::thread_t *next) noexcept;
/// Startup-selected thread switch accounting hook.  In off/idle modes this is
/// a no-op function pointer; in full mode it performs the boundary transition.
extern thread_switch_fn thread_switch_hook;
void on_thread_switch_full(const task::thread_t *next) noexcept;

u64 thread_user_time_us(const task::thread_t *thread) noexcept;
u64 thread_sys_time_us(const task::thread_t *thread) noexcept;

struct cpu_time_snapshot
{
    u64 user_ns = 0;
    u64 kernel_ns = 0;
    u64 irq_ns = 0;
    u64 idle_ns = 0;
    bool valid = false;
};

cpu_time_snapshot snapshot_cpu_time(const cpu::cpu_data_t &owner) noexcept;

} // namespace accounting

ExportC void naos_account_syscall_enter();
ExportC void naos_account_syscall_exit();
ExportC void naos_account_irq_enter();
ExportC void naos_account_irq_exit();
ExportC void naos_account_exception_enter();
ExportC void naos_account_exception_exit();
