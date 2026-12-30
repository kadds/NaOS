#include "kernel/task.hpp"
#include "kernel/arch/klib.hpp"
#include "kernel/boot_managed.hpp"
#include "kernel/errno.hpp"
#include "kernel/mm/data_plane.hpp"
#include "kernel/mm/new.hpp"
#include "kernel/pipe.hpp"
#include "kernel/signal_frame.hpp"
#include "kernel/syscall.hpp"
#include "kernel/task/binary_handle/elf_format.hpp"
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

KLOG_MODULE(kernel);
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

na_status_t validate_dynamic_exec_header(naos::data_plane::memory_object &object, const khandle &backing,
                                         u64 view_offset, u64 view_length)
{
    using bin_handle::elf_format::elf_header_64;
    using bin_handle::elf_format::program_64;

    constexpr u16 et_dyn = 3;
    constexpr u16 em_x86_64 = 62;
    constexpr u64 max_program_headers = 128;

    if (view_length < sizeof(elf_header_64) || view_offset > object.size() || view_length > object.size() - view_offset)
        return NA_STATUS_NOT_SUPPORTED;

    elf_header_64 header{};
    u64 actual = 0;
    const auto read_status =
        object.read(view_offset, reinterpret_cast<byte *>(&header), sizeof(header), actual, backing);
    if (read_status != NA_STATUS_OK)
        return read_status;
    if (actual != sizeof(header) || !bin_handle::elf_format::is_valid(header) || header.type != et_dyn ||
        header.machine != em_x86_64 || header.version != 1 || header.ehsize != sizeof(header) ||
        header.phentsize != sizeof(program_64) || header.phnum == 0 || header.phnum > max_program_headers ||
        header.phoff < sizeof(header))
        return NA_STATUS_NOT_SUPPORTED;

    const u64 table_bytes = static_cast<u64>(header.phnum) * header.phentsize;
    if (header.phoff > view_length || table_bytes > view_length - header.phoff)
        return NA_STATUS_NOT_SUPPORTED;
    return NA_STATUS_OK;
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
        buckets = memory::NewArray<futex_bucket>(memory::KernelAllocatorV, futex_bucket_count);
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
    metadata.protocol_rights =
        static_cast<u64>(NA_PROTOCOL_RIGHT_INVOKE) | static_cast<u64>(NA_PROCESS_RIGHT_WAIT) |
        static_cast<u64>(NA_PROCESS_RIGHT_INSPECT) | static_cast<u64>(NA_PROCESS_RIGHT_JOB_CONTROL) |
        static_cast<u64>(NA_PROCESS_RIGHT_START) | static_cast<u64>(NA_PROCESS_RIGHT_SCHED_CONTROL) |
        static_cast<u64>(NA_PROCESS_RIGHT_CRED_CONTROL);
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
    metadata.protocol_rights =
        static_cast<u64>(NA_PROTOCOL_RIGHT_INVOKE) | static_cast<u64>(NA_PROCESS_RIGHT_WAIT) |
        static_cast<u64>(NA_PROCESS_RIGHT_INSPECT) | static_cast<u64>(NA_PROCESS_RIGHT_JOB_CONTROL) |
        static_cast<u64>(NA_PROCESS_RIGHT_START) | static_cast<u64>(NA_PROCESS_RIGHT_TERMINATE) |
        static_cast<u64>(NA_PROCESS_RIGHT_SCHED_CONTROL) | static_cast<u64>(NA_PROCESS_RIGHT_CRED_CONTROL);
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
        auto *caller = task::current_process();
        if (caller != nullptr && caller != proc)
        {
            task::process_credentials_t ccred{};
            task::process_credentials_t tcred{};
            task::get_process_credentials(caller, ccred);
            task::get_process_credentials(proc, tcred);
            const bool allowed = (ccred.euid == 0) || (ccred.euid == tcred.ruid) || (ccred.euid == tcred.suid) ||
                                 (ccred.ruid == tcred.ruid) || (ccred.ruid == tcred.suid);
            if (!allowed)
                return EACCES;
        }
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
    auto *thread = task::current();
    auto &sigpack = thread->process->signal_pack;
    u64 current_valid = 0;
    u64 current_ignore = 0;
    sigpack.process_masks(current_valid, current_ignore);

    if (opt == SIGOPT_GET)
    {
        if (valid_mask)
            valid_value = current_valid;
        if (block_mask)
            block_value = thread->signal_block_mask.load(std::memory_order_acquire);
        if (ignore_mask)
            ignore_value = current_ignore;
        if (!write_mask(valid_mask, valid_value) || !write_mask(block_mask, block_value) ||
            !write_mask(ignore_mask, ignore_value))
            return EFAULT;
    }
    else if (opt == SIGOPT_SET)
    {
        sigpack.update_process_masks(opt, valid_mask != nullptr, valid_value, ignore_mask != nullptr, ignore_value);
        if (block_mask)
            thread->signal_block_mask.store(block_value, std::memory_order_release);
    }
    else if (opt == SIGOPT_OR)
    {
        sigpack.update_process_masks(opt, valid_mask != nullptr, valid_value, ignore_mask != nullptr, ignore_value);
        if (block_mask)
            thread->signal_block_mask.fetch_or(block_value, std::memory_order_acq_rel);
    }
    else if (opt == SIGOPT_AND)
    {
        sigpack.update_process_masks(opt, valid_mask != nullptr, valid_value, ignore_mask != nullptr, ignore_value);
        if (block_mask)
            thread->signal_block_mask.fetch_and(block_value, std::memory_order_acq_rel);
    }
    else if (opt == SIGOPT_XOR)
    {
        sigpack.update_process_masks(opt, valid_mask != nullptr, valid_value, ignore_mask != nullptr, ignore_value);
        if (block_mask)
            thread->signal_block_mask.fetch_xor(block_value, std::memory_order_acq_rel);
    }
    else if (opt == SIGOPT_INVALID_ALL)
    {
        sigpack.update_process_masks(opt, true, 0, false, 0);
    }
    else
    {
        return EPARAM;
    }

    // SIGKILL and SIGSTOP cannot be caught, ignored, or blocked.
    thread->signal_block_mask.fetch_and(~((1ULL << task::signal::sigkill) | (1ULL << task::signal::sigstop)),
                                        std::memory_order_acq_rel);
    return OK;
}

