#include "kernel/arch/klib.hpp"
#include "kernel/clock.hpp"
#include "kernel/errno.hpp"
#include "kernel/kobject.hpp"
#include "kernel/log.hpp"
#include "kernel/syscall.hpp"
#include "kernel/task.hpp"
#include "kernel/time.hpp"
#include "kernel/timer.hpp"
#include "kernel/usercopy.hpp"

namespace naos::syscall
{
namespace
{
constexpr int clock_realtime = 0;
constexpr int clock_monotonic = 1;
} // namespace

void log(const char *message)
{
    if (message == nullptr)
        return;

    const char *process_name = "process";
    if (task::has_init())
    {
        auto *process = task::current_process();
        if (process != nullptr && process->name[0] != '\0')
            process_name = process->name;
    }

    const auto emit = [process_name](const char *value, u64 length) {
        log::detail::emit_user_message(process_name, __FILE__, __LINE__, true, value, length);
    };

    constexpr u64 max_log_bytes = 4096;
    constexpr u64 output_chunk_bytes = log::max_message_length;
    char buffer[log::max_message_length + 1];
    const u64 user_begin = reinterpret_cast<u64>(message);
    u64 user_offset = 0;
    u64 buffered = 0;
    bool ends_with_newline = false;
    bool terminated = false;
    bool invalid = false;
    while (user_offset < max_log_bytes)
    {
        const u64 source = user_begin + user_offset;
        // Keep each safe copy within one user page so a bad next page does not
        // discard the already-copied prefix; KASAN checks the kernel buffer
        // once per chunk instead of once per character.
        const u64 page_remaining = memory::page_size - (source & (memory::page_size - 1));
        u64 chunk_size = output_chunk_bytes - buffered;
        if (chunk_size > page_remaining)
            chunk_size = page_remaining;
        if (chunk_size > max_log_bytes - user_offset)
            chunk_size = max_log_bytes - user_offset;

        if (naos::usercopy::copy_from(buffer + buffered, source, chunk_size) != NA_STATUS_OK)
        {
            static constexpr char invalid_log[] = "<invalid user log>";
            emit(invalid_log, sizeof(invalid_log) - 1);
            invalid = true;
            break;
        }

        u64 scanned = 0;
        for (; scanned < chunk_size; ++scanned)
        {
            if (buffer[buffered + scanned] == '\0')
            {
                buffered += scanned;
                if (buffered != 0)
                {
                    ends_with_newline = buffer[buffered - 1] == '\n';
                    buffer[buffered] = '\0';
                    emit(buffer, buffered);
                }
                terminated = true;
                break;
            }
        }

        if (terminated)
            break;

        ends_with_newline = buffer[buffered + chunk_size - 1] == '\n';
        buffered += chunk_size;
        user_offset += chunk_size;
        if (buffered == output_chunk_bytes)
        {
            buffer[buffered] = '\0';
            emit(buffer, buffered);
            buffered = 0;
        }
    }

    if (!terminated && !invalid && buffered != 0)
    {
        buffer[buffered] = '\0';
        emit(buffer, buffered);
    }
    if (!ends_with_newline)
    {
        static constexpr char newline[] = "\n";
        emit(newline, sizeof(newline) - 1);
    }
}

int clock_get(int clock_index, timeclock::time *time)
{
    if (!is_user_space_range(time, sizeof(*time)))
    {
        return EPARAM;
    }
    if (clock_index != clock_realtime && clock_index != clock_monotonic)
        return EINVAL;

    timeclock::time value(0, 0);
    const auto us = clock_index == clock_monotonic ? timer::get_high_resolution_time() : timeclock::get_current_clock();
    value.tv_nsec = static_cast<int64_t>(us % 1'000'000) * 1000;
    value.tv_sec = us / 1000000;
    return naos::usercopy::copy_to(reinterpret_cast<u64>(time), &value, sizeof(value)) == NA_STATUS_OK ? 0 : EFAULT;
}

int clock_set(int clock_index, const timeclock::time *time)
{
    if (clock_index != clock_realtime)
        return EINVAL;
    if (time == nullptr)
        return EFAULT;
    auto *process = task::has_init() ? task::current_process() : nullptr;
    if (process == nullptr || process->credentials.euid != 0)
        return EACCES;

    timeclock::time value(0, 0);
    if (naos::usercopy::copy_from(&value, reinterpret_cast<u64>(time), sizeof(value)) != NA_STATUS_OK)
        return EFAULT;
    if (value.tv_sec < 0 || value.tv_nsec < 0 || value.tv_nsec >= 1'000'000'000)
        return EINVAL;

    const u64 utc_us = static_cast<u64>(value.tv_sec) * 1'000'000ULL + static_cast<u64>(value.tv_nsec) / 1000ULL;
    timeclock::set_current_clock(utc_us);
    return 0;
}

BEGIN_SYSCALL
SYSCALL(NA_SYSCALL_LOG, log)
SYSCALL(NA_SYSCALL_CLOCK_GET, clock_get)
SYSCALL(NA_SYSCALL_CLOCK_SET, clock_set)
END_SYSCALL
} // namespace naos::syscall
