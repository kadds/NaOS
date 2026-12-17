#pragma once

#include "kernel/kobject.hpp"
#include <atomic>

namespace task
{
struct process_t;

// Published once under the target's thread_list_lock. The target owns no
// reference back to either process through this object.
struct image_lease
{
    u64 target_instance = 0;
    u64 target_exec = 0;
    u64 holder_instance = 0;
    u64 holder_exec = 0;
    u64 deadline = 0;
    bool debug_observe = false;
    bool load_module = false;
    bool jit_authorized = false;
    bool profile = false;
    bool profile_kernel = false;
    std::atomic_bool published{false};
    std::atomic_bool revoked{false};
    std::atomic_uint32_t snapshots{0};

    bool active() const;
    bool permits(const process_t &target, const process_t &holder) const;
};

bool current_thread_jit_authorized();
void publish_process_observation();
} // namespace task
