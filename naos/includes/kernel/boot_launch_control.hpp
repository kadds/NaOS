#pragma once

#include "freelibcxx/vector.hpp"
#include "kernel/boot_dependency.hpp"
#include "kernel/kobject.hpp"
#include "kernel/mm/new.hpp"
#include "kernel/mutex.hpp"
#include "kernel/service_directory.hpp"
#include "kernel/types.hpp"
#include <atomic>
#include <utility>

namespace task
{
struct process_t;
}

namespace boot
{
struct staged_profile
{
    u32 policy_id = 0;
    u8 profile_kind = 0;
    u8 root_mode = 0;
    u8 stdin_source = 0;
    u8 stdout_source = 0;
    u8 stderr_source = 0;
    bool has_observe_grant = false;
    bool loader_first = false;
    bool preparing = false;
    bool consumed = false;
    process_id active_pid = 0;
    char image_path[4096]{};
    khandle elf;
    khandle arguments;
    capability::metadata arguments_meta{};
    capability::metadata elf_meta{};
    handle_t<service::directory> service_view;
    freelibcxx::vector<expected_dependency> dependencies;
    freelibcxx::vector<service::directory::typed_grant> grants;

    staged_profile()
        : dependencies(memory::MemoryAllocatorV)
        , grants(memory::MemoryAllocatorV)
    {
    }
};

/// Boot-lifetime authority for process preparation. The owner identity is set
/// exactly once when the kernel creates vfsd and is never inferred from a PID
/// supplied in an IPC request.
class launch_control final : public kobject
{
  public:
    launch_control();
    static constexpr type_e type_of() { return type_e::boot_launch_control; }
    bool capability_is_unique() const override { return false; }

    bool bind_owner(task::process_t *owner);
    bool authorizes(const task::process_t *caller) const;
    void close_owner(process_id owner);
    i64 stage(u32 generation, staged_profile &&profile);
    void abort_staging(u32 generation);
    i64 commit(u32 generation, task::process_t *initd, u32 profile_count, task::process_t *caller);
    i64 copy_committed_profile(u32 generation, u32 policy_id, task::process_t *initd, staged_profile &profile) const;
    i64 claim_profile_slot(u32 generation, u32 policy_id, task::process_t *initd);
    i64 bind_profile_slot(u32 policy_id, process_id child_pid);
    void release_profile_slot(u32 policy_id, process_id child_pid, bool started);
    void cancel_profile_claim(u32 policy_id);
    static void process_slot_release_callback(void *context, u32 policy_id, process_id child_pid, bool started);

  private:
    std::atomic<process_id> owner_instance_{0};
    mutable lock::mutex_t transaction_lock_;
    freelibcxx::vector<staged_profile> profiles_{memory::MemoryAllocatorV};
    u32 generation_ = 0;
    u32 profile_count_ = 0;
    process_id initd_instance_ = 0;
    bool profiles_committed_ = false;
};

bool publish_launch_control(task::process_t *owner);
void close_launch_owner(process_id owner);
} // namespace boot