constexpr u32 signal_flag_info = 0x00000004;
constexpr u32 signal_flag_nodefer = 0x40000000;
constexpr u32 signal_flag_resethand = 0x80000000;

i64 sigaction(i64 signum, const na_signal_action_t *new_action, na_signal_action_t *old_action)
{
    if (signum <= 0 || signum >= static_cast<i64>(task::max_signal_count) || signum == task::signal::sigkill ||
        signum == task::signal::sigstop)
        return EINVAL;
    if ((new_action != nullptr && !is_user_space_range(new_action, sizeof(*new_action))) ||
        (old_action != nullptr && !is_user_space_range(old_action, sizeof(*old_action))))
        return EFAULT;

    na_signal_action_t requested{};
    if (new_action != nullptr &&
        naos::usercopy::copy_from(&requested, reinterpret_cast<u64>(new_action), sizeof(requested)) != NA_STATUS_OK)
        return EFAULT;
    if (new_action != nullptr &&
        (requested.reserved != 0 ||
         (requested.handler > 1 && !is_user_space_pointer(reinterpret_cast<void *>(requested.handler))) ||
         (requested.handler > 1 && !is_user_space_pointer(reinterpret_cast<void *>(requested.restorer)))))
        return EINVAL;

    auto &pack = task::current_process()->signal_pack;
    na_signal_action_t previous{};
    if (new_action == nullptr)
    {
        if (!pack.get_action(static_cast<task::signal_num_t>(signum), previous))
            return EINVAL;
        if (old_action != nullptr &&
            naos::usercopy::copy_to(reinterpret_cast<u64>(old_action), &previous, sizeof(previous)) != NA_STATUS_OK)
            return EFAULT;
        return OK;
    }

    requested.mask &= ~((1ULL << task::signal::sigkill) | (1ULL << task::signal::sigstop));
    if (!pack.set_action_and_disposition(static_cast<task::signal_num_t>(signum), requested, &previous))
        return EINVAL;
    if (old_action != nullptr &&
        naos::usercopy::copy_to(reinterpret_cast<u64>(old_action), &previous, sizeof(previous)) != NA_STATUS_OK)
        return EFAULT;
    return OK;
}

