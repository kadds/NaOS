#include "kernel/schedulers/completely_fair.hpp"
#include "kernel/schedulers/round_robin.hpp"
#include "kernel/terminal_identity.hpp"
#include "kernel/timer.hpp"
#include "kernel/ucontext.hpp"

#include "catch2_compat.hpp"
#include <cstdlib>
#include <stdexcept>
#include <string>
#include <thread>

// Run the production scheduler backends with a host CPU and allocator. No
// scheduler transitions or queue operations are replaced by the fixture.
namespace
{
cpu::cpu_data_t *host_cpu = nullptr;
u32 host_cpu_index = 0;
bool host_interrupts_enabled = true;
std::string panic_message;
u64 clock_us = 0;
u64 clock_ns = 0;
memory::KernelCommonAllocator host_allocator;
} // namespace

namespace memory
{
KernelCommonAllocator::KernelCommonAllocator() = default;
KernelCommonAllocator *KernelCommonAllocatorV = &host_allocator;
void *KernelCommonAllocator::allocate(u64 size, u64) noexcept { return std::malloc(size); }
void KernelCommonAllocator::deallocate(void *pointer) noexcept { std::free(pointer); }
} // namespace memory

namespace arch::idt
{
void enable() { host_interrupts_enabled = true; }
void disable() { host_interrupts_enabled = false; }
bool save_and_disable()
{
    const bool previous = host_interrupts_enabled;
    disable();
    return previous;
}
bool is_enable() { return host_interrupts_enabled; }
} // namespace arch::idt

namespace cpu
{
cpu_data_t &current() { return *host_cpu; }
u32 cpu_data_t::id() { return this == host_cpu ? host_cpu_index : 0; }
void cpu_data_t::set_task(task::thread_t *thread) { current_task.store(thread); }
} // namespace cpu

namespace timer
{
timeclock::microsecond_t get_high_resolution_time() { return ++clock_us; }
timeclock::nanosecond_t get_high_resolution_time_ns() noexcept { return clock_ns += 1000; }
bool high_resolution_time_is_cross_cpu_monotonic() noexcept { return true; }
} // namespace timer

namespace log
{
namespace early
{
bool runtime_started() { return true; }
void emit_formatted(level, module, const char *, u32, bool, const char *, u64, const format_arg *, u64)
{
    std::abort();
}
NoReturn void halt() { std::abort(); }
} // namespace early

bool enabled(level, module) { return false; }
namespace detail
{
void emit_message(level, module, const char *, u32, bool, const char *, u64) {}
void emit_panic_message(module, const char *, u32, bool, const char *message, u64 length, const regs_t *)
{
    panic_message.assign(message, length);
}
} // namespace detail
NoReturn void keep_panic(const regs_t *) { throw std::runtime_error(panic_message); }
} // namespace log

namespace freelibcxx
{
void assert_fail(const char *expression, const char *, int, const char *) { throw std::runtime_error(expression); }
} // namespace freelibcxx

void get_task_id(u64 &pid, u64 &tid)
{
    auto *thread = host_cpu == nullptr ? nullptr : host_cpu->get_task();
    pid = thread == nullptr || thread->process == nullptr ? 0 : thread->process->pid;
    tid = thread == nullptr ? 0 : thread->tid;
}

kobject::kobject(type_e object_type)
    : ty(object_type)
    , object_id_(0)
    , readiness_watchers_(memory::KernelCommonAllocatorV)
{
}

namespace task
{
// These objects supply identity and storage only; process creation, capability
// operations and physical context switching are outside the backend tests.
resource_table_t::resource_table_t()
    : native_handle_map(memory::KernelCommonAllocatorV)
    , next_native_handle(1)
    , native_entry_count(0)
{
}
resource_table_t::~resource_table_t() = default;
process_t::process_t()
    : command_line(memory::KernelCommonAllocatorV)
    , attributes(0)
    , exec_inherited_fds(memory::KernelCommonAllocatorV)
{
}
thread_t::thread_t()
    : state(thread_state::destroy)
    , attributes(0)
    , tid(0)
    , process(nullptr)
    , scheduler(nullptr)
    , schedule_data(nullptr)
    , register_info(nullptr)
    , kernel_stack_top(nullptr)
    , user_stack_top(nullptr)
    , user_stack_bottom(nullptr)
    , wait_counter(0)
    , epoll_wait_events(memory::KernelCommonAllocatorV)
{
}
void switch_thread(thread_t *, thread_t *next)
{
    REQUIRE_FALSE(arch::idt::is_enable());
    cpu::current().set_task(next);
}
void transition_thread_state(thread_t *thread, thread_state state) { thread->state = state; }
} // namespace task

