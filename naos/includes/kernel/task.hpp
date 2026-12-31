#pragma once
#include "arch/task.hpp"
#include "cpu.hpp"
#include "freelibcxx/allocator.hpp"
#include "freelibcxx/vector.hpp"
#include "kernel/boot_dependency.hpp"
#include "kernel/common.hpp"
#include "kernel/mm/new.hpp"
#include "kernel/mutex.hpp"
#include "kernel/task/debug_session.hpp"
#include "kernel/task/image_lease.hpp"
#include "kernel/task/process_start_lifecycle.hpp"
#include "kernel/task/profile_session.hpp"
#include "kernel/task/thread_lifecycle.hpp"
#include "kernel/time.hpp"
#include "lock.hpp"
#include "naos/abi.h"
#include "resource.hpp"
#include "signal.hpp"
#include "types.hpp"
#include "wait.hpp"
#include <memory>
#include <utility>
namespace naos::data_plane
{
class memory_object;
} // namespace naos::data_plane

namespace task::scheduler
{
class scheduler;
}

namespace dev::tty
{
class terminal_identity;
}

namespace task
{

struct thread_start_info_t
{
    void *userland_entry;
    u64 userland_stack_offset;
    void *args;
    void *tcb;
};

typedef void (*thread_start_func)(thread_start_info_t *);

/// 65536
extern const thread_id max_thread_id;

/// 1048576
extern const process_id max_process_id;

/// 65536
extern const group_id max_group_id;

extern const session_id max_session_id;

struct thread_t;
struct process_args_t;
struct session_t;
struct process_group_t;

namespace scheduler
{
struct rr_thread_metadata
{
    i64 rest_span_ns = 0;
    thread_t *previous = nullptr;
    thread_t *next = nullptr;
    bool queued = false;
    bool blocked = false;
};

struct cfs_thread_metadata
{
    i64 vtime = 0;
    u64 vtime_delta = 1024;
    u64 vtime_remainder = 0;
    thread_t *thread = nullptr;
    cfs_thread_metadata *left = nullptr;
    cfs_thread_metadata *right = nullptr;
    cfs_thread_metadata *blocked_previous = nullptr;
    cfs_thread_metadata *blocked_next = nullptr;
    u64 subtree_affinity_mask = 0;
    u8 height = 1;
    bool queued = false;
    bool blocked = false;
};
} // namespace scheduler

namespace process_attributes
{
enum attributes : flag_t
{
    destroy = 1,
    no_thread = 2,
    userspace = 4,
    job_control_cleanup_done = 8,
    job_control_stopped = 16,
    exiting = 32,
    exec_in_progress = 64,
};
} // namespace process_attributes

struct statistics_t
{
    // CPU accounting is expressed in monotonic microseconds, matching the
    // Process wait ABI and POSIX timeval precision.
    u64 user_time = 0;
    u64 iowait_time = 0;
    u64 sys_time = 0;
    u64 intr_time = 0;
    u64 soft_intr_time = 0;
    /// Exit-time memory counters captured before the address space is
    /// destroyed. Page faults are currently a single total; the rusage
    /// adapter reports them as minor faults until the VM layer distinguishes
    /// major I/O faults.
    u64 page_faults = 0;
    u64 peak_rss_pages = 0;
    u64 user_stack_pages = 0;
    u64 signals_delivered = 0;
    u64 voluntary_context_switches = 0;
    u64 involuntary_context_switches = 0;
    u64 text_pages = 0;
    u64 resident_pages = 0;
};

struct memory_accounting_t
{
    u64 process_count = 0;
    u64 thread_count = 0;
    u64 live_thread_count = 0;
    u64 vma_count = 0;
    u64 virtual_pages = 0;
    u64 mapped_pages = 0;
    u64 rss_pages = 0;
    u64 private_pages = 0;
    u64 shared_pages = 0;
    u64 committed_pages = 0;
    u64 anonymous_pages = 0;
    u64 file_cache_pages = 0;
    u64 kernel_stack_pages = 0;
    u64 user_stack_pages = 0;
    u64 page_faults = 0;
    u64 peak_rss_pages = 0;
    u64 user_time_us = 0;
    u64 system_time_us = 0;
    u64 context_switches = 0;
    u64 voluntary_context_switches = 0;
    u64 involuntary_context_switches = 0;
    u64 running_threads = 0;
    u64 sleeping_threads = 0;
    u64 zombie_threads = 0;
    u64 primary_cpu_affinity_mask = 0;
    i64 primary_nice = 0;
    u64 primary_wait_reason = 0;
    u64 primary_cpu_id = 0;
    u64 primary_static_priority = 0;
};

struct process_credentials_t
{
    u32 ruid = 0;
    u32 euid = 0;
    u32 suid = 0;
    u32 rgid = 0;
    u32 egid = 0;
    u32 sgid = 0;
    u32 flags = 0;
    u32 group_count = 0;
    u32 groups[NA_PROCESS_MAX_GROUPS]{};
    u64 cred_generation = 1;
};

struct process_credentials_update_t
{
    u32 mask = 0;
    u32 ruid = 0;
    u32 euid = 0;
    u32 suid = 0;
    u32 rgid = 0;
    u32 egid = 0;
    u32 sgid = 0;
    u32 flags = 0;
    u32 group_count = 0;
    u32 groups[NA_PROCESS_MAX_GROUPS]{};
};

/// The process struct
struct process_t
{
    process_id pid;
    /// Process IDs are monotonic for the boot lifetime and are never reused.
    u64 start_time_ns = 0;
    char name[32]{};
    /// NUL-terminated argv joined with single spaces. This is dynamically
    /// sized because Process.get_command_line writes into an external
    /// MemoryObject instead of placing a fixed array in ProcessStatus.
    freelibcxx::vector<byte> command_line;
    lock::spinlock_t command_line_lock;
    std::atomic_uint64_t attributes;
    process_id parent_pid;     ///< The parent process id
    void *mm_info;             ///< Memory map infomation
    resource_table_t resource; ///< Resource table
    /// Explicit bootstrap console capabilities; there is no fd-number keyed
    /// kernel object table.
    na_handle_t console_in_handle = NA_HANDLE_INVALID;
    na_handle_t console_out_handle = NA_HANDLE_INVALID;
    na_handle_t console_err_handle = NA_HANDLE_INVALID;
    /// A native child consumes this endpoint exactly once during startup.
    na_handle_t bootstrap_channel_handle = NA_HANDLE_INVALID;
    /// Optional scoped ServiceDirectory installed by the kernel for an early
    /// platform service. It is consumed only as a lookup view during the
    /// early-service bootstrap and never grants service registration rights.
    na_handle_t early_service_directory_handle = NA_HANDLE_INVALID;
    /// Replace normal bootstrap stdout/stderr with a kernel klog stream.
    bool klog_stdio = false;
    /// Handles carried across an in-place exec.  The old image has already
    /// consumed its bootstrap channel, so the new image receives the
    /// namespace directly from the retained resource table on its first
    /// bootstrap call.
    na_handle_t exec_root_directory = NA_HANDLE_INVALID;
    na_handle_t exec_current_directory = NA_HANDLE_INVALID;
    na_handle_t exec_service_directory = NA_HANDLE_INVALID;
    lock::mutex_t exec_bootstrap_lock;
    freelibcxx::vector<na_process_fd_entry_t> exec_inherited_fds;
    std::atomic_bool exec_bootstrap_pending{false};
    std::atomic_bool managed_bootstrap_pending{false};
    u8 managed_boot_role = 0;
    bool managed_daemon = false;
    bool managed_process_spawn = false;
    handle_t<boot::expected_dependencies> managed_dependencies;
    void (*managed_slot_release)(void *, u32, process_id, bool started) = nullptr;
    void *managed_slot_context = nullptr;
    u32 managed_policy_id = 0;
    /// Exact sealed main image authorized for a managed loader-first handoff.
    khandle managed_main_image;
    std::atomic_bool bootstrap_consumed{false};
    /// Identifies the current image even after the one-shot loader handoff.
    std::atomic_uint64_t exec_generation{1};
    handle_t<image_lease> observation;
    handle_t<debug_session_state> debug_session;
    handle_t<profile_session_state> profile_session;
    std::atomic<profile_session_state *> profile_session_irq{nullptr};
    /// The nonzero generation authorizes one image_enter by the main thread.
    std::atomic_uint64_t loader_generation{0};
    na_handle_t pending_loader_target = NA_HANDLE_INVALID;
    std::atomic<process_start_state> start_state{process_start_state::unstarted};
    void *thread_id_gen;
    wait_queue_t wait_queue;
    wait_queue_t child_wait_queue;
    kobject completion_readiness{kobject::type_e::unknown};
    kobject signal_readiness{kobject::type_e::unknown};
    std::atomic_int wait_counter;
    std::atomic_bool wait_claimed;
    std::atomic_bool wait_stop_reported{false};
    i64 last_stop_signal = 0;
    std::atomic_uint64_t child_wait_generation;
    std::atomic_uint64_t capability_refs;
    std::atomic_uint64_t internal_refs{0};
    std::atomic_bool storage_released;
    std::atomic_uint64_t thread_count{0};
    std::atomic_bool exit_cleanup_started{false};
    std::atomic_uint64_t signals_delivered{0};
    /// IPC calls from threads that have exited; live-thread counts are
    /// aggregated from each thread's local counter on snapshot.
    u64 ipc_calls = 0;
    /// Default scheduling attributes inherited by newly created threads.
    std::atomic<u64> default_cpumask{0xFFFFFFFFFFFFFFFFULL};
    std::atomic<i8> default_nice{0};
    /// OOM killer score adjustment (-1000 = exempt/protected, +1000 = kill first).
    std::atomic<i16> oom_score_adj{0};
    /// Set once the kernel OOM killer has targeted this process so retries pick a fresh victim.
    std::atomic<bool> oom_killed{false};
    lock::spinlock_t credentials_lock;
    process_credentials_t credentials{};

