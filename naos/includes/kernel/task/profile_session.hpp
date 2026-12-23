#pragma once

#include "kernel/arch/cpu.hpp"
#include "kernel/arch/regs.hpp"
#include "kernel/handle.hpp"
#include "kernel/kobject.hpp"
#include "kernel/lock.hpp"
#include "kernel/task/image_lease.hpp"
#include "naos/perf_sample.h"
#include <atomic>

namespace task
{
struct process_t;
struct thread_t;

struct profile_session_state
{
    static constexpr u32 max_filter_tids = 64;
    static constexpr u32 max_filter_cpus = 64;
    static constexpr u32 max_sample_hz = 1000;
    static constexpr u32 ring_bytes = 256u * 1024u;

    handle_t<image_lease> lease;
    u64 target_pid = 0;
    u64 target_exec = 0;
    u64 target_mapping_gen = 0;
    u32 sample_hz = 99;
    u64 period_ns = 10'000'000ULL;
    u64 deadline_ns = 0;
    u8 mode_mask = NA_PERF_MODE_USER;
    u32 user_stack_bytes = 0;
    u16 kernel_max_frames = 0;

    u32 tid_count = 0;
    u64 filter_tids[max_filter_tids]{};
    u32 cpu_count = 0;
    u32 filter_cpus[max_filter_cpus]{};

    std::atomic<u8> state{NA_PERF_STATE_ACTIVE};
    std::atomic<u8> stop_reason{NA_PERF_STOP_NONE};
    std::atomic<u64> samples{0};
    std::atomic<u64> dropped_samples{0};
    std::atomic<u64> truncated_samples{0};

    mutable lock::spinlock_t lock;
    u64 next_cpu_sample_ns[arch::cpu::max_cpu_support]{};

    byte *ring = nullptr;
    void (*ring_deleter)(byte *) noexcept = nullptr;
    u32 ring_head = 0;
    u32 ring_tail = 0;
    u32 ring_used = 0;
    u32 queued_records = 0;

    kobject *owner_object = nullptr;

    profile_session_state(handle_t<image_lease> l, u64 pid, u64 exec_gen, u64 map_gen, u32 hz, u64 deadline, u8 modes,
                          u32 stack_bytes, u16 kframes);
    ~profile_session_state()
    {
        if (ring != nullptr && ring_deleter != nullptr)
        {
            ring_deleter(ring);
            ring = nullptr;
        }
    }

    bool ring_ready() const noexcept { return ring != nullptr; }
    bool active_for_production() const noexcept
    {
        return state.load(std::memory_order_acquire) == NA_PERF_STATE_ACTIVE && lease && lease->active();
    }

    bool tid_allowed(u64 tid) const noexcept
    {
        if (tid_count == 0)
            return true;
        for (u32 i = 0; i < tid_count; ++i)
            if (filter_tids[i] == tid)
                return true;
        return false;
    }

    bool cpu_allowed(u32 cpu_id) const noexcept
    {
        if (cpu_count == 0)
            return true;
        for (u32 i = 0; i < cpu_count; ++i)
            if (filter_cpus[i] == cpu_id)
                return true;
        return false;
    }

    void stop_production(u8 terminal_state, u8 reason, bool discard_queue) noexcept;
    void discard_ring_locked() noexcept;
    u32 peek_next_record_size_locked() const noexcept;
    bool push_record_locked(const na_perf_sample_header_v1_t &hdr, const u64 *kernel_pcs,
                            const byte *user_stack) noexcept;
    bool pop_record_locked(byte *dst, u32 dst_cap, u32 &out_size) noexcept;
};

void profile_register_active() noexcept;
void profile_unregister_active() noexcept;
bool profile_sampling_active() noexcept;
/// Called by the timer fast path in hard IRQ context with the interrupted
/// register frame.  Samples the current process session when due, advances
/// its absolute next-sample deadline, and returns the next deadline for this
/// CPU (0 when no session covers this CPU).
u64 profile_timer_sample(const regs_t *regs, u64 now_ns) noexcept;
/// Recompute this CPU's timer sampling deadline from the currently running
/// thread.  Used on thread switches and on session changes via IPI.
void profile_update_current_cpu_slot() noexcept;
void profile_notify_sessions_changed() noexcept;
/// Remove `session` from `process` if it is still the active session and
/// return true. The caller owns stopping/unregistering it afterward.
bool detach_process_profile_session(process_t &process, profile_session_state *session) noexcept;
void stop_process_profile_session(process_t &process, u8 terminal_state, u8 reason, bool discard_queue = false);
} // namespace task
