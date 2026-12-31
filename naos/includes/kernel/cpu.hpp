#pragma once
#include "freelibcxx/linked_list.hpp"
#include "kernel/common.hpp"
#include "kernel/mm/kasan.hpp"
#include "kernel/mm/page.hpp"
#include "kernel/static_key.hpp"
#include "lock.hpp"
#include "wait.hpp"

namespace task
{
struct thread_t;
} // namespace task
namespace memory::vm
{
class info_t;
}
namespace timeclock
{
class event_clock;
class event_source;
} // namespace timeclock

namespace cpu
{
typedef void (*call_cpu_func_t)(u64 user_data);

enum class account_state : u8
{
    idle = 0,
    user = 1,
    kernel = 2,
    irq = 3,
};

/// Per-CPU CPU-time state machine.  Tick modes store nanoseconds in `stamp`;
/// full nohz boundary accounting stores raw TSC cycles in the same field.
struct cpu_accounting_t
{
    std::atomic<u32> state{static_cast<u32>(account_state::idle)};
    std::atomic_uint64_t stamp{0};
    u32 irq_depth = 0;
    u8 irq_saved_state[16]{};
    u32 exception_depth = 0;
    u8 exception_saved_state[16]{};

    NAOS_KASAN_NOSAN account_state get_state() const noexcept
    {
        return static_cast<account_state>(state.load(std::memory_order_relaxed));
    }
    NAOS_KASAN_NOSAN void set_state(account_state value) noexcept
    {
        state.store(static_cast<u32>(value), std::memory_order_relaxed);
    }
    NAOS_KASAN_NOSAN u64 get_stamp() const noexcept { return stamp.load(std::memory_order_relaxed); }
    NAOS_KASAN_NOSAN void set_stamp(u64 value) noexcept { stamp.store(value, std::memory_order_relaxed); }
};

struct call_cpu_operation_t
{
    call_cpu_func_t func = nullptr;
    u64 data = 0;
};

enum class call_cpu_enqueue_result : u8
{
    full,
    queued,
    queued_needs_ipi,
};

struct load_data_t
{
    u64 last_sched_time = 0;
    u64 last_tick_time = 0;
    u64 last_account_time = 0;
    u64 last_exec_account_ns = 0;
    u64 running_task_time = 0;
    u64 schedule_times = 0;

    u64 load_calc_times = 0;
    u64 last_load_time = 0;
    u64 calcing_load_fac = 0;

    std::atomic<u64> recent_load_fac{0};
    u64 last_migration_time = 0;
};

struct cpu_metrics_t
{
    std::atomic_uint64_t sample_time_ns{0};
    std::atomic_uint64_t last_account_time_ns{0};
    std::atomic_uint64_t accounted_time_intervals{0};
    std::atomic_uint64_t pending_irq_time_ns{0};
    std::atomic_uint64_t user_time_ns{0};
    std::atomic_uint64_t kernel_time_ns{0};
    std::atomic_uint64_t irq_time_ns{0};
    std::atomic_uint64_t idle_time_ns{0};
    std::atomic_uint64_t scheduler_time_ns{0};
    std::atomic_uint64_t context_switches{0};
    std::atomic_uint64_t preemptions{0};
    std::atomic_uint64_t migrations_in{0};
    std::atomic_uint64_t migrations_out{0};
    std::atomic_uint64_t interrupts{0};
    std::atomic_uint64_t ipis{0};
    std::atomic_uint64_t syscalls{0};
    std::atomic_uint64_t page_faults{0};
    std::atomic_uint64_t schedule_count{0};
    std::atomic_uint64_t voluntary_switches{0};
    std::atomic_uint64_t involuntary_switches{0};
    std::atomic_uint64_t idle_entries{0};
    std::atomic_uint64_t idle_exits{0};
    std::atomic_uint64_t wakeup_local{0};
    std::atomic_uint64_t wakeup_remote{0};
    std::atomic_uint64_t reschedule_ipis{0};
    std::atomic_uint64_t time_slice_expirations{0};
    std::atomic_uint64_t runqueue_length{0};
    std::atomic_uint64_t runqueue_wait_time_ns{0};
    std::atomic_uint64_t load_balance_count{0};
    std::atomic_uint64_t ipc_calls{0};
    std::atomic_uint64_t ipc_replies{0};
    std::atomic_uint64_t ipc_sends{0};
    std::atomic_uint64_t ipc_receives{0};
    std::atomic_uint64_t ipc_bytes_copied{0};
    std::atomic_uint64_t ipc_capabilities_transferred{0};
    std::atomic_uint64_t ipc_failures{0};
    std::atomic_uint64_t ipc_timeouts{0};
    std::atomic_uint64_t fpu_xsave_count{0};
    std::atomic_uint64_t memory_object_shared_faults{0};
    // Tickless clock observability counters.
    std::atomic_uint64_t timer_irqs{0};
    std::atomic_uint64_t timer_irqs_spurious{0};
    std::atomic_uint64_t early_fires{0};
    std::atomic_uint64_t rearm_skipped{0};
    std::atomic_uint64_t callbacks_run{0};
    std::atomic_uint64_t tick_stops{0};
    std::atomic_uint64_t tick_restarts{0};
    std::atomic_uint64_t housekeeping_ticks{0};
    std::atomic_uint64_t arm_count{0};
    std::atomic_uint64_t arm_skipped{0};
    std::atomic_uint64_t apic_reg_reads{0};
    std::atomic_uint64_t apic_reg_writes{0};
    std::atomic_uint64_t tsc_deadline_writes{0};
    std::atomic_uint64_t sampler_hits{0};
    std::atomic_uint64_t acct_boundary_events{0};
    std::atomic_uint64_t nohz_idle_ns{0};
    std::atomic_uint64_t nohz_busy_ns{0};
    std::atomic_uint64_t tick_restart_reason[6]{};
    // Full-nohz raw TSC cycle buckets; converted to ns only on read.
    std::atomic_uint64_t user_cycles{0};
    std::atomic_uint64_t kernel_cycles{0};
    std::atomic_uint64_t irq_cycles{0};
    std::atomic_uint64_t idle_cycles{0};
    std::atomic_uint64_t accounted_cycle_intervals{0};
    u32 irq_depth = 0;
    u64 irq_start_ns = 0;

