#pragma once

#include "kernel/arch/cpu.hpp"

namespace arch::cpu
{
extern cpu_t per_cpu_data[max_cpu_support];
extern std::atomic_int next_cpuid;
extern std::atomic_int last_cpuid;
extern u64 allocate_base;
} // namespace arch::cpu
