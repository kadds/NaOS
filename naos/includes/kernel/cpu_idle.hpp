#pragma once

#include "kernel/types.hpp"

namespace cpu_idle
{

/// Enter the CPU idle state until an interrupt arrives.  HLT is the only
/// implementation for now; future deep C-states must satisfy ARAT or provide
/// timer broadcast before changing the idle entry instruction.
void idle_enter(u64 expected_idle_ns) noexcept;
void idle_exit() noexcept;

} // namespace cpu_idle
