#pragma once
#include "kernel/common.hpp"
#include "kernel/types.hpp"
#include "time.hpp"
namespace timeclock
{

// start 1970

void init();

microsecond_t get_current_clock();
microsecond_t get_startup_clock();
void set_current_clock(microsecond_t utc_microseconds);

} // namespace timeclock
