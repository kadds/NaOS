#pragma once
#include "freelibcxx/linked_list.hpp"
#include "kernel/common.hpp"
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
} // namespace cpu