namespace
{
using namespace task;

struct scheduler_fixture
{
    cpu::cpu_data_t cpu;
    process_t idle_process;
    process_t process;
    thread_t idle;
    thread_t first;
    thread_t second;
    scheduler::completely_fair_scheduler cfs;
    scheduler::round_robin_scheduler rr;
    scheduler::scheduler &backend;
    bool first_owned = true;
    bool second_owned = true;

    explicit scheduler_fixture(bool realtime)
        : backend(realtime ? static_cast<scheduler::scheduler &>(rr) : static_cast<scheduler::scheduler &>(cfs))
    {
        host_cpu = &cpu;
        host_cpu_index = 0;
        host_interrupts_enabled = true;
        idle_process.pid = 0;
        process.pid = 42;
        process.mm_info = &process;
        idle.process = &idle_process;
        idle.state = thread_state::running;
        cpu.set_task(&idle);
        cpu.set_idle_task(&idle);
        cfs.init_cpu();
        rr.init_cpu();
        first.process = second.process = &process;
        first.scheduler = second.scheduler = &backend;
        first.state = thread_state::ready;
        second.state = thread_state::ready;
        first.tid = 1;
        second.tid = 2;
        backend.add(&first);
        backend.add(&second);
        idle.attributes |= thread_attributes::need_schedule;
        schedule();
        REQUIRE(cpu.get_task() == &first);
        REQUIRE(backend.scheduleable_task_count() == 1);
    }

    bool schedule()
    {
        auto &owner = cpu::current();
        uctx::RawSpinLockUninterruptibleContext guard(owner.rq_lock);
        auto *previous = owner.get_task();
        auto *next = scheduler::pick_next(owner, rr, cfs);
        previous->attributes &= ~thread_attributes::need_schedule;
        if (previous == next)
            return false;
        scheduler::commit_switch(owner, previous, next);
        switch_thread(previous, next);
        return true;
    }

    ~scheduler_fixture()
    {
        if (first_owned)
            backend.remove(&first);
        if (second_owned)
            backend.remove(&second);
        rr.destroy_cpu();
        cfs.destroy_cpu();
        host_cpu = nullptr;
    }

    void remove_second()
    {
        second_owned = false;
        backend.remove(&second);
    }
};
} // namespace

TEST_CASE("RR expires a time slice without duplicating the outgoing runnable", "[scheduler]")
{
    scheduler_fixture fixture(true);
    u64 now_ns = 100'000'000;
    fixture.cpu.edit_load_data().last_exec_account_ns = now_ns;
    for (int tick = 0; tick < 100 && !(fixture.first.attributes & task::thread_attributes::need_schedule); ++tick)
    {
        now_ns += 5'000'000;
        fixture.backend.schedule_tick(now_ns);
    }
    REQUIRE(fixture.first.attributes & task::thread_attributes::need_schedule);
    fixture.schedule();
    REQUIRE(fixture.cpu.get_task() == &fixture.second);
    REQUIRE(fixture.backend.scheduleable_task_count() == 1);
}

TEST_CASE("CFS keeps the current runnable in place when no ready task outranks it", "[scheduler][cfs]")
{
    scheduler_fixture fixture(false);
    fixture.remove_second();
    REQUIRE(fixture.cfs.scheduleable_task_count() == 0);

    fixture.first.attributes |= task::thread_attributes::need_schedule;
    REQUIRE_FALSE(fixture.schedule());

    REQUIRE(fixture.cpu.get_task() == &fixture.first);
    REQUIRE(fixture.first.state == task::thread_state::running);
    REQUIRE_FALSE(fixture.first.cfs_scheduler_data.queued);
    REQUIRE(fixture.cfs.scheduleable_task_count() == 0);
}

TEST_CASE("CFS switches when a ready task has an earlier vruntime", "[scheduler][cfs]")
{
    scheduler_fixture fixture(false);
    fixture.first.cfs_scheduler_data.vtime = 1;
    fixture.first.attributes |= task::thread_attributes::need_schedule;

    REQUIRE(fixture.schedule());

    REQUIRE(fixture.cpu.get_task() == &fixture.second);
    REQUIRE(fixture.first.state == task::thread_state::ready);
    REQUIRE(fixture.first.cfs_scheduler_data.queued);
    REQUIRE(fixture.cfs.scheduleable_task_count() == 1);
}

