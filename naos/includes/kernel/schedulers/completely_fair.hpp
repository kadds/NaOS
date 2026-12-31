#pragma once
#include "kernel/lock.hpp"
#include "kernel/scheduler.hpp"

namespace task::scheduler
{

class completely_fair_scheduler : public scheduler
{
  private:
    timeclock::microsecond_t sched_min_granularity_us;
    timeclock::microsecond_t sched_wakeup_granularity_us;

  public:
    static const scheduler_class clazz = scheduler_class::cfs;

    void add(thread_t *thread, cpu::cpu_data_t &owner = cpu::current()) override;
    void remove(thread_t *thread, cpu::cpu_data_t &owner = cpu::current()) override;
    void update_state(thread_t *thread, thread_state state, cpu::cpu_data_t &owner = cpu::current()) override;
    void prepare_switch_out(thread_t *thread, cpu::cpu_data_t &owner = cpu::current()) override;
    thread_t *pick_next(cpu::cpu_data_t &owner) override;
    thread_t *pick_handoff(cpu::cpu_data_t &owner, thread_t *hint);
    void take_ready(thread_t *thread, cpu::cpu_data_t &owner) override;
    void schedule_tick(u64 now_ns) override;
    u64 scheduleable_task_count(cpu::cpu_data_t &owner = cpu::current()) override;
    thread_t *get_migratable_task(cpu::cpu_data_t &source, u32 destination, bool affinity_only) override;
    void migrate(thread_t *thread, cpu::cpu_data_t &source, cpu::cpu_data_t &destination) override;
    void set_affinity(thread_t *thread, cpu_mask_t mask, cpu::cpu_data_t &owner) override;

    void init_cpu() override;
    void destroy_cpu() override;
    completely_fair_scheduler();
};
} // namespace task::scheduler
