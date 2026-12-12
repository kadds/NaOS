#pragma once
#include "freelibcxx/linked_list.hpp"
#include "kernel/common.hpp"
#include "kernel/mm/page.hpp"
#include "lock.hpp"
#include "wait.hpp"

namespace task
{
struct thread_t;
} // namespace task
namespace timeclock
{
class event_clock;
class event_source;
} // namespace timeclock

namespace cpu
{
typedef void (*call_cpu_func_t)(u64 user_data);
typedef void (*task_func)(u64);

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

struct next_schedule_microtask_data_t
{
    task_func func;
    u64 data;
};

struct load_data_t
{
    u64 last_sched_time = 0;
    u64 last_tick_time = 0;
    u64 last_account_time = 0;
    u64 running_task_time = 0;
    u64 schedule_times = 0;

    u64 load_calc_times = 0;
    u64 last_load_time = 0;
    u64 calcing_load_fac = 0;

    u64 recent_load_fac = 0;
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

/// per cpu data
class cpu_data_t
{
    static constexpr u32 call_cpu_queue_capacity = 64;

    std::atomic<task::thread_t *> current_task{nullptr};
    task::thread_t *idle_task = nullptr;
    u32 smp_id;
    void *schedule_data[2];
    void *tasklet_queue = nullptr;
    load_data_t load_data;
    cpu_metrics_t metrics;
    allocator_cpu_metrics_t allocator_metrics;
    void *timer_queue;

    timeclock::event_clock *event_clock = nullptr;
    timeclock::event_source *event_source = nullptr;
    bool timer_kernel_space = false;
    void *clock_queue = nullptr;

    call_cpu_operation_t call_cpu_queue[call_cpu_queue_capacity]{};
    u32 call_cpu_queue_head = 0;
    u32 call_cpu_queue_tail = 0;
    u32 call_cpu_queue_size = 0;
    lock::spinlock_t call_cpu_queue_lock;

    task::wait_queue_t *soft_irq_wait_queue;

    freelibcxx::linked_list<next_schedule_microtask_data_t> schedule_microtask_queue;

  public:
    friend void init();
    cpu_data_t()
        : schedule_microtask_queue(memory::KernelCommonAllocatorV) {};
    cpu_data_t(const cpu_data_t &) = delete;
    cpu_data_t &operator=(const cpu_data_t &) = delete;

    bool is_bsp();
    u32 id();
    void set_task(task::thread_t *task);

    task::thread_t *get_task() { return current_task.load(std::memory_order_acquire); }
    void set_idle_task(::task::thread_t *task) { idle_task = task; }
    task::thread_t *get_idle_task() { return idle_task; }

    bool has_task() { return current_task.load(std::memory_order_acquire) != nullptr; }

    void set_schedule_data(u64 index, void *data) { schedule_data[index] = data; }

    void *get_schedule_data(u64 index) { return schedule_data[index]; }

    void *get_tasklet_queue() { return tasklet_queue; }

    void set_tasklet_queue(void *queue) { tasklet_queue = queue; }

    load_data_t &edit_load_data() { return load_data; }
    cpu_metrics_t &edit_metrics() { return metrics; }
    const cpu_metrics_t &get_metrics() const { return metrics; }
    allocator_cpu_metrics_t &edit_allocator_metrics() { return allocator_metrics; }
    const allocator_cpu_metrics_t &get_allocator_metrics() const { return allocator_metrics; }

    void *get_timer_queue() { return timer_queue; }

    void set_timer_queue(void *timer_queue) { this->timer_queue = timer_queue; }

    void set_event_clock(timeclock::event_clock *clock) { event_clock = clock; }
    timeclock::event_clock *get_event_clock() { return event_clock; }

    void set_event_source(timeclock::event_source *source) { event_source = source; }
    timeclock::event_source *get_event_source() { return event_source; }

    void set_timer_kernel_space(bool value) { timer_kernel_space = value; }
    bool timer_was_kernel_space() const { return timer_kernel_space; }

    void *get_clock_queue() { return clock_queue; }

    void set_clock_queue(void *q) { clock_queue = q; }

    call_cpu_enqueue_result enqueue_call_cpu(const call_cpu_operation_t &operation);
    bool try_dequeue_call_cpu(call_cpu_operation_t &operation);

    task::wait_queue_t *get_soft_irq_wait_queue() { return soft_irq_wait_queue; }

    freelibcxx::linked_list<next_schedule_microtask_data_t> &get_microtask_queue() { return schedule_microtask_queue; }
};
cpu_data_t &current();
bool has_init();
bool current_is_initialized();
void init();
/// get cpu count
u64 count();
/// get cpu[id] data
cpu_data_t &get(u32 id);
/// Get initialized CPU data without dereferencing a CPU that has not started.
cpu_data_t *get_if_initialized(u32 id);
} // namespace cpu
