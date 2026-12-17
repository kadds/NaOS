#pragma once

#include "kernel/common.hpp"
#include "kernel/handle.hpp"
#include "kernel/kobject.hpp"
#include "kernel/lock.hpp"
#include "kernel/task/image_lease.hpp"
#include "kernel/types.hpp"
#include <atomic>

struct regs_t;

namespace task
{
struct process_t;
struct thread_t;

struct bpf_event_record_v1
{
    u32 size;
    u32 version;
    u64 time_ns;
    u32 cpu;
    u32 reserved;
    u64 tid;
    u64 probe_id;
    u64 exec_generation;
    u64 entry;
    u64 sequence;
};
static_assert(sizeof(bpf_event_record_v1) == 64);

namespace debug_state
{
enum : u32
{
    active = 0,
    detaching = 1,
    detached = 2,
    revoked = 3,
    target_exited = 4,
    reader_closed = 5,
};
} // namespace debug_state

struct hw_breakpoint_slot
{
    bool active = false;
    u64 breakpoint_id = 0;
    u64 address = 0;
    u64 tid = 0;
    u64 exec_generation = 0;
    u64 mapping_generation = 0;
};

struct debug_session_state
{
    static constexpr u32 max_breakpoints = 4;
    static constexpr u32 min_queue_capacity = 16;
    static constexpr u32 max_queue_capacity = 4096;

    handle_t<image_lease> lease;
    u64 target_pid = 0;
    u64 target_exec = 0;

    mutable lock::spinlock_t lock;
    hw_breakpoint_slot slots[max_breakpoints]{};
    bpf_event_record_v1 *ring = nullptr;
    void (*ring_deleter)(bpf_event_record_v1 *, u32) = nullptr;
    u32 capacity = 0;
    u32 head = 0;
    u32 tail = 0;
    u32 count = 0;
    kobject *reader_object = nullptr;

    std::atomic_uint32_t state{debug_state::active};
    std::atomic_uint32_t end_reason{0};
    std::atomic_uint64_t hits{0};
    std::atomic_uint64_t dropped_hits{0};
    std::atomic_uint64_t sequence{0};
    std::atomic_uint64_t next_bp_id{1};
    std::atomic_bool reader_taken{false};
    std::atomic_uint64_t excluded_tid{0};

    explicit debug_session_state(handle_t<image_lease> grant, u64 pid, u64 exec_gen, u32 queue_capacity);
    ~debug_session_state()
    {
        if (ring != nullptr && ring_deleter != nullptr)
        {
            ring_deleter(ring, capacity);
            ring = nullptr;
            capacity = 0;
        }
    }

    bool ring_ready() const { return ring != nullptr && capacity != 0; }
    bool active_for_production() const;
    void stop_production(u32 terminal_state, u32 reason);
    void clear_all_breakpoints();
};

/// Program x86-64 DR0-DR3/DR7 for the given thread on the current CPU.
/// Safe to call with interrupts disabled (context switch / hard IRQ).
void sync_debug_registers_for_thread(thread_t *thread) noexcept;

/// Handle a user-mode #DB (vector 1) exception. Returns true if consumed by
/// an active debug session hardware execution breakpoint; false preserves
/// existing SIGTRAP delivery.
bool handle_debug_exception(regs_t *regs) noexcept;

/// Stop any active debug session attached to `process` (e.g. on exit or exec).
void stop_process_debug_session(process_t &process, u32 terminal_state, u32 reason);

namespace managed_thread_status
{
enum : u32
{
    prepared = 0,
    running = 1,
    exited = 2,
    cancelled = 3,
    failed = 4,
};
} // namespace managed_thread_status

struct managed_thread_state
{
    mutable lock::spinlock_t lock;
    std::atomic_uint32_t state{managed_thread_status::prepared};
    std::atomic_uint64_t tid{0};
    std::atomic_int64_t exit_code{0};
    kobject *owner_object = nullptr;

    void notify_exit(i64 code) noexcept;
};
} // namespace task
