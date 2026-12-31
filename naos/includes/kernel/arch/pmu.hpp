#pragma once

#include "kernel/common.hpp"

namespace arch::pmu
{
struct snapshot
{
    bool valid = false;
    u64 instructions_retired = 0;
    u64 cpu_cycles = 0;
    u64 ref_cycles = 0;
};

void init_cpu(u32 cpu_id);
bool is_enabled(u32 cpu_id);
void sample_current_cpu();
bool read_cpu_snapshot(u32 cpu_id, snapshot &out);
} // namespace arch::pmu
