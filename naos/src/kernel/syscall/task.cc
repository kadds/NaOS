#include "kernel/task.hpp"
#include "kernel/arch/klib.hpp"
#include "kernel/errno.hpp"
#include "kernel/mm/data_plane.hpp"
#include "kernel/mm/new.hpp"
#include "kernel/pipe.hpp"
#include "kernel/syscall.hpp"
#include "kernel/time.hpp"
#include "kernel/timer.hpp"
#include "kernel/usercopy.hpp"
#include "naos/abi.h"
#include "naos/bootstrap.hpp"
#include "naos/generated/system/Directory.hpp"
#include "naos/generated/system/File.hpp"
#include "naos/generated/system/Process.hpp"
#include "naos/generated/system/ServiceDirectory.hpp"
#include "naos/generated/system/Stream.hpp"
#include "naos/generated/system_uapi.h"
#include <algorithm>
#include <atomic>
#include <limits>
#include <utility>

namespace naos::syscall
{

namespace
{
na_status_t native_status_from_errno(i64 error)
{
    switch (error)
    {
        case 0:
            return NA_STATUS_OK;
        case EFAULT:
            return NA_STATUS_FAULT;
        case EINVAL:
            return NA_STATUS_INVALID_ARGUMENT;
        case EBADF:
        case ECHILD:
            return NA_STATUS_INVALID_HANDLE;
        case ENOMEM:
            return NA_STATUS_RESOURCE_EXHAUSTED;
        case ENOEXEC:
            return NA_STATUS_NOT_SUPPORTED;
        case EIO:
            return NA_STATUS_IO_ERROR;
        default:
            return NA_STATUS_IO_ERROR;
    }
}

int validate_tcb_address(void *pointer)
{
    // The kernel stores this as an opaque FS-base value. TCB layout and
    // lifetime belong to the userland runtime; do not inspect user TCB data.
    if (!is_user_space_range(pointer, sizeof(void *)))
        return EPARAM;
    return 0;
}

bool valid_exec_directory(task::resource_table_t &resources, na_handle_t handle)
{
    capability::entry entry;
    if (!resources.lookup_native(handle, entry) || !entry.object)
        return false;
    return entry.meta.binding == NA_BINDING_CLIENT_END && entry.meta.scope == NA_SCOPE_DIRECTORY &&
           entry.meta.revision == naos::system::Directory::revision &&
           memcmp(entry.meta.protocol_uuid.bytes, naos::system::Directory::protocol_uuid.bytes,
                  sizeof(entry.meta.protocol_uuid.bytes)) == 0;
}

bool valid_exec_service_directory(task::resource_table_t &resources, na_handle_t handle)
{
    capability::entry entry;
    if (!resources.lookup_native(handle, entry) || !entry.object)
        return false;
    return entry.meta.binding == NA_BINDING_KERNEL_VIEW && entry.meta.scope == NA_SCOPE_SERVICE_DIRECTORY &&
           entry.meta.revision == naos::system::ServiceDirectory::revision &&
           memcmp(entry.meta.protocol_uuid.bytes, naos::system::ServiceDirectory::protocol_uuid.bytes,
                  sizeof(entry.meta.protocol_uuid.bytes)) == 0;
}

capability::metadata pipe_stream_metadata()
{
    capability::metadata metadata;
    metadata.binding = NA_BINDING_KERNEL_VIEW;
    metadata.protocol_uuid = naos::system::Stream::protocol_uuid;
    metadata.scope = NA_SCOPE_STREAM;
    metadata.revision = naos::system::Stream::revision;
    metadata.meta_rights = NA_RIGHT_DUPLICATE | NA_RIGHT_TRANSFER | NA_RIGHT_WAIT | NA_RIGHT_INSPECT;
    metadata.protocol_rights = NA_PROTOCOL_RIGHT_INVOKE;
    return metadata;
}
} // namespace

enum futex_op
{
    futex_wake = 1,
    futex_wait = 2,
};

struct futex_bucket
{
    task::wait_queue_t waiters;
};

struct futex_timeout
{
    futex_bucket &bucket;
    task::process_t *process;
    const int *pointer;
    std::atomic_bool &timed_out;