    thread_t *main_thread;
    u64 ret_val;
    signal_num_t exit_signal = 0;
    statistics_t statistics{};

    lock::spinlock_t thread_list_lock;
    void *thread_list; ///< The threads belong to process
    void *schedule_data;
    signal_pack_t signal_pack;

    /// Session and process-group membership used by job control.
    ::session_id session_id = 0;
    group_id process_group_id = 0;
    session_t *session = nullptr;
    process_group_t *process_group = nullptr;
    dev::tty::terminal_identity *controlling_terminal = nullptr;
    handle_t<dev::tty::terminal_identity> controlling_terminal_ref;

    /// Only meaningful on the session leader. The value is shared through the
    /// session leader rather than duplicated in every process in the session.
    group_id foreground_process_group = 0;
    process_t();
    bool reaped() const { return (attributes.load(std::memory_order_acquire) & process_attributes::destroy) != 0; }
};

/// Marks the current process as exclusively preparing an in-place exec.
/// Construct this before reading the exec fd snapshot so sibling threads
/// cannot close descriptors between validation and the address-space switch.
class exec_admission_t
{
  public:
    explicit exec_admission_t(process_t *process);
    ~exec_admission_t();

    exec_admission_t(const exec_admission_t &) = delete;
    exec_admission_t &operator=(const exec_admission_t &) = delete;