i64 sigreturn(u64 user_frame)
{
    auto *thread = task::current();
    if (thread == nullptr || thread->signal_depth == 0)
        return EINVAL;
    auto &state = thread->signal_restore[thread->signal_depth - 1];
    if (state.user_frame != user_frame ||
        !is_user_space_range(reinterpret_cast<void *>(user_frame + offsetof(task::signal_frame::frame_t, context)),
                             sizeof(task::signal_frame::ucontext_t)))
        return EFAULT;

    task::signal_frame::ucontext_t context{};
    if (naos::usercopy::copy_from(&context, user_frame + offsetof(task::signal_frame::frame_t, context),
                                  sizeof(context)) != NA_STATUS_OK)
        return EFAULT;
    regs_t restored = state.regs;
    if (!task::signal_frame::restore(context, restored, state.syscall_origin) ||
        !is_user_space_pointer(reinterpret_cast<void *>(state.syscall_origin ? restored.rcx : restored.rip)) ||
        !is_user_space_pointer(reinterpret_cast<void *>(restored.rsp)))
        return EINVAL;

    if (!state.syscall_origin)
        restored.vector = 257;

    auto *syscall_regs = reinterpret_cast<regs_t *>(reinterpret_cast<u64>(thread->kernel_stack_top) - sizeof(regs_t));
    *syscall_regs = restored;
    thread->signal_block_mask.store((context.signal_mask << 1) &
                                        ~((1ULL << task::signal::sigkill) | (1ULL << task::signal::sigstop)),
                                    std::memory_order_release);
    if (thread->register_info != nullptr && thread->register_info->sse_context != nullptr)
    {
        memcpy(thread->register_info->sse_context, state.sse_state, sizeof(state.sse_state));
        thread->register_info->sse_saved = true;
    }
    --thread->signal_depth;
    return restored.rax;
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

int set_thread_name(const char *name, u64 len)
{
    auto *thread = task::current();
    if (thread == nullptr)
        return EFAILED;
    if (len == 0)
    {
        thread->name[0] = '\0';
        return OK;
    }
    if (name == nullptr)
        return EFAULT;
    const u64 copy_len = len < sizeof(thread->name) - 1 ? len : sizeof(thread->name) - 1;
    if (!is_user_space_range(name, copy_len))
        return EFAULT;
    char buf[sizeof(thread->name)]{};
    if (naos::usercopy::copy_from(buf, reinterpret_cast<u64>(name), copy_len) != NA_STATUS_OK)
        return EFAULT;
    buf[copy_len] = '\0';
    memcpy(thread->name, buf, sizeof(thread->name));
    return OK;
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

    // Native and mlibc join state is maintained with user-space futexes.
    // Publish detachment and the return TID before another CPU can run the thread.
    thread_id tid = 0;
    if (task::create_thread(task::current_process(), task::enter_userland_start, entry, arg,
                            task::create_thread_flags::detached, tcb, &tid))
        return tid;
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
    freelibcxx::vector<na_process_fd_entry_t> inherited_fds(memory::KernelAllocatorV);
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
            {
                KLOG_WARN("exec invalid inherited descriptor pid={} fd={} handle={}", process->pid, descriptor.fd,
                          descriptor.handle);
                return NA_STATUS_INVALID_HANDLE;
            }
            const bool terminal_scope = descriptor_entry.meta.scope == NA_SCOPE_TERMINAL_MASTER ||
                                        descriptor_entry.meta.scope == NA_SCOPE_TERMINAL_SLAVE;
            if (terminal_scope != ((descriptor.attributes & NA_PROCESS_FD_FLAG_TERMINAL) != 0))
                return NA_STATUS_WRONG_SCOPE;
            if (descriptor.job_control != NA_HANDLE_INVALID)
            {
                capability::entry job_control_entry;
                if (!process->resource.lookup_native(descriptor.job_control, job_control_entry) ||
                    !job_control_entry.object)
                {
                    KLOG_WARN("exec invalid job control pid={} fd={} handle={}", process->pid, descriptor.fd,
                              descriptor.job_control);
                    return NA_STATUS_INVALID_HANDLE;
                }
            }
            seen_fds[descriptor.fd] = true;
            inherited_fds.push_back(descriptor);
        }
    }

    freelibcxx::vector<na_handle_t> close_on_exec_handles(memory::KernelAllocatorV);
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
            {
                KLOG_WARN("exec invalid close-on-exec pid={} handle={}", process->pid, handle);
                return NA_STATUS_INVALID_HANDLE;
            }
            const bool preserved = handle == values.executable || handle == values.root_directory ||
                                   handle == values.current_directory || handle == values.service_directory ||
                                   // The process keeps these handles as its bootstrap console
                                   // independently of the new image's fd table. A CLOEXEC fd
                                   // may alias one of them, but must not close the process-level
                                   // console capability before the new image bootstraps.
                                   handle == process->console_in_handle || handle == process->console_out_handle ||
                                   handle == process->console_err_handle ||
                                   std::any_of(inherited_fds.begin(), inherited_fds.end(), [&](const auto &entry) {
                                       return entry.handle == handle || entry.job_control == handle;
                                   });
            if (!preserved)
                close_on_exec_handles.push_back(handle);
        }
    }

    capability::entry entry;
    if (process == nullptr || !process->resource.lookup_native(values.executable, entry) || !entry.object)
    {
        KLOG_WARN("exec invalid image handle={}", values.executable);
        return NA_STATUS_INVALID_HANDLE;
    }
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
        if ((entry.meta.meta_rights & NA_RIGHT_INSPECT) == 0 || memory_object == nullptr ||
            entry.meta.view_length == 0 || entry.meta.view_offset > memory_object->size() ||
            entry.meta.view_length > memory_object->size() - entry.meta.view_offset || !memory_object->immutable() ||
            (entry.meta.view_offset & (memory::page_size - 1)) != 0 ||
            ((entry.meta.view_length & (memory::page_size - 1)) != 0 &&
             entry.meta.view_length != memory_object->size() - entry.meta.view_offset))
            return NA_STATUS_ACCESS_DENIED;
        const auto image_status =
            validate_dynamic_exec_header(*memory_object, entry.object, entry.meta.view_offset, entry.meta.view_length);
        if (image_status != NA_STATUS_OK)
            return image_status;

        task::process_args_ptr arguments;
        const auto args_status = task::capture_process_args(values.path, values.argv, values.envp, arguments);
        if (args_status != NA_STATUS_OK)
            return args_status;

        auto interpreter = boot::make_boot_interpreter_image();
        if (!interpreter)
            return NA_STATUS_NOT_SUPPORTED;
        khandle interpreter_backing(interpreter.get_control());
        entry.object.reset();
        const auto result =
            task::execve(std::move(interpreter), std::move(interpreter_backing), values.executable,
                         std::move(arguments), admission, values.root_directory, values.current_directory,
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
         ~(NA_PROCESS_SPAWN_DEFERRED_START | NA_PROCESS_SPAWN_KLOG_STDIO | NA_PROCESS_SPAWN_UNMANAGED)) != 0 ||
        values.reserved0 != 0 || values.reserved1 != 0 || values.executable == NA_HANDLE_INVALID ||
        values.bootstrap_endpoint == NA_HANDLE_INVALID || values.process == 0)
        return NA_STATUS_INVALID_ARGUMENT;

    if (!is_user_space_range(reinterpret_cast<void *>(values.process), sizeof(na_handle_t)) ||
        (values.pid != 0 && !is_user_space_range(reinterpret_cast<void *>(values.pid), sizeof(process_id))))
        return NA_STATUS_FAULT;
    if (values.pid != 0 &&
        naos::usercopy::ranges_overlap(values.process, sizeof(na_handle_t), values.pid, sizeof(process_id)))
        return NA_STATUS_INVALID_ARGUMENT;

    auto *parent = task::current_process();
    // Managed services can spawn only when their admitted boot policy
    // explicitly enables it. Spawned children remain managed daemons and
    // cannot pass the privilege on through fork or exec.
    const bool managed_child_spawn = parent != nullptr && parent->managed_daemon && parent->managed_process_spawn;
    if (parent != nullptr && parent->managed_daemon && !managed_child_spawn)
        return NA_STATUS_ACCESS_DENIED;
    const bool unmanaged_spawn = (values.flags & NA_PROCESS_SPAWN_UNMANAGED) != 0;
    if (unmanaged_spawn && !managed_child_spawn)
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
    if (endpoint_entry.meta.binding != NA_BINDING_RAW_CHANNEL_END)
        return NA_STATUS_WRONG_BINDING;

    task::process_args_ptr arguments;
    const auto args_status = task::capture_process_args(values.path, values.argv, values.envp, arguments);
    if (args_status != NA_STATUS_OK)
        return args_status;

    auto interpreter = boot::make_boot_interpreter_image();
    if (!interpreter)
        return NA_STATUS_NOT_SUPPORTED;
    khandle interpreter_backing(interpreter.get_control());

    na_resource_disposition_t dispositions[2]{};
    dispositions[0].handle = values.executable;
    dispositions[0].operation = NA_RESOURCE_MOVE;
    dispositions[1].handle = values.bootstrap_endpoint;
    dispositions[1].operation = NA_RESOURCE_MOVE;
    capability::transfer_record_list records(memory::KernelAllocatorV);
    auto status = parent->resource.take_native_batch(dispositions, 2, NA_HANDLE_INVALID, records);
    if (status != NA_STATUS_OK)
        return status;
    auto restore = [&](na_status_t failure) {
        const auto restore_status = parent->resource.restore_native_batch(records);
        return restore_status == NA_STATUS_OK ? failure : restore_status;
    };

    auto &target = records[0].resource;
    const auto &target_meta = target.meta();
    const auto *target_image = target.object()->get<naos::data_plane::memory_object>();
    if (target_image == nullptr || target_meta.view_length == 0 || target_meta.view_offset > target_image->size() ||
        target_meta.view_length > target_image->size() - target_meta.view_offset ||
        (target_meta.meta_rights & NA_RIGHT_INSPECT) == 0 || !target_image->immutable() ||
        (target_meta.view_offset & (memory::page_size - 1)) != 0 ||
        ((target_meta.view_length & (memory::page_size - 1)) != 0 &&
         target_meta.view_length != target_image->size() - target_meta.view_offset))
        return restore(NA_STATUS_ACCESS_DENIED);

    auto child_flags = task::create_process_flags::deferred_start | task::create_process_flags::no_shared_root |
                       task::create_process_flags::no_shared_work_dir | task::create_process_flags::no_shared_files |
                       task::create_process_flags::no_shared_stdin | task::create_process_flags::no_shared_stdout |
                       task::create_process_flags::no_shared_stderror;
    child_flags |= task::create_process_flags::interpreter_first;

    task::process_t *child = nullptr;
    if (memory_object_executable)
    {
        child = task::create_process(std::move(interpreter), std::move(interpreter_backing), std::move(arguments),
                                     child_flags);
    }

    if (child == nullptr)
        return restore(NA_STATUS_RESOURCE_EXHAUSTED);
    child->console_in_handle = NA_HANDLE_INVALID;
    child->console_out_handle = NA_HANDLE_INVALID;
    child->console_err_handle = NA_HANDLE_INVALID;
    child->klog_stdio = (values.flags & NA_PROCESS_SPAWN_KLOG_STDIO) != 0;
    child->managed_daemon = managed_child_spawn && !unmanaged_spawn;

    auto metadata = target.meta();
    metadata.meta_rights &= NA_RIGHT_INSPECT;
    metadata.protocol_rights &= NA_MEMORY_RIGHT_READ | NA_MEMORY_RIGHT_MAP | NA_MEMORY_RIGHT_INFO;
    child->pending_loader_target = child->resource.install_native(target.object(), metadata);
    if (child->pending_loader_target == NA_HANDLE_INVALID)
    {
        task::abort_unstarted_process(child);
        return restore(NA_STATUS_RESOURCE_EXHAUSTED);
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

    freelibcxx::vector<na_handle_t> outputs(memory::KernelAllocatorV);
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
SYSCALL(NA_SYSCALL_SIGACTION, sigaction)
SYSCALL(NA_SYSCALL_SIGRETURN, sigreturn)
SYSCALL(NA_SYSCALL_FORK, fork)
SYSCALL(NA_SYSCALL_CLONE, clone)
SYSCALL(NA_SYSCALL_YIELD, yield)
SYSCALL(NA_SYSCALL_PROCESS_EXEC, process_exec)
SYSCALL(NA_SYSCALL_PROCESS_HANDLE_OPEN, process_handle_open)
SYSCALL(NA_SYSCALL_PROCESS_SPAWN, process_spawn)
SYSCALL(NA_SYSCALL_IMAGE_ENTER, image_enter)
SYSCALL(NA_SYSCALL_PIPE_CREATE, pipe_create)
SYSCALL(NA_SYSCALL_SET_THREAD_NAME, set_thread_name)

END_SYSCALL

} // namespace naos::syscall