    void wake(timeclock::microsecond_t) noexcept
    {
        timed_out.store(true, std::memory_order_release);
        bucket.waiters.do_wake_up_matching(process, pointer);
    }
};

constexpr u64 futex_bucket_count = 64;
std::atomic<futex_bucket *> futex_buckets{nullptr};
std::atomic_flag futex_buckets_lock = ATOMIC_FLAG_INIT;

futex_bucket *ensure_futex_buckets()
{
    auto *buckets = futex_buckets.load(std::memory_order_acquire);
    if (buckets != nullptr)
        return buckets;
    while (futex_buckets_lock.test_and_set(std::memory_order_acquire))
        cpu_pause();
    buckets = futex_buckets.load(std::memory_order_relaxed);
    if (buckets == nullptr)
    {
        // wait_queue_t is larger than the fixed common allocator's largest
        // slab. Keep this long-lived table in the virtual allocator; the
        // wait-list nodes still use their normal bounded allocation path.
        buckets = memory::NewArray<futex_bucket>(memory::KernelVirtualAllocatorV, futex_bucket_count);
        futex_buckets.store(buckets, std::memory_order_release);
    }
    futex_buckets_lock.clear(std::memory_order_release);
    return buckets;
}

futex_bucket &bucket_for(futex_bucket *buckets, const task::process_t *process, const int *ptr)
{
    u64 key = reinterpret_cast<u64>(process);
    const u64 address = reinterpret_cast<u64>(ptr) >> 2;
    key ^= address + 0x9e3779b97f4a7c15ULL + (key << 6) + (key >> 2);
    key ^= key >> 30;
    key *= 0xbf58476d1ce4e5b9ULL;
    key ^= key >> 27;
    key *= 0x94d049bb133111ebULL;
    key ^= key >> 31;
    return buckets[key & (futex_bucket_count - 1)];
}

int futex(int *ptr, int op, int val, const timeclock::time *timeout, int val2)
{
    (void)val2;
    if (ptr == nullptr || !is_user_space_range(ptr, sizeof(*ptr)))
        return EFAULT;

    auto *process = task::current_process();
    if (process == nullptr)
        return EFAILED;
    auto *buckets = ensure_futex_buckets();
    if (buckets == nullptr)
        return EFAILED;
    auto &bucket = bucket_for(buckets, process, ptr);
    if (op == futex_op::futex_wait)
    {
        int observed = 0;

        timeclock::time relative(0, 0);
        bool has_timeout = timeout != nullptr;
        if (has_timeout &&
            naos::usercopy::copy_from(&relative, reinterpret_cast<u64>(timeout), sizeof(relative)) != NA_STATUS_OK)
            return EFAULT;
        if (has_timeout && (relative.tv_sec < 0 || relative.tv_nsec < 0 || relative.tv_nsec >= 1000000000))
            return EPARAM;

        std::atomic_uint64_t wake_sequence{0};
        std::atomic_bool timed_out{false};
        timer::watcher_id deadline_watcher = timer::invalid_watcher_id;
        futex_timeout timeout_wakeup{bucket, process, ptr, timed_out};
        auto *waiter = task::current();
        if (has_timeout)
        {
            const auto seconds = static_cast<u64>(relative.tv_sec);
            const auto nanoseconds = static_cast<u64>(relative.tv_nsec);
            if (seconds > std::numeric_limits<u64>::max() / 1000000 ||
                seconds * 1000000 > std::numeric_limits<u64>::max() - nanoseconds / 1000)
                return EOVERFLOW;
            const auto duration = seconds * 1000000 + nanoseconds / 1000;
            const auto now = timer::get_high_resolution_time();
            if (duration > std::numeric_limits<u64>::max() - now)
                return EOVERFLOW;
            if (duration == 0)
            {
                if (naos::usercopy::copy_from(&observed, reinterpret_cast<u64>(ptr), sizeof(observed)) != NA_STATUS_OK)
                    return EFAULT;
                return observed == val ? ETIMEDOUT : EAGAIN;
            }
            deadline_watcher =
                timer::schedule_at(now + duration, timer::timer_handler::bind<&futex_timeout::wake>(timeout_wakeup));
            if (deadline_watcher == timer::invalid_watcher_id)
                return EFAILED;
            if (waiter != nullptr)
                waiter->wait_timeout_watcher = deadline_watcher;
        }

        const auto wait_result = bucket.waiters.do_wait_result(
            [&timed_out, &wake_sequence, ptr, val] {
                int current = 0;
                if (naos::usercopy::copy_from(&current, reinterpret_cast<u64>(ptr), sizeof(current)) != NA_STATUS_OK)
                    return true;
                return timed_out.load(std::memory_order_acquire) ||
                       wake_sequence.load(std::memory_order_acquire) != 0 || current != val;
            },
            process, ptr, &wake_sequence, true, nullptr, task::block_reason::futex);
        const auto disarm_deadline = [&] {
            if (deadline_watcher == timer::invalid_watcher_id)
                return;
            (void)timer::cancel(deadline_watcher);
            if (waiter != nullptr && waiter->wait_timeout_watcher == deadline_watcher)
                waiter->wait_timeout_watcher = timer::invalid_watcher_id;
            deadline_watcher = timer::invalid_watcher_id;
        };
        if (wait_result == task::wait_result::process_exit)
        {
            disarm_deadline();
            task::do_exit_thread(0);
        }
        disarm_deadline();

        if (naos::usercopy::copy_from(&observed, reinterpret_cast<u64>(ptr), sizeof(observed)) != NA_STATUS_OK)
            return EFAULT;
        if (observed != val)
            return EAGAIN;
        if (observed == val && timed_out.load(std::memory_order_acquire))
            return ETIMEDOUT;
        return 0;
    }
    else if (op == futex_op::futex_wake)
    {
        if (val <= 0)
            return 0;
        return static_cast<int>(bucket.waiters.do_wake_up_matching(process, ptr, static_cast<u64>(val)));
    }
    return EPARAM;
}

/// exit process with return value
void exit(i64 ret_value) { task::do_exit(ret_value); }

NoReturn void exit_thread(i64 ret)
{
    if (task::current()->attributes & task::thread_attributes::main)
    {
        task::do_exit(ret);
    }
    else
    {
        task::do_exit_thread(ret);
    }
}

thread_id current_tid() { return task::current()->tid; }

process_id current_pid() { return task::current_process()->pid; }

na_status_t process_handle_open(i64 pid, na_handle_t *output)
{
    if (output == nullptr || !is_user_space_range(output, sizeof(*output)))
        return NA_STATUS_FAULT;

    khandle object;
    const auto open_status = task::open_process_handle(task::current_process(), pid, object);
    if (open_status != 0)
        return native_status_from_errno(open_status);

    capability::metadata metadata;
    metadata.binding = NA_BINDING_KERNEL_VIEW;
    metadata.protocol_uuid = naos::system::Process::protocol_uuid;
    metadata.scope = NA_SCOPE_PROCESS;
    metadata.revision = naos::system::Process::revision;
    metadata.meta_rights = NA_RIGHT_DUPLICATE | NA_RIGHT_TRANSFER | NA_RIGHT_WAIT | NA_RIGHT_INSPECT;
    metadata.protocol_rights = static_cast<u64>(NA_PROTOCOL_RIGHT_INVOKE) | static_cast<u64>(NA_PROCESS_RIGHT_WAIT) |
                               static_cast<u64>(NA_PROCESS_RIGHT_INSPECT) |
                               static_cast<u64>(NA_PROCESS_RIGHT_JOB_CONTROL) |
                               static_cast<u64>(NA_PROCESS_RIGHT_START);
    const auto handle = task::current_process()->resource.install_native(std::move(object), metadata);
    if (handle == NA_HANDLE_INVALID)
        return NA_STATUS_RESOURCE_EXHAUSTED;
    const auto copy_status = naos::usercopy::copy_to(reinterpret_cast<u64>(output), &handle, sizeof(handle));
    if (copy_status != NA_STATUS_OK)
        task::current_process()->resource.close_native(handle);
    return copy_status;
}

namespace
{
capability::metadata process_capability_metadata()
{
    capability::metadata metadata;
    metadata.binding = NA_BINDING_KERNEL_VIEW;
    metadata.protocol_uuid = naos::system::Process::protocol_uuid;
    metadata.scope = NA_SCOPE_PROCESS;
    metadata.revision = naos::system::Process::revision;
    metadata.meta_rights = NA_RIGHT_DUPLICATE | NA_RIGHT_TRANSFER | NA_RIGHT_WAIT | NA_RIGHT_INSPECT;
    metadata.protocol_rights = static_cast<u64>(NA_PROTOCOL_RIGHT_INVOKE) | static_cast<u64>(NA_PROCESS_RIGHT_WAIT) |
                               static_cast<u64>(NA_PROCESS_RIGHT_INSPECT) |
                               static_cast<u64>(NA_PROCESS_RIGHT_JOB_CONTROL) |
                               static_cast<u64>(NA_PROCESS_RIGHT_START) | static_cast<u64>(NA_PROCESS_RIGHT_TERMINATE);
    return metadata;
}

} // namespace

/// sleep current thread
int sleep(const timeclock::time *time)
{
    if (!is_user_space_range(time, sizeof(*time)))
        return EPARAM;
    timeclock::time value(0, 0);
    if (naos::usercopy::copy_from(&value, reinterpret_cast<u64>(time), sizeof(value)) != NA_STATUS_OK)
        return EFAULT;
    timeclock::microsecond_t duration = 0;
    if (!timeclock::try_to_microseconds(value, duration))
        return EPARAM;
    return task::do_sleep(duration) ? OK : EFAILED;
}

struct sig_info_t
{
    u64 error;
    u64 code;
    u64 status;
    u64 tid;
    u64 pid;
};

struct target_t
{
    u64 id;
    flag_t flags;
};

enum target_flags : flag_t
{
    send_to_process = 1,
    send_to_group = 2,
};

u64 sigsend(target_t *target, task::signal_num_t num, sig_info_t *info)
{
    if (!is_user_space_range(target, sizeof(*target)))
        return EPARAM;
    if (info != nullptr && !is_user_space_range(info, sizeof(*info)))
        return EPARAM;

    target_t target_values{};
    if (naos::usercopy::copy_from(&target_values, reinterpret_cast<u64>(target), sizeof(target_values)) != NA_STATUS_OK)
        return EFAULT;

    sig_info_t info_values{};
    if (info != nullptr &&
        naos::usercopy::copy_from(&info_values, reinterpret_cast<u64>(info), sizeof(info_values)) != NA_STATUS_OK)
        return EFAULT;

    if (target_values.flags != send_to_process && target_values.flags != send_to_group)
        return EPARAM;
    if (num >= task::max_signal_count)
        return EPARAM;

    if (target_values.flags == send_to_process)
    {
        auto proc = task::find_pid(target_values.id);
        if (proc == nullptr)
            return ENOEXIST;
        if (num != 0)
        {
            if (info != nullptr)
                proc->signal_pack.send(proc, num, info_values.error, info_values.code, info_values.status);
            else
                proc->signal_pack.send(proc, num, 0, 0, 0);
        }
    }
    else
    {
        const auto group =
            target_values.id == 0 ? task::current_process()->process_group_id : static_cast<group_id>(target_values.id);
        const auto result = task::send_signal_to_process_group(group, num, info != nullptr ? info_values.error : 0,
                                                               info != nullptr ? info_values.code : 0,
                                                               info != nullptr ? info_values.status : 0);
        if (result < 0)
            return result;
    }

    return OK;
}

#define SIGOPT_GET 1
#define SIGOPT_SET 2
#define SIGOPT_OR 3
#define SIGOPT_AND 4
#define SIGOPT_XOR 5
#define SIGOPT_INVALID_ALL 6

i64 sigmask(int opt, u64 *valid_mask, u64 *block_mask, u64 *ignore_mask)
{
    if ((valid_mask && !is_user_space_range(valid_mask, sizeof(*valid_mask))) ||
        (block_mask && !is_user_space_range(block_mask, sizeof(*block_mask))) ||
        (ignore_mask && !is_user_space_range(ignore_mask, sizeof(*ignore_mask))))
        return EFAULT;

    u64 valid_value = 0;
    u64 block_value = 0;
    u64 ignore_value = 0;
    const auto read_mask = [](u64 *source, u64 &destination) {
        if (source == nullptr)
            return true;
        return naos::usercopy::copy_from(&destination, reinterpret_cast<u64>(source), sizeof(destination)) ==
               NA_STATUS_OK;
    };
    const auto write_mask = [](u64 *destination, u64 value) {
        return destination == nullptr ||
               naos::usercopy::copy_to(reinterpret_cast<u64>(destination), &value, sizeof(value)) == NA_STATUS_OK;
    };
    if (opt != SIGOPT_GET && opt != SIGOPT_INVALID_ALL)
    {
        if (!read_mask(valid_mask, valid_value) || !read_mask(block_mask, block_value) ||
            !read_mask(ignore_mask, ignore_value))
            return EFAULT;
    }
    auto &sigpack = task::current_process()->signal_pack;

    auto &valid = sigpack.get_mask().get_valid_set();
    auto &block = sigpack.get_mask().get_block_set();
    auto &ignore = sigpack.get_mask().get_ignore_set();

    if (opt == SIGOPT_GET)
    {
        if (valid_mask)
            valid_value = valid.get();
        if (block_mask)
            block_value = block.get();
        if (ignore_mask)
            ignore_value = ignore.get();
        if (!write_mask(valid_mask, valid_value) || !write_mask(block_mask, block_value) ||
            !write_mask(ignore_mask, ignore_value))
            return EFAULT;
    }
    else if (opt == SIGOPT_SET)
    {
        if (valid_mask)
            valid.set(valid_value);
        if (block_mask)
            block.set(block_value);
        if (ignore_mask)
            ignore.set(ignore_value);
    }
    else if (opt == SIGOPT_OR)
    {
        if (valid_mask)
            valid.set(valid_value | valid.get());
        if (block_mask)
            block.set(block_value | block.get());
        if (ignore_mask)
            ignore.set(ignore_value | ignore.get());
    }
    else if (opt == SIGOPT_AND)
    {
        if (valid_mask)
            valid.set(valid_value & valid.get());
        if (block_mask)
            block.set(block_value & block.get());
        if (ignore_mask)
            ignore.set(ignore_value & ignore.get());
    }
    else if (opt == SIGOPT_XOR)
    {
        if (valid_mask)
            valid.set(valid_value ^ valid.get());
        if (block_mask)
            block.set(block_value ^ block.get());
        if (ignore_mask)
            ignore.set(ignore_value ^ ignore.get());
    }
    else if (opt == SIGOPT_INVALID_ALL)
    {
        valid.set(0);
    }
    else
    {
        return EPARAM;
    }

    // SIGKILL and SIGSTOP cannot be caught, ignored, or blocked.
    valid -= task::signal::sigkill;
    valid -= task::signal::sigstop;
    block -= task::signal::sigkill;
    block -= task::signal::sigstop;
    ignore -= task::signal::sigkill;
    ignore -= task::signal::sigstop;
    return OK;
}

int set_tcb(void *p)
{
    const auto validation = validate_tcb_address(p);
    if (validation != 0)
        return validation;
    auto t = task::current();
    task::set_tcb(t, p);

    return 0;
}

int fork() { return task::current_process()->managed_daemon ? EACCES : task::fork(); }

int clone(void *entry, void *arg, void *tcb)
{
    if (task::current_process()->loader_generation.load(std::memory_order_acquire) != 0)
        return EPERM;
    if (!is_user_space_pointer(entry) || !is_user_space_pointer_or_null(arg))
        return EPARAM;
    const auto tcb_validation = validate_tcb_address(tcb);
    if (tcb_validation != 0)
        return tcb_validation;

    auto t = task::create_thread(task::current_process(), task::enter_userland_start, entry, arg, 0, tcb);
    if (t)
    {
        // Native and mlibc join state is maintained in user space with
        // futexes. Reap the kernel thread as soon as it exits so a process
        // exit cannot encounter a destroy-state thread that has no kernel
        // join syscall.
        t->attributes |= task::thread_attributes::detached;
        return t->tid;
    }
    return EFAILED;
}

na_status_t process_exec(const na_process_exec_frame_t *frame)
{
    if (frame == nullptr || !is_user_space_range(frame, sizeof(u32)))
        return NA_STATUS_FAULT;

    na_process_exec_frame_t values{};
    const auto copy_status = naos::usercopy::copy_versioned(values, frame);
    if (copy_status != NA_STATUS_OK)
        return copy_status;
    if (values.flags != 0 || values.reserved0 != 0 || values.reserved1 != 0 || values.reserved2 != 0 ||
        values.reserved3 != 0 || values.close_on_exec_count > NA_PROCESS_EXEC_MAX_CLOSE_HANDLES ||
        (values.close_on_exec_count != 0 && values.close_on_exec_handles == 0) ||
        values.executable == NA_HANDLE_INVALID || values.inherited_fd_count > NA_PROCESS_FD_MAX_INHERITED ||
        (values.inherited_fd_count != 0 && values.inherited_fds == 0))
        return NA_STATUS_INVALID_ARGUMENT;

    auto *process = task::current_process();
    if (process == nullptr)
        return NA_STATUS_INVALID_HANDLE;
    if (process->managed_daemon)
        return NA_STATUS_ACCESS_DENIED;
    if (process->loader_generation.load(std::memory_order_acquire) != 0)
        return NA_STATUS_ACCESS_DENIED;
    task::exec_admission_t admission(process);
    if (!admission.acquired())
        return NA_STATUS_WOULD_BLOCK;
    const bool has_exec_namespace = values.root_directory != NA_HANDLE_INVALID ||
                                    values.current_directory != NA_HANDLE_INVALID ||
                                    values.service_directory != NA_HANDLE_INVALID;
    if (!has_exec_namespace && values.inherited_fd_count != 0)
        return NA_STATUS_INVALID_ARGUMENT;
    if (has_exec_namespace &&
        (values.root_directory == NA_HANDLE_INVALID || values.current_directory == NA_HANDLE_INVALID ||
         values.service_directory == NA_HANDLE_INVALID ||
         !valid_exec_directory(process->resource, values.root_directory) ||
         !valid_exec_directory(process->resource, values.current_directory) ||
         !valid_exec_service_directory(process->resource, values.service_directory)))
        return NA_STATUS_INVALID_ARGUMENT;
    freelibcxx::vector<na_process_fd_entry_t> inherited_fds(memory::KernelCommonAllocatorV);
    if (values.inherited_fd_count != 0)
    {
        if (!is_user_space_range(reinterpret_cast<const void *>(values.inherited_fds),
                                 static_cast<u64>(values.inherited_fd_count) * sizeof(na_process_fd_entry_t)))
            return NA_STATUS_FAULT;
        inherited_fds.ensure(values.inherited_fd_count);
        if (inherited_fds.capacity() < values.inherited_fd_count)
            return NA_STATUS_RESOURCE_EXHAUSTED;
        bool seen_fds[NA_PROCESS_FD_MAX]{};
        constexpr u32 valid_attributes = NA_PROCESS_FD_FLAG_TERMINAL | NA_PROCESS_FD_FLAG_MASTER |
                                         NA_PROCESS_FD_FLAG_TOSTOP | NA_PROCESS_FD_FLAG_HAS_PTY_LOCATOR;
        for (u32 i = 0; i < values.inherited_fd_count; ++i)
        {
            na_process_fd_entry_t descriptor{};
            const auto descriptor_status = naos::usercopy::copy_from(
                &descriptor, values.inherited_fds + static_cast<u64>(i) * sizeof(descriptor), sizeof(descriptor));
            if (descriptor_status != NA_STATUS_OK)
                return descriptor_status;
            if (descriptor.fd >= NA_PROCESS_FD_MAX || seen_fds[descriptor.fd] ||
                descriptor.handle == NA_HANDLE_INVALID || descriptor.reserved0 != 0 ||
                (descriptor.attributes & ~valid_attributes) != 0 ||
                ((descriptor.attributes & NA_PROCESS_FD_FLAG_MASTER) != 0 &&
                 (descriptor.attributes & NA_PROCESS_FD_FLAG_TERMINAL) == 0) ||
                ((descriptor.attributes & NA_PROCESS_FD_FLAG_HAS_PTY_LOCATOR) != 0 &&
                 (descriptor.attributes & NA_PROCESS_FD_FLAG_TERMINAL) == 0))
                return NA_STATUS_INVALID_ARGUMENT;

            capability::entry descriptor_entry;
            if (!process->resource.lookup_native(descriptor.handle, descriptor_entry) || !descriptor_entry.object)
                return NA_STATUS_INVALID_HANDLE;
            const bool terminal_scope = descriptor_entry.meta.scope == NA_SCOPE_TERMINAL_MASTER ||
                                        descriptor_entry.meta.scope == NA_SCOPE_TERMINAL_SLAVE;
            if (terminal_scope != ((descriptor.attributes & NA_PROCESS_FD_FLAG_TERMINAL) != 0))
                return NA_STATUS_WRONG_SCOPE;
            if (descriptor.job_control != NA_HANDLE_INVALID)
            {
                capability::entry job_control_entry;
                if (!process->resource.lookup_native(descriptor.job_control, job_control_entry) ||
                    !job_control_entry.object)
                    return NA_STATUS_INVALID_HANDLE;
            }
            seen_fds[descriptor.fd] = true;
            inherited_fds.push_back(descriptor);
        }
    }

    freelibcxx::vector<na_handle_t> close_on_exec_handles(memory::KernelCommonAllocatorV);
    if (values.close_on_exec_count != 0)
    {
        const auto byte_count = static_cast<u64>(values.close_on_exec_count) * sizeof(na_handle_t);
        if (!is_user_space_range(reinterpret_cast<const void *>(values.close_on_exec_handles), byte_count))
            return NA_STATUS_FAULT;
        close_on_exec_handles.ensure(values.close_on_exec_count);
        if (close_on_exec_handles.capacity() < values.close_on_exec_count)
            return NA_STATUS_RESOURCE_EXHAUSTED;
        for (u32 i = 0; i < values.close_on_exec_count; ++i)
        {
            na_handle_t handle = NA_HANDLE_INVALID;
            const auto handle_status = naos::usercopy::copy_from(
                &handle, values.close_on_exec_handles + static_cast<u64>(i) * sizeof(handle), sizeof(handle));
            if (handle_status != NA_STATUS_OK)
                return handle_status;
            if (handle == NA_HANDLE_INVALID)
                return NA_STATUS_INVALID_ARGUMENT;
            for (const auto previous : close_on_exec_handles)
                if (previous == handle)
                    return NA_STATUS_INVALID_ARGUMENT;

            capability::entry close_entry;
            if (!process->resource.lookup_native(handle, close_entry) || !close_entry.object)
                return NA_STATUS_INVALID_HANDLE;
            const bool preserved =
                handle == values.executable || handle == values.pager || handle == values.root_directory ||
                handle == values.current_directory || handle == values.service_directory ||
                // The process keeps these handles as its bootstrap console
                // independently of the new image's fd table. A CLOEXEC fd
                // may alias one of them, but must not close the process-level
                // console capability before the new image bootstraps.
                handle == process->console_in_handle || handle == process->console_out_handle ||
                handle == process->console_err_handle ||
                std::any_of(inherited_fds.begin(), inherited_fds.end(),
                            [&](const auto &entry) { return entry.handle == handle || entry.job_control == handle; });
            if (!preserved)
                close_on_exec_handles.push_back(handle);
        }
    }

    capability::entry entry;
    if (process == nullptr || !process->resource.lookup_native(values.executable, entry) || !entry.object)
        return NA_STATUS_INVALID_HANDLE;
    if (entry.meta.binding == NA_BINDING_MEMORY_OBJECT)
    {
        // Executables may travel as MemoryObjects (USERSPACE_FILESYSTEM_ADR
        // §5.3.3). Loading reads the image and privately maps its segments,
        // so both READ and MAP are mandatory; WRITE is not.
        if (entry.meta.scope != NA_SCOPE_MEMORY_OBJECT)
            return NA_STATUS_WRONG_SCOPE;
        const auto required = NA_MEMORY_RIGHT_READ | NA_MEMORY_RIGHT_MAP;
        if ((entry.meta.protocol_rights & required) != required)
            return NA_STATUS_ACCESS_DENIED;
        auto *memory_object = entry.object->get<naos::data_plane::memory_object>();
        if (memory_object == nullptr)
            return NA_STATUS_WRONG_BINDING;

        khandle pager;
        if (values.pager != NA_HANDLE_INVALID)
        {
            capability::entry pager_entry;
            if (!process->resource.lookup_native(values.pager, pager_entry) || !pager_entry.object ||
                pager_entry.meta.binding != NA_BINDING_CLIENT_END || pager_entry.meta.scope != NA_SCOPE_FILE ||
                (pager_entry.meta.protocol_rights & NA_PROTOCOL_RIGHT_INVOKE) == 0 ||
                memcmp(pager_entry.meta.protocol_uuid.bytes, naos::system::File::protocol_uuid.bytes,
                       sizeof(pager_entry.meta.protocol_uuid.bytes)) != 0)
                return NA_STATUS_WRONG_BINDING;
            pager = pager_entry.object;
        }

        task::process_args_ptr arguments;
        const auto args_status = task::capture_process_args(values.path, values.argv, values.envp, arguments);
        if (args_status != NA_STATUS_OK)
            return args_status;

        handle_t<naos::data_plane::memory_object> object(entry.object.get_control());
        khandle backing = entry.object;
        // Successful exec never unwinds this syscall frame, so the copied
        // lookup entry would otherwise keep one MemoryObject reference alive
        // forever. The two explicit handles above now own the references
        // needed by ELF loading and the VMA mappings.
        entry.object.reset();
        const auto result =
            task::execve(std::move(object), std::move(backing), values.executable, std::move(arguments), admission,
                         std::move(pager), values.pager, values.root_directory, values.current_directory,
                         values.service_directory, std::move(inherited_fds), std::move(close_on_exec_handles));
        return native_status_from_errno(result);
    }
    return NA_STATUS_WRONG_BINDING;
}

na_status_t process_spawn(const na_process_spawn_frame_t *frame)
{
    if (frame == nullptr || !is_user_space_range(frame, sizeof(u32)))
        return NA_STATUS_FAULT;

    na_process_spawn_frame_t values{};
    const auto copy_status = naos::usercopy::copy_versioned(values, frame);
    if (copy_status != NA_STATUS_OK)
        return copy_status;
    if (values.struct_size != sizeof(values) ||
        (values.flags &
         ~(NA_PROCESS_SPAWN_DEFERRED_START | NA_PROCESS_SPAWN_KLOG_STDIO | NA_PROCESS_SPAWN_LOADER_FIRST)) != 0 ||
        values.reserved0 != 0 || values.reserved1 != 0 || values.executable == NA_HANDLE_INVALID ||
        values.bootstrap_endpoint == NA_HANDLE_INVALID || values.process == 0)
        return NA_STATUS_INVALID_ARGUMENT;

    if (!is_user_space_range(reinterpret_cast<void *>(values.process), sizeof(na_handle_t)) ||
        (values.pid != 0 && !is_user_space_range(reinterpret_cast<void *>(values.pid), sizeof(process_id))))
        return NA_STATUS_FAULT;
    if (values.pid != 0 &&
        naos::usercopy::ranges_overlap(values.process, sizeof(na_handle_t), values.pid, sizeof(process_id)))
        return NA_STATUS_INVALID_ARGUMENT;

    const bool loader_first = (values.flags & NA_PROCESS_SPAWN_LOADER_FIRST) != 0;
    auto *parent = task::current_process();
    // Managed services can spawn only when their admitted boot policy
    // explicitly enables it. Spawned children remain managed daemons and
    // cannot pass the privilege on through fork or exec.
    const bool managed_child_spawn = parent != nullptr && parent->managed_daemon && parent->managed_process_spawn;
    if (parent != nullptr && parent->managed_daemon && !managed_child_spawn)
        return NA_STATUS_ACCESS_DENIED;
    capability::entry executable_entry;
    capability::entry endpoint_entry;
    if (parent == nullptr || !parent->resource.lookup_native(values.executable, executable_entry) ||
        !parent->resource.lookup_native(values.bootstrap_endpoint, endpoint_entry) || !executable_entry.object ||
        !endpoint_entry.object)
        return NA_STATUS_INVALID_HANDLE;
    const bool memory_object_executable = executable_entry.meta.binding == NA_BINDING_MEMORY_OBJECT;
    if (!memory_object_executable)
        return NA_STATUS_WRONG_BINDING;
    if (memory_object_executable)
    {
        // Same admission contract as process_exec: READ to parse the image,
        // MAP because loading privately maps its PT_LOAD segments.
        if (executable_entry.meta.scope != NA_SCOPE_MEMORY_OBJECT)
            return NA_STATUS_WRONG_SCOPE;
        const auto required = NA_MEMORY_RIGHT_READ | NA_MEMORY_RIGHT_MAP;
        if ((executable_entry.meta.protocol_rights & required) != required)
            return NA_STATUS_ACCESS_DENIED;
        if (executable_entry.object->get<naos::data_plane::memory_object>() == nullptr)
            return NA_STATUS_WRONG_BINDING;
    }
    khandle pager;
    if (values.pager != NA_HANDLE_INVALID)
    {
        capability::entry pager_entry;
        if (!parent->resource.lookup_native(values.pager, pager_entry) || !pager_entry.object ||
            pager_entry.meta.binding != NA_BINDING_CLIENT_END || pager_entry.meta.scope != NA_SCOPE_FILE ||
            (pager_entry.meta.protocol_rights & NA_PROTOCOL_RIGHT_INVOKE) == 0 ||
            memcmp(pager_entry.meta.protocol_uuid.bytes, naos::system::File::protocol_uuid.bytes,
                   sizeof(pager_entry.meta.protocol_uuid.bytes)) != 0)
            return NA_STATUS_WRONG_BINDING;
        pager = pager_entry.object;
    }
    if (endpoint_entry.meta.binding != NA_BINDING_RAW_CHANNEL_END)
        return NA_STATUS_WRONG_BINDING;

    task::process_args_ptr arguments;
    const auto args_status = task::capture_process_args(values.path, values.argv, values.envp, arguments);
    if (args_status != NA_STATUS_OK)
        return args_status;

    na_resource_disposition_t dispositions[2]{};
    dispositions[0].handle = values.executable;
    dispositions[0].operation = NA_RESOURCE_MOVE;
    dispositions[1].handle = values.bootstrap_endpoint;
    dispositions[1].operation = NA_RESOURCE_MOVE;
    capability::transfer_record_list records(memory::KernelCommonAllocatorV);
    auto status = parent->resource.take_native_batch(dispositions, 2, NA_HANDLE_INVALID, records);
    if (status != NA_STATUS_OK)
        return status;
    auto restore = [&](na_status_t failure) {
        const auto restore_status = parent->resource.restore_native_batch(records);
        return restore_status == NA_STATUS_OK ? failure : restore_status;
    };

    auto &target = records[0].resource;
    if (loader_first)
    {
        const auto &meta = target.meta();
        const auto *image = target.object()->get<naos::data_plane::memory_object>();
        if (image == nullptr || meta.view_length == 0 || meta.view_offset > image->size() ||
            meta.view_length > image->size() - meta.view_offset)
            return restore(NA_STATUS_INVALID_ARGUMENT);
        if ((meta.meta_rights & NA_RIGHT_INSPECT) == 0 || !image->immutable())
            return restore(NA_STATUS_ACCESS_DENIED);
        if ((meta.view_offset & (memory::page_size - 1)) != 0 ||
            ((meta.view_length & (memory::page_size - 1)) != 0 &&
             meta.view_length != image->size() - meta.view_offset) ||
            pager)
            return restore(NA_STATUS_INVALID_ARGUMENT);
    }

    auto child_flags = task::create_process_flags::deferred_start | task::create_process_flags::no_shared_root |
                       task::create_process_flags::no_shared_work_dir | task::create_process_flags::no_shared_files |
                       task::create_process_flags::no_shared_stdin | task::create_process_flags::no_shared_stdout |
                       task::create_process_flags::no_shared_stderror;
    if (loader_first)
        child_flags |= task::create_process_flags::loader_first;

    task::process_t *child = nullptr;
    if (memory_object_executable)
    {
        handle_t<naos::data_plane::memory_object> object(records[0].resource.object().get_control());
        khandle backing = records[0].resource.object();
        child = task::create_process(std::move(object), std::move(backing), std::move(arguments), child_flags,
                                     std::move(pager));
    }

    if (child == nullptr)
        return restore(NA_STATUS_RESOURCE_EXHAUSTED);
    child->console_in_handle = NA_HANDLE_INVALID;
    child->console_out_handle = NA_HANDLE_INVALID;
    child->console_err_handle = NA_HANDLE_INVALID;
    child->klog_stdio = (values.flags & NA_PROCESS_SPAWN_KLOG_STDIO) != 0;
    child->managed_daemon = managed_child_spawn;

    if (loader_first)
    {
        auto metadata = target.meta();
        metadata.meta_rights &= NA_RIGHT_INSPECT;
        metadata.protocol_rights &= NA_MEMORY_RIGHT_READ | NA_MEMORY_RIGHT_MAP | NA_MEMORY_RIGHT_INFO;
        child->pending_loader_target = child->resource.install_native(target.object(), metadata);
        if (child->pending_loader_target == NA_HANDLE_INVALID)
        {
            task::abort_unstarted_process(child);
            return restore(NA_STATUS_RESOURCE_EXHAUSTED);
        }
    }
    // Keep the original transit reference until the whole spawn commits.
    // This lets a failed output copy restore the caller's channel handle.
    auto &bootstrap = records[1].resource;
    child->bootstrap_channel_handle = child->resource.install_native(bootstrap.object(), bootstrap.meta());
    if (child->bootstrap_channel_handle == NA_HANDLE_INVALID)
    {
        task::abort_unstarted_process(child);
        return restore(NA_STATUS_RESOURCE_EXHAUSTED);
    }

    auto process_object = handle_t<task::process_object>::make(child);
    if (!process_object)
    {
        task::abort_unstarted_process(child);
        return restore(NA_STATUS_RESOURCE_EXHAUSTED);
    }

    freelibcxx::vector<na_handle_t> outputs(memory::KernelCommonAllocatorV);
    status = parent->resource.reserve_native(outputs, 1);
    if (status != NA_STATUS_OK)
        return restore(status);
    const auto process_handle = outputs[0];
    status = naos::usercopy::copy_to(values.process, &process_handle, sizeof(process_handle));
    if (status == NA_STATUS_OK && values.pid != 0)
    {
        const auto pid = child->pid;
        status = naos::usercopy::copy_to(values.pid, &pid, sizeof(pid));
    }
    if (status == NA_STATUS_OK)
        status = parent->resource.activate_native(
            process_handle,
            capability::transferred_resource(khandle(process_object.get_control()), process_capability_metadata()));
    if (status != NA_STATUS_OK)
    {
        parent->resource.rollback_native(outputs);
        return restore(status);
    }

    parent->resource.commit_native_batch(records);
    if ((values.flags & NA_PROCESS_SPAWN_DEFERRED_START) == 0 && !task::start_process(child) &&
        child->start_state.load(std::memory_order_acquire) != task::process_start_state::started)
        return NA_STATUS_OBJECT_REVOKED;
    return NA_STATUS_OK;
}

na_status_t image_enter(const na_image_enter_frame_t *frame)
{
    na_image_enter_frame_t values{};
    const auto status = naos::usercopy::copy_versioned(values, frame);
    return status == NA_STATUS_OK ? task::image_enter(values) : status;
}
int yield()
{
    task::thread_yield();
    return 0;
}

na_status_t pipe_create(na_pipe_create_frame_t *frame)
{
    if (frame == nullptr || !is_user_space_range(frame, sizeof(*frame)))
        return NA_STATUS_FAULT;

    auto shared = handle_t<dev::pipe::state>::make();
    if (!shared)
        return NA_STATUS_RESOURCE_EXHAUSTED;
    auto read_endpoint = handle_t<dev::pipe::stream_endpoint>::make(shared, true);
    auto write_endpoint = handle_t<dev::pipe::stream_endpoint>::make(std::move(shared), false);
    if (!read_endpoint || !write_endpoint)
        return NA_STATUS_RESOURCE_EXHAUSTED;

    const auto metadata = pipe_stream_metadata();
    auto &resources = task::current_process()->resource;
    na_pipe_create_frame_t result{};
    result.read_end = resources.install_native(khandle(read_endpoint.get_control()), metadata);
    if (result.read_end == NA_HANDLE_INVALID)
        return NA_STATUS_RESOURCE_EXHAUSTED;
    result.write_end = resources.install_native(khandle(write_endpoint.get_control()), metadata);
    if (result.write_end == NA_HANDLE_INVALID)
    {
        resources.close_native(result.read_end);
        return NA_STATUS_RESOURCE_EXHAUSTED;
    }

    const auto status = naos::usercopy::copy_to(reinterpret_cast<u64>(frame), &result, sizeof(result));
    if (status != NA_STATUS_OK)
    {
        resources.close_native(result.read_end);
        resources.close_native(result.write_end);
    }
    return status;
}

BEGIN_SYSCALL

SYSCALL(NA_SYSCALL_FUTEX, futex)
SYSCALL(NA_SYSCALL_EXIT, exit)
SYSCALL(NA_SYSCALL_EXIT_THREAD, exit_thread)
SYSCALL(NA_SYSCALL_SLEEP, sleep)
SYSCALL(NA_SYSCALL_CURRENT_PID, current_pid)
SYSCALL(NA_SYSCALL_CURRENT_TID, current_tid)
SYSCALL(NA_SYSCALL_SIGSEND, sigsend)
SYSCALL(NA_SYSCALL_SIGMASK, sigmask)
SYSCALL(NA_SYSCALL_SET_TCB, set_tcb)
SYSCALL(NA_SYSCALL_FORK, fork)
SYSCALL(NA_SYSCALL_CLONE, clone)
SYSCALL(NA_SYSCALL_YIELD, yield)
SYSCALL(NA_SYSCALL_PROCESS_EXEC, process_exec)
SYSCALL(NA_SYSCALL_PROCESS_HANDLE_OPEN, process_handle_open)
SYSCALL(NA_SYSCALL_PROCESS_SPAWN, process_spawn)
SYSCALL(NA_SYSCALL_IMAGE_ENTER, image_enter)
SYSCALL(NA_SYSCALL_PIPE_CREATE, pipe_create)

END_SYSCALL

} // namespace naos::syscall
