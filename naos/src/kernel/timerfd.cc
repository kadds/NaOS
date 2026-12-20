#include "kernel/timerfd.hpp"

#include "kernel/clock.hpp"
#include "kernel/mm/new.hpp"
#include "kernel/resource.hpp"
#include "kernel/syscall.hpp"
#include "kernel/task.hpp"
#include "kernel/ucontext.hpp"
#include "kernel/usercopy.hpp"
#include "naos/generated/system_uapi.h"

namespace dev
{
struct timerfd::shot
{
    timerfd *owner = nullptr;
    u64 generation = 0;

    void fire(timeclock::microsecond_t now_us) noexcept
    {
        if (owner != nullptr)
            owner->on_timer(generation, static_cast<u64>(now_us) * timeclock::nanoseconds_per_microsecond);
    }
};

u64 timerfd::monotonic_now_ns()
{
    return static_cast<u64>(timer::get_high_resolution_time_ns());
}

u64 timerfd::clock_now_ns(u32 clock_id)
{
    if (clock_id == NA_TIMERFD_CLOCK_REALTIME)
        return static_cast<u64>(timeclock::get_current_clock()) * timeclock::nanoseconds_per_microsecond;
    return monotonic_now_ns();
}

timerfd::timerfd(u32 clock_id, u32 flags)
    : kobject(type_of())
    , clock_id_(clock_id)
    , flags_(flags)
{
}

timerfd::~timerfd()
{
    cancel_current(true);
    wait_queue_.do_wake_up();
}

void timerfd::cancel_current(bool closing)
{
    timer::watcher_id watcher = timer::invalid_watcher_id;
    shot *old_shot = nullptr;
    {
        uctx::RawSpinLockUninterruptibleContext guard(lock_);
        if (closing)
            closing_ = true;
        generation_++;
        armed_ = false;
        watcher = watcher_;
        watcher_ = timer::invalid_watcher_id;
        old_shot = shot_;
        shot_ = nullptr;
    }
    if (watcher != timer::invalid_watcher_id)
        (void)timer::cancel(watcher);
    if (old_shot != nullptr)
        memory::Delete<>(memory::KernelCommonAllocatorV, old_shot);
}

na_signal_t timerfd::capability_signals() const
{
    uctx::RawSpinLockUninterruptibleContext guard(lock_);
    return expirations_ != 0 ? NA_SIGNAL_READABLE : 0;
}

na_status_t timerfd::settime(u32 flags, u64 interval_ns, u64 value_ns, state &old_state)
{
    const auto mono_now = monotonic_now_ns();
    const auto clock_now = clock_now_ns(clock_id_);
    old_state = {};
    timer::watcher_id old_watcher = timer::invalid_watcher_id;
    shot *old_shot = nullptr;
    bool arm = value_ns != 0;
    u64 new_generation = 0;
    u64 new_deadline = 0;
    shot *new_shot = nullptr;
    {
        uctx::RawSpinLockUninterruptibleContext guard(lock_);
        if (closing_)
            return NA_STATUS_OBJECT_REVOKED;
        old_state.interval_ns = interval_ns_;
        old_state.armed = armed_;
        if (armed_)
            old_state.remaining_ns = next_deadline_ns_ > mono_now ? next_deadline_ns_ - mono_now : 0;

        generation_++;
        new_generation = generation_;
        old_watcher = watcher_;
        watcher_ = timer::invalid_watcher_id;
        old_shot = shot_;
        shot_ = nullptr;
        armed_ = false;
        expirations_ = 0;
        interval_ns_ = interval_ns;
        if (arm)
        {
            if ((flags & NA_TIMERFD_FLAG_ABSTIME) != 0)
            {
                if (value_ns <= clock_now)
                    new_deadline = mono_now;
                else
                    new_deadline = mono_now + (value_ns - clock_now);
            }
            else
            {
                new_deadline = mono_now + value_ns;
            }
            armed_ = true;
            next_deadline_ns_ = new_deadline;
            new_shot = memory::New<shot>(memory::KernelCommonAllocatorV);
            if (new_shot == nullptr)
            {
                armed_ = false;
                interval_ns_ = 0;
            }
            else
            {
                new_shot->owner = this;
                new_shot->generation = new_generation;
                shot_ = new_shot;
            }
        }
    }
    if (old_watcher != timer::invalid_watcher_id)
        (void)timer::cancel(old_watcher);
    if (old_shot != nullptr)
        memory::Delete<>(memory::KernelCommonAllocatorV, old_shot);

    if (new_shot != nullptr && arm)
    {
        const u64 deadline_ns = new_deadline;
        const auto deadline_us =
            static_cast<timeclock::microsecond_t>((deadline_ns + timeclock::nanoseconds_per_microsecond - 1) /
                                                  timeclock::nanoseconds_per_microsecond);
        const auto watcher =
            timer::schedule_at(deadline_us, timer::timer_handler::bind<&shot::fire>(*new_shot));
        if (watcher == timer::invalid_watcher_id)
        {
            bool delete_shot = false;
            {
                uctx::RawSpinLockUninterruptibleContext guard(lock_);
                if (shot_ == new_shot)
                {
                    shot_ = nullptr;
                    armed_ = false;
                    interval_ns_ = 0;
                    delete_shot = true;
                }
            }
            if (delete_shot)
                memory::Delete<>(memory::KernelCommonAllocatorV, new_shot);
            return NA_STATUS_RESOURCE_EXHAUSTED;
        }
        bool stale = false;
        {
            uctx::RawSpinLockUninterruptibleContext guard(lock_);
            if (armed_ && generation_ == new_generation && shot_ == new_shot)
                watcher_ = watcher;
            else
                stale = true;
        }
        if (stale)
        {
            (void)timer::cancel(watcher);
            bool delete_shot = false;
            {
                uctx::RawSpinLockUninterruptibleContext guard(lock_);
                if (shot_ == new_shot)
                {
                    shot_ = nullptr;
                    delete_shot = true;
                }
            }
            if (delete_shot)
                memory::Delete<>(memory::KernelCommonAllocatorV, new_shot);
        }
    }
    notify_readiness();
    wait_queue_.do_wake_up();
    return NA_STATUS_OK;
}

na_status_t timerfd::gettime(state &current)
{
    const auto mono_now = monotonic_now_ns();
    uctx::RawSpinLockUninterruptibleContext guard(lock_);
    current = {};
    current.interval_ns = interval_ns_;
    current.armed = armed_;
    if (armed_)
        current.remaining_ns = next_deadline_ns_ > mono_now ? next_deadline_ns_ - mono_now : 0;
    return NA_STATUS_OK;
}

na_status_t timerfd::read(u64 &expirations)
{
    const bool nonblock = (flags_ & NA_TIMERFD_FLAG_NONBLOCK) != 0;
    for (;;)
    {
        bool changed = false;
        {
            uctx::RawSpinLockUninterruptibleContext guard(lock_);
            if (expirations_ != 0)
            {
                expirations = expirations_;
                expirations_ = 0;
                changed = true;
            }
            else if (nonblock)
            {
                return NA_STATUS_WOULD_BLOCK;
            }
        }
        if (changed)
        {
            notify_readiness();
            return NA_STATUS_OK;
        }
        const auto result = wait_queue_.do_wait_result(
            [this] {
                uctx::RawSpinLockUninterruptibleContext guard(lock_);
                return expirations_ != 0;
            },
            nullptr, nullptr, nullptr, false, nullptr, task::block_reason::notification);
        if (result == task::wait_result::process_exit)
            return NA_STATUS_IO_ERROR;
        if (result == task::wait_result::interrupted)
            return NA_STATUS_INTERRUPTED;
    }
}

void timerfd::on_timer(u64 generation, u64 now_ns)
{
    shot *current_shot = nullptr;
    bool reschedule = false;
    u64 deadline_ns = 0;
    {
        uctx::RawSpinLockUninterruptibleContext guard(lock_);
        if (closing_ || !armed_ || generation_ != generation || shot_ == nullptr ||
            shot_->generation != generation)
            return;
        if (expirations_ != UINT64_MAX)
            expirations_++;
        current_shot = shot_;
        if (interval_ns_ != 0)
        {
            if (next_deadline_ns_ <= UINT64_MAX - interval_ns_)
                next_deadline_ns_ += interval_ns_;
            else
                next_deadline_ns_ = now_ns;
            if (next_deadline_ns_ <= now_ns)
                next_deadline_ns_ = now_ns + interval_ns_;
            deadline_ns = next_deadline_ns_;
            reschedule = true;
            watcher_ = timer::invalid_watcher_id;
        }
        else
        {
            armed_ = false;
            watcher_ = timer::invalid_watcher_id;
        }
    }
    notify_readiness();
    wait_queue_.do_wake_up();

    if (reschedule && current_shot != nullptr)
    {
        const auto deadline_us =
            static_cast<timeclock::microsecond_t>((deadline_ns + timeclock::nanoseconds_per_microsecond - 1) /
                                                  timeclock::nanoseconds_per_microsecond);
        const auto watcher =
            timer::schedule_at(deadline_us, timer::timer_handler::bind<&shot::fire>(*current_shot));
        bool stale = false;
        {
            uctx::RawSpinLockUninterruptibleContext guard(lock_);
            if (!closing_ && armed_ && generation_ == generation && shot_ == current_shot &&
                watcher != timer::invalid_watcher_id)
                watcher_ = watcher;
            else
                stale = true;
        }
        if (stale && watcher != timer::invalid_watcher_id)
        {
            (void)timer::cancel(watcher);
            bool delete_shot = false;
            {
                uctx::RawSpinLockUninterruptibleContext guard(lock_);
                if (shot_ == current_shot)
                {
                    shot_ = nullptr;
                    delete_shot = true;
                }
            }
            if (delete_shot)
                memory::Delete<>(memory::KernelCommonAllocatorV, current_shot);
        }
    }
}
} // namespace dev