TEST_CASE("scheduler block requests are idempotent", "[scheduler]")
{
    for (bool realtime : {false, true})
    {
        scheduler_fixture fixture(realtime);
        fixture.backend.update_state(&fixture.second, task::thread_state::stop);
        REQUIRE_NOTHROW(fixture.backend.update_state(&fixture.second, task::thread_state::stop));
        REQUIRE(fixture.backend.scheduleable_task_count() == 0);
    }
}

TEST_CASE("scheduler removal releases and clears metadata exactly once", "[scheduler]")
{
    for (bool realtime : {false, true})
    {
        scheduler_fixture fixture(realtime);
        fixture.remove_second();
        REQUIRE(fixture.second.schedule_data == nullptr);
        REQUIRE_NOTHROW(fixture.backend.remove(&fixture.second));
        REQUIRE(fixture.backend.scheduleable_task_count() == 0);
    }
}

TEST_CASE("a wake before switch out cancels the pending block", "[scheduler]")
{
    for (bool realtime : {false, true})
    {
        scheduler_fixture fixture(realtime);
        fixture.backend.update_state(&fixture.first, task::thread_state::stop);
        REQUIRE(fixture.first.state == task::thread_state::running);
        REQUIRE(fixture.first.attributes & task::thread_attributes::block_to_stop);
        fixture.backend.update_state(&fixture.first, task::thread_state::ready);
        REQUIRE(fixture.first.state == task::thread_state::running);
        REQUIRE_FALSE(fixture.first.attributes & task::thread_attributes::block_to_stop);
        REQUIRE(fixture.backend.scheduleable_task_count() == 1);
    }
}

TEST_CASE("ordinary wakes preserve job control stops", "[scheduler]")
{
    for (bool realtime : {false, true})
    {
        scheduler_fixture fixture(realtime);
        fixture.backend.update_state(&fixture.second, task::thread_state::stop);
        fixture.second.attributes |= task::thread_attributes::job_control_stopped;
        fixture.backend.update_state(&fixture.second, task::thread_state::ready);
        REQUIRE(fixture.second.state == task::thread_state::stop);
        REQUIRE(fixture.backend.scheduleable_task_count() == 0);
        fixture.second.attributes &= ~task::thread_attributes::job_control_stopped;
        fixture.backend.update_state(&fixture.second, task::thread_state::ready);
        REQUIRE(fixture.second.state == task::thread_state::ready);
        REQUIRE(fixture.backend.scheduleable_task_count() == 1);
    }
}

TEST_CASE("late wakes cannot requeue an exiting thread", "[scheduler]")
{
    for (bool realtime : {false, true})
    {
        scheduler_fixture fixture(realtime);
        fixture.backend.update_state(&fixture.second, task::thread_state::stop);
        REQUIRE(fixture.second.exit_lifecycle.try_begin_exit());
        fixture.backend.update_state(&fixture.second, task::thread_state::ready);
        REQUIRE(fixture.second.state == task::thread_state::stop);
        REQUIRE(fixture.backend.scheduleable_task_count() == 0);
    }
}

TEST_CASE("exiting threads leave the CPU without returning to a scheduler queue", "[scheduler]")
{
    for (bool realtime : {false, true})
    {
        scheduler_fixture fixture(realtime);
        REQUIRE(fixture.first.exit_lifecycle.try_begin_exit());
        fixture.first.attributes |= task::thread_attributes::need_schedule;
        fixture.schedule();
        REQUIRE(fixture.first.state == task::thread_state::stop);
        REQUIRE(fixture.cpu.get_task() == &fixture.second);
        REQUIRE(fixture.backend.scheduleable_task_count() == 0);
    }
}

TEST_CASE("dispatch allows cooperative process exit", "[scheduler]")
{
    for (bool realtime : {false, true})
    {
        scheduler_fixture fixture(realtime);
        fixture.process.attributes |= task::process_attributes::exiting;
        fixture.backend.update_state(&fixture.first, task::thread_state::stop);
        fixture.schedule();
        REQUIRE(fixture.cpu.get_task() == &fixture.second);
    }
}

