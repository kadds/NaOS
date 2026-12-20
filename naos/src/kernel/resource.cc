#include "kernel/resource.hpp"
#include "kernel/mm/data_plane.hpp"
#include "kernel/mm/memory.hpp"
#include "kernel/mm/new.hpp"
#include "kernel/ucontext.hpp"
#include "naos/generated/system_uapi.h"
#include <utility>
namespace task
{
KLOG_MODULE(task);

resource_table_t::resource_table_t()
    : native_handle_map(memory::KernelCommonAllocatorV)
    , next_native_handle(1)
    , native_entry_count(0)
{
}

resource_table_t::~resource_table_t() { clear(); }

void resource_table_t::discard_transfer_node(void *, void *slot)
{
    memory::KernelCommonAllocatorV->Delete<>(static_cast<native_node_t *>(slot));
}

na_handle_t resource_table_t::allocate_native_handle_locked()
{
    if (native_entry_count >= NA_CAPABILITY_MAX_PER_PROCESS || next_native_handle == NA_HANDLE_INVALID)
        return NA_HANDLE_INVALID;

    const na_handle_t handle = next_native_handle;
    next_native_handle++;
    return handle;
}

void resource_table_t::clear_native_locked(freelibcxx::vector<khandle> &released)
{
    if (released.capacity() < native_handle_map.size())
        return;
    for (auto it = native_handle_map.begin(); it != native_handle_map.end(); ++it)
    {
        if (it->value.object)
        {
            const size_t previous_size = released.size();
            released.push_back(it->value.object);
            if (released.size() == previous_size)
            {
                released.clear();
                return;
            }
        }
    }
    native_handle_map.clear();
    native_entry_count = 0;
}

na_handle_t resource_table_t::install_native(khandle object, capability::metadata meta)
{
    if (!object)
        return NA_HANDLE_INVALID;

    capability::entry entry;
    entry.object = std::move(object);
    entry.generation = NA_HANDLE_INVALID;
    entry.state = capability::entry_state::active;
    entry.meta = meta;
    khandle callback_object;
    callback_object = entry.object;
    auto *prepared_node =
        memory::KernelCommonAllocatorV->New<native_node_t>(nullptr, NA_HANDLE_INVALID, std::move(entry));
    if (prepared_node == nullptr)
        return NA_HANDLE_INVALID;

    native_handle_map_t::bucket_reservation bucket_reservation;
    na_handle_t handle = NA_HANDLE_INVALID;
    bool inserted = false;
    while (!inserted)
    {
        size_t required_capacity;
        size_t current_capacity;
        {
            uctx::RawReadLockUninterruptibleContext icu(native_map_lock);
            required_capacity = native_handle_map.capacity_for_count(native_handle_map.size() + 1);
            current_capacity = native_handle_map.capacity();
        }
        if (required_capacity > current_capacity && bucket_reservation.capacity() < required_capacity &&
            !native_handle_map.prepare_capacity(required_capacity, bucket_reservation))
        {
            memory::KernelCommonAllocatorV->Delete<>(prepared_node);
            return NA_HANDLE_INVALID;
        }

        bool retry_with_larger_reservation = false;
        {
            uctx::RawWriteLockUninterruptibleContext icu(native_map_lock);
            if (native_entry_count >= NA_CAPABILITY_MAX_PER_PROCESS)
            {
                handle = NA_HANDLE_INVALID;
            }
            else
            {
                required_capacity = native_handle_map.capacity_for_count(native_handle_map.size() + 1);
                current_capacity = native_handle_map.capacity();
                if (required_capacity > current_capacity && bucket_reservation.capacity() < required_capacity)
                {
                    retry_with_larger_reservation = true;
                }
                else
                {
                    handle = allocate_native_handle_locked();
                    if (handle != NA_HANDLE_INVALID)
                    {
                        prepared_node->content.key = handle;
                        prepared_node->content.value.generation = handle;
                        inserted = native_handle_map.insert_prepared(prepared_node, bucket_reservation);
                        if (inserted)
                        {
                            native_entry_count++;
                            prepared_node = nullptr;
                        }
                    }
                }
            }
        }
        if (retry_with_larger_reservation)
            continue;
        if (!inserted)
        {
            memory::KernelCommonAllocatorV->Delete<>(prepared_node);
            return NA_HANDLE_INVALID;
        }
    }

    callback_object->on_capability_acquire(capability::location::table_root);
    return handle;
}

na_status_t resource_table_t::reserve_native(freelibcxx::vector<na_handle_t> &handles, u64 count)
{
    handles.clear();
    if (count > NA_CAPABILITY_MAX_PER_PROCESS)
        return NA_STATUS_RESOURCE_EXHAUSTED;
    if (count == 0)
        return NA_STATUS_OK;
    if (!handles.ensure(count) || handles.capacity() < count || handles.data() == nullptr)
    {
        KLOG_ERROR("native handle reservation could not allocate output handles count={}", count);
        return NA_STATUS_RESOURCE_EXHAUSTED;
    }

    freelibcxx::vector<native_node_t *> prepared_nodes(memory::KernelCommonAllocatorV);
    if (!prepared_nodes.ensure(count) || prepared_nodes.capacity() < count || prepared_nodes.data() == nullptr)
    {
        KLOG_ERROR("native handle reservation could not allocate node list count={}", count);
        return NA_STATUS_RESOURCE_EXHAUSTED;
    }
    for (u64 i = 0; i < count; i++)
    {
        capability::entry entry;
        entry.generation = NA_HANDLE_INVALID;
        entry.state = capability::entry_state::reserved;
        auto *node = memory::KernelCommonAllocatorV->New<native_node_t>(nullptr, NA_HANDLE_INVALID, std::move(entry));
        if (node == nullptr)
        {
            KLOG_ERROR("native handle reservation could not allocate node {}/{}", i, count);
            for (auto *prepared : prepared_nodes)
                memory::KernelCommonAllocatorV->Delete<>(prepared);
            return NA_STATUS_RESOURCE_EXHAUSTED;
        }
        const size_t previous_size = prepared_nodes.size();
        prepared_nodes.push_back(node);
        if (prepared_nodes.size() == previous_size)
        {
            KLOG_ERROR("native handle reservation could not append node {}/{}", i, count);
            memory::KernelCommonAllocatorV->Delete<>(node);
            for (auto *prepared : prepared_nodes)
                memory::KernelCommonAllocatorV->Delete<>(prepared);
            return NA_STATUS_RESOURCE_EXHAUSTED;
        }
    }

    native_handle_map_t::bucket_reservation bucket_reservation;
    na_status_t status = NA_STATUS_RESOURCE_EXHAUSTED;
    bool complete = false;
    const char *failure_stage = "reservation commit";
    u64 observed_entry_count = 0;
    na_handle_t observed_next_handle = NA_HANDLE_INVALID;
    size_t observed_map_size = 0;
    size_t observed_map_capacity = 0;
    size_t observed_required_capacity = 0;
    size_t observed_reserved_capacity = 0;
    while (!complete)
    {
        size_t required_capacity;
        size_t current_capacity;
        {
            uctx::RawReadLockUninterruptibleContext icu(native_map_lock);
            required_capacity = native_handle_map.capacity_for_count(native_handle_map.size() + count);
            current_capacity = native_handle_map.capacity();
        }
        if (required_capacity > current_capacity && bucket_reservation.capacity() < required_capacity &&
            !native_handle_map.prepare_capacity(required_capacity, bucket_reservation))
        {
            failure_stage = "bucket allocation";
            break;
        }

        bool retry_with_larger_reservation = false;
        {
            uctx::RawWriteLockUninterruptibleContext icu(native_map_lock);
            if (count > NA_CAPABILITY_MAX_PER_PROCESS - native_entry_count)
            {
                status = NA_STATUS_RESOURCE_EXHAUSTED;
                failure_stage = "capability limit";
                observed_entry_count = native_entry_count;
                observed_next_handle = next_native_handle;
            }
            else
            {
                required_capacity = native_handle_map.capacity_for_count(native_handle_map.size() + count);
                current_capacity = native_handle_map.capacity();
                if (required_capacity > current_capacity && bucket_reservation.capacity() < required_capacity)
                {
                    retry_with_larger_reservation = true;
                }
                else
                {
                    u64 inserted_count = 0;
                    for (; inserted_count < count; inserted_count++)
                    {
                        const auto handle = allocate_native_handle_locked();
                        if (handle == NA_HANDLE_INVALID)
                        {
                            failure_stage = "handle value exhaustion";
                            observed_entry_count = native_entry_count;
                            observed_next_handle = next_native_handle;
                            break;
                        }

                        auto *node = prepared_nodes[inserted_count];
                        node->content.key = handle;
                        node->content.value.generation = handle;
                        if (!native_handle_map.insert_prepared(node, bucket_reservation))
                        {
                            failure_stage = "hash insertion";
                            observed_entry_count = native_entry_count;
                            observed_next_handle = next_native_handle;
                            observed_map_size = native_handle_map.size();
                            observed_map_capacity = native_handle_map.capacity();
                            observed_required_capacity =
                                native_handle_map.capacity_for_count(native_handle_map.size() + 1);
                            observed_reserved_capacity = bucket_reservation.capacity();
                            break;
                        }

                        native_entry_count++;
                        const size_t previous_handle_count = handles.size();
                        handles.push_back(handle);
                        if (handles.size() == previous_handle_count)
                        {
                            prepared_nodes[inserted_count] = native_handle_map.detach(handle);
                            native_entry_count--;
                            break;
                        }
                        prepared_nodes[inserted_count] = nullptr;
                    }
                    if (inserted_count == count)
                    {
                        status = NA_STATUS_OK;
                        complete = true;
                    }
                    else
                    {
                        for (size_t i = 0; i < handles.size(); i++)
                            prepared_nodes[i] = native_handle_map.detach(handles[i]);
                        native_entry_count -= handles.size();
                        handles.clear();
                    }
                }
            }
        }
        if (retry_with_larger_reservation)
            continue;
        if (!complete)
            break;
    }

    for (auto *node : prepared_nodes)
        if (node != nullptr)
            memory::KernelCommonAllocatorV->Delete<>(node);
    if (status != NA_STATUS_OK)
    {
        KLOG_ERROR("native handle reservation failed stage={} requested={} entries={} next_handle={} map_size={} "
                   "map_capacity={} required_capacity={} reserved_capacity={}",
                   failure_stage, count, observed_entry_count, observed_next_handle, observed_map_size,
                   observed_map_capacity, observed_required_capacity, observed_reserved_capacity);
    }
    return status;
}

na_status_t resource_table_t::activate_native(na_handle_t handle, capability::transferred_resource &&resource)
{
    if (handle == NA_HANDLE_INVALID || !resource.valid())
        return NA_STATUS_INVALID_ARGUMENT;

    khandle callback_object;
    {
        uctx::RawWriteLockUninterruptibleContext icu(native_map_lock);
        auto *existing = native_handle_map.get_ptr(handle);
        if (existing == nullptr || existing->state != capability::entry_state::reserved)
            return NA_STATUS_INVALID_HANDLE;

        auto object = resource.take_object_without_callback();
        if (!object)
            return NA_STATUS_INVALID_ARGUMENT;
        existing->object = std::move(object);
        existing->state = capability::entry_state::active;
        existing->meta = resource.meta();
        callback_object = existing->object;
    }
    callback_object->on_capability_acquire(capability::location::table_root);
    callback_object->on_capability_release(capability::location::in_transit);
    return NA_STATUS_OK;
}

void resource_table_t::rollback_native(const freelibcxx::vector<na_handle_t> &handles)
{
    uctx::RawWriteLockUninterruptibleContext icu(native_map_lock);
    for (auto handle : handles)
    {
        auto existing = native_handle_map.get(handle);
        if (existing.has_value() && existing->state == capability::entry_state::reserved)
        {
            native_handle_map.remove(handle);
            native_entry_count--;
        }
    }
}

bool resource_table_t::lookup_native(na_handle_t handle, capability::entry &entry)
{
    uctx::RawReadLockUninterruptibleContext icu(native_map_lock);
    auto found = native_handle_map.get(handle);
    if (!found.has_value() || found->state != capability::entry_state::active)
        return false;
    entry = std::move(*found);
    return true;
}

resource_table_t::native_lookup_result resource_table_t::lookup_native_with_admission(na_handle_t handle,
                                                                                      capability::entry &entry,
                                                                                      native_lookup_admission admission,
                                                                                      void *context)
{
    if (admission == nullptr)
        return native_lookup_result::not_found;
    uctx::RawReadLockUninterruptibleContext icu(native_map_lock);
    auto found = native_handle_map.get(handle);
    if (!found.has_value() || found->state != capability::entry_state::active)
        return native_lookup_result::not_found;
    entry = *found;
    return admission(context, entry) ? native_lookup_result::ready : native_lookup_result::retry;
}

bool resource_table_t::has_native_object_type(kobject::type_e type)
{
    uctx::RawReadLockUninterruptibleContext icu(native_map_lock);
    for (auto it = native_handle_map.begin(); it != native_handle_map.end(); ++it)
    {
        if (it->value.state == capability::entry_state::active && it->value.object &&
            it->value.object->get_ktype() == type)
            return true;
    }
    return false;
}

bool resource_table_t::has_native_protocol_right(u64 right)
{
    uctx::RawReadLockUninterruptibleContext icu(native_map_lock);
    for (auto it = native_handle_map.begin(); it != native_handle_map.end(); ++it)
    {
        if (it->value.state == capability::entry_state::active && it->value.object &&
            (it->value.meta.protocol_rights & right) == right)
            return true;
    }
    return false;
}

u64 resource_table_t::active_native_count()
{
    u64 count = 0;
    uctx::RawReadLockUninterruptibleContext icu(native_map_lock);
    for (auto it = native_handle_map.begin(); it != native_handle_map.end(); ++it)
        if (it->value.state == capability::entry_state::active && it->value.object)
            ++count;
    return count;
}

na_signal_t resource_table_t::native_signals(na_handle_t handle)
{
    capability::entry entry;
    if (!lookup_native(handle, entry) || !entry.object)
        return 0;
    return entry.object->capability_signals();
}

na_status_t resource_table_t::close_native(na_handle_t handle)
{
    if (handle == NA_HANDLE_INVALID)
        return NA_STATUS_INVALID_HANDLE;

    khandle released;
    {
        uctx::RawWriteLockUninterruptibleContext icu(native_map_lock);
        auto found = native_handle_map.get(handle);
        if (!found.has_value() || found->state != capability::entry_state::active)
            return NA_STATUS_INVALID_HANDLE;
        released = std::move(found->object);
        native_handle_map.remove(handle);
        native_entry_count--;
    }
    if (released)
        released->on_capability_release(capability::location::table_root);
    return NA_STATUS_OK;
}

na_status_t resource_table_t::duplicate_native(na_handle_t source, na_meta_rights_t requested_rights,
                                               na_handle_t &result)
{
    result = NA_HANDLE_INVALID;
    auto validate_source = [&](const capability::entry &entry, na_meta_rights_t &rights) {
        if (entry.state != capability::entry_state::active || !entry.object)
            return NA_STATUS_INVALID_HANDLE;
        if ((entry.meta.meta_rights & NA_RIGHT_DUPLICATE) == 0 || entry.object->capability_is_unique())
            return NA_STATUS_ACCESS_DENIED;
        rights = requested_rights == 0 ? entry.meta.meta_rights : requested_rights;
        if ((rights & ~entry.meta.meta_rights) != 0)
            return NA_STATUS_ACCESS_DENIED;
        return NA_STATUS_OK;
    };

    na_meta_rights_t rights = 0;
    capability::entry prepared_entry;
    {
        uctx::RawReadLockUninterruptibleContext icu(native_map_lock);
        auto found = native_handle_map.get(source);
        if (!found.has_value())
            return NA_STATUS_INVALID_HANDLE;
        const auto status = validate_source(*found, rights);
        if (status != NA_STATUS_OK)
            return status;
        prepared_entry.meta.meta_rights = rights;
    }

    auto *prepared_node =
        memory::KernelCommonAllocatorV->New<native_node_t>(nullptr, NA_HANDLE_INVALID, std::move(prepared_entry));
    if (prepared_node == nullptr)
        return NA_STATUS_RESOURCE_EXHAUSTED;

    native_handle_map_t::bucket_reservation bucket_reservation;
    khandle callback_object;
    na_status_t status = NA_STATUS_RESOURCE_EXHAUSTED;
    while (true)
    {
        size_t required_capacity;
        size_t current_capacity;
        {
            uctx::RawReadLockUninterruptibleContext icu(native_map_lock);
            required_capacity = native_handle_map.capacity_for_count(native_handle_map.size() + 1);
            current_capacity = native_handle_map.capacity();
        }
        if (required_capacity > current_capacity && bucket_reservation.capacity() < required_capacity &&
            !native_handle_map.prepare_capacity(required_capacity, bucket_reservation))
            break;

        bool retry_with_larger_reservation = false;
        {
            uctx::RawWriteLockUninterruptibleContext icu(native_map_lock);
            auto found = native_handle_map.get(source);
            if (!found.has_value())
            {
                status = NA_STATUS_INVALID_HANDLE;
            }
            else if ((status = validate_source(*found, rights)) == NA_STATUS_OK)
            {
                if (native_entry_count >= NA_CAPABILITY_MAX_PER_PROCESS)
                {
                    status = NA_STATUS_RESOURCE_EXHAUSTED;
                }
                else
                {
                    required_capacity = native_handle_map.capacity_for_count(native_handle_map.size() + 1);
                    current_capacity = native_handle_map.capacity();
                    if (required_capacity > current_capacity && bucket_reservation.capacity() < required_capacity)
                    {
                        retry_with_larger_reservation = true;
                    }
                    else
                    {
                        const auto handle = allocate_native_handle_locked();
                        if (handle == NA_HANDLE_INVALID)
                        {
                            status = NA_STATUS_RESOURCE_EXHAUSTED;
                        }
                        else
                        {
                            // Keep the source entry live. Duplicate creates a second
                            // capability with attenuated rights; move is explicit.
                            auto duplicated = *found;
                            duplicated.meta.meta_rights = rights;
                            duplicated.generation = handle;
                            prepared_node->content.value = std::move(duplicated);
                            prepared_node->content.key = handle;
                            callback_object = prepared_node->content.value.object;
                            if (!native_handle_map.insert_prepared(prepared_node, bucket_reservation))
                            {
                                status = NA_STATUS_RESOURCE_EXHAUSTED;
                            }
                            else
                            {
                                native_entry_count++;
                                result = handle;
                                status = NA_STATUS_OK;
                                prepared_node = nullptr;
                            }
                        }
                    }
                }
            }
        }
        if (retry_with_larger_reservation)
            continue;
        break;
    }

    if (prepared_node != nullptr)
        memory::KernelCommonAllocatorV->Delete<>(prepared_node);
    if (status != NA_STATUS_OK)
        return status;
    callback_object->on_capability_acquire(capability::location::table_root);
    return NA_STATUS_OK;
}

na_status_t resource_table_t::restrict_native(na_handle_t source, const na_handle_restriction_t &restriction,
                                              na_handle_t &result, capability::entry &source_backup)
{
    result = NA_HANDLE_INVALID;
    source_backup = {};
    constexpr u32 known_flags = NA_RESTRICTION_SCOPE | NA_RESTRICTION_REVISION | NA_RESTRICTION_FEATURES |
                                NA_RESTRICTION_META_RIGHTS | NA_RESTRICTION_PROTOCOL_RIGHTS | NA_RESTRICTION_RANGE;
    if (restriction.struct_size != sizeof(restriction) || (restriction.flags & ~known_flags) != 0)
        return NA_STATUS_INVALID_ARGUMENT;
    auto validate_source = [&](const capability::entry &entry, na_meta_rights_t &rights, u64 &protocol_rights,
                               u64 &view_offset, u64 &view_length) {
        if (entry.state != capability::entry_state::active || !entry.object)
            return NA_STATUS_INVALID_HANDLE;
        rights =
            (restriction.flags & NA_RESTRICTION_META_RIGHTS) == 0 ? entry.meta.meta_rights : restriction.meta_rights;
        if ((rights & ~entry.meta.meta_rights) != 0)
            return NA_STATUS_ACCESS_DENIED;
        protocol_rights = (restriction.flags & NA_RESTRICTION_PROTOCOL_RIGHTS) == 0 ? entry.meta.protocol_rights
                                                                                    : restriction.protocol_rights;
        if ((protocol_rights & ~entry.meta.protocol_rights) != 0)
            return NA_STATUS_ACCESS_DENIED;
        if ((restriction.flags & NA_RESTRICTION_SCOPE) != 0 &&
            (restriction.scope == 0 || restriction.scope != entry.meta.scope))
            return NA_STATUS_ACCESS_DENIED;
        if ((restriction.flags & NA_RESTRICTION_REVISION) != 0 &&
            (restriction.revision == 0 || restriction.revision > entry.meta.revision))
            return NA_STATUS_ACCESS_DENIED;
        if ((restriction.flags & NA_RESTRICTION_FEATURES) != 0 && (restriction.features & ~entry.meta.features) != 0)
            return NA_STATUS_ACCESS_DENIED;
        view_offset = entry.meta.view_offset;
        view_length = entry.meta.view_length;
        if ((restriction.flags & NA_RESTRICTION_RANGE) == 0)
            return NA_STATUS_OK;
        if (entry.meta.binding != NA_BINDING_MEMORY_OBJECT || entry.meta.scope != NA_SCOPE_MEMORY_OBJECT ||
            entry.object->get<naos::data_plane::memory_object>() == nullptr || restriction.view_length == 0 ||
            restriction.view_offset > entry.meta.view_length ||
            restriction.view_length > entry.meta.view_length - restriction.view_offset ||
            entry.meta.view_offset > ~u64(0) - restriction.view_offset)
            return NA_STATUS_INVALID_ARGUMENT;
        view_offset = entry.meta.view_offset + restriction.view_offset;
        view_length = restriction.view_length;
        return NA_STATUS_OK;
    };

    na_meta_rights_t rights = 0;
    u64 protocol_rights = 0;
    u64 restricted_view_offset = 0;
    u64 restricted_view_length = 0;
    {
        uctx::RawReadLockUninterruptibleContext icu(native_map_lock);
        auto found = native_handle_map.get(source);
        if (!found.has_value())
            return NA_STATUS_INVALID_HANDLE;
        const auto status =
            validate_source(*found, rights, protocol_rights, restricted_view_offset, restricted_view_length);
        if (status != NA_STATUS_OK)
            return status;
    }

    capability::entry prepared_entry;
    auto *prepared_node =
        memory::KernelCommonAllocatorV->New<native_node_t>(nullptr, NA_HANDLE_INVALID, std::move(prepared_entry));
    if (prepared_node == nullptr)
        return NA_STATUS_RESOURCE_EXHAUSTED;

    native_handle_map_t::bucket_reservation bucket_reservation;
    na_status_t status = NA_STATUS_RESOURCE_EXHAUSTED;
    while (true)
    {
        size_t required_capacity;
        size_t current_capacity;
        {
            uctx::RawReadLockUninterruptibleContext icu(native_map_lock);
            required_capacity = native_handle_map.capacity_for_count(native_handle_map.size() + 1);
            current_capacity = native_handle_map.capacity();
        }
        if (required_capacity > current_capacity && bucket_reservation.capacity() < required_capacity &&
            !native_handle_map.prepare_capacity(required_capacity, bucket_reservation))
            break;

        bool retry_with_larger_reservation = false;
        {
            uctx::RawWriteLockUninterruptibleContext icu(native_map_lock);
            auto *source_entry = native_handle_map.get_ptr(source);
            if (source_entry == nullptr)
            {
                status = NA_STATUS_INVALID_HANDLE;
            }
            else if ((status = validate_source(*source_entry, rights, protocol_rights, restricted_view_offset,
                                               restricted_view_length)) == NA_STATUS_OK)
            {
                if (native_entry_count >= NA_CAPABILITY_MAX_PER_PROCESS)
                {
                    status = NA_STATUS_RESOURCE_EXHAUSTED;
                }
                else
                {
                    required_capacity = native_handle_map.capacity_for_count(native_handle_map.size() + 1);
                    current_capacity = native_handle_map.capacity();
                    if (required_capacity > current_capacity && bucket_reservation.capacity() < required_capacity)
                    {
                        retry_with_larger_reservation = true;
                    }
                    else
                    {
                        const auto handle = allocate_native_handle_locked();
                        if (handle == NA_HANDLE_INVALID)
                        {
                            status = NA_STATUS_RESOURCE_EXHAUSTED;
                        }
                        else
                        {
                            source_backup = *source_entry;
                            auto restricted = source_backup;
                            restricted.state = capability::entry_state::reserved;
                            restricted.object.reset();
                            restricted.meta.meta_rights = rights;
                            restricted.meta.protocol_rights = protocol_rights;
                            if ((restriction.flags & NA_RESTRICTION_SCOPE) != 0)
                                restricted.meta.scope = restriction.scope;
                            if ((restriction.flags & NA_RESTRICTION_REVISION) != 0)
                                restricted.meta.revision = restriction.revision;
                            if ((restriction.flags & NA_RESTRICTION_FEATURES) != 0)
                                restricted.meta.features = restriction.features;
                            restricted.meta.view_offset = restricted_view_offset;
                            restricted.meta.view_length = restricted_view_length;
                            restricted.meta.dynamic_view =
                                source_backup.meta.dynamic_view && (restriction.flags & NA_RESTRICTION_RANGE) == 0;
                            restricted.generation = handle;
                            prepared_node->content.value = std::move(restricted);
                            prepared_node->content.key = handle;
                            if (!native_handle_map.insert_prepared(prepared_node, bucket_reservation))
                            {
                                status = NA_STATUS_RESOURCE_EXHAUSTED;
                            }
                            else
                            {
                                native_handle_map.get_ptr(source)->state = capability::entry_state::restricting;
                                native_entry_count++;
                                result = handle;
                                status = NA_STATUS_OK;
                                prepared_node = nullptr;
                            }
                        }
                    }
                }
            }
        }
        if (retry_with_larger_reservation)
            continue;
        break;
    }

    if (prepared_node != nullptr)
        memory::KernelCommonAllocatorV->Delete<>(prepared_node);
    if (status != NA_STATUS_OK)
        source_backup = {};
    return status;
}

na_status_t resource_table_t::commit_restrict(na_handle_t source, na_handle_t restricted)
{
    if (source == NA_HANDLE_INVALID || restricted == NA_HANDLE_INVALID)
        return NA_STATUS_INVALID_ARGUMENT;

    khandle callback_object;
    {
        uctx::RawWriteLockUninterruptibleContext icu(native_map_lock);
        auto *source_entry = native_handle_map.get_ptr(source);
        auto *pending = native_handle_map.get_ptr(restricted);
        if (source_entry == nullptr || source_entry->state != capability::entry_state::restricting ||
            !source_entry->object || pending == nullptr || pending->state != capability::entry_state::reserved)
            return NA_STATUS_INVALID_HANDLE;

        pending->object = std::move(source_entry->object);
        pending->state = capability::entry_state::active;
        callback_object = pending->object;
        native_handle_map.remove(source);
        native_entry_count--;
    }
    // The object remains a table-root capability; the old implementation
    // emitted an acquire/release pair to preserve hook accounting. Keep that
    // accounting, but never run it while native_map_lock is held.
    callback_object->on_capability_acquire(capability::location::table_root);
    callback_object->on_capability_release(capability::location::table_root);
    return NA_STATUS_OK;
}

na_status_t resource_table_t::rollback_restrict(na_handle_t source, na_handle_t restricted,
                                                capability::entry &source_backup)
{
    if (source == NA_HANDLE_INVALID || restricted == NA_HANDLE_INVALID || !source_backup.object)
        return NA_STATUS_INVALID_ARGUMENT;
    uctx::RawWriteLockUninterruptibleContext icu(native_map_lock);
    auto source_entry = native_handle_map.get_ptr(source);
    auto restricted_entry = native_handle_map.get_ptr(restricted);
    if (source_entry == nullptr || source_entry->state != capability::entry_state::restricting ||
        !source_entry->object || restricted_entry == nullptr ||
        restricted_entry->state != capability::entry_state::reserved)
        return NA_STATUS_INVALID_HANDLE;
    native_handle_map.remove(restricted);
    native_entry_count--;
    source_entry->state = capability::entry_state::active;
    return NA_STATUS_OK;
}

na_status_t resource_table_t::clone_fork_bindings(const resource_table_t &source)
{
    if (this == &source)
        return NA_STATUS_INVALID_ARGUMENT;
    {
        uctx::RawReadLockUninterruptibleContext destination_guard(native_map_lock);
        if (native_entry_count != 0)
            return NA_STATUS_INVALID_ARGUMENT;
    }

    auto fork_inheritable = [](const capability::entry &entry) {
        // A directory capability is a namespace cursor, not a freely
        // shareable open description. Keep one inherited reference long
        // enough for the child runtime to call Directory.clone_binding;
        // the runtime then releases this temporary reference. This also
        // covers restricted endpoint metadata whose binding is narrowed
        // during a vfsd handoff.
        if (entry.meta.scope == NA_SCOPE_DIRECTORY && entry.meta.binding == NA_BINDING_CLIENT_END)
            return true;
        if (entry.meta.binding != NA_BINDING_KERNEL_VIEW && entry.meta.binding != NA_BINDING_CLIENT_END)
            return false;
        if ((entry.meta.meta_rights & NA_RIGHT_DUPLICATE) != 0)
            return true;

        // Terminal endpoints are unique while they are live bindings, but
        // fork must retain the original endpoint long enough for the
        // child runtime to ask ttyd for a fresh binding. This is a narrow
        // fork-only exception; ordinary unique capabilities never cross a
        // fork boundary.
        return entry.meta.binding == NA_BINDING_CLIENT_END &&
               (entry.meta.scope == NA_SCOPE_TERMINAL_MASTER || entry.meta.scope == NA_SCOPE_TERMINAL_SLAVE);
    };

    freelibcxx::vector<native_node_t *> prepared_nodes(memory::KernelCommonAllocatorV);
    freelibcxx::vector<khandle> acquired(memory::KernelCommonAllocatorV);
    native_handle_map_t::bucket_reservation bucket_reservation;
    na_status_t status = NA_STATUS_OK;
    size_t node_capacity = 0;
    size_t committed_count = 0;
    while (true)
    {
        size_t clonable = 0;
        {
            uctx::RawReadLockUninterruptibleContext source_guard(const_cast<lock::rw_lock_t &>(source.native_map_lock));
            for (auto it = source.native_handle_map.begin(); it != source.native_handle_map.end(); ++it)
            {
                const auto &entry = it->value;
                if (entry.state == capability::entry_state::active && entry.object && fork_inheritable(entry))
                    clonable++;
            }
        }
        if (clonable > NA_CAPABILITY_MAX_PER_PROCESS)
        {
            for (auto *node : prepared_nodes)
                memory::KernelCommonAllocatorV->Delete<>(node);
            return NA_STATUS_RESOURCE_EXHAUSTED;
        }
        if (clonable > node_capacity)
        {
            if (!prepared_nodes.ensure(clonable) || !acquired.ensure(clonable) ||
                prepared_nodes.capacity() < clonable || acquired.capacity() < clonable ||
                (clonable != 0 && (prepared_nodes.data() == nullptr || acquired.data() == nullptr)))
            {
                for (auto *node : prepared_nodes)
                    memory::KernelCommonAllocatorV->Delete<>(node);
                return NA_STATUS_RESOURCE_EXHAUSTED;
            }
            for (size_t i = node_capacity; i < clonable; i++)
            {
                capability::entry empty;
                auto *node =
                    memory::KernelCommonAllocatorV->New<native_node_t>(nullptr, NA_HANDLE_INVALID, std::move(empty));
                if (node == nullptr)
                {
                    for (size_t j = 0; j < prepared_nodes.size(); j++)
                        memory::KernelCommonAllocatorV->Delete<>(prepared_nodes[j]);
                    prepared_nodes.clear();
                    return NA_STATUS_RESOURCE_EXHAUSTED;
                }
                const size_t previous_size = prepared_nodes.size();
                prepared_nodes.push_back(node);
                if (prepared_nodes.size() == previous_size)
                {
                    memory::KernelCommonAllocatorV->Delete<>(node);
                    for (auto *prepared : prepared_nodes)
                        memory::KernelCommonAllocatorV->Delete<>(prepared);
                    prepared_nodes.clear();
                    return NA_STATUS_RESOURCE_EXHAUSTED;
                }
            }
            node_capacity = clonable;
        }

        size_t required_capacity;
        size_t current_capacity;
        {
            uctx::RawReadLockUninterruptibleContext destination_guard(native_map_lock);
            if (native_entry_count != 0)
            {
                status = NA_STATUS_INVALID_ARGUMENT;
                break;
            }
            current_capacity = native_handle_map.capacity();
            required_capacity = clonable == 0 ? current_capacity : native_handle_map.capacity_for_count(clonable);
        }
        if (required_capacity > current_capacity && bucket_reservation.capacity() < required_capacity &&
            !native_handle_map.prepare_capacity(required_capacity, bucket_reservation))
        {
            for (auto *node : prepared_nodes)
                memory::KernelCommonAllocatorV->Delete<>(node);
            return NA_STATUS_RESOURCE_EXHAUSTED;
        }

        bool retry_with_more_capacity = false;
        bool failed = false;
        bool destination_busy = false;
        {
            uctx::RawReadLockUninterruptibleContext source_guard(const_cast<lock::rw_lock_t &>(source.native_map_lock));
            uctx::RawWriteLockUninterruptibleContext destination_guard(native_map_lock);
            if (native_entry_count != 0)
            {
                destination_busy = true;
            }
            else
            {
                size_t current_clonable = 0;
                for (auto it = source.native_handle_map.begin(); it != source.native_handle_map.end(); ++it)
                {
                    const auto &entry = it->value;
                    if (entry.state == capability::entry_state::active && entry.object && fork_inheritable(entry))
                        current_clonable++;
                }
                current_capacity = native_handle_map.capacity();
                required_capacity =
                    current_clonable == 0 ? current_capacity : native_handle_map.capacity_for_count(current_clonable);
                if (current_clonable > node_capacity ||
                    (required_capacity > current_capacity && bucket_reservation.capacity() < required_capacity))
                {
                    retry_with_more_capacity = true;
                }
                else
                {
                    acquired.clear();
                    size_t inserted_count = 0;
                    for (auto it = source.native_handle_map.begin(); it != source.native_handle_map.end(); ++it)
                    {
                        const auto &entry = it->value;
                        if (entry.state != capability::entry_state::active || !entry.object || !fork_inheritable(entry))
                            continue;

                        auto *node = prepared_nodes[inserted_count];
                        node->content.key = it->key;
                        node->content.value = entry;
                        node->content.value.generation = it->key;
                        const size_t previous_acquired_count = acquired.size();
                        acquired.push_back(node->content.value.object);
                        if (acquired.size() == previous_acquired_count)
                        {
                            failed = true;
                            break;
                        }
                        if (!native_handle_map.insert_prepared(node, bucket_reservation))
                        {
                            failed = true;
                            break;
                        }
                        native_entry_count++;
                        inserted_count++;
                    }
                    if (failed)
                    {
                        for (size_t i = 0; i < inserted_count; i++)
                            native_handle_map.detach(prepared_nodes[i]->content.key);
                        native_entry_count = 0;
                        acquired.clear();
                    }
                    else
                    {
                        next_native_handle = source.next_native_handle;
                        committed_count = inserted_count;
                    }
                }
            }
        }
        if (destination_busy)
        {
            for (auto *node : prepared_nodes)
                memory::KernelCommonAllocatorV->Delete<>(node);
            return NA_STATUS_INVALID_ARGUMENT;
        }
        if (retry_with_more_capacity)
            continue;
        if (failed)
        {
            for (auto *node : prepared_nodes)
                memory::KernelCommonAllocatorV->Delete<>(node);
            return NA_STATUS_RESOURCE_EXHAUSTED;
        }
        break;
    }

    if (status != NA_STATUS_OK)
    {
        for (auto *node : prepared_nodes)
            memory::KernelCommonAllocatorV->Delete<>(node);
        return status;
    }

    for (size_t i = committed_count; i < node_capacity; i++)
        memory::KernelCommonAllocatorV->Delete<>(prepared_nodes[i]);

    for (auto &object : acquired)
        object->on_capability_acquire(capability::location::table_root);
    prepared_nodes.clear();
    return NA_STATUS_OK;
}

na_status_t resource_table_t::take_native_batch(const na_resource_disposition_t *dispositions, u64 count,
                                                na_handle_t target, capability::transfer_record_list &records)
{
    records.clear();
    if (count > NA_CHANNEL_MAX_RESOURCES || (count != 0 && dispositions == nullptr))
        return NA_STATUS_INVALID_ARGUMENT;
    if (!records.ensure(count) || records.capacity() < count || (count != 0 && records.data() == nullptr))
        return NA_STATUS_RESOURCE_EXHAUSTED;

    freelibcxx::vector<capability::entry> snapshots(memory::KernelCommonAllocatorV);
    freelibcxx::vector<u32> operations(memory::KernelCommonAllocatorV);
    freelibcxx::vector<native_node_t *> detached_nodes(memory::KernelCommonAllocatorV);
    if (!snapshots.ensure(count) || !operations.ensure(count) || !detached_nodes.ensure(count) ||
        snapshots.capacity() < count || operations.capacity() < count || detached_nodes.capacity() < count ||
        (count != 0 &&
         (snapshots.data() == nullptr || operations.data() == nullptr || detached_nodes.data() == nullptr)))
        return NA_STATUS_RESOURCE_EXHAUSTED;
    detached_nodes.resize(count, nullptr);
    if (detached_nodes.size() != count)
        return NA_STATUS_RESOURCE_EXHAUSTED;

    bool preparation_failed = false;
    {
        uctx::RawWriteLockUninterruptibleContext icu(native_map_lock);
        for (u64 i = 0; i < count; i++)
        {
            const auto &disposition = dispositions[i];
            if (disposition.handle == NA_HANDLE_INVALID || disposition.flags != 0 || disposition.handle == target)
                return NA_STATUS_INVALID_ARGUMENT;
            for (u64 j = 0; j < i; j++)
            {
                if (dispositions[j].handle == disposition.handle)
                    return NA_STATUS_INVALID_ARGUMENT;
            }

            auto found = native_handle_map.get(disposition.handle);
            if (!found.has_value() || found->state != capability::entry_state::active)
                return NA_STATUS_INVALID_HANDLE;
            if (!found->object)
                return NA_STATUS_INVALID_HANDLE;

            const auto operation = disposition.operation;
            if (operation != NA_RESOURCE_MOVE && operation != NA_RESOURCE_DUPLICATE)
                return NA_STATUS_INVALID_ARGUMENT;
            if ((found->meta.meta_rights & NA_RIGHT_TRANSFER) == 0)
                return NA_STATUS_ACCESS_DENIED;
            if (operation == NA_RESOURCE_DUPLICATE &&
                ((found->meta.meta_rights & NA_RIGHT_DUPLICATE) == 0 || found->object->capability_is_unique()))
                return NA_STATUS_ACCESS_DENIED;

            const auto rights = disposition.rights == 0 ? found->meta.meta_rights : disposition.rights;
            if ((rights & ~found->meta.meta_rights) != 0)
                return NA_STATUS_ACCESS_DENIED;
            if (disposition.scope != 0 && disposition.scope != found->meta.scope)
                return NA_STATUS_ACCESS_DENIED;

            // Both dispositions carry the requested attenuation in transit.
            // For DUPLICATE the source remains unchanged; MOVE removes it
            // below after the transfer record has captured this snapshot.
            auto snapshot = *found;
            snapshot.meta.meta_rights = rights;
            if (disposition.scope != 0)
                snapshot.meta.scope = disposition.scope;
            const size_t previous_snapshot_count = snapshots.size();
            snapshots.push_back(std::move(snapshot));
            if (snapshots.size() == previous_snapshot_count)
            {
                preparation_failed = true;
                break;
            }
            const size_t previous_operation_count = operations.size();
            operations.push_back(operation);
            if (operations.size() == previous_operation_count)
            {
                preparation_failed = true;
                break;
            }
        }
    }
    if (preparation_failed)
        return NA_STATUS_RESOURCE_EXHAUSTED;

    // Build every output record before detaching any MOVE source. The record
    // list has reserved capacity, and a failed push leaves the resource table
    // untouched.
    for (u64 i = 0; i < count; i++)
    {
        capability::transferred_resource resource(snapshots[i].object, snapshots[i].meta);
        const size_t previous_record_count = records.size();
        records.push_back(capability::transfer_record(dispositions[i].handle, operations[i] == NA_RESOURCE_MOVE,
                                                      std::move(resource)));
        if (records.size() == previous_record_count)
        {
            records.clear();
            return NA_STATUS_RESOURCE_EXHAUSTED;
        }
    }

    na_status_t detach_status = NA_STATUS_OK;
    {
        uctx::RawWriteLockUninterruptibleContext icu(native_map_lock);
        // Revalidate the snapshot after record construction released the map
        // lock. This keeps a concurrent close/restrict from changing the
        // capability between validation and MOVE detachment.
        for (u64 i = 0; i < count; i++)
        {
            const auto &disposition = dispositions[i];
            auto *found = native_handle_map.get_ptr(disposition.handle);
            if (found == nullptr || found->state != capability::entry_state::active || !found->object ||
                found->object.get_control() != snapshots[i].object.get_control())
            {
                detach_status = NA_STATUS_INVALID_HANDLE;
                break;
            }
            if ((found->meta.meta_rights & NA_RIGHT_TRANSFER) == 0 ||
                (disposition.operation == NA_RESOURCE_DUPLICATE &&
                 ((found->meta.meta_rights & NA_RIGHT_DUPLICATE) == 0 || found->object->capability_is_unique())) ||
                (disposition.rights != 0 && (disposition.rights & ~found->meta.meta_rights) != 0) ||
                (disposition.scope != 0 && disposition.scope != found->meta.scope))
            {
                detach_status = NA_STATUS_ACCESS_DENIED;
                break;
            }
        }

        if (detach_status == NA_STATUS_OK)
        {
            for (u64 i = 0; i < count; i++)
            {
                if (operations[i] != NA_RESOURCE_MOVE)
                    continue;
                auto *node = native_handle_map.detach(dispositions[i].handle);
                if (node == nullptr)
                {
                    detach_status = NA_STATUS_RESOURCE_EXHAUSTED;
                    for (u64 j = 0; j < i; j++)
                    {
                        if (detached_nodes[j] != nullptr)
                        {
                            native_handle_map.attach(detached_nodes[j]);
                            detached_nodes[j] = nullptr;
                        }
                    }
                    break;
                }
                detached_nodes[i] = node;
            }
        }
    }
    if (detach_status != NA_STATUS_OK)
    {
        records.clear();
        return detach_status;
    }

    for (u64 i = 0; i < count; i++)
    {
        if (operations[i] == NA_RESOURCE_MOVE)
        {
            auto &record = records[i];
            auto *node = detached_nodes[i];
            record.restore_token =
                capability::transfer_restore_token(this, node, &resource_table_t::discard_transfer_node);
            record.resource.object()->on_capability_handoff(capability::location::table_root,
                                                            capability::location::in_transit);
            node->content.value.object.reset();
        }
    }
    return NA_STATUS_OK;
}

na_status_t resource_table_t::restore_native_batch(capability::transfer_record_list &records)
{
    {
        uctx::RawWriteLockUninterruptibleContext icu(native_map_lock);
        for (auto &record : records)
        {
            if (record.moved && record.restore_token.valid())
            {
                if (!record.restore_token.belongs_to(this) || record.source == NA_HANDLE_INVALID ||
                    !record.resource.valid() || native_handle_map.has(record.source))
                    return NA_STATUS_RESOURCE_EXHAUSTED;
            }
        }

        for (auto &record : records)
        {
            if (!record.moved)
                continue;
            if (!record.restore_token.valid())
                continue;
            auto *node = static_cast<native_node_t *>(record.restore_token.slot());
            if (!native_handle_map.attach(node))
                return NA_STATUS_RESOURCE_EXHAUSTED;
            node->content.value.object = record.resource.take_object_without_callback();
            node->content.value.state = capability::entry_state::active;
            record.restore_token.set_callback_object(node->content.value.object);
            record.restore_token.disarm();
        }
    }

    // Transit release and table-root acquire are deliberately outside the
    // map lock. The detached map node is already reserved by the transfer,
    // so rollback performs no allocation.
    for (auto &record : records)
    {
        if (!record.restore_token.callback_object())
            record.resource.release_transit();
        if (!record.moved || !record.restore_token.callback_object())
            continue;
        record.restore_token.callback_object()->on_capability_acquire(capability::location::table_root);
        record.restore_token.callback_object()->on_capability_release(capability::location::in_transit);
        record.restore_token.callback_object().reset();
    }
    return NA_STATUS_OK;
}

void resource_table_t::commit_native_batch(capability::transfer_record_list &records)
{
    uctx::RawWriteLockUninterruptibleContext icu(native_map_lock);
    for (auto &record : records)
    {
        if (!record.moved || !record.restore_token.belongs_to(this))
            continue;
        auto *node = static_cast<native_node_t *>(record.restore_token.slot());
        native_handle_map.destroy_detached(node);
        native_entry_count--;
        record.restore_token.disarm();
    }
}

void resource_table_t::clear()
{
    freelibcxx::vector<khandle> released(memory::KernelCommonAllocatorV);
    bool cleared_with_batch = false;
    while (true)
    {
        size_t required_capacity;
        {
            uctx::RawReadLockUninterruptibleContext icu(native_map_lock);
            required_capacity = native_handle_map.size();
        }
        if (released.capacity() < required_capacity &&
            (!released.ensure(required_capacity) || released.capacity() < required_capacity))
            break;

        released.clear();
        {
            uctx::RawWriteLockUninterruptibleContext icu(native_map_lock);
            if (released.capacity() >= native_handle_map.size())
            {
                clear_native_locked(released);
                cleared_with_batch = native_handle_map.size() == 0 && native_entry_count == 0;
            }
        }
        if (cleared_with_batch)
            break;
    }

    if (!cleared_with_batch)
    {
        // If the allocator cannot reserve a callback list, drain one detached
        // node at a time. The node and its object stay alive until after the
        // lock is released, so callbacks are never lost and no allocation is
        // needed to clear the table.
        while (true)
        {
            native_node_t *detached = nullptr;
            khandle released_object;
            {
                uctx::RawWriteLockUninterruptibleContext icu(native_map_lock);
                auto first = native_handle_map.begin();
                if (first == native_handle_map.end())
                {
                    native_entry_count = 0;
                    break;
                }
                detached = native_handle_map.detach(first->key);
                if (detached != nullptr)
                {
                    if (native_entry_count != 0)
                        native_entry_count--;
                    released_object = std::move(detached->content.value.object);
                }
            }
            if (detached == nullptr)
                continue;
            if (released_object)
                released_object->on_capability_release(capability::location::table_root);
            native_handle_map.destroy_detached(detached);
        }
    }

    for (auto &object : released)
        object->on_capability_release(capability::location::table_root);
}

} // namespace task