    bool acquired() const { return process_ != nullptr; }
    bool owns(const process_t *process) const { return process_ == process; }
    void release();

  private:
    process_t *process_ = nullptr;
};

struct job_control_info
{
    session_id session = 0;
    group_id process_group = 0;
    group_id foreground_process_group = 0;
    bool has_controlling_tty = false;
};

/// A process capability keeps the process state alive after the parent reaps
/// it.  The user-visible identity is the resource-table handle, never pid.
class process_object final : public kobject
{
  public:
    explicit process_object(process_t *process);
    handle_t<image_lease> image_access;
    ~process_object() override;

    static constexpr type_e type_of() { return type_e::process; }

    process_t *process() { return process_; }
    const process_t *process() const { return process_; }
    na_signal_t capability_signals() const override;
    u64 capability_state() const override;

  private:
    const kobject &readiness_source() const noexcept override;
    process_t *process_;
};

// Kernel-only pin for lease validation. Never install this unfiltered into a resource table.
handle_t<process_object> pin_observation_process(u64 instance, const process_t *grantor = nullptr);
bool process_has_business_thread_locked(const process_t &process, thread_id tid);
thread_id create_managed_thread(process_t *target, handle_t<image_lease> lease, handle_t<managed_thread_state> state,
                                void *entry, void *stack_top, void *tcb, u64 start_arg);

struct process_snapshot_entry
{
    process_id pid = 0;
    khandle object;
};

enum class thread_state : u8
{
    ready = 0, ///< Can schedule
    running,   ///< Running at a CPU
    stop,      ///< Can't reschedule
    destroy,
};

struct thread_snapshot_entry
{
    u64 sample_time_ns = 0;
    u64 clock_domain = 0;
    thread_id tid = 0;
    thread_state state{};
    flag_t attributes = 0;
    u32 cpu_id = 0;
    u8 static_priority = 0;
    i8 dynamic_priority = 0;
    u64 user_time_us = 0;
    u64 system_time_us = 0;
    u64 cpu_affinity_mask = 0;
    u64 runnable_time_ns = 0;
    u64 blocked_time_ns = 0;
    u64 context_switches = 0;
    u64 voluntary_context_switches = 0;
    u64 involuntary_context_switches = 0;
    u64 wait_reason = 0;
    u64 validity = 0;
    u64 page_faults = 0;
    u64 syscalls = 0;
    u64 ipc_calls = 0;
    u64 wakeups = 0;
    u64 preemptions = 0;
    u64 migrations_in = 0;
    u64 migrations_out = 0;
    char name[32]{};
};

namespace thread_attributes
{
enum attributes : flag_t
{
    need_schedule = 1,
    block_to_stop = 4,
    voluntary_context_switch = 1UL << 10,
    detached = 8,
    main = 16,
    real_time = 32,
    job_control_stopped = 256,
    exit_pending = 512, ///< Exported status bit; the exit lifecycle owns the internal state.
    exit_wakeup_pending = 1UL << 11,
};
} // namespace thread_attributes
struct preempt_t
{
  private:
    std::atomic_int preempt_counter;

