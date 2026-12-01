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

KLOG_MODULE(ipc);

namespace service
{
namespace
{
handle_control *global_service_directory_control = nullptr;

bool connect_allowed(const char *uri, u64 uri_size, process_id listener_owner, const task::process_t *caller)
{
    constexpr char vfs_admin[] = "naos://service/fs/vfs/admin";
    constexpr u64 vfs_admin_size = sizeof(vfs_admin) - 1;
    if (uri_size != vfs_admin_size || memcmp(uri, vfs_admin, vfs_admin_size) != 0)
        return true;

    // The admin listener is a private control plane.  Its authority is
    // published by vfsd and only its explicitly spawned rootfs worker may
    // acquire a mount capability.  A ServiceDirectory locator alone is not an
    // ACL and must never widen this decision.
    return caller != nullptr && listener_owner != 0 && caller->parent_pid == listener_owner &&
           strcmp(caller->name, "exfatd") == 0;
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
    , entries_(memory::KernelCommonAllocatorV)
    , listeners_(memory::KernelCommonAllocatorV)
    , view_uris_(memory::KernelCommonAllocatorV)
    , view_publish_uris_(memory::KernelCommonAllocatorV)
{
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
    freelibcxx::vector<khandle> objects(memory::KernelCommonAllocatorV);
    freelibcxx::vector<khandle> endpoints(memory::KernelCommonAllocatorV);
    objects.ensure(entries_.size());
    endpoints.ensure(listeners_.size() * 2);
    {
        uctx::RawSpinLockUninterruptibleContext guard(lock_);
        for (auto &value : entries_)
            objects.push_back(std::move(value.object));
        entries_.clear();
        for (auto &value : listeners_)
        {
            endpoints.push_back(std::move(value.send_endpoint));
            endpoints.push_back(std::move(value.descriptor));
        }
        listeners_.clear();
    }
    for (auto &object : objects)
    {
        release_table_root(object);
    }
    for (auto &endpoint : endpoints)
    {
        release_table_root(endpoint);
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
    if (!view_parent_)
        return true;
    for (const auto &allowed : view_uris_)
    {
        if (allowed.size() == uri_size && memcmp(allowed.data(), uri, static_cast<size_t>(uri_size)) == 0)
            return view_parent_->permits(uri, uri_size);
    }
    return false;
}

bool directory::permits_publish(const char *uri, u64 uri_size) const
{
    if (!view_parent_)
        return true;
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

void directory::release_listener(listener_entry &value)
{
    release_table_root(value.send_endpoint);
    release_table_root(value.descriptor);
}

i64 directory::register_service(const char *uri, u64 uri_size, capability::transfer_record &record, bool one_shot,
                                process_id owner)
{
    if (view_parent_)
    {
        if (!permits_publish(uri, uri_size))
            return EACCES;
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
            entries_.push_back(std::move(stored_uri), std::move(object), metadata, one_shot, owner);
            inserted = true;
        }
    }
    if (!inserted)
        release_table_root(object);
    allocation_lock_.unlock();
    return result;
}

i64 directory::resolve_service(const char *uri, u64 uri_size, capability::transferred_resource &resource)
{
    return resolve_service_inner(uri, uri_size, resource, false);
}

i64 directory::resolve_service_inner(const char *uri, u64 uri_size, capability::transferred_resource &resource,
                                     bool scoped_view)
{
    if (!valid_uri(uri, uri_size))
        return EINVAL;
    if (view_parent_)
    {
        if (!permits(uri, uri_size))
        {
            char uri_debug[256]{};
            memcpy(uri_debug, uri, static_cast<size_t>(uri_size));
            KLOG_WARN("ServiceDirectory scoped resolve denied (uri='{}', uri_size={}, allowed={})", uri_debug, uri_size,
                      view_uris_.size());
            return EACCES;
        }
        return view_parent_->resolve_service_inner(uri, uri_size, resource, true);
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
            result = ENOENT;
        else
        {
            auto &value = entries_[static_cast<u64>(index)];
            if (!value.object)
                result = EIO;
            else
            {
                object = value.object;
                metadata = value.metadata;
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

    listener_entry retired(memory::KernelCommonAllocatorV, khandle{}, khandle{}, 0, 0);
    bool has_retired = false;
    i64 result = 0;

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
                listeners_.push_back(std::move(stored_uri), std::move(send_endpoint), std::move(descriptor),
                                     max_pending, owner);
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
    return 0;
}

i64 directory::connect_service(const char *uri, u64 uri_size, const na_uuid_t &expected_uuid, u64 requested_rights,
                               u64 requested_revision, u64 requested_features, task::process_t *caller,
                               capability::transferred_resource &client_resource, u64 &selected_revision,
                               u64 &selected_features)
{
    return connect_service_inner(uri, uri_size, expected_uuid, requested_rights, requested_revision, requested_features,
                                 caller, client_resource, selected_revision, selected_features, false);
}

i64 directory::connect_service_inner(const char *uri, u64 uri_size, const na_uuid_t &expected_uuid,
                                     u64 requested_rights, u64 requested_revision, u64 requested_features,
                                     task::process_t *caller, capability::transferred_resource &client_resource,
                                     u64 &selected_revision, u64 &selected_features, bool scoped_view)
{
    client_resource = {};
    selected_revision = 0;
    selected_features = 0;
    if (!valid_uri(uri, uri_size))
        return EINVAL;
    if (view_parent_)
    {
        if (!permits(uri, uri_size))
            return EACCES;
        return view_parent_->connect_service_inner(uri, uri_size, expected_uuid, requested_rights, requested_revision,
                                                   requested_features, caller, client_resource, selected_revision,
                                                   selected_features, true);
    }
    if (!connect_uri_allowed(uri, uri_size, scoped_view))
        return EACCES;

    khandle listener_endpoint;
    khandle listener_descriptor;
    u64 max_pending = 0;
    process_id listener_owner = 0;
    listener_entry retired(memory::KernelCommonAllocatorV, khandle{}, khandle{}, 0, 0);
    bool stale_listener = false;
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
                listener_endpoint = listener.send_endpoint;
                listener_descriptor = listener.descriptor;
                max_pending = listener.max_pending;
                listener_owner = listener.owner;
            }
        }
    }
    allocation_lock_.unlock();
    if (!listener_endpoint && !stale_listener)
        return ENOENT;
    if (stale_listener)
    {
        release_listener(retired);
        return ENOENT;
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
    selected_features = descriptor.features;
    return 0;
}

i64 directory::unregister_service(const char *uri, u64 uri_size, process_id owner)
{
    if (view_parent_)
        return EACCES;
    if (!valid_uri(uri, uri_size))
        return EINVAL;

    entry retired(freelibcxx::string(memory::KernelCommonAllocatorV), khandle{}, {}, false, 0);
    i64 result = 0;
    allocation_lock_.lock();
    {
        uctx::RawSpinLockUninterruptibleContext guard(lock_);
        const auto index = find_locked(uri, uri_size);
        if (index < 0)
            result = ENOENT;
        else if (owner != 0 && entries_[static_cast<u64>(index)].owner != owner)
            result = EACCES;
        else
        {
            retired = std::move(entries_[static_cast<u64>(index)]);
            entries_.remove_at(static_cast<u64>(index));
        }
    }
    allocation_lock_.unlock();
    if (result != 0)
        return result;
    release_entry(retired);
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
    return result;
}

void directory::cleanup_owner(process_id owner)
{
    if (owner == 0)
        return;

    freelibcxx::vector<khandle> objects(memory::KernelCommonAllocatorV);
    freelibcxx::vector<khandle> endpoints(memory::KernelCommonAllocatorV);
    allocation_lock_.lock();
    u64 entry_count = 0;
    u64 listener_count = 0;
    {
        uctx::RawSpinLockUninterruptibleContext guard(lock_);
        entry_count = entries_.size();
        listener_count = listeners_.size();
    }
    objects.ensure(entry_count);
    endpoints.ensure(listener_count * 2);
    {
        uctx::RawSpinLockUninterruptibleContext guard(lock_);
        for (u64 i = 0; i < entries_.size();)
        {
            if (entries_[i].owner != owner)
            {
                i++;
                continue;
            }
            objects.push_back(std::move(entries_[i].object));
            entries_.remove_at(i);
        }
        for (u64 i = 0; i < listeners_.size();)
        {
            if (listeners_[i].owner != owner)
            {
                i++;
                continue;
            }
            endpoints.push_back(std::move(listeners_[i].send_endpoint));
            endpoints.push_back(std::move(listeners_[i].descriptor));
            listeners_.remove_at(i);
        }
    }
    allocation_lock_.unlock();

    for (auto &object : objects)
    {
        release_table_root(object);
    }
    for (auto &endpoint : endpoints)
    {
        release_table_root(endpoint);
    }
}

} // namespace service
