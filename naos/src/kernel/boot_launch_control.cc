#include "kernel/boot_launch_control.hpp"
#include "kernel/boot_managed.hpp"
#include "kernel/errno.hpp"
#include "kernel/mm/data_plane.hpp"
#include "kernel/service_directory.hpp"
#include "kernel/task.hpp"
#include "naos/generated/system/BootLaunchControl.hpp"

namespace boot
{
namespace
{
std::atomic<launch_control *> boot_launch_authority{nullptr};
}

launch_control::launch_control()
    : kobject(type_e::boot_launch_control)
{
}

bool launch_control::bind_owner(task::process_t *owner)
{
    if (owner == nullptr || owner->pid == 0)
        return false;
    process_id expected = 0;
    return owner_instance_.compare_exchange_strong(expected, owner->pid, std::memory_order_release,
                                                   std::memory_order_relaxed);
}

bool launch_control::authorizes(const task::process_t *caller) const
{
    return caller != nullptr && caller->pid != 0 && owner_instance_.load(std::memory_order_acquire) == caller->pid;
}

void launch_control::close_owner(process_id owner)
{
    if (owner == 0 || !owner_instance_.compare_exchange_strong(owner, 0, std::memory_order_acq_rel))
        return;
    transaction_lock_.lock();
    if (!profiles_committed_)
    {
        profiles_.clear();
        generation_ = 0;
    }
    transaction_lock_.unlock();
}

i64 launch_control::stage(u32 generation, staged_profile &&profile)
{
    if (generation == 0 || profile.policy_id == 0)
        return EINVAL;
    transaction_lock_.lock();
    if (owner_instance_.load(std::memory_order_acquire) == 0 || profiles_committed_ ||
        (generation_ != 0 && generation_ != generation))
    {
        transaction_lock_.unlock();
        return EBUSY;
    }
    for (const auto &existing : profiles_)
    {
        if (existing.policy_id == profile.policy_id)
        {
            if (profile.profile_kind != 3)
            {
                profiles_.clear();
                generation_ = 0;
            }
            transaction_lock_.unlock();
            return EEXIST;
        }
    }
    const bool too_many = profiles_.size() >= 66;
    u64 image_total = 0;
    for (const auto &existing : profiles_)
    {
        auto existing_image_handle = existing.elf.as<naos::data_plane::memory_object>();
        auto *existing_image = existing_image_handle ? &*existing_image_handle : nullptr;
        if (existing_image == nullptr)
        {
            transaction_lock_.unlock();
            return EIO;
        }
        bool already_counted = false;
        for (const auto &prior : profiles_)
            if (&prior == &existing)
                break;
            else if (prior.elf.get_control() == existing.elf.get_control())
            {
                already_counted = true;
                break;
            }
        if (!already_counted)
            image_total += existing_image->size();
    }
    auto new_image_handle = profile.elf.as<naos::data_plane::memory_object>();
    auto *new_image = new_image_handle ? &*new_image_handle : nullptr;
    if (new_image == nullptr)
    {
        transaction_lock_.unlock();
        return EINVAL;
    }
    bool image_already_counted = false;
    for (const auto &existing : profiles_)
        if (existing.elf.get_control() == profile.elf.get_control())
        {
            image_already_counted = true;
            break;
        }
    if (!image_already_counted)
        image_total += new_image->size();
    if (image_total > 64 * 1024 * 1024)
    {
        if (profile.profile_kind != 3)
        {
            profiles_.clear();
            generation_ = 0;
        }
        transaction_lock_.unlock();
        return E2BIG;
    }
    if (too_many || !profiles_.ensure(profiles_.size() + 1))
    {
        if (generation_ == generation && profile.profile_kind != 3)
        {
            profiles_.clear();
            generation_ = 0;
        }
        transaction_lock_.unlock();
        return too_many ? E2BIG : ENOMEM;
    }
    profiles_.push_back(std::move(profile));
    generation_ = generation;
    transaction_lock_.unlock();
    return 0;
}

void launch_control::abort_staging(u32 generation)
{
    transaction_lock_.lock();
    if (!profiles_committed_ && generation_ == generation)
    {
        profiles_.clear();
        generation_ = 0;
    }
    transaction_lock_.unlock();
}

i64 launch_control::commit(u32 generation, task::process_t *initd, u32 profile_count, task::process_t *caller)
{
    if (generation == 0 || initd == nullptr || caller == nullptr || initd->parent_pid != caller->pid ||
        initd->pid == caller->pid || initd->reaped())
        return EACCES;
    transaction_lock_.lock();
    if (!authorizes(caller))
    {
        transaction_lock_.unlock();
        return EACCES;
    }
    if (profiles_committed_)
    {
        const bool repeated_commit =
            generation_ == generation && initd_instance_ == initd->pid && profile_count_ == profile_count &&
            initd->start_state.load(std::memory_order_acquire) != task::process_start_state::aborted;
        transaction_lock_.unlock();
        return repeated_commit ? 0 : EBUSY;
    }
    if (initd->start_state.load(std::memory_order_acquire) != task::process_start_state::unstarted ||
        generation_ != (profiles_.empty() ? 0 : generation) || profiles_.size() != profile_count)
    {
        if (!profiles_committed_ && generation_ == generation)
        {
            profiles_.clear();
            generation_ = 0;
        }
        transaction_lock_.unlock();
        return EINVAL;
    }
    generation_ = generation;
    initd_instance_ = initd->pid;
    profile_count_ = profile_count;
    profiles_committed_ = true;
    transaction_lock_.unlock();
    return 0;
}

i64 launch_control::copy_committed_profile(u32 generation, u32 policy_id, task::process_t *initd,
                                           staged_profile &copy) const
{
    transaction_lock_.lock();
    if (!profiles_committed_ || generation_ != generation || initd == nullptr || initd_instance_ != initd->pid ||
        initd->reaped() || initd->start_state.load(std::memory_order_acquire) != task::process_start_state::started)
    {
        transaction_lock_.unlock();
        return EACCES;
    }
    const staged_profile *source = nullptr;
    for (const auto &profile : profiles_)
        if (profile.policy_id == policy_id)
        {
            source = &profile;
            break;
        }
    if (source == nullptr)
    {
        transaction_lock_.unlock();
        return ENOENT;
    }
    copy.policy_id = source->policy_id;
    copy.profile_kind = source->profile_kind;
    copy.root_mode = source->root_mode;
    copy.stdin_source = source->stdin_source;
    copy.stdout_source = source->stdout_source;
    copy.stderr_source = source->stderr_source;
    copy.has_observe_grant = source->has_observe_grant;
    copy.loader_first = source->loader_first;
    memcpy(copy.image_path, source->image_path, sizeof(copy.image_path));
    copy.elf = source->elf;
    copy.elf_meta = source->elf_meta;
    copy.arguments = source->arguments;
    copy.arguments_meta = source->arguments_meta;
    copy.service_view = source->service_view;
    if (!copy.dependencies.ensure(source->dependencies.size()))
    {
        transaction_lock_.unlock();
        return ENOMEM;
    }
    for (const auto &dependency : source->dependencies)
    {
        freelibcxx::string uri(dependency.uri);
        if (uri.size() != dependency.uri.size())
        {
            transaction_lock_.unlock();
            return ENOMEM;
        }
        copy.dependencies.push_back(std::move(uri), dependency.publication_id);
    }
    transaction_lock_.unlock();
    return 0;
}

i64 launch_control::claim_profile_slot(u32 generation, u32 policy_id, task::process_t *initd)
{
    transaction_lock_.lock();
    if (!profiles_committed_ || generation_ != generation || initd == nullptr || initd_instance_ != initd->pid ||
        initd->reaped() || initd->start_state.load(std::memory_order_acquire) != task::process_start_state::started)
    {
        transaction_lock_.unlock();
        return EACCES;
    }
    for (auto &profile : profiles_)
    {
        if (profile.policy_id != policy_id)
            continue;
        if (profile.preparing || profile.active_pid != 0 || (profile.profile_kind == 3 && profile.consumed))
        {
            transaction_lock_.unlock();
            return EBUSY;
        }
        profile.preparing = true;
        transaction_lock_.unlock();
        return 0;
    }
    transaction_lock_.unlock();
    return ENOENT;
}

i64 launch_control::bind_profile_slot(u32 policy_id, process_id child_pid)
{
    if (child_pid == 0)
        return EINVAL;
    transaction_lock_.lock();
    for (auto &profile : profiles_)
    {
        if (profile.policy_id == policy_id)
        {
            if (!profile.preparing || profile.active_pid != 0)
            {
                transaction_lock_.unlock();
                return EBUSY;
            }
            profile.preparing = false;
            profile.active_pid = child_pid;
            transaction_lock_.unlock();
            return 0;
        }
    }
    transaction_lock_.unlock();
    return ENOENT;
}

void launch_control::release_profile_slot(u32 policy_id, process_id child_pid, bool started)
{
    transaction_lock_.lock();
    for (auto &profile : profiles_)
    {
        if (profile.policy_id == policy_id && profile.active_pid == child_pid)
        {
            profile.active_pid = 0;
            if (started && profile.profile_kind == 3)
                profile.consumed = true;
            break;
        }
    }
    transaction_lock_.unlock();
}

void launch_control::cancel_profile_claim(u32 policy_id)
{
    transaction_lock_.lock();
    for (auto &profile : profiles_)
    {
        if (profile.policy_id == policy_id && profile.preparing)
        {
            profile.preparing = false;
            break;
        }
    }
    transaction_lock_.unlock();
}

void launch_control::process_slot_release_callback(void *context, u32 policy_id, process_id child_pid, bool started)
{
    auto *authority = static_cast<launch_control *>(context);
    if (authority != nullptr)
        authority->release_profile_slot(policy_id, child_pid, started);
}

bool publish_launch_control(task::process_t *owner)
{
    auto object = handle_t<launch_control>::make();
    if (!object || !object->bind_owner(owner))
        return false;
    capability::metadata metadata;
    metadata.binding = NA_BINDING_KERNEL_VIEW;
    metadata.protocol_uuid = naos::system::BootLaunchControl::protocol_uuid;
    metadata.scope = 44;
    metadata.revision = naos::system::BootLaunchControl::revision;
    metadata.features = naos::system::BootLaunchControl::features;
    metadata.meta_rights = NA_RIGHT_INSPECT;
    metadata.protocol_rights = NA_PROTOCOL_RIGHT_INVOKE;
    khandle service_object(object.get_control());
    if (service::register_kernel_service(service::boot_launch_control_uri, sizeof(service::boot_launch_control_uri) - 1,
                                         std::move(service_object), metadata, false) != 0)
        return false;
    boot_launch_authority.store(&*object, std::memory_order_release);
    return true;
}

void close_launch_owner(process_id owner)
{
    auto *authority = boot_launch_authority.load(std::memory_order_acquire);
    if (authority != nullptr)
        authority->close_owner(owner);
}
} // namespace boot
