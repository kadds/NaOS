#include "kernel/service_directory.hpp"
#include "kernel/service_directory_policy.hpp"

#include "kernel/errno.hpp"
#include "kernel/ipc/channel.hpp"
#include "kernel/ipc/invocation.hpp"
#include "kernel/log.hpp"
#include "kernel/mm/memory.hpp"
#include "kernel/mm/new.hpp"
#include "kernel/task.hpp"
#include "kernel/ucontext.hpp"

#include <atomic>

KLOG_MODULE(ipc);

namespace service
{
namespace
{
handle_control *global_service_directory_control = nullptr;
std::atomic<u64> active_watch_count{0};
constexpr u64 max_directory_watches = 4096;
constexpr u64 max_process_watches = 512;

bool connect_allowed(const char *uri, u64 uri_size, process_id listener_owner, const task::process_t *caller)
{
    constexpr char vfs_admin[] = "naos://service/fs/vfs/admin";
    constexpr u64 vfs_admin_size = sizeof(vfs_admin) - 1;
    if (uri_size != vfs_admin_size || memcmp(uri, vfs_admin, vfs_admin_size) != 0)
        return true;

    // The admin listener is a private control plane. A typed directory grant
    // controls which child may connect; this ancestry check prevents a
    // transferred locator from widening the authority to unrelated processes.
    return caller != nullptr && listener_owner != 0 && caller->parent_pid == listener_owner;
}
} // namespace

void release_table_root(khandle &value);

handle_t<directory> get_global_service_directory() { return handle_t<directory>(global_service_directory_control); }

void set_global_service_directory(handle_t<directory> directory)
{
    if (!directory)
        return;
    auto *control = directory.get_control();
    control->ref++;
    // The kernel keeps one reference for the lifetime of the system.
    global_service_directory_control = control;
}

i64 register_kernel_service(const char *uri, u64 uri_size, khandle object, capability::metadata meta, bool one_shot)
{
    auto directory = get_global_service_directory();
    if (!directory)
        return ENOENT;
    capability::transferred_resource resource(object, meta);
    capability::transfer_record record(NA_HANDLE_INVALID, true, std::move(resource));
    return directory->register_service(uri, uri_size, record, one_shot);
}

directory::directory()
    : kobject(type_e::service_directory)
    , entries_(memory::MemoryAllocatorV)
    , listeners_(memory::MemoryAllocatorV)
    , view_uris_(memory::MemoryAllocatorV)
    , view_publish_uris_(memory::MemoryAllocatorV)
    , view_grants_(memory::MemoryAllocatorV)
{
}

handle_t<directory> directory::make_typed_view(const handle_t<directory> &parent,
                                               freelibcxx::vector<typed_grant> &&grants)
{
    if (!parent)
        return {};
    auto view = handle_t<directory>::make();
    if (!view)
        return {};
    view->view_parent_ = parent;
    view->typed_view_ = true;
    view->view_grants_ = std::move(grants);
    for (const auto &grant : view->view_grants_)
    {
        const auto *uri = grant.uri.data();
        const auto size = grant.uri.size();
        const bool configset = size == sizeof(boot_configset_uri) - 1 && memcmp(uri, boot_configset_uri, size) == 0;
        const bool launch_control =
            size == sizeof(boot_launch_control_uri) - 1 && memcmp(uri, boot_launch_control_uri, size) == 0;
        const auto *parent_grant = parent->find_grant(grant.uri.data(), grant.uri.size(), grant.operation);
        if ((configset || launch_control) &&
            (grant.operation != grant_operation::resolve ||
             (grant.meta_rights & (NA_RIGHT_DUPLICATE | NA_RIGHT_TRANSFER)) != 0 ||
             (!parent->boot_manager_view_ && (!parent->typed_view_ || parent_grant == nullptr))))
            return {};
        if (requires_scoped_view_to_resolve(uri, size) && !parent->view_parent_)
            return {};
        if (parent->typed_view_ && parent_grant == nullptr)
            return {};
        if (!parent->typed_view_ && !parent->permits(grant.uri.data(), grant.uri.size()))
            return {};
        if ((grant.operation == grant_operation::listen || grant.operation == grant_operation::register_service) &&
            !parent->permits_publish(uri, size))
            return {};
        if (parent_grant != nullptr &&
            (grant.binding != parent_grant->binding ||
             memcmp(grant.protocol_uuid.bytes, parent_grant->protocol_uuid.bytes, sizeof(grant.protocol_uuid.bytes)) !=
                 0 ||
             grant.min_revision < parent_grant->min_revision || grant.max_revision > parent_grant->max_revision ||
             (grant.features & ~parent_grant->features) != 0 ||
             (grant.protocol_rights & ~parent_grant->protocol_rights) != 0 ||
             (grant.meta_rights & ~parent_grant->meta_rights) != 0))
            return {};
    }
    return view;
}

handle_t<directory> directory::make_boot_manager_view(const handle_t<directory> &parent)
{
    if (!parent)
        return {};
    auto view = handle_t<directory>::make();
    if (view)
    {
        view->view_parent_ = parent;
        view->boot_manager_view_ = true;
    }
    return view;
}

handle_t<directory> directory::make_scoped_view(const handle_t<directory> &parent, const char *const *uris,
                                                u64 uri_count)
{
    if (!parent || !uri_allowlist_is_subset(uris, uri_count, parent_permits_uri, &*parent))
        return {};
    auto view = handle_t<directory>::make();
    if (!view)
        return {};
    view->view_parent_ = parent;
    view->view_uris_.ensure(uri_count);
    if (view->view_uris_.capacity() < uri_count)
        return {};
    for (u64 index = 0; index < uri_count; index++)
    {
        const char *uri = uris[index];
        if (uri == nullptr)
            return {};
        const u64 size = strlen(uri);
        if (!valid_uri(uri, size))
            return {};
        freelibcxx::string stored(memory::KernelCommonAllocatorV, uri, static_cast<int>(size));
        if (stored.size() != size)
            return {};
        view->view_uris_.push_back(std::move(stored));
    }
    return view;
}

handle_t<directory> directory::make_scoped_provider_view(const handle_t<directory> &parent, const char *const *uris,
                                                         u64 uri_count, const char *const *publish_uris,
                                                         u64 publish_uri_count)
{
    if (!parent || !uri_allowlist_is_subset(publish_uris, publish_uri_count, parent_permits_publish_uri, &*parent))
        return {};
    auto view = make_scoped_view(parent, uris, uri_count);
    if (!view)
        return {};
    view->view_publish_uris_.ensure(publish_uri_count);
    if (view->view_publish_uris_.capacity() < publish_uri_count)
        return {};
    for (u64 index = 0; index < publish_uri_count; index++)
    {
        const char *uri = publish_uris[index];
        if (uri == nullptr)
            return {};
        const u64 size = strlen(uri);
        if (!valid_uri(uri, size))
            return {};
        freelibcxx::string stored(memory::KernelCommonAllocatorV, uri, static_cast<int>(size));
        if (stored.size() != size)
            return {};
        view->view_publish_uris_.push_back(std::move(stored));
    }
    return view;
}

handle_t<directory> directory::make_private_registry(u64 max_entries)
{
    if (max_entries == 0)
        return {};
    auto registry = handle_t<directory>::make();
    if (!registry)
        return {};
    registry->private_registry_ = true;
    registry->private_registry_entry_limit_ = max_entries;
    return registry;
}

bool directory::parent_permits_uri(const void *context, const char *uri, u64 uri_size)
{
    const auto *parent = static_cast<const directory *>(context);
    return parent != nullptr && parent->permits(uri, uri_size);
}

bool directory::parent_permits_publish_uri(const void *context, const char *uri, u64 uri_size)
{
    const auto *parent = static_cast<const directory *>(context);
    return parent != nullptr && parent->permits_publish(uri, uri_size);
}

directory::~directory()
{
    freelibcxx::vector<khandle> objects(memory::MemoryAllocatorV);
    freelibcxx::vector<listener_entry> retired_listeners(memory::MemoryAllocatorV);
    objects.ensure(entries_.size());
    retired_listeners.ensure(listeners_.size());
    {
        uctx::RawSpinLockUninterruptibleContext guard(lock_);
        for (auto &value : entries_)
            objects.push_back(std::move(value.object));
        entries_.clear();
        for (auto &value : listeners_)
            retired_listeners.push_back(std::move(value));
        listeners_.clear();
    }
    for (auto &object : objects)
    {
        release_table_root(object);
    }
    for (auto &listener : retired_listeners)
        release_listener(listener);
}

i64 directory::watch_publication(const char *uri, u64 uri_size, u64 observed_publication_id, process_id owner_pid,
                                 void *context, watch_notify notify, watch_cancel cancel,
                                 publication_snapshot &snapshot, bool &queued, naos::ipc::invocation_state &state,
                                 const handle_t<directory> &self, bool scoped_view)
{
    queued = false;
    if (!valid_uri(uri, uri_size) || owner_pid == 0 || notify == nullptr || cancel == nullptr)
        return EINVAL;
    if (view_parent_)
    {
        if (typed_view_ && find_grant(uri, uri_size, grant_operation::observe) == nullptr)
            return EACCES;
        if (!permits(uri, uri_size))
            return EACCES;
        return view_parent_->watch_publication(uri, uri_size, observed_publication_id, owner_pid, context, notify,
                                               cancel, snapshot, queued, state, view_parent_, true);
    }
    allocation_lock_.lock();
    auto result = inspect_publication_inner(uri, uri_size, snapshot, scoped_view);
    if (result != 0)
    {
        allocation_lock_.unlock();
        return result;
    }
    if (snapshot.publication_id != observed_publication_id)
    {
        allocation_lock_.unlock();
        return 0;
    }
    u64 process_watch_count = 0;
    bool duplicate_uri = false;
    {
        uctx::RawSpinLockUninterruptibleContext guard(lock_);
        for (const auto *watcher = watchers_; watcher != nullptr; watcher = watcher->next)
        {
            if (watcher->owner_pid == owner_pid)
            {
                process_watch_count++;
                if (watcher->uri.size() == uri_size && memcmp(watcher->uri.data(), uri, uri_size) == 0)
                    duplicate_uri = true;
            }
        }
    }
    if (duplicate_uri)
    {
        allocation_lock_.unlock();
        return EALREADY;
    }
    if (process_watch_count >= max_process_watches)
    {
        allocation_lock_.unlock();
        return ENOSPC;
    }
    auto current = active_watch_count.load(std::memory_order_relaxed);
    while (current < max_directory_watches &&
           !active_watch_count.compare_exchange_weak(current, current + 1, std::memory_order_acq_rel,
                                                     std::memory_order_relaxed))
    {
    }
    if (current >= max_directory_watches)
    {
        allocation_lock_.unlock();
        return ENOSPC;
    }
    freelibcxx::string stored(memory::KernelCommonAllocatorV, uri, static_cast<int>(uri_size));
    if (stored.size() != uri_size || next_watch_token_ == 0)
    {
        active_watch_count.fetch_sub(1, std::memory_order_acq_rel);
        allocation_lock_.unlock();
        return ENOMEM;
    }
    const auto token = next_watch_token_++;
    auto *watcher = memory::New<watch_entry>(memory::KernelCommonAllocatorV, std::move(stored), observed_publication_id,
                                             owner_pid, token, context, notify, cancel);
    if (watcher == nullptr)
    {
        active_watch_count.fetch_sub(1, std::memory_order_acq_rel);
        allocation_lock_.unlock();
        return ENOMEM;
    }
    {
        uctx::RawSpinLockUninterruptibleContext guard(lock_);
        // Deadline callbacks may remove a watch without taking the sleepable
        // allocation lock. Publish the callback and waiter under the same lock.
        if (state.set_deferred_cancel(this, token, cancel_watch_from_invocation, self))
        {
            watcher->next = watchers_;
            watchers_ = watcher;
            queued = true;
        }
    }
    allocation_lock_.unlock();
    if (!queued)
    {
        memory::Delete<>(memory::KernelCommonAllocatorV, watcher);
        active_watch_count.fetch_sub(1, std::memory_order_acq_rel);
        return ECANCELED;
    }
    return 0;
}

void directory::cancel_watch_from_invocation(void *context, u64 watch_token)
{
    static_cast<directory *>(context)->cancel_publication_watch(watch_token);
}

void directory::cancel_publication_watch(u64 watch_token)
{
    watch_entry *retired = nullptr;
    {
        uctx::RawSpinLockUninterruptibleContext guard(lock_);
        for (auto **link = &watchers_; *link != nullptr; link = &(*link)->next)
            if ((*link)->token == watch_token)
            {
                retired = *link;
                *link = retired->next;
                break;
            }
    }
    if (retired == nullptr)
        return;
    active_watch_count.fetch_sub(1, std::memory_order_acq_rel);
    retired->cancel(retired->context, retired->token, this);
    memory::Delete<>(memory::KernelCommonAllocatorV, retired);
}

void directory::notify_publication_change(const char *uri, u64 uri_size)
{
    watch_entry *ready = nullptr;
    u64 ready_count = 0;
    allocation_lock_.lock();
    publication_snapshot snapshot{};
    // Only already-authorized watchers can receive this registry update.
    if (inspect_publication_inner(uri, uri_size, snapshot, true) != 0)
        snapshot = {};
    {
        uctx::RawSpinLockUninterruptibleContext guard(lock_);
        for (auto **link = &watchers_; *link != nullptr;)
        {
            auto *watcher = *link;
            if (watcher->uri.size() == uri_size && memcmp(watcher->uri.data(), uri, uri_size) == 0 &&
                watcher->observed_publication_id != snapshot.publication_id)
            {
                *link = watcher->next;
                watcher->next = ready;
                ready = watcher;
                ready_count++;
            }
            else
                link = &watcher->next;
        }
    }
    allocation_lock_.unlock();
    if (ready_count != 0)
        active_watch_count.fetch_sub(ready_count, std::memory_order_acq_rel);
    while (ready != nullptr)
    {
        auto *watcher = ready;
        ready = watcher->next;
        watcher->notify(watcher->context, watcher->token, this, snapshot);
        memory::Delete<>(memory::KernelCommonAllocatorV, watcher);
    }
}

bool directory::valid_uri(const char *uri, u64 uri_size)
{
    constexpr char prefix[] = "naos://";
    constexpr u64 prefix_size = sizeof(prefix) - 1;
    if (uri == nullptr || uri_size <= prefix_size || uri_size > 255 ||
        memcmp(uri, prefix, static_cast<size_t>(prefix_size)) != 0)
        return false;
    bool segment_has_value = false;
    bool segment_is_dot = true;
    u64 segment_size = 0;
    for (u64 i = prefix_size; i < uri_size; i++)
    {
        const auto value = static_cast<unsigned char>(uri[i]);
        if (value == '/')
        {
            if (!segment_has_value || segment_is_dot)
                return false;
            segment_has_value = false;
            segment_is_dot = true;
            segment_size = 0;
            continue;
        }
        const bool alpha = (value >= 'a' && value <= 'z') || (value >= 'A' && value <= 'Z');
        const bool digit = value >= '0' && value <= '9';
        if (!alpha && !digit && value != '-' && value != '_' && value != '.' && value != '~')
            return false;
        segment_has_value = true;
        segment_size++;
        if (segment_size > 2 || value != '.')
            segment_is_dot = false;
    }
    return segment_has_value && !segment_is_dot;
}

bool directory::permits(const char *uri, u64 uri_size) const
{
    if (!view_parent_ || boot_manager_view_)
        return true;
    if (typed_view_)
        return find_grant(uri, uri_size, grant_operation::resolve) != nullptr ||
               find_grant(uri, uri_size, grant_operation::connect) != nullptr ||
               find_grant(uri, uri_size, grant_operation::observe) != nullptr ||
               find_grant(uri, uri_size, grant_operation::listen) != nullptr ||
               find_grant(uri, uri_size, grant_operation::register_service) != nullptr;
    for (const auto &allowed : view_uris_)
    {
        if (allowed.size() == uri_size && memcmp(allowed.data(), uri, static_cast<size_t>(uri_size)) == 0)
            return view_parent_->permits(uri, uri_size);
    }
    return false;
}

const directory::typed_grant *directory::find_grant(const char *uri, u64 uri_size, grant_operation operation) const
{
    for (const auto &grant : view_grants_)
        if (grant.operation == operation && grant.uri.size() == uri_size &&
            memcmp(grant.uri.data(), uri, static_cast<size_t>(uri_size)) == 0)
            return &grant;
    return nullptr;
}

bool directory::permits_publish(const char *uri, u64 uri_size) const
{
    if (!view_parent_ || boot_manager_view_)
        return true;
    if (typed_view_)
        return find_grant(uri, uri_size, grant_operation::listen) != nullptr ||
               find_grant(uri, uri_size, grant_operation::register_service) != nullptr;
    for (const auto &allowed : view_publish_uris_)
    {
        if (allowed.size() == uri_size && memcmp(allowed.data(), uri, static_cast<size_t>(uri_size)) == 0)
            return view_parent_->permits_publish(uri, uri_size);
    }
    return false;
}

i64 directory::validate_view_uri(const char *uri, u64 uri_size) const
{
    if (!valid_uri(uri, uri_size))
        return EINVAL;
    if (!permits(uri, uri_size) || (!view_parent_ && requires_scoped_view_to_resolve(uri, uri_size)))
        return EACCES;
    return 0;
}

i64 directory::find_locked(const char *uri, u64 uri_size) const
{
    const auto entries = entries_.cspan();
    for (u64 i = 0; i < entries_.size(); i++)
    {
        if (entries[i].uri.size() == uri_size && memcmp(entries[i].uri.data(), uri, static_cast<size_t>(uri_size)) == 0)
            return static_cast<i64>(i);
    }
    return -1;
}

i64 directory::find_listener_locked(const char *uri, u64 uri_size) const
{
    const auto listeners = listeners_.cspan();
    for (u64 i = 0; i < listeners_.size(); i++)
    {
        if (listeners[i].uri.size() == uri_size &&
            memcmp(listeners[i].uri.data(), uri, static_cast<size_t>(uri_size)) == 0)
            return static_cast<i64>(i);
    }
    return -1;
}

void release_table_root(khandle &value)
{
    if (value)
        value->on_capability_release(capability::location::table_root);
    value.reset();
}

void directory::release_entry(entry &value) { release_table_root(value.object); }

void directory::listener_peer_closed_callback(void *context, u64 publication_id)
{
    if (context != nullptr)
        static_cast<directory *>(context)->listener_peer_closed(publication_id);
}

void directory::release_listener(listener_entry &value, bool peer_close_callback)
{
    auto endpoint = value.send_endpoint.as<naos::ipc::raw_channel_endpoint>();
    if (endpoint && endpoint->state() != nullptr && !peer_close_callback)
        endpoint->state()->unregister_peer_closed_callback(static_cast<u8>(1 - endpoint->side()), this,
                                                           value.publication_id);
    release_table_root(value.send_endpoint);
    release_table_root(value.descriptor);
}

void directory::listener_peer_closed(u64 publication_id)
{
    char uri[256]{};
    u64 uri_size = 0;
    listener_entry retired(freelibcxx::string(memory::KernelCommonAllocatorV), khandle{}, khandle{}, 0, 0, 0);
    bool found = false;
    allocation_lock_.lock();
    {
        uctx::RawSpinLockUninterruptibleContext guard(lock_);
        for (u64 index = 0; index < listeners_.size(); ++index)
        {
            if (listeners_[index].publication_id != publication_id)
                continue;
            auto endpoint = listeners_[index].send_endpoint.as<naos::ipc::raw_channel_endpoint>();
            if (!endpoint || endpoint->state() == nullptr ||
                (endpoint->state()->signals(endpoint->side()) & NA_SIGNAL_PEER_CLOSED) == 0)
                break;
            uri_size = listeners_[index].uri.size();
            memcpy(uri, listeners_[index].uri.data(), static_cast<size_t>(uri_size));
            retired = std::move(listeners_[index]);
            listeners_.remove_at(index);
            found = true;
            break;
        }
    }
    allocation_lock_.unlock();
    if (found)
    {
        release_listener(retired, true);
        if (uri_size != 0)
            notify_publication_change(uri, uri_size);
    }
}

i64 directory::register_service(const char *uri, u64 uri_size, capability::transfer_record &record, bool one_shot,
                                process_id owner)
{
    if (view_parent_)
    {
        const typed_grant *grant = typed_view_ ? find_grant(uri, uri_size, grant_operation::register_service) : nullptr;
        if (typed_view_ && grant == nullptr)
            return EACCES;
        if (!permits_publish(uri, uri_size))
            return EACCES;
        if (grant != nullptr)
        {
            const auto &metadata = record.resource.meta();
            if (metadata.binding != grant->binding ||
                memcmp(metadata.protocol_uuid.bytes, grant->protocol_uuid.bytes, sizeof(grant->protocol_uuid.bytes)) !=
                    0 ||
                metadata.revision < grant->min_revision || metadata.revision > grant->max_revision ||
                (metadata.features & ~grant->features) != 0 ||
                (metadata.protocol_rights & ~grant->protocol_rights) != 0 ||
                (metadata.meta_rights & ~grant->meta_rights) != 0)
                return EACCES;
        }
        return view_parent_->register_service(uri, uri_size, record, one_shot, owner);
    }
    if (!valid_uri(uri, uri_size) || !record.moved || !record.resource.valid())
        return EINVAL;

    // Materialize and reserve before taking the registry lock. The lock only
    // protects the name/index commit; URI allocation and vector growth must
    // never run in that critical section.
    freelibcxx::string stored_uri(memory::KernelCommonAllocatorV, uri, static_cast<int>(uri_size));
    if (stored_uri.size() != uri_size)
        return ENOMEM;
    allocation_lock_.lock();
    u64 required_capacity = 0;
    bool full = false;
    {
        uctx::RawSpinLockUninterruptibleContext guard(lock_);
        required_capacity = entries_.size() + 1;
        full = private_registry_ && (entries_.size() >= private_registry_entry_limit_ ||
                                     listeners_.size() >= private_registry_entry_limit_ - entries_.size());
    }
    if (full)
    {
        allocation_lock_.unlock();
        return ENOSPC;
    }
    entries_.ensure(required_capacity);
    if (entries_.capacity() < required_capacity)
    {
        allocation_lock_.unlock();
        return ENOMEM;
    }

    khandle object;
    const auto metadata = record.resource.meta();
    i64 result = 0;
    bool inserted = false;
    {
        uctx::RawSpinLockUninterruptibleContext guard(lock_);
        if (find_locked(uri, uri_size) >= 0 || find_listener_locked(uri, uri_size) >= 0)
            result = EEXIST;
    }
    if (result != 0)
    {
        allocation_lock_.unlock();
        return result;
    }
    object = record.resource.take_object_to_table();
    if (!object)
    {
        allocation_lock_.unlock();
        return EINVAL;
    }
    {
        uctx::RawSpinLockUninterruptibleContext guard(lock_);
        if (find_locked(uri, uri_size) >= 0 || find_listener_locked(uri, uri_size) >= 0)
            result = EEXIST;
        else
        {
            if (next_publication_id_ == 0)
                result = ENOSPC;
            else
            {
                entries_.push_back(std::move(stored_uri), std::move(object), metadata, one_shot, owner,
                                   next_publication_id_++);
                inserted = true;
            }
        }
    }
    if (!inserted)
        release_table_root(object);
    allocation_lock_.unlock();
    if (inserted)
        notify_publication_change(uri, uri_size);
    return result;
}

i64 directory::resolve_service(const char *uri, u64 uri_size, capability::transferred_resource &resource,
                               u64 expected_publication_id)
{
    return resolve_service_inner(uri, uri_size, resource, false, expected_publication_id);
}

i64 directory::resolve_service_inner(const char *uri, u64 uri_size, capability::transferred_resource &resource,
                                     bool scoped_view, u64 expected_publication_id, const typed_grant *limit)
{
    if (!valid_uri(uri, uri_size))
        return EINVAL;
    if (view_parent_)
    {
        const typed_grant *grant = typed_view_ ? find_grant(uri, uri_size, grant_operation::resolve) : nullptr;
        if (typed_view_ && grant == nullptr)
            return EACCES;
        if (!permits(uri, uri_size))
        {
            char uri_debug[256]{};
            memcpy(uri_debug, uri, static_cast<size_t>(uri_size));
            KLOG_WARN("ServiceDirectory scoped resolve denied (uri='{}', uri_size={}, allowed={})", uri_debug, uri_size,
                      view_uris_.size());
            return EACCES;
        }
        return view_parent_->resolve_service_inner(uri, uri_size, resource, true, expected_publication_id,
                                                   limit == nullptr ? grant : limit);
    }
    if (!resolve_uri_allowed(uri, uri_size, scoped_view))
    {
        KLOG_WARN("ServiceDirectory unscoped sensitive resolve denied (uri_size={})", uri_size);
        return EACCES;
    }

    khandle object;
    capability::metadata metadata{};
    bool one_shot = false;
    i64 result = 0;
    allocation_lock_.lock();
    {
        uctx::RawSpinLockUninterruptibleContext guard(lock_);
        const auto index = find_locked(uri, uri_size);
        if (index < 0)
            result = expected_publication_id == 0 ? ENOENT : ESTALE;
        else
        {
            auto &value = entries_[static_cast<u64>(index)];
            if (!value.object)
                result = EIO;
            else if (expected_publication_id != 0 && value.publication_id != expected_publication_id)
                result = ESTALE;
            else if (limit != nullptr &&
                     (value.metadata.binding != limit->binding ||
                      memcmp(value.metadata.protocol_uuid.bytes, limit->protocol_uuid.bytes,
                             sizeof(limit->protocol_uuid.bytes)) != 0 ||
                      value.metadata.revision < limit->min_revision || value.metadata.revision > limit->max_revision ||
                      (value.metadata.features & limit->features) != limit->features))
                result = EACCES;
            else
            {
                object = value.object;
                metadata = value.metadata;
                if (limit != nullptr)
                {
                    metadata.features &= limit->features;
                    metadata.protocol_rights &= limit->protocol_rights;
                    metadata.meta_rights &= limit->meta_rights;
                }
                one_shot = value.one_shot || value.object->capability_is_unique();
                if (one_shot)
                {
                    object = std::move(value.object);
                    entries_.remove_at(static_cast<u64>(index));
                }
            }
        }
    }
    allocation_lock_.unlock();
    if (result != 0)
        return result;
    if (one_shot)
        notify_publication_change(uri, uri_size);
    resource = capability::transferred_resource(std::move(object), metadata);
    if (one_shot)
        resource.object()->on_capability_handoff(capability::location::table_root, capability::location::in_transit);
    return 0;
}

i64 directory::listen_service(const char *uri, u64 uri_size, khandle send_endpoint, khandle descriptor, u64 max_pending,
                              process_id owner)
{
    if (view_parent_)
    {
        const typed_grant *grant = typed_view_ ? find_grant(uri, uri_size, grant_operation::listen) : nullptr;
        if (typed_view_ && grant == nullptr)
        {
            release_table_root(send_endpoint);
            release_table_root(descriptor);
            return EACCES;
        }
        if (grant != nullptr)
        {
            auto protocol = descriptor.as<naos::ipc::protocol_descriptor>();
            if (!protocol || grant->binding != NA_BINDING_SERVER_END ||
                memcmp(protocol->descriptor().uuid.bytes, grant->protocol_uuid.bytes,
                       sizeof(grant->protocol_uuid.bytes)) != 0 ||
                protocol->descriptor().revision < grant->min_revision ||
                protocol->descriptor().revision > grant->max_revision ||
                (protocol->descriptor().features & ~grant->features) != 0)
            {
                release_table_root(send_endpoint);
                release_table_root(descriptor);
                return EACCES;
            }
        }
        if (permits_publish(uri, uri_size))
            return view_parent_->listen_service(uri, uri_size, std::move(send_endpoint), std::move(descriptor),
                                                max_pending, owner);
        release_table_root(send_endpoint);
        release_table_root(descriptor);
        return EACCES;
    }
    auto release_transferred = [&]() {
        release_table_root(send_endpoint);
        release_table_root(descriptor);
    };
    if (!valid_uri(uri, uri_size) || max_pending == 0 || !send_endpoint || !descriptor)
    {
        release_transferred();
        return EINVAL;
    }

    auto send = send_endpoint.as<naos::ipc::raw_channel_endpoint>();
    auto protocol = descriptor.as<naos::ipc::protocol_descriptor>();
    if (!send || !protocol || send->state() == nullptr || max_pending > send->state()->max_messages())
    {
        release_transferred();
        return EINVAL;
    }

    freelibcxx::string stored_uri(memory::KernelCommonAllocatorV, uri, static_cast<int>(uri_size));
    if (stored_uri.size() != uri_size)
    {
        release_transferred();
        return ENOMEM;
    }
    allocation_lock_.lock();
    u64 required_capacity = 0;
    bool full = false;
    {
        uctx::RawSpinLockUninterruptibleContext guard(lock_);
        required_capacity = listeners_.size() + 1;
        full = private_registry_ && (entries_.size() >= private_registry_entry_limit_ ||
                                     listeners_.size() >= private_registry_entry_limit_ - entries_.size());
    }
    if (full)
    {
        allocation_lock_.unlock();
        release_transferred();
        return ENOSPC;
    }
    listeners_.ensure(required_capacity);
    if (listeners_.capacity() < required_capacity)
    {
        allocation_lock_.unlock();
        release_transferred();
        return ENOMEM;
    }

    listener_entry retired(memory::KernelCommonAllocatorV, khandle{}, khandle{}, 0, 0, 0);
    bool has_retired = false;
    i64 result = 0;
    u64 publication_id = 0;
    khandle callback_endpoint;

    {
        uctx::RawSpinLockUninterruptibleContext guard(lock_);
        if (find_locked(uri, uri_size) >= 0)
            result = EEXIST;
        else
        {
            const auto existing = find_listener_locked(uri, uri_size);
            if (existing >= 0)
            {
                auto old_send =
                    listeners_[static_cast<u64>(existing)].send_endpoint.as<naos::ipc::raw_channel_endpoint>();
                auto *old_send_ptr = old_send.operator&();
                if (old_send_ptr != nullptr && old_send_ptr->state() != nullptr &&
                    (old_send_ptr->state()->signals(old_send_ptr->side()) & NA_SIGNAL_PEER_CLOSED) == 0)
                    result = EEXIST;
                else
                {
                    retired = std::move(listeners_[static_cast<u64>(existing)]);
                    listeners_.remove_at(static_cast<u64>(existing));
                    has_retired = true;
                }
            }
            if (result == 0)
            {
                if (next_publication_id_ == 0)
                    result = ENOSPC;
                else
                {
                    publication_id = next_publication_id_++;
                    listeners_.push_back(std::move(stored_uri), std::move(send_endpoint), std::move(descriptor),
                                         max_pending, owner, publication_id);
                    callback_endpoint = listeners_[listeners_.size() - 1].send_endpoint;
                }
            }
        }
    }
    allocation_lock_.unlock();
    if (result != 0)
    {
        release_transferred();
        return result;
    }
    if (has_retired)
        release_listener(retired);
    auto callback_raw = callback_endpoint.as<naos::ipc::raw_channel_endpoint>();
    if (callback_raw && callback_raw->state() != nullptr)
    {
        const auto watched_side = static_cast<u8>(1 - callback_raw->side());
        const bool subscribed = callback_raw->state()->register_peer_closed_callback(watched_side, this, publication_id,
                                                                                     listener_peer_closed_callback);
        if (!subscribed)
            listener_peer_closed(publication_id);
        else
        {
            bool still_published = false;
            allocation_lock_.lock();
            {
                uctx::RawSpinLockUninterruptibleContext guard(lock_);
                for (const auto &listener : listeners_)
                    if (listener.publication_id == publication_id)
                    {
                        still_published = true;
                        break;
                    }
            }
            allocation_lock_.unlock();
            if (!still_published)
                callback_raw->state()->unregister_peer_closed_callback(watched_side, this, publication_id);
        }
    }
    notify_publication_change(uri, uri_size);
    return 0;
}

i64 directory::connect_service(const char *uri, u64 uri_size, const na_uuid_t &expected_uuid, u64 requested_rights,
                               u64 requested_revision, u64 requested_features, task::process_t *caller,
                               capability::transferred_resource &client_resource, u64 &selected_revision,
                               u64 &selected_features, u64 expected_publication_id)
{
    return connect_service_inner(uri, uri_size, expected_uuid, requested_rights, requested_revision, requested_features,
                                 caller, client_resource, selected_revision, selected_features, false,
                                 expected_publication_id);
}

i64 directory::connect_service_inner(const char *uri, u64 uri_size, const na_uuid_t &expected_uuid,
                                     u64 requested_rights, u64 requested_revision, u64 requested_features,
                                     task::process_t *caller, capability::transferred_resource &client_resource,
                                     u64 &selected_revision, u64 &selected_features, bool scoped_view,
                                     u64 expected_publication_id, const typed_grant *limit)
{
    client_resource = {};
    selected_revision = 0;
    selected_features = 0;
    if (!valid_uri(uri, uri_size))
        return EINVAL;
    if (view_parent_)
    {
        const typed_grant *grant = typed_view_ ? find_grant(uri, uri_size, grant_operation::connect) : nullptr;
        if (typed_view_ && grant == nullptr)
            return EACCES;
        if (!permits(uri, uri_size))
            return EACCES;
        if (grant != nullptr)
        {
            const u64 effective_rights = requested_rights == 0 ? NA_PROTOCOL_RIGHT_INVOKE : requested_rights;
            if (grant->binding != NA_BINDING_SERVER_END ||
                memcmp(expected_uuid.bytes, grant->protocol_uuid.bytes, sizeof(expected_uuid.bytes)) != 0 ||
                (effective_rights & ~grant->protocol_rights) != 0 || (requested_features & ~grant->features) != 0)
                return EACCES;
        }
        return view_parent_->connect_service_inner(uri, uri_size, expected_uuid, requested_rights, requested_revision,
                                                   requested_features, caller, client_resource, selected_revision,
                                                   selected_features, true, expected_publication_id,
                                                   limit == nullptr ? grant : limit);
    }
    if (!connect_uri_allowed(uri, uri_size, scoped_view))
        return EACCES;

    khandle listener_endpoint;
    khandle listener_descriptor;
    u64 max_pending = 0;
    process_id listener_owner = 0;
    listener_entry retired(memory::KernelCommonAllocatorV, khandle{}, khandle{}, 0, 0, 0);
    bool stale_listener = false;
    bool stale_publication = false;
    bool negotiation_failed = false;
    allocation_lock_.lock();
    {
        uctx::RawSpinLockUninterruptibleContext guard(lock_);
        const auto index = find_listener_locked(uri, uri_size);
        if (index >= 0)
        {
            auto &listener = listeners_[static_cast<u64>(index)];
            auto send = listener.send_endpoint.as<naos::ipc::raw_channel_endpoint>();
            auto protocol = listener.descriptor.as<naos::ipc::protocol_descriptor>();
            if (!send || !protocol || send->state() == nullptr ||
                (send->state()->signals(send->side()) & NA_SIGNAL_PEER_CLOSED) != 0)
            {
                retired = std::move(listener);
                listeners_.remove_at(static_cast<u64>(index));
                stale_listener = true;
            }
            else
            {
                if (expected_publication_id != 0 && listener.publication_id != expected_publication_id)
                    stale_publication = true;
                else if (limit != nullptr && (protocol->descriptor().revision < limit->min_revision ||
                                              protocol->descriptor().revision > limit->max_revision ||
                                              (protocol->descriptor().features & limit->features) != limit->features))
                    negotiation_failed = true;
                else
                {
                    listener_endpoint = listener.send_endpoint;
                    listener_descriptor = listener.descriptor;
                    max_pending = listener.max_pending;
                    listener_owner = listener.owner;
                }
            }
        }
    }
    allocation_lock_.unlock();
    if (stale_publication)
        return ESTALE;
    if (negotiation_failed)
        return ENOTSUP;
    if (!listener_endpoint && !stale_listener)
        return expected_publication_id == 0 ? ENOENT : ESTALE;
    if (stale_listener)
    {
        release_listener(retired);
        notify_publication_change(uri, uri_size);
        return expected_publication_id == 0 ? ENOENT : ESTALE;
    }
    if (!connect_allowed(uri, uri_size, listener_owner, caller))
        return EACCES;

    auto send = listener_endpoint.as<naos::ipc::raw_channel_endpoint>();
    auto protocol = listener_descriptor.as<naos::ipc::protocol_descriptor>();
    if (!send || !protocol || send->state() == nullptr)
    {
        return ENOENT;
    }

    const auto &descriptor = protocol->descriptor();
    if (memcmp(descriptor.uuid.bytes, expected_uuid.bytes, sizeof(expected_uuid.bytes)) != 0)
        return EINVAL;
    if (requested_revision != 0 && requested_revision > descriptor.revision)
        return ENOTSUP;
    if ((requested_features & ~descriptor.features) != 0)
        return ENOTSUP;
    // A zero request is the least-privileged connect, not an implicit request
    // for every method right published by the provider.  Callers that need a
    // privileged protocol surface must name those rights explicitly and still
    // pass the URI ACL above.
    const u64 client_protocol_rights = requested_rights == 0 ? NA_PROTOCOL_RIGHT_INVOKE : requested_rights;
    if ((client_protocol_rights & ~descriptor.protocol_rights) != 0)
        return EACCES;
    khandle client_object;
    khandle server_object;
    capability::metadata client_metadata;
    capability::metadata server_metadata;
    const auto create_status = naos::ipc::create_protocol_endpoint_objects(
        descriptor, nullptr, client_object, server_object, client_metadata, server_metadata);
    if (create_status != NA_STATUS_OK)
    {
        switch (create_status)
        {
            case NA_STATUS_RESOURCE_EXHAUSTED:
                return ENOMEM;
            case NA_STATUS_ACCESS_DENIED:
                return EACCES;
            case NA_STATUS_INVALID_ARGUMENT:
                return EINVAL;
            default:
                return EIO;
        }
    }

    client_metadata.protocol_rights = client_protocol_rights | NA_PROTOCOL_RIGHT_INVOKE;
    if (limit != nullptr)
    {
        client_metadata.meta_rights &= limit->meta_rights;
        client_metadata.features &= limit->features;
    }
    const auto negotiated_features = client_metadata.features;

    capability::transfer_record_list records(memory::KernelCommonAllocatorV);
    records.push_back(capability::transfer_record(
        NA_HANDLE_INVALID, true, capability::transferred_resource(std::move(server_object), server_metadata)));
    auto *message =
        memory::New<naos::ipc::channel_message>(memory::KernelCommonAllocatorV, send->state()->core_channel(), 0, 1);
    if (message == nullptr || !message->valid())
    {
        if (message != nullptr)
            memory::Delete<>(memory::KernelCommonAllocatorV, message);
        return ENOMEM;
    }

    const auto enqueue_status = send->state()->enqueue_kernel(send->side(), message, records, max_pending);
    if (enqueue_status != NA_STATUS_OK)
    {
        memory::Delete<>(memory::KernelCommonAllocatorV, message);
        switch (enqueue_status)
        {
            case NA_STATUS_WOULD_BLOCK:
                return EAGAIN;
            case NA_STATUS_RESOURCE_EXHAUSTED:
                return ENOMEM;
            default:
                return EIO;
        }
    }

    client_resource = capability::transferred_resource(std::move(client_object), client_metadata);
    selected_revision = descriptor.revision;
    selected_features = limit == nullptr ? requested_features : negotiated_features;
    return 0;
}

i64 directory::inspect_publication(const char *uri, u64 uri_size, publication_snapshot &snapshot)
{
    return inspect_publication_synced(uri, uri_size, snapshot, false);
}

i64 directory::inspect_publication_synced(const char *uri, u64 uri_size, publication_snapshot &snapshot,
                                          bool scoped_view)
{
    snapshot = {};
    if (!valid_uri(uri, uri_size))
        return EINVAL;
    if (view_parent_)
    {
        if ((typed_view_ && find_grant(uri, uri_size, grant_operation::observe) == nullptr) || !permits(uri, uri_size))
            return EACCES;
        return view_parent_->inspect_publication_synced(uri, uri_size, snapshot, true);
    }
    allocation_lock_.lock();
    const auto result = inspect_publication_inner(uri, uri_size, snapshot, scoped_view);
    allocation_lock_.unlock();
    return result;
}

i64 directory::inspect_publication_inner(const char *uri, u64 uri_size, publication_snapshot &snapshot,
                                         bool scoped_view)
{
    snapshot = {};
    if (!valid_uri(uri, uri_size))
        return EINVAL;
    if (view_parent_)
    {
        if ((typed_view_ && find_grant(uri, uri_size, grant_operation::observe) == nullptr) || !permits(uri, uri_size))
            return EACCES;
        return view_parent_->inspect_publication_inner(uri, uri_size, snapshot, true);
    }
    if (!resolve_uri_allowed(uri, uri_size, scoped_view))
        return EACCES;

    uctx::RawSpinLockUninterruptibleContext guard(lock_);
    const auto entry_index = find_locked(uri, uri_size);
    if (entry_index >= 0)
    {
        const auto &value = entries_[static_cast<u64>(entry_index)];
        if (!value.object)
            return EIO;
        snapshot.publication_id = value.publication_id;
        snapshot.kind = 1;
        snapshot.binding = static_cast<u8>(value.metadata.binding);
        snapshot.protocol_uuid = value.metadata.protocol_uuid;
        snapshot.revision = value.metadata.revision;
        snapshot.features = value.metadata.features;
        snapshot.owner_pid = value.owner;
        snapshot.owner_instance = value.owner;
        return 0;
    }

    const auto listener_index = find_listener_locked(uri, uri_size);
    if (listener_index < 0)
        return 0;
    const auto &value = listeners_[static_cast<u64>(listener_index)];
    const auto send = value.send_endpoint.as<naos::ipc::raw_channel_endpoint>();
    const auto protocol = value.descriptor.as<naos::ipc::protocol_descriptor>();
    if (!send || !protocol || send->state() == nullptr ||
        (send->state()->signals(send->side()) & NA_SIGNAL_PEER_CLOSED) != 0)
        return 0;
    const auto &descriptor = protocol->descriptor();
    snapshot.publication_id = value.publication_id;
    snapshot.kind = 2;
    snapshot.binding = NA_BINDING_SERVER_END;
    snapshot.protocol_uuid = descriptor.uuid;
    snapshot.revision = descriptor.revision;
    snapshot.features = descriptor.features;
    snapshot.owner_pid = value.owner;
    snapshot.owner_instance = value.owner;
    return 0;
}

i64 directory::with_expected_publications(const freelibcxx::vector<boot::expected_dependency> &expected,
                                          freelibcxx::function_ref<i64()> commit)
{
    if (view_parent_)
        return view_parent_->with_expected_publications(expected, commit);
    allocation_lock_.lock();
    i64 result = 0;
    {
        uctx::RawSpinLockUninterruptibleContext guard(lock_);
        for (const auto &dependency : expected)
        {
            const auto *uri = dependency.uri.data();
            const auto length = dependency.uri.size();
            const auto entry_index = find_locked(uri, length);
            if (entry_index >= 0 && entries_[static_cast<u64>(entry_index)].publication_id == dependency.publication_id)
                continue;
            const auto listener_index = find_listener_locked(uri, length);
            if (listener_index < 0)
            {
                result = ESTALE;
                break;
            }
            const auto &listener = listeners_[static_cast<u64>(listener_index)];
            const auto channel = listener.send_endpoint.as<naos::ipc::raw_channel_endpoint>();
            if (listener.publication_id != dependency.publication_id || !channel || channel->state() == nullptr ||
                (channel->state()->signals(channel->side()) & NA_SIGNAL_PEER_CLOSED) != 0)
            {
                result = ESTALE;
                break;
            }
        }
    }
    // Keep publication mutations excluded until the caller commits its
    // dependent state, but never invoke a potentially blocking callback
    // while holding the directory's spinlock.
    if (result == 0)
        result = commit();
    allocation_lock_.unlock();
    return result;
}

i64 directory::validate_expected_publication(const char *uri, u64 uri_size, u64 expected_publication_id)
{
    if (expected_publication_id == 0)
        return 0;
    publication_snapshot snapshot{};
    const auto result = inspect_publication(uri, uri_size, snapshot);
    if (result != 0)
        return result;
    return snapshot.publication_id == expected_publication_id ? 0 : ESTALE;
}

i64 directory::unregister_service(const char *uri, u64 uri_size, process_id owner)
{
    if (view_parent_)
    {
        if (!typed_view_ || (find_grant(uri, uri_size, grant_operation::register_service) == nullptr &&
                             find_grant(uri, uri_size, grant_operation::listen) == nullptr))
            return EACCES;
        return view_parent_->unregister_service(uri, uri_size, owner);
    }
    if (!valid_uri(uri, uri_size))
        return EINVAL;

    entry retired(freelibcxx::string(memory::KernelCommonAllocatorV), khandle{}, {}, false, 0, 0);
    listener_entry retired_listener(freelibcxx::string(memory::KernelCommonAllocatorV), khandle{}, khandle{}, 0, 0, 0);
    bool removed_entry = false;
    bool removed_listener = false;
    i64 result = 0;
    allocation_lock_.lock();
    {
        uctx::RawSpinLockUninterruptibleContext guard(lock_);
        const auto index = find_locked(uri, uri_size);
        if (index >= 0)
        {
            if (owner != 0 && entries_[static_cast<u64>(index)].owner != owner)
                result = EACCES;
            else
            {
                retired = std::move(entries_[static_cast<u64>(index)]);
                entries_.remove_at(static_cast<u64>(index));
                removed_entry = true;
            }
        }
        else
        {
            const auto listener_index = find_listener_locked(uri, uri_size);
            if (listener_index < 0)
                result = ENOENT;
            else if (owner != 0 && listeners_[static_cast<u64>(listener_index)].owner != owner)
                result = EACCES;
            else
            {
                retired_listener = std::move(listeners_[static_cast<u64>(listener_index)]);
                listeners_.remove_at(static_cast<u64>(listener_index));
                removed_listener = true;
            }
        }
    }
    allocation_lock_.unlock();
    if (result != 0)
        return result;
    if (removed_entry)
        release_entry(retired);
    if (removed_listener)
        release_listener(retired_listener);
    notify_publication_change(uri, uri_size);
    return 0;
}

i64 directory::list_services(const char *prefix, u64 prefix_size, u64 offset, u64 requested_bytes,
                             freelibcxx::vector<byte> &records, u64 &next, u64 &count) const
{
    if (view_parent_)
        return EACCES;
    if ((prefix == nullptr && prefix_size != 0) || prefix_size > 255 || requested_bytes > NA_CHANNEL_MAX_MESSAGE_BYTES)
        return EINVAL;

    // A trailing slash is accepted for a subtree prefix, but matching is
    // always on a URI segment boundary (".../fs" must not match ".../fs2").
    while (prefix_size != 0 && prefix[prefix_size - 1] == '/')
        prefix_size--;
    if (prefix_size != 0 && !valid_uri(prefix, prefix_size))
        return EINVAL;

    // Reserve output storage before taking the registry lock. The locked
    // section only copies bytes into this buffer and cannot grow it.
    records.ensure(requested_bytes);
    if (records.capacity() < requested_bytes)
        return ENOMEM;

    allocation_lock_.lock();
    i64 result = 0;
    {
        uctx::RawSpinLockUninterruptibleContext guard(lock_);
        records.clear();
        next = 0;
        count = 0;
        u64 matching_index = 0;
        bool output_full = false;
        auto append_if_matching = [&](const freelibcxx::string &uri) {
            if (output_full)
                return;
            const bool prefix_matches =
                prefix_size == 0 ||
                (uri.size() >= prefix_size && memcmp(uri.data(), prefix, static_cast<size_t>(prefix_size)) == 0 &&
                 (uri.size() == prefix_size || uri.data()[prefix_size] == '/'));
            if (!prefix_matches)
                return;
            if (matching_index < offset)
            {
                matching_index++;
                return;
            }
            if (uri.size() + 1 > requested_bytes - records.size())
            {
                output_full = true;
                return;
            }
            for (u64 j = 0; j < uri.size(); j++)
                records.push_back(static_cast<byte>(uri.data()[j]));
            records.push_back(static_cast<byte>(0));
            matching_index++;
            next = matching_index;
            count++;
        };
        const auto entries = entries_.cspan();
        for (u64 i = 0; i < entries_.size() && !output_full; i++)
        {
            append_if_matching(entries[i].uri);
        }
        const auto listeners = listeners_.cspan();
        for (u64 i = 0; i < listeners_.size() && !output_full; i++)
        {
            append_if_matching(listeners[i].uri);
        }
        if (offset > matching_index && count == 0)
            result = EINVAL;
    }
    allocation_lock_.unlock();
    return result;
}

void directory::cleanup_owner(process_id owner)
{
    if (owner == 0)
        return;

    for (;;)
    {
        entry retired(freelibcxx::string(memory::KernelCommonAllocatorV), khandle{}, {}, false, 0, 0);
        char uri[256]{};
        u64 uri_size = 0;
        bool found = false;
        allocation_lock_.lock();
        {
            uctx::RawSpinLockUninterruptibleContext guard(lock_);
            for (u64 i = 0; i < entries_.size(); ++i)
            {
                if (entries_[i].owner != owner)
                    continue;
                uri_size = entries_[i].uri.size();
                memcpy(uri, entries_[i].uri.data(), static_cast<size_t>(uri_size));
                retired = std::move(entries_[i]);
                entries_.remove_at(i);
                found = true;
                break;
            }
        }
        allocation_lock_.unlock();
        if (!found)
            break;
        release_entry(retired);
        notify_publication_change(uri, uri_size);
    }

    for (;;)
    {
        listener_entry retired(freelibcxx::string(memory::KernelCommonAllocatorV), khandle{}, khandle{}, 0, 0, 0);
        char uri[256]{};
        u64 uri_size = 0;
        bool found = false;
        allocation_lock_.lock();
        {
            uctx::RawSpinLockUninterruptibleContext guard(lock_);
            for (u64 i = 0; i < listeners_.size(); ++i)
            {
                if (listeners_[i].owner != owner)
                    continue;
                uri_size = listeners_[i].uri.size();
                memcpy(uri, listeners_[i].uri.data(), static_cast<size_t>(uri_size));
                retired = std::move(listeners_[i]);
                listeners_.remove_at(i);
                found = true;
                break;
            }
        }
        allocation_lock_.unlock();
        if (!found)
            break;
        release_listener(retired);
        notify_publication_change(uri, uri_size);
    }

    for (;;)
    {
        watch_entry *retired = nullptr;
        {
            uctx::RawSpinLockUninterruptibleContext guard(lock_);
            for (auto **link = &watchers_; *link != nullptr; link = &(*link)->next)
            {
                if ((*link)->owner_pid != owner)
                    continue;
                retired = *link;
                *link = retired->next;
                retired->next = nullptr;
                break;
            }
        }
        if (retired == nullptr)
            break;
        active_watch_count.fetch_sub(1, std::memory_order_acq_rel);
        retired->cancel(retired->context, retired->token, this);
        memory::Delete<>(memory::KernelCommonAllocatorV, retired);
    }
}

} // namespace service