  public:
    bool preemptible() { return preempt_counter == 0; }
    void enable_preempt() { preempt_counter--; }
    void disable_preempt() { preempt_counter++; }
    int get() const { return preempt_counter.load(); }
    void set(int val) { preempt_counter.store(val); }
    preempt_t()
        : preempt_counter(0)
    {
    }
};

struct cpu_mask_t
{
    std::atomic<u64> mask{~u64{0}};
    cpu_mask_t() = default;
    cpu_mask_t(u64 value)
        : mask(value)
    {
    }
    cpu_mask_t(const cpu_mask_t &other)
        : mask(other.mask.load(std::memory_order_relaxed))
    {
    }
    cpu_mask_t &operator=(const cpu_mask_t &other)
    {
        mask.store(other.mask.load(std::memory_order_relaxed), std::memory_order_relaxed);
        return *this;
    }
};

/// The thread struct
struct thread_t
{
    static constexpr u32 signal_frame_capacity = 8;
    struct signal_restore_state
    {
        regs_t regs{};
        u64 user_frame = 0;
        u64 signal_mask = 0;
        bool syscall_origin = false;
        u8 sse_state[832]{};
    };

    static constexpr u32 direct_io_lease_capacity = 16;
    struct direct_io_range
    {
        u16 first_port = 0;
        u32 port_count = 0;
    };