    void begin_irq(u64 now_ns)
    {
        if (irq_depth++ == 0)
            irq_start_ns = now_ns;
    }

    void end_irq(u64 now_ns)
    {
        if (irq_depth == 0)
            return;
        if (--irq_depth == 0 && now_ns >= irq_start_ns)
            pending_irq_time_ns.fetch_add(now_ns - irq_start_ns, std::memory_order_relaxed);
    }
};

struct allocator_cpu_metrics_t
{
    static constexpr u32 buddy_order_count = 12;
    static constexpr u32 buddy_failure_order_count = buddy_order_count + 1;
    static constexpr u32 physical_category_count = static_cast<u32>(memory::physical_page_category::count);

    std::atomic_uint64_t allocation_requests{0};
    std::atomic_uint64_t allocation_failures{0};
    std::atomic_uint64_t requested_pages{0};
    std::atomic_uint64_t allocations_by_order[buddy_order_count]{};
    std::atomic_uint64_t frees_by_order[buddy_order_count]{};
    std::atomic_uint64_t failures_by_order[buddy_failure_order_count]{};
    // Allocations and frees may run on different CPUs. Signed shards keep
    // each update local while their sum remains the live category count.
    std::atomic_int64_t physical_category_pages[physical_category_count]{};
};

struct alignas(64) ipc_budget_cache_t
{
    u64 messages = 0;
    u64 bytes = 0;
    u64 resources = 0;
    u64 domain_messages = 0;
    u64 domain_bytes = 0;
    u64 domain_resources = 0;
    u64 next_kobject_id = 0;
    u64 end_kobject_id = 0;
    void *invocation_request_freelist = nullptr;
    u32 invocation_request_freelist_count = 0;
};

/// per cpu data
class cpu_data_t
{
    static constexpr u32 call_cpu_queue_capacity = 64;

    std::atomic<task::thread_t *> current_task{nullptr};
    task::thread_t *idle_task = nullptr;
    u32 smp_id;
    void *schedule_data[2]{};
    void *tasklet_queue = nullptr;
    load_data_t load_data;
    cpu_metrics_t metrics;
    allocator_cpu_metrics_t allocator_metrics;
    void *timer_queue;

    timeclock::event_clock *event_clock = nullptr;
    timeclock::event_source *event_source = nullptr;
    void *clock_queue = nullptr;
    std::atomic_bool timer_due{false};
    u64 timer_irq_entry_ns = 0;
    u64 timer_irq_exit_ns = 0;

    call_cpu_operation_t call_cpu_queue[call_cpu_queue_capacity]{};
    u32 call_cpu_queue_head = 0;
    u32 call_cpu_queue_tail = 0;
    u32 call_cpu_queue_size = 0;
    lock::spinlock_t call_cpu_queue_lock;

    task::wait_queue_t *soft_irq_wait_queue;