namespace naos::syscall
{
namespace
{
capability::metadata timerfd_metadata()
{
    capability::metadata metadata;
    metadata.binding = NA_BINDING_TIMERFD;
    metadata.meta_rights = NA_RIGHT_DUPLICATE | NA_RIGHT_TRANSFER | NA_RIGHT_WAIT | NA_RIGHT_INSPECT;
    return metadata;
}

na_status_t lookup_timerfd(na_handle_t handle, dev::timerfd *&output)
{
    output = nullptr;
    auto *process = task::current_process();
    capability::entry entry;
    if (process == nullptr || !process->resource.lookup_native(handle, entry) || !entry.object)
        return NA_STATUS_INVALID_HANDLE;
    if (entry.meta.binding != NA_BINDING_TIMERFD)
        return NA_STATUS_WRONG_BINDING;
    output = entry.object->get<dev::timerfd>();
    return output != nullptr ? NA_STATUS_OK : NA_STATUS_WRONG_BINDING;
}

bool timespec_to_ns(const na_timespec_t &value, u64 &nanoseconds)
{
    if (value.tv_sec < 0 || value.tv_nsec < 0 || value.tv_nsec >= 1000000000)
        return false;
    constexpr u64 billion = 1000000000;
    const u64 seconds = static_cast<u64>(value.tv_sec);
    if (seconds > (UINT64_MAX - static_cast<u64>(value.tv_nsec)) / billion)
        return false;
    nanoseconds = seconds * billion + static_cast<u64>(value.tv_nsec);
    return true;
}

na_timespec_t ns_to_timespec(u64 nanoseconds)
{
    na_timespec_t result{};
    result.tv_sec = static_cast<int64_t>(nanoseconds / 1000000000);
    result.tv_nsec = static_cast<int64_t>(nanoseconds % 1000000000);
    return result;
}

na_itimerspec_t timer_state_to_spec(const dev::timerfd::state &state)
{
    na_itimerspec_t spec{};
    spec.interval = ns_to_timespec(state.interval_ns);
    spec.value = ns_to_timespec(state.remaining_ns);
    return spec;
}

na_status_t timerfd_create(u32 clock_id, u32 flags, na_handle_t *output)
{
    if (output == nullptr || !is_user_space_range(output, sizeof(*output)))
        return NA_STATUS_FAULT;
    constexpr u32 known_flags = NA_TIMERFD_FLAG_NONBLOCK | NA_TIMERFD_FLAG_CLOEXEC;
    if ((flags & ~known_flags) != 0 ||
        (clock_id != NA_TIMERFD_CLOCK_REALTIME && clock_id != NA_TIMERFD_CLOCK_MONOTONIC))
        return NA_STATUS_INVALID_ARGUMENT;
    auto object = handle_t<dev::timerfd>::make(clock_id, flags);
    if (!object)
        return NA_STATUS_RESOURCE_EXHAUSTED;
    auto &resources = task::current_process()->resource;
    const auto handle = resources.install_native(khandle(object.get_control()), timerfd_metadata());
    if (handle == NA_HANDLE_INVALID)
        return NA_STATUS_RESOURCE_EXHAUSTED;
    const auto status = usercopy::copy_to(reinterpret_cast<u64>(output), &handle, sizeof(handle));
    if (status != NA_STATUS_OK)
        resources.close_native(handle);
    return status;
}

na_status_t timerfd_settime(na_handle_t handle, u32 flags, const na_itimerspec_t *new_value,
                            na_itimerspec_t *old_value)
{
    if (new_value == nullptr || !is_user_space_range(new_value, sizeof(*new_value)))
        return NA_STATUS_FAULT;
    if (old_value != nullptr && !is_user_space_range(old_value, sizeof(*old_value)))
        return NA_STATUS_FAULT;
    constexpr u32 known_flags = NA_TIMERFD_FLAG_ABSTIME | NA_TIMERFD_FLAG_CANCEL_ON_SET;
    if ((flags & ~known_flags) != 0)
        return NA_STATUS_INVALID_ARGUMENT;
    na_itimerspec_t input{};
    if (usercopy::copy_from(&input, reinterpret_cast<u64>(new_value), sizeof(input)) != NA_STATUS_OK)
        return NA_STATUS_FAULT;
    u64 interval_ns = 0, value_ns = 0;
    if (!timespec_to_ns(input.interval, interval_ns) || !timespec_to_ns(input.value, value_ns))
        return NA_STATUS_INVALID_ARGUMENT;
    dev::timerfd *object = nullptr;
    if (const auto lookup = lookup_timerfd(handle, object); lookup != NA_STATUS_OK)
        return lookup;
    dev::timerfd::state old{};
    const auto status = object->settime(flags, interval_ns, value_ns, old);
    if (status != NA_STATUS_OK)
        return status;
    if (old_value != nullptr)
    {
        const auto spec = timer_state_to_spec(old);
        return usercopy::copy_to(reinterpret_cast<u64>(old_value), &spec, sizeof(spec));
    }
    return NA_STATUS_OK;
}

na_status_t timerfd_gettime(na_handle_t handle, na_itimerspec_t *current)
{
    if (current == nullptr || !is_user_space_range(current, sizeof(*current)))
        return NA_STATUS_FAULT;
    dev::timerfd *object = nullptr;
    if (const auto lookup = lookup_timerfd(handle, object); lookup != NA_STATUS_OK)
        return lookup;
    dev::timerfd::state state{};
    const auto status = object->gettime(state);
    if (status != NA_STATUS_OK)
        return status;
    const auto spec = timer_state_to_spec(state);
    return usercopy::copy_to(reinterpret_cast<u64>(current), &spec, sizeof(spec));
}

na_status_t timerfd_read(na_handle_t handle, u64 *expirations)
{
    if (expirations == nullptr || !is_user_space_range(expirations, sizeof(*expirations)))
        return NA_STATUS_FAULT;
    dev::timerfd *object = nullptr;
    if (const auto lookup = lookup_timerfd(handle, object); lookup != NA_STATUS_OK)
        return lookup;
    u64 count = 0;
    const auto status = object->read(count);
    if (status != NA_STATUS_OK)
        return status;
    return usercopy::copy_to(reinterpret_cast<u64>(expirations), &count, sizeof(count));
}

} // namespace

BEGIN_SYSCALL
SYSCALL(NA_SYSCALL_TIMERFD_CREATE, timerfd_create)
SYSCALL(NA_SYSCALL_TIMERFD_SETTIME, timerfd_settime)
SYSCALL(NA_SYSCALL_TIMERFD_GETTIME, timerfd_gettime)
SYSCALL(NA_SYSCALL_TIMERFD_READ, timerfd_read)
END_SYSCALL
} // namespace naos::syscall
