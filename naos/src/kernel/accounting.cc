#include "kernel/accounting.hpp"

#include "kernel/arch/cpu.hpp"
#include "kernel/arch/klib.hpp"
#include "kernel/arch/tsc.hpp"
#include "kernel/log.hpp"
#include "kernel/mm/kasan.hpp"
#include "kernel/patch.hpp"
#include "kernel/task.hpp"
#include "kernel/time/event_clock.hpp"

KLOG_MODULE(kernel);

namespace
{
template <typename Atomic> void increment_saturated(Atomic &counter) noexcept
{
    auto old = counter.load(std::memory_order_relaxed);
    while (old != static_cast<u64>(-1) &&
           !counter.compare_exchange_weak(old, old + 1, std::memory_order_relaxed, std::memory_order_relaxed))
    {
    }
}

/// Per-CPU accounting buckets have a single writer (the local CPU). Plain
/// relaxed load/store avoids a locked read-modify-write on syscall and IRQ
/// boundaries while keeping metadata reads tear-free on x86-64.
template <typename Atomic> NAOS_KASAN_NOSAN void add_single_writer(Atomic &counter, u64 delta) noexcept
{
    if (delta == 0)
        return;
    const u64 old = counter.load(std::memory_order_relaxed);
    counter.store(old > static_cast<u64>(-1) - delta ? static_cast<u64>(-1) : old + delta, std::memory_order_relaxed);
}

u64 add_saturated(u64 lhs, u64 rhs) noexcept
{
    if (rhs > static_cast<u64>(-1) - lhs)
        return static_cast<u64>(-1);
    return lhs + rhs;
}

NAOS_KASAN_NOSAN void add_cycle_bucket(cpu::cpu_metrics_t &metrics, cpu::account_state state, u64 cycles) noexcept
{
    if (cycles == 0)
        return;
    auto *bucket = &metrics.idle_cycles;
    switch (state)
    {
        case cpu::account_state::idle:
            bucket = &metrics.idle_cycles;
            break;
        case cpu::account_state::user:
            bucket = &metrics.user_cycles;
            break;
        case cpu::account_state::kernel:
            bucket = &metrics.kernel_cycles;
            break;
        case cpu::account_state::irq:
            bucket = &metrics.irq_cycles;
            break;
    }
    add_single_writer(*bucket, cycles);
}

void add_ns_bucket(cpu::cpu_metrics_t &metrics, cpu::account_state state, u64 ns) noexcept
{
    if (ns == 0)
        return;
    auto *bucket = &metrics.idle_time_ns;
    switch (state)
    {
        case cpu::account_state::idle:
            bucket = &metrics.idle_time_ns;
            break;
        case cpu::account_state::user:
            bucket = &metrics.user_time_ns;
            break;
        case cpu::account_state::kernel:
            bucket = &metrics.kernel_time_ns;
            break;
        case cpu::account_state::irq:
            bucket = &metrics.irq_time_ns;
            break;
    }
    bucket->fetch_add(ns, std::memory_order_relaxed);
}

void on_thread_switch_noop(const task::thread_t *) noexcept {}

NAOS_KASAN_NOSAN void full_transition(cpu::cpu_data_t &owner, cpu::account_state new_state, u64 now_cycles) noexcept
{
    auto &acct = owner.edit_accounting();
    auto &metrics = owner.edit_metrics();
    const auto old_state = acct.get_state();
    const u64 previous = acct.get_stamp();
    u64 timestamp = now_cycles;
    if (previous != 0)
    {
        if (timestamp < previous)
            timestamp = previous;
        const u64 delta = timestamp - previous;
        if (delta != 0)
        {
            add_cycle_bucket(metrics, old_state, delta);
            add_single_writer(metrics.accounted_cycle_intervals, 1);
            if (old_state == cpu::account_state::user || old_state == cpu::account_state::kernel)
            {
                auto *thread = owner.get_task();
                if (thread != nullptr && thread->process != nullptr &&
                    (thread->process->attributes.load(std::memory_order_relaxed) &
                     task::process_attributes::userspace) != 0)
                {
                    if (old_state == cpu::account_state::user)
                        add_single_writer(thread->user_cycles, delta);
                    else
                        add_single_writer(thread->sys_cycles, delta);
                }
            }
        }
    }
    acct.set_state(new_state);
    acct.set_stamp(timestamp);
    add_single_writer(metrics.acct_boundary_events, 1);
}

u64 pending_thread_cycles(const task::thread_t *thread, cpu::account_state wanted) noexcept
{
    if (thread == nullptr || !::cpu::has_init())
        return 0;
    const u32 cpu_id = thread->cpuid.load(std::memory_order_relaxed);
    auto *owner = ::cpu::get_if_initialized(cpu_id);
    if (owner == nullptr || owner->get_task() != thread)
        return 0;
    const auto &acct = owner->get_accounting();
    if (acct.get_state() != wanted)
        return 0;
    const u64 stamp = acct.get_stamp();
    const u64 now = read_tsc_raw();
    return now > stamp ? now - stamp : 0;
}

void patch_site(char *begin, char *end, bool keep_call) noexcept
{
    const ptrdiff_t length = end - begin;
    if (length != 5)
        KLOG_PANIC("accounting patch site has unexpected size {}", static_cast<u64>(length));
    if (keep_call)
        return;
#if NAOS_KERNEL_CODE_PATCHING_ENABLED
    constexpr u8 nop[5] = {0x0f, 0x1f, 0x44, 0x00, 0x00};
    arch::patch::text_poke(begin, nop, sizeof(nop));
#endif
}
} // namespace

