#pragma once

#include "naos/abi.h"

namespace task
{
struct process_t;
}

namespace naos::syscall
{
/// Receive and install the current child's startup capabilities before its
/// first user instruction. The child's one-shot channel is consumed even if
/// the received message is invalid. On success, frame holds the child-local
/// handles and the process console bindings have been set.
na_status_t take_process_start_resources(task::process_t &process, na_bootstrap_frame_t &frame);
} // namespace naos::syscall
