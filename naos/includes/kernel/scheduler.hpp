#pragma once
#include "freelibcxx/linked_list.hpp"
#include "kernel/common.hpp"
#include "task.hpp"

namespace task::scheduler
{
using thread_list_t = freelibcxx::linked_list<task::thread_t *>;

enum class scheduler_class : flag_t
{
    round_robin,
    cfs,
};

///
/// \brief interface of all schedulers
///
///
class scheduler
{
  public:
    // All queue operations require the owner's rq_lock and disabled interrupts.
    virtual void add(thread_t *thread, cpu::cpu_data_t &owner = cpu::current()) = 0;
    virtual void remove(thread_t *thread, cpu::cpu_data_t &owner = cpu::current()) = 0;
    virtual void update_state(thread_t *thread, thread_state state, cpu::cpu_data_t &owner = cpu::current()) = 0;
    virtual void prepare_switch_out(thread_t *thread, cpu::cpu_data_t &owner = cpu::current()) = 0;
    virtual thread_t *pick_next(cpu::cpu_data_t &owner) = 0;
    virtual void take_ready(thread_t *thread, cpu::cpu_data_t &owner) = 0;
    virtual void schedule_tick(u64 now_ns) = 0;
    virtual u64 scheduleable_task_count(cpu::cpu_data_t &owner = cpu::current()) = 0;
    virtual thread_t *get_migratable_task(cpu::cpu_data_t &source, u32 destination, bool affinity_only) = 0;
    virtual void migrate(thread_t *thread, cpu::cpu_data_t &source, cpu::cpu_data_t &destination) = 0;
    virtual void set_affinity(thread_t *thread, cpu_mask_t mask, cpu::cpu_data_t &owner) = 0;
    virtual void init_cpu() = 0;
    virtual void destroy_cpu() = 0;

    scheduler() = default;
    scheduler(const scheduler &) = delete;
    scheduler &operator=(const scheduler &) = delete;
    virtual ~scheduler() {};
};

// Select before committing the outgoing membership so CFS can keep its
// current thread without removing and reinserting the same AVL node.
inline thread_t *pick_next(cpu::cpu_data_t &owner, scheduler &rr, scheduler &cfs)
{
    thread_t *next = nullptr;
    if (owner.get_task()->attributes & thread_attributes::block_to_stop)
        next = cfs.pick_next(owner);
    if (!next)
        next = rr.pick_next(owner);
    if (!next)
        next = cfs.pick_next(owner);
    return next ? next : owner.get_idle_task();
}

inline void commit_switch(cpu::cpu_data_t &owner, thread_t *previous, thread_t *next)
{
    previous->scheduler->prepare_switch_out(previous, owner);
    if (next != owner.get_idle_task())
        next->scheduler->take_ready(next, owner);
    transition_thread_state(next, thread_state::running);
}

void init();
void init_cpu();

typedef void (*remove_func)(u64 data);

void add(thread_t *thread, scheduler_class scher);
void remove(thread_t *thread, remove_func, u64 user_data);
void update_state(thread_t *thread, thread_state state);
void update_state_async(thread_t *thread, thread_state state, std::atomic_uint32_t *wake_reference = nullptr);
void update_state_sync(thread_t *thread, thread_state state);
void set_cpu_mask(thread_t *thread, cpu_mask_t mask);
u64 online_cpu_mask();
u64 cfs_vtime_delta_for_nice(i8 nice);
i64 set_nice(thread_t *thread, i8 nice);
void get_load_average(u64 &avg1, u64 &avg5, u64 &avg15);
void tick_from_timer(u64 now_ns, bool interrupted_user, bool have_context) noexcept;
void housekeeping_from_timer(u64 now_ns) noexcept;
ExportC void finish_switch();

ExportC void schedule();
bool has_ready_tasks(cpu::cpu_data_t &owner) noexcept;

} // namespace task::scheduler