TEST_CASE("dispatch skips threads with an exit claim", "[scheduler]")
{
    for (bool realtime : {false, true})
    {
        scheduler_fixture fixture(realtime);
        REQUIRE(fixture.second.exit_lifecycle.try_begin_exit());
        fixture.backend.update_state(&fixture.first, task::thread_state::stop);
        if (!fixture.schedule())
            fixture.schedule();
        REQUIRE(fixture.cpu.get_task() == &fixture.idle);
    }
}

TEST_CASE("a late wake cannot cancel a running thread's exit", "[scheduler]")
{
    for (bool realtime : {false, true})
    {
        scheduler_fixture fixture(realtime);
        REQUIRE(fixture.first.exit_lifecycle.try_begin_exit());
        fixture.backend.update_state(&fixture.first, task::thread_state::stop);
        fixture.backend.update_state(&fixture.first, task::thread_state::ready);
        REQUIRE(fixture.first.attributes & task::thread_attributes::block_to_stop);
        REQUIRE(fixture.first.attributes & task::thread_attributes::need_schedule);
        fixture.schedule();
        REQUIRE(fixture.first.state == task::thread_state::stop);
        REQUIRE(fixture.backend.scheduleable_task_count() == 0);
    }
}

TEST_CASE("switch out preparation is idempotent", "[scheduler]")
{
    for (bool realtime : {false, true})
    {
        scheduler_fixture fixture(realtime);
        fixture.backend.prepare_switch_out(&fixture.first);
        fixture.backend.prepare_switch_out(&fixture.first);
        REQUIRE(fixture.backend.scheduleable_task_count() == 2);
        fixture.backend.update_state(&fixture.first, task::thread_state::stop);
        fixture.backend.prepare_switch_out(&fixture.first);
        fixture.backend.prepare_switch_out(&fixture.first);
        REQUIRE(fixture.backend.scheduleable_task_count() == 1);
        fixture.backend.update_state(&fixture.first, task::thread_state::ready);
        REQUIRE(fixture.backend.scheduleable_task_count() == 2);
    }
}

TEST_CASE("completed threads ignore late wakes and preserve status encoding", "[scheduler]")
{
    for (bool realtime : {false, true})
    {
        scheduler_fixture fixture(realtime);
        REQUIRE(fixture.second.exit_lifecycle.try_begin_exit());
        REQUIRE(fixture.second.status_attributes() & task::thread_attributes::exit_pending);
        REQUIRE_FALSE(fixture.second.attributes & task::thread_attributes::exit_pending);
        fixture.remove_second();
        fixture.second.state = task::thread_state::destroy;
        REQUIRE(fixture.second.exit_lifecycle.complete_exit());
        REQUIRE_FALSE(fixture.second.status_attributes() & task::thread_attributes::exit_pending);
        REQUIRE(static_cast<unsigned>(fixture.second.state.load()) == 3);
        REQUIRE_NOTHROW(fixture.backend.update_state(&fixture.second, task::thread_state::ready));
        REQUIRE(fixture.second.state == task::thread_state::destroy);
        REQUIRE(fixture.backend.scheduleable_task_count() == 0);
    }
}

TEST_CASE("a process with released execution resources cannot be dispatched", "[scheduler]")
{
    for (bool realtime : {false, true})
    {
        for (auto flags : {task::process_attributes::no_thread, task::process_attributes::destroy,
                           task::process_attributes::userspace})
        {
            scheduler_fixture fixture(realtime);
            fixture.process.attributes = flags;
            fixture.process.mm_info = nullptr;
            fixture.backend.update_state(&fixture.first, task::thread_state::stop);
            if (!fixture.schedule())
                fixture.schedule();
            REQUIRE(fixture.cpu.get_task() == &fixture.idle);
        }
    }
}

