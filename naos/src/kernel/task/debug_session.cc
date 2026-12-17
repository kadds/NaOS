#include "kernel/task/debug_session.hpp"
#include "kernel/arch/cpu.hpp"
#include "kernel/arch/klib.hpp"
#include "kernel/cpu.hpp"
#include "kernel/mm/new.hpp"
#include "kernel/smp.hpp"
#include "kernel/task.hpp"
#include "kernel/timer.hpp"
#include "kernel/ucontext.hpp"

namespace task
{
namespace
{
struct cpu_debug_cache
{
    u64 dr[4]{};
    u64 dr7 = 0;
};

cpu_debug_cache per_cpu_debug[arch::cpu::max_cpu_support]{};

inline void write_dr0(u64 val) noexcept { __asm__ __volatile__("movq %0, %%dr0" : : "r"(val)); }
inline void write_dr1(u64 val) noexcept { __asm__ __volatile__("movq %0, %%dr1" : : "r"(val)); }
inline void write_dr2(u64 val) noexcept { __asm__ __volatile__("movq %0, %%dr2" : : "r"(val)); }
inline void write_dr3(u64 val) noexcept { __asm__ __volatile__("movq %0, %%dr3" : : "r"(val)); }
inline void write_dr6(u64 val) noexcept { __asm__ __volatile__("movq %0, %%dr6" : : "r"(val)); }
inline void write_dr7(u64 val) noexcept { __asm__ __volatile__("movq %0, %%dr7" : : "r"(val)); }

inline u64 read_dr6() noexcept
{
    u64 val = 0;
    __asm__ __volatile__("movq %%dr6, %0" : "=r"(val));
    return val;
}

inline void program_cpu_debug_regs(u32 cpuid, const u64 (&dr)[4], u64 dr7) noexcept
{
    if (cpuid >= arch::cpu::max_cpu_support)
        return;
    auto &cache = per_cpu_debug[cpuid];
    if (dr7 == 0 && cache.dr7 == 0)
        return;
    if (cache.dr7 != 0)
        write_dr7(0);
    if (dr7 != 0)
    {
        if (cache.dr[0] != dr[0])
            write_dr0(dr[0]);
        if (cache.dr[1] != dr[1])
            write_dr1(dr[1]);
        if (cache.dr[2] != dr[2])
            write_dr2(dr[2]);
        if (cache.dr[3] != dr[3])
            write_dr3(dr[3]);
        write_dr6(0);
        write_dr7(dr7);
        for (u32 i = 0; i < 4; ++i)
            cache.dr[i] = dr[i];
    }
    cache.dr7 = dr7;
}
} // namespace

debug_session_state::debug_session_state(handle_t<image_lease> grant, u64 pid, u64 exec_gen, u32 queue_capacity)
    : lease(std::move(grant))
    , target_pid(pid)
    , target_exec(exec_gen)
{
    if (queue_capacity < min_queue_capacity)
        queue_capacity = min_queue_capacity;
    if (queue_capacity > max_queue_capacity)
        queue_capacity = max_queue_capacity;
    ring = memory::NewArray<bpf_event_record_v1>(memory::MemoryAllocatorV, queue_capacity);
    if (ring != nullptr)
    {
        capacity = queue_capacity;
        ring_deleter = [](bpf_event_record_v1 *ptr, u32 cap) {
            memory::DeleteArray(memory::MemoryAllocatorV, ptr, cap);
        };
    }
}

bool debug_session_state::active_for_production() const
{
    if (state.load(std::memory_order_acquire) != debug_state::active)
        return false;
    return lease && lease->active();
}

void debug_session_state::clear_all_breakpoints()
{
    uctx::RawSpinLockUninterruptibleContext guard(lock);
    for (auto &slot : slots)
        slot = hw_breakpoint_slot{};
}

void debug_session_state::stop_production(u32 terminal_state, u32 reason)
{
    {
        uctx::RawSpinLockUninterruptibleContext guard(lock);
        for (auto &slot : slots)
            slot = hw_breakpoint_slot{};
        u32 expected = debug_state::active;
        if (state.compare_exchange_strong(expected, terminal_state, std::memory_order_acq_rel))
            end_reason.store(reason, std::memory_order_release);
        else if (expected == debug_state::detaching && terminal_state != debug_state::detaching)
        {
            state.store(terminal_state, std::memory_order_release);
            end_reason.store(reason, std::memory_order_release);
        }
        if (reader_object != nullptr)
            reader_object->notify_readiness();
    }
}

void sync_debug_registers_for_thread(thread_t *thread) noexcept
{
    if (!cpu::current_is_initialized())
        return;
    const u32 cpuid = cpu::current().id();
    u64 dr[4]{};
    u64 dr7 = 0;

    if (thread != nullptr && thread->process != nullptr && !thread->managed_lease)
    {
        auto *session = &thread->process->debug_session;
        if (session != nullptr && session->active_for_production() &&
            session->excluded_tid.load(std::memory_order_acquire) != thread->tid &&
            thread->process->exec_generation.load(std::memory_order_acquire) == session->target_exec)
        {
            uctx::RawSpinLockUninterruptibleContext guard(session->lock);
            for (u32 i = 0; i < debug_session_state::max_breakpoints; ++i)
            {
                const auto &slot = session->slots[i];
                if (!slot.active)
                    continue;
                if (slot.tid != 0 && slot.tid != thread->tid)
                    continue;
                dr[i] = slot.address;
                // Local enable bit (L0..L3 = bit 2*i); RW=00 (exec), LEN=00 (1-byte).
                dr7 |= (1ULL << (i * 2));
            }
        }
    }
    program_cpu_debug_regs(cpuid, dr, dr7);
}

bool handle_debug_exception(regs_t *regs) noexcept
{
    if (regs == nullptr || (regs->cs & 0x3) == 0)
        return false;
    const u64 dr6 = read_dr6();
    const u64 hit_mask = dr6 & 0xFULL;
    if (hit_mask == 0)
        return false;

    auto *thread = task::current();
    if (thread == nullptr || thread->process == nullptr || thread->managed_lease)
        return false;
    auto *session = &thread->process->debug_session;
    if (session == nullptr || session->excluded_tid.load(std::memory_order_acquire) == thread->tid)
        return false;

    bool matched = false;
    {
        uctx::RawSpinLockUninterruptibleContext guard(session->lock);
        for (u32 i = 0; i < debug_session_state::max_breakpoints; ++i)
        {
            if ((hit_mask & (1ULL << i)) == 0)
                continue;
            const auto &slot = session->slots[i];
            if (!slot.active)
                continue;
            if (slot.tid != 0 && slot.tid != thread->tid)
                continue;
            if (slot.address != regs->rip)
                continue;
            matched = true;
            if (session->active_for_production() && session->ring != nullptr)
            {
                const u64 seq = session->sequence.fetch_add(1, std::memory_order_acq_rel) + 1;
                session->hits.fetch_add(1, std::memory_order_relaxed);
                if (session->count < session->capacity)
                {
                    auto &rec = session->ring[session->tail];
                    rec.size = sizeof(bpf_event_record_v1);
                    rec.version = 1;
                    rec.time_ns = timer::get_high_resolution_time_ns();
                    rec.cpu = cpu::current().id();
                    rec.reserved = 0;
                    rec.tid = thread->tid;
                    rec.probe_id = slot.breakpoint_id;
                    rec.exec_generation = slot.exec_generation;
                    rec.entry = regs->rip;
                    rec.sequence = seq;
                    session->tail = (session->tail + 1) % session->capacity;
                    ++session->count;
                    if (session->reader_object != nullptr)
                        session->reader_object->notify_readiness();
                }
                else
                {
                    session->dropped_hits.fetch_add(1, std::memory_order_relaxed);
                }
            }
            break;
        }
    }

    if (!matched)
        return false;

    write_dr6(0);
    // Set RFLAGS.RF (bit 16) so iretq executes the target instruction without
    // immediately re-triggering the same instruction breakpoint.
    regs->rflags |= (1ULL << 16);
    return true;
}

void stop_process_debug_session(process_t &process, u32 terminal_state, u32 reason)
{
    handle_t<debug_session_state> session;
    {
        uctx::RawSpinLockUninterruptibleContext guard(process.thread_list_lock);
        session = process.debug_session;
    }
    if (!session)
        return;
    session->stop_production(terminal_state, reason);
    SMP::sync_all_debug_registers();
    {
        uctx::RawSpinLockUninterruptibleContext guard(process.thread_list_lock);
        if (&process.debug_session == &session)
            process.debug_session.reset();
    }
}

void managed_thread_state::notify_exit(i64 code) noexcept
{
    uctx::RawSpinLockUninterruptibleContext guard(lock);
    exit_code.store(code, std::memory_order_release);
    state.store(managed_thread_status::exited, std::memory_order_release);
    if (owner_object != nullptr)
        owner_object->notify_readiness();
}
} // namespace task
