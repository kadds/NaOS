#include "kernel/eventfd.hpp"

#include "kernel/resource.hpp"
#include "kernel/syscall.hpp"
#include "kernel/task.hpp"
#include "kernel/ucontext.hpp"
#include "kernel/usercopy.hpp"
#include "naos/generated/system_uapi.h"

namespace dev
{
eventfd::eventfd(u64 initial, u32 flags)
    : kobject(type_of())
    , flags_(flags)
    , count_(initial <= counter_max ? initial : 0)
{
}

na_signal_t eventfd::capability_signals() const
{
    uctx::RawSpinLockUninterruptibleContext guard(lock_);
    na_signal_t signals = 0;
    if (count_ != 0)
        signals |= NA_SIGNAL_READABLE;
    if (count_ < counter_max)
        signals |= NA_SIGNAL_WRITABLE;
    return signals;
}

void eventfd::publish_change()
{
    notify_readiness();
    wait_queue_.do_wake_up();
}

na_status_t eventfd::read(u64 &value)
{
    const bool nonblock = (flags_ & NA_EVENTFD_FLAG_NONBLOCK) != 0;
    const bool semaphore = (flags_ & NA_EVENTFD_FLAG_SEMAPHORE) != 0;
    for (;;)
    {
        bool changed = false;
        {
            uctx::RawSpinLockUninterruptibleContext guard(lock_);
            if (can_read_locked())
            {
                if (semaphore)
                {
                    count_--;
                    value = 1;
                }
                else
                {
                    value = count_;
                    count_ = 0;
                }
                changed = true;
            }
            else if (nonblock)
            {
                return NA_STATUS_WOULD_BLOCK;
            }
        }
        if (changed)
        {
            publish_change();
            return NA_STATUS_OK;
        }
        const auto result = wait_queue_.do_wait_result(
            [this] {
                uctx::RawSpinLockUninterruptibleContext guard(lock_);
                return can_read_locked();
            },
            nullptr, nullptr, nullptr, false, nullptr, task::block_reason::notification);
        if (result == task::wait_result::process_exit)
            return NA_STATUS_IO_ERROR;
        if (result == task::wait_result::interrupted)
            return NA_STATUS_INTERRUPTED;
    }
}

na_status_t eventfd::write(u64 value)
{
    if (value == 0 || value > counter_max)
        return NA_STATUS_INVALID_ARGUMENT;
    const bool nonblock = (flags_ & NA_EVENTFD_FLAG_NONBLOCK) != 0;
    for (;;)
    {
        bool changed = false;
        {
            uctx::RawSpinLockUninterruptibleContext guard(lock_);
            if (can_write_locked(value))
            {
                count_ += value;
                changed = true;
            }
            else if (nonblock)
            {
                return NA_STATUS_WOULD_BLOCK;
            }
        }
        if (changed)
        {
            publish_change();
            return NA_STATUS_OK;
        }
        const auto result = wait_queue_.do_wait_result(
            [this, value] {
                uctx::RawSpinLockUninterruptibleContext guard(lock_);
                return can_write_locked(value);
            },
            nullptr, nullptr, nullptr, false, nullptr, task::block_reason::notification);
        if (result == task::wait_result::process_exit)
            return NA_STATUS_IO_ERROR;
        if (result == task::wait_result::interrupted)
            return NA_STATUS_INTERRUPTED;
    }
}
} // namespace dev

namespace naos::syscall
{
namespace
{
capability::metadata eventfd_metadata()
{
    capability::metadata metadata;
    metadata.binding = NA_BINDING_EVENTFD;
    metadata.meta_rights = NA_RIGHT_DUPLICATE | NA_RIGHT_TRANSFER | NA_RIGHT_WAIT | NA_RIGHT_INSPECT;
    return metadata;
}

na_status_t lookup_eventfd(na_handle_t handle, dev::eventfd *&output)
{
    output = nullptr;
    auto *process = task::current_process();
    capability::entry entry;
    if (process == nullptr || !process->resource.lookup_native(handle, entry) || !entry.object)
        return NA_STATUS_INVALID_HANDLE;
    if (entry.meta.binding != NA_BINDING_EVENTFD)
        return NA_STATUS_WRONG_BINDING;
    output = entry.object->get<dev::eventfd>();
    return output != nullptr ? NA_STATUS_OK : NA_STATUS_WRONG_BINDING;
}

na_status_t eventfd_create(u64 initial, u32 flags, na_handle_t *output)
{
    if (output == nullptr || !is_user_space_range(output, sizeof(*output)))
        return NA_STATUS_FAULT;
    constexpr u32 known_flags =
        NA_EVENTFD_FLAG_SEMAPHORE | NA_EVENTFD_FLAG_NONBLOCK | NA_EVENTFD_FLAG_CLOEXEC;
    if ((flags & ~known_flags) != 0 || initial > dev::eventfd::counter_max)
        return NA_STATUS_INVALID_ARGUMENT;

    auto object = handle_t<dev::eventfd>::make(initial, flags);
    if (!object)
        return NA_STATUS_RESOURCE_EXHAUSTED;
    auto &resources = task::current_process()->resource;
    const auto handle = resources.install_native(khandle(object.get_control()), eventfd_metadata());
    if (handle == NA_HANDLE_INVALID)
        return NA_STATUS_RESOURCE_EXHAUSTED;
    const auto status = usercopy::copy_to(reinterpret_cast<u64>(output), &handle, sizeof(handle));
    if (status != NA_STATUS_OK)
        resources.close_native(handle);
    return status;
}

na_status_t eventfd_read(na_handle_t handle, u64 *output)
{
    if (output == nullptr || !is_user_space_range(output, sizeof(*output)))
        return NA_STATUS_FAULT;
    dev::eventfd *object = nullptr;
    if (const auto lookup = lookup_eventfd(handle, object); lookup != NA_STATUS_OK)
        return lookup;
    u64 value = 0;
    const auto status = object->read(value);
    if (status != NA_STATUS_OK)
        return status;
    return usercopy::copy_to(reinterpret_cast<u64>(output), &value, sizeof(value));
}

na_status_t eventfd_write(na_handle_t handle, u64 value)
{
    dev::eventfd *object = nullptr;
    if (const auto lookup = lookup_eventfd(handle, object); lookup != NA_STATUS_OK)
        return lookup;
    return object->write(value);
}

} // namespace

BEGIN_SYSCALL
SYSCALL(NA_SYSCALL_EVENTFD_CREATE, eventfd_create)
SYSCALL(NA_SYSCALL_EVENTFD_READ, eventfd_read)
SYSCALL(NA_SYSCALL_EVENTFD_WRITE, eventfd_write)
END_SYSCALL
} // namespace naos::syscall