TEST_CASE("migration transfers queue membership and policy metadata", "[scheduler]")
{
    for (bool realtime : {false, true})
    {
        scheduler_fixture fixture(realtime);
        auto *source_data = fixture.second.schedule_data;
        cpu::cpu_data_t target_cpu;
        task::thread_t target_idle;
        target_idle.process = &fixture.idle_process;
        target_idle.state = task::thread_state::running;
        target_cpu.set_idle_task(&target_idle);
        target_cpu.set_task(&target_idle);
        host_cpu = &target_cpu;
        host_cpu_index = 1;
        fixture.cfs.init_cpu();
        fixture.rr.init_cpu();
        {
            uctx::RawSpinLockUninterruptibleContext source_guard(fixture.cpu.rq_lock);
            uctx::RawSpinLockUninterruptibleContext target_guard(target_cpu.rq_lock);
            fixture.backend.migrate(&fixture.second, fixture.cpu, target_cpu);
        }
        REQUIRE(fixture.backend.scheduleable_task_count(fixture.cpu) == 0);
        REQUIRE(fixture.second.schedule_data == source_data);
        REQUIRE(fixture.second.cpuid == 1);
        REQUIRE(fixture.second.schedule_data != nullptr);
        REQUIRE(fixture.backend.scheduleable_task_count() == 1);
        target_idle.attributes |= task::thread_attributes::need_schedule;
        fixture.schedule();
        REQUIRE(target_cpu.get_task() == &fixture.second);
        REQUIRE(fixture.backend.scheduleable_task_count() == 0);
        fixture.remove_second();
        fixture.rr.destroy_cpu();
        fixture.cfs.destroy_cpu();
        host_cpu = &fixture.cpu;
        host_cpu_index = 0;
    }
}

TEST_CASE("kernel process workers are distinct from the CPU idle thread", "[scheduler]")
{
    for (bool realtime : {false, true})
    {
        scheduler_fixture fixture(realtime);
        fixture.first.process = &fixture.idle_process;
        fixture.second.process = &fixture.idle_process;
        fixture.backend.update_state(&fixture.second, task::thread_state::stop);
        fixture.backend.update_state(&fixture.second, task::thread_state::ready);
        REQUIRE(fixture.backend.scheduleable_task_count() == 1);
        fixture.backend.prepare_switch_out(&fixture.first);
        REQUIRE(fixture.backend.scheduleable_task_count() == 2);
    }
}

TEST_CASE("CFS affinity refresh changes migration eligibility", "[scheduler][cfs]")
{
    scheduler_fixture fixture(false);
    auto &cpu = fixture.cpu;
    uctx::RawSpinLockUninterruptibleContext guard(cpu.rq_lock);
    fixture.cfs.set_affinity(&fixture.second, task::cpu_mask_t(1), cpu);
    REQUIRE(fixture.cfs.get_migratable_task(cpu, 1, false) == nullptr);
    fixture.cfs.set_affinity(&fixture.second, task::cpu_mask_t(2), cpu);
    REQUIRE(fixture.cfs.get_migratable_task(cpu, 1, true) == &fixture.second);
    REQUIRE(fixture.cfs.pick_next(cpu) == &fixture.first);
}

TEST_CASE("CFS anchors new and woken threads at the CPU virtual time", "[scheduler][cfs]")
{
    scheduler_fixture fixture(false);
    auto &cpu = fixture.cpu;
    uctx::RawSpinLockUninterruptibleContext guard(cpu.rq_lock);
    fixture.cfs.update_state(&fixture.second, task::thread_state::stop, cpu);
    fixture.first.cfs_scheduler_data.vtime = 5000;
    const u64 now_ns = 100'000'000;
    cpu.edit_load_data().last_exec_account_ns = now_ns - 5'000'000;
    fixture.cfs.schedule_tick(now_ns);
    fixture.cfs.update_state(&fixture.second, task::thread_state::ready, cpu);
    REQUIRE(fixture.second.cfs_scheduler_data.vtime == 5000);
    task::thread_t third;
    third.process = &fixture.process;
    third.state = task::thread_state::ready;
    third.scheduler = &fixture.cfs;
    third.tid = 3;
    fixture.cfs.add(&third, cpu);
    REQUIRE(third.cfs_scheduler_data.vtime == 6024);
    fixture.cfs.remove(&third, cpu);
}

TEST_CASE("CFS nice weights map [-20, 19] monotonically to vtime_delta", "[scheduler][cfs]")
{
    const u64 delta_m20 = task::scheduler::cfs_vtime_delta_for_nice(-20);
    const u64 delta_0 = task::scheduler::cfs_vtime_delta_for_nice(0);
    const u64 delta_p10 = task::scheduler::cfs_vtime_delta_for_nice(10);
    const u64 delta_p19 = task::scheduler::cfs_vtime_delta_for_nice(19);
    REQUIRE(delta_m20 == 11);
    REQUIRE(delta_0 == 1024);
    REQUIRE(delta_p10 > delta_0 * 8);
    REQUIRE(delta_p19 > delta_p10 * 5);
    for (i8 n = -19; n <= 19; ++n)
    {
        REQUIRE(task::scheduler::cfs_vtime_delta_for_nice(n) >= task::scheduler::cfs_vtime_delta_for_nice(n - 1));
    }
}

