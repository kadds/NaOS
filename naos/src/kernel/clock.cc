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

KLOG_MODULE(kernel);
namespace timeclock
{

// offset UTC seconds
i64 location_offset;

microsecond_t start_time_microseconds;
u64 start_time_monotonic_ns;
const microsecond_t time_1970_to_start = (30ul * 365 + (2000 - 1970) / 4) * 24 * 60 * 60 * 1000 * 1000;

void init()
{
    location_offset = 0;
    arch::device::RTC::init();
    start_time_microseconds = arch::device::RTC::get_current_clock();
    start_time_monotonic_ns = timer::get_high_resolution_time_ns();

    freelibcxx::string str(memory::KernelCommonAllocatorV);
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
    const u64 now_us = timer::get_high_resolution_time();
    const u64 start_us = start_time_monotonic_ns / 1000;
    const u64 elapsed_us = now_us >= start_us ? now_us - start_us : 0;
    return start_time_microseconds + elapsed_us;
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