    std::atomic<thread_state> state;
    std::atomic_ulong attributes;
    thread_id tid;
    char name[32]{};
    process_t *process;
    scheduler::scheduler *scheduler;
    void *schedule_data;
    scheduler::cfs_thread_metadata cfs_scheduler_data;
    scheduler::rr_thread_metadata rr_scheduler_data;
    void (*scheduler_cleanup)(u64) = nullptr;
    u64 scheduler_cleanup_data = 0;
    thread_t *scheduler_cleanup_next = nullptr;
    ::arch::task::register_info_t *register_info;
    /// The kernel context RSP value
    void *kernel_stack_top;
    void *user_stack_top;
    void *user_stack_bottom;
    thread_lifecycle exit_lifecycle;
    std::atomic_bool join_requested{false};
    /// Non-null only for a managed auxiliary thread bound to an observation lease.
    handle_t<image_lease> managed_lease;
    handle_t<managed_thread_state> managed_state;
    std::atomic_bool in_syscall{false};
    bool reclaiming = false;

    /// Direct I/O leases are kernel-owned and never represented as user
    /// handles. They are populated only after scoped capability admission
    /// binds each range to this execution thread; an empty set is explicit
    /// all-deny.
    direct_io_range direct_io_leases[direct_io_lease_capacity]{};
    u32 direct_io_lease_count = 0;
    lock::mutex_t direct_io_lease_update_lock;
    lock::spinlock_t direct_io_lease_lock;
    std::atomic_uint64_t direct_io_lease_generation{1};

    /// from 0 - 255, 0 is the highest priority, 100 - 139 to user thread, default is 125
    u8 static_priority = 0;
    /// dynamic priority
    ///
    /// -128 - 128, minimum value means a CPU bound thread, maximum value means a IO
    /// bound thread, the default value is 0.
    i8 dynamic_priority = 0;
    /// run in cpu core
    std::atomic<u32> cpuid{0};
    cpu_mask_t cpumask;
    statistics_t statistics;
    std::atomic_uint64_t runnable_time_ns{0};
    std::atomic_uint64_t blocked_time_ns{0};
    std::atomic_uint64_t state_since_ns{0};
    std::atomic_uint32_t wake_source_cpu{~u32{0}};
    std::atomic_uint64_t context_switches{0};
    std::atomic_uint64_t voluntary_switches{0};
    std::atomic_uint64_t involuntary_switches{0};
    std::atomic_uint64_t page_faults{0};
    std::atomic_uint64_t syscalls{0};
    std::atomic_uint64_t ipc_calls{0};
    std::atomic_uint64_t wakeups{0};
    std::atomic_uint64_t preemptions{0};
    std::atomic_uint64_t migrations_in{0};
    std::atomic_uint64_t migrations_out{0};
    /// Full-nohz boundary accounting accumulates raw TSC cycles here; reads
    /// convert to microseconds with the shared TSC frequency.
    std::atomic_uint64_t user_cycles{0};
    std::atomic_uint64_t sys_cycles{0};
    std::atomic<block_reason> wait_reason{block_reason::none};
    std::atomic_bool state_metrics_valid{true};
    preempt_t preempt_data;
    u32 inline_dispatch_depth = 0;
    wait_queue_t wait_queue;
    std::atomic_int wait_counter;
    // Per-thread epoll syscall scratch keeps the common readiness buffer alive
    // across waits without sharing storage between concurrent waiters.
    freelibcxx::vector<na_epoll_event_t> epoll_wait_events;
    u64 error_code = 0;
    /// Signal masks are per-thread; dispositions and pending events are
    /// shared by the process.
    std::atomic_uint64_t signal_block_mask{0};
    std::atomic_uint64_t signal_wakeup_sequence{0};
    signal_restore_state signal_restore[signal_frame_capacity]{};
    u32 signal_depth = 0;
    std::atomic<wait_queue_t *> do_wait_queue_now{nullptr};
    wait_context_t async_wait_context;
    std::atomic_uint32_t wait_queue_wake_refs{0};
    /// Timer used to wake a thread blocked in sleep().
    u64 sleep_watcher = 0;
    /// Timer used by a blocking wait with a deadline.
    u64 wait_timeout_watcher = 0;
    void *tcb = 0;
    process_args_t *pending_start_arguments = nullptr;