TEST_CASE("CFS migration re-anchors vruntime to destination min_vruntime with clamped delta", "[scheduler][cfs]")
{
    scheduler_fixture fixture(false);
    auto &source_cpu = fixture.cpu;
    cpu::cpu_data_t target_cpu;
    task::thread_t target_idle;
    target_idle.process = &fixture.idle_process;
    target_idle.state = task::thread_state::running;
    target_cpu.set_idle_task(&target_idle);
    target_cpu.set_task(&target_idle);

    task::thread_t target_runner;
    target_runner.process = &fixture.process;
    target_runner.state = task::thread_state::ready;
    target_runner.scheduler = &fixture.cfs;
    target_runner.tid = 10;

    auto *previous_cpu = host_cpu;
    host_cpu = &target_cpu;
    host_cpu_index = 1;
    fixture.cfs.init_cpu();
    fixture.rr.init_cpu();
    {
        uctx::RawSpinLockUninterruptibleContext guard(target_cpu.rq_lock);
        fixture.cfs.add(&target_runner, target_cpu);
    }
    target_idle.attributes |= task::thread_attributes::need_schedule;
    REQUIRE(fixture.schedule());
    REQUIRE(target_cpu.get_task() == &target_runner);
    target_runner.cfs_scheduler_data.vtime = 20000;
    {
        uctx::RawSpinLockUninterruptibleContext guard(target_cpu.rq_lock);
        const u64 now_ns = 100'000'000;
        target_cpu.edit_load_data().last_exec_account_ns = now_ns - 5'000'000;
        fixture.cfs.schedule_tick(now_ns); // destination min_vruntime advances to 21024
    }

    // Keep host_cpu pointed at target_cpu so target_cpu.id() returns 1 while source_cpu.id() returns 0.
    // Give source thread a large lag relative to source min_vruntime (0) so it clamps to max_vtime_lag (10240).
    {
        uctx::RawSpinLockUninterruptibleContext source_guard(source_cpu.rq_lock);
        uctx::RawSpinLockUninterruptibleContext target_guard(target_cpu.rq_lock);
        fixture.second.cfs_scheduler_data.vtime = 50000;
        fixture.cfs.migrate(&fixture.second, source_cpu, target_cpu);
    }
    REQUIRE(fixture.second.cpuid == 1);
    REQUIRE(fixture.second.cfs_scheduler_data.vtime == 31264);

    {
        uctx::RawSpinLockUninterruptibleContext guard(target_cpu.rq_lock);
        fixture.cfs.remove(&fixture.second, target_cpu);
        fixture.cfs.remove(&target_runner, target_cpu);
        fixture.first_owned = true;
        fixture.second_owned = false;
    }
    fixture.cfs.destroy_cpu();
    fixture.rr.destroy_cpu();
    host_cpu = previous_cpu;
    host_cpu_index = 0;
}

TEST_CASE("ticket spinlock serializes concurrent critical sections", "[scheduler][lock]")
{
    lock::spinlock_t lock;
    int value = 0;
    std::thread workers[8];
    for (auto &worker : workers)
        worker = std::thread([&] {
            for (int iteration = 0; iteration < 2000; ++iteration)
            {
                lock.lock();
                ++value;
                lock.unlock();
            }
        });
    for (auto &worker : workers)
        worker.join();
    REQUIRE(value == 16000);
    REQUIRE(lock.try_lock());
    REQUIRE_FALSE(lock.try_lock());
    lock.unlock();
}

TEST_CASE("a waiting writer prevents new read lock admissions", "[scheduler][lock]")
{
    lock::rw_lock_t lock;
    std::atomic<int> order{0};
    std::atomic<int> writer_order{0};
    std::atomic<int> reader_order{0};
    lock.lock_read();
    std::thread writer([&] {
        lock.lock_write();
        writer_order = ++order;
        lock.unlock_write();
    });
    while (lock.try_lock_read())
    {
        lock.unlock_read();
        std::this_thread::yield();
    }
    std::thread reader([&] {
        lock.lock_read();
        reader_order = ++order;
        lock.unlock_read();
    });
    lock.unlock_read();
    writer.join();
    reader.join();
    REQUIRE(writer_order == 1);
    REQUIRE(reader_order == 2);
}