extern "C" char naos_account_syscall_enter_site[];
extern "C" char naos_account_syscall_enter_site_end[];
extern "C" char naos_account_syscall_exit_site[];
extern "C" char naos_account_syscall_exit_site_end[];
extern "C" char naos_account_irq_enter_site[];
extern "C" char naos_account_irq_enter_site_end[];
extern "C" char naos_account_irq_exit_site[];
extern "C" char naos_account_irq_exit_site_end[];
extern "C" char naos_account_exception_enter_site[];
extern "C" char naos_account_exception_enter_site_end[];
extern "C" char naos_account_exception_exit_site[];
extern "C" char naos_account_exception_exit_site_end[];

namespace accounting
{

DEFINE_STATIC_KEY_FALSE(full_boundary_key);

thread_switch_fn thread_switch_hook = &on_thread_switch_noop;

void configure(bool full_enabled) noexcept
{
    patch_site(naos_account_syscall_enter_site, naos_account_syscall_enter_site_end, full_enabled);
    patch_site(naos_account_syscall_exit_site, naos_account_syscall_exit_site_end, full_enabled);
    patch_site(naos_account_irq_enter_site, naos_account_irq_enter_site_end, full_enabled);
    patch_site(naos_account_irq_exit_site, naos_account_irq_exit_site_end, full_enabled);
    patch_site(naos_account_exception_enter_site, naos_account_exception_enter_site_end, full_enabled);
    patch_site(naos_account_exception_exit_site, naos_account_exception_exit_site_end, full_enabled);
#if NAOS_KERNEL_CODE_PATCHING_ENABLED
    if (!full_enabled)
        arch::patch::serialize_pipeline();
#endif
    thread_switch_hook = full_enabled ? &on_thread_switch_full : &on_thread_switch_noop;
    if (full_enabled)
        kernel::patch::static_key_enable(full_boundary_key);
}

void init_cpu() noexcept
{
    auto &owner = ::cpu::current();
    auto &acct = owner.edit_accounting();
    acct.set_state(cpu::account_state::idle);
    acct.irq_depth = 0;
    acct.exception_depth = 0;
    if (full_boundary_key.enabled())
    {
        acct.set_stamp(read_tsc_raw());
    }
    else
    {
        auto *clock = owner.get_event_clock();
        acct.set_stamp(clock == nullptr ? 0 : clock->now_ns());
    }
}

void account_tick(cpu::cpu_data_t &owner, cpu::account_state new_state, u64 now_ns) noexcept
{
    if (full_boundary_enabled())
        return;
    auto &acct = owner.edit_accounting();
    auto &metrics = owner.edit_metrics();
    const u64 previous = acct.get_stamp();
    const auto old_state = acct.get_state();
    if (previous == 0)
    {
        acct.set_stamp(now_ns);
        acct.set_state(new_state);
        return;
    }
    if (now_ns <= previous)
    {
        acct.set_state(new_state);
        return;
    }
    const u64 delta = now_ns - previous;
    u64 irq_ns = metrics.pending_irq_time_ns.exchange(0, std::memory_order_relaxed);
    if (irq_ns > delta)
        irq_ns = delta;
    const u64 non_irq_ns = delta - irq_ns;
    if (old_state == cpu::account_state::irq)
    {
        add_ns_bucket(metrics, cpu::account_state::irq, non_irq_ns);
    }
    else
    {
        add_ns_bucket(metrics, old_state, non_irq_ns);
    }
    add_ns_bucket(metrics, cpu::account_state::irq, irq_ns);
    increment_saturated(metrics.accounted_time_intervals);
    acct.set_stamp(now_ns);
    acct.set_state(new_state);
}

void on_thread_switch_full(const task::thread_t *next) noexcept
{
    if (!full_boundary_enabled() || !::cpu::current_is_initialized())
        return;
    auto &owner = ::cpu::current();
    cpu::account_state next_state = cpu::account_state::kernel;
    if (next != nullptr && next == owner.get_idle_task())
    {
        next_state = cpu::account_state::idle;
    }
    else if (next != nullptr && next->process != nullptr &&
             (next->process->attributes.load(std::memory_order_relaxed) & task::process_attributes::userspace) != 0 &&
             !next->in_syscall.load(std::memory_order_relaxed))
    {
        next_state = cpu::account_state::user;
    }
    full_transition(owner, next_state, read_tsc_raw());
}

u64 thread_user_time_us(const task::thread_t *thread) noexcept
{
    if (thread == nullptr)
        return 0;
    if (!full_boundary_enabled())
        return thread->statistics.user_time;
    u64 cycles = thread->user_cycles.load(std::memory_order_relaxed);
    cycles = add_saturated(cycles, pending_thread_cycles(thread, cpu::account_state::user));
    return arch::TSC::cycles_to_ns(cycles) / timeclock::nanoseconds_per_microsecond;
}

u64 thread_sys_time_us(const task::thread_t *thread) noexcept
{
    if (thread == nullptr)
        return 0;
    if (!full_boundary_enabled())
        return thread->statistics.sys_time;
    u64 cycles = thread->sys_cycles.load(std::memory_order_relaxed);
    cycles = add_saturated(cycles, pending_thread_cycles(thread, cpu::account_state::kernel));
    return arch::TSC::cycles_to_ns(cycles) / timeclock::nanoseconds_per_microsecond;
}

cpu_time_snapshot snapshot_cpu_time(const cpu::cpu_data_t &owner) noexcept
{
    const auto &metrics = owner.get_metrics();
    cpu_time_snapshot result{};
    if (!full_boundary_enabled())
    {
        result.user_ns = metrics.user_time_ns.load(std::memory_order_relaxed);
        result.kernel_ns = metrics.kernel_time_ns.load(std::memory_order_relaxed);
        result.irq_ns = metrics.irq_time_ns.load(std::memory_order_relaxed);
        result.idle_ns = metrics.idle_time_ns.load(std::memory_order_relaxed);
        result.valid = metrics.accounted_time_intervals.load(std::memory_order_relaxed) != 0;
        return result;
    }

    u64 user_cycles = metrics.user_cycles.load(std::memory_order_relaxed);
    u64 kernel_cycles = metrics.kernel_cycles.load(std::memory_order_relaxed);
    u64 irq_cycles = metrics.irq_cycles.load(std::memory_order_relaxed);
    u64 idle_cycles = metrics.idle_cycles.load(std::memory_order_relaxed);
    const auto &acct = owner.get_accounting();
    const u64 stamp = acct.get_stamp();
    if (stamp != 0)
    {
        const u64 now = read_tsc_raw();
        if (now > stamp)
        {
            const u64 delta = now - stamp;
            switch (acct.get_state())
            {
                case cpu::account_state::idle:
                    idle_cycles = add_saturated(idle_cycles, delta);
                    break;
                case cpu::account_state::user:
                    user_cycles = add_saturated(user_cycles, delta);
                    break;
                case cpu::account_state::kernel:
                    kernel_cycles = add_saturated(kernel_cycles, delta);
                    break;
                case cpu::account_state::irq:
                    irq_cycles = add_saturated(irq_cycles, delta);
                    break;
            }
        }
    }
    result.user_ns = arch::TSC::cycles_to_ns(user_cycles);
    result.kernel_ns = arch::TSC::cycles_to_ns(kernel_cycles);
    result.irq_ns = arch::TSC::cycles_to_ns(irq_cycles);
    result.idle_ns = arch::TSC::cycles_to_ns(idle_cycles);
    result.valid = metrics.accounted_cycle_intervals.load(std::memory_order_relaxed) != 0 || user_cycles != 0 ||
                   kernel_cycles != 0 || irq_cycles != 0 || idle_cycles != 0;
    return result;
}

} // namespace accounting