  public:
    cpu_accounting_t accounting;
    friend void init();
    cpu_data_t() = default;
    lock::spinlock_t rq_lock;
    std::atomic_bool initialized{false};
    std::atomic_bool scheduler_ready{false};
    task::thread_t *switch_previous = nullptr;
    task::thread_t *cleanup_head = nullptr;
    task::thread_t *ipc_handoff_hint = nullptr;
    u32 inline_dispatch_depth = 0;
    bool affinity_pending = false;
    memory::vm::info_t *active_mm = nullptr;
    ipc_budget_cache_t ipc_budget;
    u64 pcid_generation = 1;
    u16 next_pcid = 1;
    cpu_data_t(const cpu_data_t &) = delete;
    cpu_data_t &operator=(const cpu_data_t &) = delete;

    bool is_bsp();
    u32 id();
    void set_task(task::thread_t *task);

    NAOS_KASAN_NOSAN task::thread_t *get_task() { return current_task.load(std::memory_order_acquire); }
    void set_idle_task(::task::thread_t *task) { idle_task = task; }
    task::thread_t *get_idle_task() { return idle_task; }

    bool has_task() { return current_task.load(std::memory_order_acquire) != nullptr; }

    void set_schedule_data(u64 index, void *data) { schedule_data[index] = data; }

    void *get_schedule_data(u64 index) { return schedule_data[index]; }

    void *get_tasklet_queue() { return tasklet_queue; }

    void set_tasklet_queue(void *queue) { tasklet_queue = queue; }

    load_data_t &edit_load_data() { return load_data; }
    NAOS_KASAN_NOSAN cpu_metrics_t &edit_metrics() { return metrics; }
    NAOS_KASAN_NOSAN const cpu_metrics_t &get_metrics() const { return metrics; }
    allocator_cpu_metrics_t &edit_allocator_metrics() { return allocator_metrics; }
    const allocator_cpu_metrics_t &get_allocator_metrics() const { return allocator_metrics; }

    void *get_timer_queue() { return timer_queue; }

    void set_timer_queue(void *timer_queue) { this->timer_queue = timer_queue; }

    void set_event_clock(timeclock::event_clock *clock) { event_clock = clock; }
    timeclock::event_clock *get_event_clock() { return event_clock; }

    void set_event_source(timeclock::event_source *source) { event_source = source; }
    timeclock::event_source *get_event_source() { return event_source; }

    void mark_timer_due() { timer_due.store(true, std::memory_order_release); }
    bool consume_timer_due() { return timer_due.exchange(false, std::memory_order_acq_rel); }

    void set_timer_irq_entry_ns(u64 value) noexcept { timer_irq_entry_ns = value; }
    u64 get_timer_irq_entry_ns() const noexcept { return timer_irq_entry_ns; }
    void set_timer_irq_exit_ns(u64 value) noexcept { timer_irq_exit_ns = value; }
    u64 get_timer_irq_exit_ns() const noexcept { return timer_irq_exit_ns; }

    NAOS_KASAN_NOSAN cpu_accounting_t &edit_accounting() noexcept { return accounting; }
    NAOS_KASAN_NOSAN const cpu_accounting_t &get_accounting() const noexcept { return accounting; }

    void *get_clock_queue() { return clock_queue; }

    void set_clock_queue(void *q) { clock_queue = q; }

    call_cpu_enqueue_result enqueue_call_cpu(const call_cpu_operation_t &operation);
    bool try_dequeue_call_cpu(call_cpu_operation_t &operation);

    task::wait_queue_t *get_soft_irq_wait_queue() { return soft_irq_wait_queue; }
};
extern kernel::patch::static_key_false cpu_has_init_key;
extern kernel::patch::static_key_false cpu_all_initialized_key;
NAOS_KASAN_NOSAN cpu_data_t &current();
NAOS_KASAN_NOSAN bool has_init_slow() noexcept;
NAOS_KASAN_NOSAN bool current_is_initialized_slow() noexcept;
void mark_all_initialized() noexcept;

[[gnu::always_inline]] inline NAOS_KASAN_NOSAN bool has_init() noexcept
{
    if (kernel::patch::static_branch_likely(cpu_has_init_key))
        return true;
    return has_init_slow();
}

[[gnu::always_inline]] inline NAOS_KASAN_NOSAN bool current_is_initialized() noexcept
{
    if (kernel::patch::static_branch_likely(cpu_all_initialized_key))
        return true;
    return current_is_initialized_slow();
}
void init();
/// get cpu count
u64 count();
/// get cpu[id] data
cpu_data_t &get(u32 id);
/// Get initialized CPU data without dereferencing a CPU that has not started.
cpu_data_t *get_if_initialized(u32 id);
} // namespace cpu
