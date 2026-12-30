#include "kernel/clock.hpp"
#include "freelibcxx/formatter.hpp"
#include "freelibcxx/string.hpp"
#include "freelibcxx/time.hpp"
#include "kernel/arch/rtc.hpp"
#include "kernel/log.hpp"
#include "kernel/mm/memory.hpp"
#include "kernel/mm/new.hpp"
#include "kernel/timer.hpp"
#include "kernel/ucontext.hpp"
#include <atomic>

KLOG_MODULE(kernel);
namespace timeclock
{

// offset UTC seconds
i64 location_offset;

microsecond_t start_time_microseconds;
u64 start_time_monotonic_ns;
std::atomic<i64> realtime_offset_us{0};
const microsecond_t time_1970_to_start = (30ul * 365 + (2000 - 1970) / 4) * 24 * 60 * 60 * 1000 * 1000;

void init()
{
    location_offset = 0;
    arch::device::RTC::init();
    start_time_microseconds = arch::device::RTC::get_current_clock();
    start_time_monotonic_ns = timer::get_high_resolution_time_ns();
    realtime_offset_us.store(
        static_cast<i64>(start_time_microseconds) - static_cast<i64>(start_time_monotonic_ns / 1000),
        std::memory_order_release);

    freelibcxx::string str(memory::KernelAllocatorV);
    str.resize(20);

    if (auto val = freelibcxx::tm_t::from_posix_seconds(start_time_microseconds / 1000 / 1000); val.has_value())
    {
        val->format(str.span());
    }
    else
    {
        KLOG_PANIC("rtc get clock fail {}", start_time_microseconds);
    }

    KLOG_INFO("RTC: {}", str.data());
}

microsecond_t get_current_clock()
{
    // Use the same microsecond domain as CLOCK_MONOTONIC so the realtime
    // minus monotonic offset stays constant instead of toggling by 1us with
    // the nanosecond remainder.
    const i64 now_us = static_cast<i64>(timer::get_high_resolution_time());
    const i64 offset = realtime_offset_us.load(std::memory_order_acquire);
    const i64 current = now_us + offset;
    return current > 0 ? static_cast<microsecond_t>(current) : 0;
}

void set_current_clock(microsecond_t utc_microseconds)
{
    const i64 now_us = static_cast<i64>(timer::get_high_resolution_time());
    realtime_offset_us.store(static_cast<i64>(utc_microseconds) - now_us, std::memory_order_release);
}

microsecond_t get_startup_clock() { return start_time_microseconds; }

time to_time(microsecond_t t)
{
    return time{
        static_cast<int64_t>(t / 1000),
        static_cast<int64_t>(t % 1000 * 1000),
    };
}

} // namespace timeclock