    // A fault-safe usercopy temporarily arms the page-fault dispatcher with
    // a recovery continuation.  These fields are per-thread because a
    // process may have concurrent syscalls touching different user buffers.
    volatile bool usercopy_active = false;
    volatile u64 usercopy_resume = 0;
    volatile u64 usercopy_instruction = 0;
    volatile u64 usercopy_user_begin = 0;
    volatile u64 usercopy_user_end = 0;

    void wake_from_sleep(timeclock::microsecond_t) noexcept;

    thread_t();

    flag_t status_attributes() const
    {
        auto result = attributes.load(std::memory_order_acquire);
        if (exit_lifecycle.phase() == thread_lifecycle_phase::exiting && state != thread_state::destroy)
            result |= thread_attributes::exit_pending;
        return result;
    }
};

inline constexpr u64 cpumask_none = 0xFFFFFFFFFFFFFFFF;

void init();
bool has_init();
/// Refresh the current user address space's shared kernel mappings after a
/// kernel vmalloc/vfree operation updates the canonical kernel page table.
void sync_current_kernel_space();
void start_task_idle();
void switch_thread(thread_t *old, thread_t *new_task);
void complete_switch_arch();
void transition_thread_state(thread_t *thread, thread_state state);

/// Install or revoke the kernel-internal direct-I/O lease associated with a
/// thread.  No userspace syscall exposes this mutation.
u64 direct_io_lease_generation(const thread_t *thread);
bool direct_io_lease_generation_is_current(const thread_t *thread, u64 generation);
bool set_direct_io_lease(thread_t *thread, u64 generation, u16 first_port, u32 port_count);
bool release_direct_io_lease(thread_t *thread, u64 generation, u16 first_port, u32 port_count);
void revoke_direct_io_lease(thread_t *thread);

namespace create_thread_flags
{
enum create_thread_flags : flag_t
{
    immediately = 1,
    noreturn = 4,

    real_time_rr = 4096,
    pin_current_cpu = 8192,
    detached = 16384,
};
} // namespace create_thread_flags

namespace create_process_flags
{
enum create_process_flags : flag_t
{
    noreturn = 1UL,
    binary_file = 1UL << 1,
    real_time_rr = 1UL << 2,
    pin_current_cpu = 8192,
    deferred_start = 1UL << 3,
    interpreter_first = 1UL << 4,

    no_shared_root = 1UL << 20,
    no_shared_work_dir = 1UL << 21,

    no_shared_stdin = 1UL << 22,
    no_shared_stderror = 1UL << 23,
    no_shared_stdout = 1UL << 24,
    no_shared_files = 1UL << 25,
};
} // namespace create_process_flags

struct args_array_item_t
{
    u32 size;
    u32 offset;
    args_array_item_t(u32 size, u32 offset)
        : size(size)
        , offset(offset)
    {
    }
};

struct process_args_t
{
    void *program_header;
    u64 program_header_entry_size;
    u64 program_header_count;
    u64 base_address;
    u64 hwcap;
    freelibcxx::vector<byte> data;
    freelibcxx::vector<args_array_item_t> argv;
    freelibcxx::vector<args_array_item_t> env;
    process_args_t(freelibcxx::Allocator *allocator, freelibcxx::Allocator *data_allocator)
        : program_header(nullptr)
        , program_header_entry_size(0)
        , program_header_count(0)
        , base_address(0)
        , hwcap(0)
        , data(data_allocator)
        , argv(allocator)
        , env(allocator)
    {
    }