ExportC NAOS_KASAN_NOSAN void naos_account_syscall_enter()
{
    if (!accounting::full_boundary_enabled() || !::cpu::current_is_initialized())
        return;
    auto &owner = ::cpu::current();
    full_transition(owner, cpu::account_state::kernel, read_tsc_raw());
}

ExportC NAOS_KASAN_NOSAN void naos_account_syscall_exit()
{
    if (!accounting::full_boundary_enabled() || !::cpu::current_is_initialized())
        return;
    auto &owner = ::cpu::current();
    full_transition(owner, cpu::account_state::user, read_tsc_raw());
}

ExportC NAOS_KASAN_NOSAN void naos_account_irq_enter()
{
    if (!accounting::full_boundary_enabled() || !::cpu::current_is_initialized())
        return;
    auto &owner = ::cpu::current();
    auto &acct = owner.edit_accounting();
    const auto previous = acct.get_state();
    full_transition(owner, cpu::account_state::irq, read_tsc_raw());
    if (acct.irq_depth < sizeof(acct.irq_saved_state))
        acct.irq_saved_state[acct.irq_depth] = static_cast<u8>(previous);
    ++acct.irq_depth;
}

ExportC NAOS_KASAN_NOSAN void naos_account_irq_exit()
{
    if (!accounting::full_boundary_enabled() || !::cpu::current_is_initialized())
        return;
    auto &owner = ::cpu::current();
    auto &acct = owner.edit_accounting();
    if (acct.irq_depth == 0)
        return;
    --acct.irq_depth;
    cpu::account_state restored = cpu::account_state::irq;
    if (acct.irq_depth < sizeof(acct.irq_saved_state))
        restored = static_cast<cpu::account_state>(acct.irq_saved_state[acct.irq_depth]);
    full_transition(owner, restored, read_tsc_raw());
}

ExportC NAOS_KASAN_NOSAN void naos_account_exception_enter()
{
    if (!accounting::full_boundary_enabled() || !::cpu::current_is_initialized())
        return;
    auto &owner = ::cpu::current();
    auto &acct = owner.edit_accounting();
    const auto previous = acct.get_state();
    full_transition(owner, cpu::account_state::kernel, read_tsc_raw());
    if (acct.exception_depth < sizeof(acct.exception_saved_state))
        acct.exception_saved_state[acct.exception_depth] = static_cast<u8>(previous);
    ++acct.exception_depth;
}

ExportC NAOS_KASAN_NOSAN void naos_account_exception_exit()
{
    if (!accounting::full_boundary_enabled() || !::cpu::current_is_initialized())
        return;
    auto &owner = ::cpu::current();
    auto &acct = owner.edit_accounting();
    if (acct.exception_depth == 0)
        return;
    --acct.exception_depth;
    cpu::account_state restored = cpu::account_state::kernel;
    if (acct.exception_depth < sizeof(acct.exception_saved_state))
        restored = static_cast<cpu::account_state>(acct.exception_saved_state[acct.exception_depth]);
    full_transition(owner, restored, read_tsc_raw());
}
