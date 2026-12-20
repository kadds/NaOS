#include "kernel/signalfd.hpp"

#include "kernel/resource.hpp"
#include "kernel/syscall.hpp"
#include "kernel/task.hpp"
#include "kernel/ucontext.hpp"
#include "kernel/usercopy.hpp"

namespace dev
{
signalfd_object::signalfd_object(task::process_t *process, handle_t<task::process_object> process_ref, u64 mask,
                                 u32 flags)
    : kobject(type_of())
    , process_(process)
    , process_ref_(std::move(process_ref))
    , mask_(mask)
    , flags_(flags)
{
}

signalfd_object::~signalfd_object() = default;

const kobject &signalfd_object::readiness_source() const noexcept
{
    if (process_ != nullptr)
        return process_->signal_readiness;
    return *this;
}

na_signal_t signalfd_object::capability_signals() const
{
    if (process_ == nullptr)
        return NA_SIGNAL_OBJECT_REVOKED;
    uctx::RawSpinLockUninterruptibleContext guard(lock_);
    return process_->signal_pack.has_pending_matching(mask_) ? NA_SIGNAL_READABLE : 0;
}

void signalfd_object::update_mask(u64 mask)
{
    {
        uctx::RawSpinLockUninterruptibleContext guard(lock_);
        mask_ = mask;
    }
    notify_readiness();
}

na_status_t signalfd_object::read(na_siginfo_t &info)
{
    const bool nonblock = (flags_ & NA_SIGNALFD_FLAG_NONBLOCK) != 0;
    for (;;)
    {
        if (process_ == nullptr)
            return NA_STATUS_INVALID_HANDLE;
        u64 mask = 0;
        {
            uctx::RawSpinLockUninterruptibleContext guard(lock_);
            mask = mask_;
        }
        bool found = false;
        na_siginfo_t result{};
        task::signal_info_t pending{};
        while (process_->signal_pack.take_pending_matching(mask, pending))
        {
            if (!found)
            {
                result.number = pending.number;
                result.error = pending.error;
                result.code = pending.code;
                result.pid = pending.pid;
                result.tid = pending.tid;
                result.status = pending.status;
                found = true;
            }
        }
        if (found)
        {
            info = result;
            notify_readiness();
            return NA_STATUS_OK;
        }
        if (nonblock)
            return NA_STATUS_WOULD_BLOCK;
        const auto wait = process_->signal_pack.wait_for_matching(mask);
        if (wait == task::wait_result::process_exit)
            return NA_STATUS_IO_ERROR;
        if (wait == task::wait_result::interrupted)
            return NA_STATUS_INTERRUPTED;
    }
}
} // namespace dev

namespace naos::syscall
{
namespace
{
capability::metadata signalfd_metadata()
{
    capability::metadata metadata;
    metadata.binding = NA_BINDING_SIGNALFD;
    metadata.meta_rights = NA_RIGHT_DUPLICATE | NA_RIGHT_TRANSFER | NA_RIGHT_WAIT | NA_RIGHT_INSPECT;
    return metadata;
}

na_status_t lookup_signalfd(na_handle_t handle, dev::signalfd_object *&output)
{
    output = nullptr;
    auto *process = task::current_process();
    capability::entry entry;
    if (process == nullptr || !process->resource.lookup_native(handle, entry) || !entry.object)
        return NA_STATUS_INVALID_HANDLE;
    if (entry.meta.binding != NA_BINDING_SIGNALFD)
        return NA_STATUS_WRONG_BINDING;
    output = entry.object->get<dev::signalfd_object>();
    return output != nullptr ? NA_STATUS_OK : NA_STATUS_WRONG_BINDING;
}

u64 sanitize_mask(u64 mask)
{
    const u64 forbidden = (1ULL << task::signal::sigkill) | (1ULL << task::signal::sigstop);
    return mask & ~forbidden;
}

na_status_t signalfd_create(na_handle_t handle, const u64 *mask_pointer, u32 flags, na_handle_t *output)
{
    if (mask_pointer == nullptr || !is_user_space_range(mask_pointer, sizeof(*mask_pointer)))
        return NA_STATUS_FAULT;
    if (output == nullptr || !is_user_space_range(output, sizeof(*output)))
        return NA_STATUS_FAULT;
    constexpr u32 known_flags = NA_SIGNALFD_FLAG_NONBLOCK | NA_SIGNALFD_FLAG_CLOEXEC;
    if ((flags & ~known_flags) != 0)
        return NA_STATUS_INVALID_ARGUMENT;
    u64 mask = 0;
    if (usercopy::copy_from(&mask, reinterpret_cast<u64>(mask_pointer), sizeof(mask)) != NA_STATUS_OK)
        return NA_STATUS_FAULT;
    mask = sanitize_mask(mask);

    if (handle != NA_HANDLE_INVALID)
    {
        dev::signalfd_object *object = nullptr;
        if (const auto lookup = lookup_signalfd(handle, object); lookup != NA_STATUS_OK)
            return lookup;
        object->update_mask(mask);
        return usercopy::copy_to(reinterpret_cast<u64>(output), &handle, sizeof(handle));
    }

    auto *process = task::current_process();
    if (process == nullptr)
        return NA_STATUS_INVALID_ARGUMENT;
    auto process_ref = handle_t<task::process_object>::make(process);
    if (!process_ref)
        return NA_STATUS_RESOURCE_EXHAUSTED;
    auto object = handle_t<dev::signalfd_object>::make(process, std::move(process_ref), mask, flags);
    if (!object)
        return NA_STATUS_RESOURCE_EXHAUSTED;
    auto &resources = process->resource;
    const auto installed = resources.install_native(khandle(object.get_control()), signalfd_metadata());
    if (installed == NA_HANDLE_INVALID)
        return NA_STATUS_RESOURCE_EXHAUSTED;
    const auto status = usercopy::copy_to(reinterpret_cast<u64>(output), &installed, sizeof(installed));
    if (status != NA_STATUS_OK)
        resources.close_native(installed);
    return status;
}

na_status_t signalfd_read(na_handle_t handle, na_siginfo_t *info)
{
    if (info == nullptr || !is_user_space_range(info, sizeof(*info)))
        return NA_STATUS_FAULT;
    dev::signalfd_object *object = nullptr;
    if (const auto lookup = lookup_signalfd(handle, object); lookup != NA_STATUS_OK)
        return lookup;
    na_siginfo_t value{};
    const auto status = object->read(value);
    if (status != NA_STATUS_OK)
        return status;
    return usercopy::copy_to(reinterpret_cast<u64>(info), &value, sizeof(value));
}

} // namespace

BEGIN_SYSCALL
SYSCALL(NA_SYSCALL_SIGNALFD_CREATE, signalfd_create)
SYSCALL(NA_SYSCALL_SIGNALFD_READ, signalfd_read)
END_SYSCALL
} // namespace naos::syscall