    const char *path() const { return reinterpret_cast<const char *>(data.data()); }
};

struct process_args_deleter
{
    void operator()(process_args_t *args) const;
};
using process_args_ptr = std::unique_ptr<process_args_t, process_args_deleter>;

thread_t *create_thread(process_t *process, thread_start_func start_func, void *userland_entry, void *arg, flag_t flags,
                        void *tcb = nullptr, thread_id *created_tid = nullptr);
NoReturn void enter_userland(thread_t *thread, u64 stack_offset, void *entry, u64 args, void *tcb = nullptr);
NoReturn void enter_userland_start(thread_start_info_t *info);

na_status_t capture_process_args(u64 path, u64 argv, u64 envp, process_args_ptr &result);
process_args_ptr make_boot_process_args(const char *path);
na_status_t image_enter(const na_image_enter_frame_t &frame);

process_t *create_process(handle_t<naos::data_plane::memory_object> object, khandle backing,
                          process_args_ptr process_args, flag_t flags, khandle pager = {},
                          process_t *parent_override = nullptr);

/// Publish a process created with create_process_flags::deferred_start.
bool start_process(process_t *process, i64 *start_error = nullptr);

/// Tear down a process that has a prepared but never scheduled main thread.
void abort_unstarted_process(process_t *process);

process_t *create_kernel_process(const char *name, thread_start_func start_func, void *arg, flag_t flags);

int fork();

int execve(handle_t<naos::data_plane::memory_object> interpreter, khandle interpreter_backing,
           na_handle_t target_handle, process_args_ptr process_args, exec_admission_t &admission,
           na_handle_t root_directory, na_handle_t current_directory, na_handle_t service_directory,
           freelibcxx::vector<na_process_fd_entry_t> &&inherited_fds,
           freelibcxx::vector<na_handle_t> &&close_on_exec_handles);

NoReturn void do_exit(i64 value);

bool do_sleep(timeclock::microsecond_t duration);

i64 wait_process_children(process_t *parent, i64 requested_pid, flag_t flags, i64 &ret, process_id &waited_pid,
                          statistics_t &statistics, khandle *waited_process = nullptr);
i64 wait_process_children(process_t *parent, i64 requested_pid, flag_t flags, i64 &ret, process_id &waited_pid,
                          statistics_t &statistics, freelibcxx::function_ref<bool()> interrupt,
                          freelibcxx::function_ref<void(wait_queue_t *)> register_wait_queue,
                          khandle *waited_process = nullptr);
i64 wait_process_handle(process_t *parent, process_t *target, flag_t flags, i64 &ret, process_id &waited_pid,
                        statistics_t &statistics);
i64 wait_process_handle(process_t *parent, process_t *target, flag_t flags, i64 &ret, process_id &waited_pid,
                        statistics_t &statistics, freelibcxx::function_ref<bool()> interrupt,
                        freelibcxx::function_ref<void(wait_queue_t *)> register_wait_queue);
i64 open_process_handle(process_t *caller, i64 requested_pid, khandle &object);

NoReturn void do_exit_thread(i64 ret);
u64 detach_thread(thread_t *thd);
u64 join_thread(thread_t *thd, i64 &ret);

thread_t *find_kernel_stack_thread(void *stack_ptr);

namespace exit_control_flags
{
enum : flag_t
{
    core_dump = 2,
};
} // namespace exit_control_flags

void stop_thread(thread_t *thread, flag_t flags);
void continue_thread(thread_t *thread, flag_t flags);
void stop_process(process_t *process, flag_t flags = 0);
void continue_process(process_t *process, flag_t flags = 0);

/// Wake waiters in this process whose thread mask allows the queued signal.
void notify_signal_waiters(process_t *process, signal_num_t signal);

process_t *find_pid(process_id pid);
bool set_process_oom_score_adj(process_id pid, i16 score_adj) noexcept;
i16 get_process_oom_score_adj(process_id pid) noexcept;
bool kill_oom_victim(u64 total_usable_pages) noexcept;
/// Open a bounded, PID-ordered snapshot of process capabilities. The returned
/// objects keep exited processes alive until the caller transfers or drops
/// them; `next_pid` is zero when the page is complete.
i64 open_process_snapshot(process_id after_pid, u64 limit, freelibcxx::vector<process_snapshot_entry> &entries,
                          process_id &next_pid);
i64 open_process_control_handle(process_id pid, khandle &out);
i64 snapshot_all_processes(freelibcxx::vector<process_snapshot_entry> &entries);
i64 set_process_cpu_affinity(process_t *target, thread_id tid, u64 cpu_mask, u64 &effective_mask);
i64 get_process_cpu_affinity(process_t *target, thread_id tid, u64 &cpu_mask, u64 &online_mask);
i64 set_process_nice(process_t *target, thread_id tid, i32 nice, bool allow_elevate, i32 &effective_nice);

i64 open_thread_snapshot(process_t *process, thread_id after_tid, u64 limit,
                         freelibcxx::vector<thread_snapshot_entry> &entries, thread_id &next_tid);
u64 process_ipc_calls(process_t *process);

na_status_t read_process_command_line(process_t *process, naos::data_plane::memory_object &buffer, u64 size,
                                      u64 &actual_bytes, u64 &required_bytes);
na_status_t read_process_name(process_t *process, naos::data_plane::memory_object &buffer, u64 size, u64 &actual_bytes,
                              u64 &required_bytes);
thread_t *find_tid(process_t *process, thread_id tid);

void get_process_memory_accounting(const process_t *process, memory_accounting_t &accounting);
bool get_system_memory_accounting(memory_accounting_t &accounting);

/// Create a new session for a process and make it the session and process-group
/// leader. Returns a negative kernel errno on failure, or the new session id.
i64 setsid(process_t *process);

/// Move a process into an existing process group, or create the group's leader
/// group when pgid == target pid. pid == 0 means the caller.
int setpgid(process_t *caller, process_id pid, group_id pgid);

/// Snapshot the job-control state associated with a process capability.
bool get_job_control_info(const process_t *process, job_control_info &info);
bool get_controlling_terminal_locator(const process_t *process, na_terminal_locator_t &locator);

/// Terminal-identity based job control used by the userspace terminal driver.
int attach_controlling_terminal(process_t *process, handle_t<dev::tty::terminal_identity> terminal, bool force = false);
void detach_controlling_terminal(process_t *process);
void detach_session_terminal(dev::tty::terminal_identity *terminal);
i64 get_foreground_process_group(dev::tty::terminal_identity *terminal);
int set_foreground_process_group(process_t *process, dev::tty::terminal_identity *terminal, group_id pgid);
i64 check_terminal_job_control(process_t *process, dev::tty::terminal_identity *terminal, bool input,
                               bool tostop = false, bool acquire_io_lease = false);
dev::tty::terminal_identity *get_controlling_terminal(process_t *process);

void exit_process(process_t *process, i64 ret, flag_t flags, signal_num_t exit_signal = 0);

process_t *get_init_process();

void set_init_process(process_t *proc);

inline thread_t *current()
{
    auto &t = cpu::current();
    if (likely(&t))
    {
        return (thread_t *)t.get_task();
    }
    return nullptr;
}
inline process_t *current_process()
{
    auto t = current();
    if (likely(t))
    {
        return t->process;
    }
    return nullptr;
}

void set_cpu_mask(thread_t *thd, cpu_mask_t mask);

static inline cpu_mask_t current_cpu_mask() { return (1ul << cpu::current().id()); }

void thread_yield();
void user_schedule();

void set_tcb(thread_t *t, void *p);

struct main_stack_data_t
{
    int argc;
    char **argv;
    char **envp;
};
void write_main_stack(thread_t *thread, main_stack_data_t stack);

void inherit_process_credentials(process_t *child, process_t *parent);
int get_process_credentials(process_t *target, process_credentials_t &out);
int set_process_credentials(process_t *caller, process_t *target, const process_credentials_update_t &update,
                            u64 &new_generation);

} // namespace task
