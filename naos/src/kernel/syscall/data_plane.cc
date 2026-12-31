#include "kernel/mm/data_plane.hpp"
#include "kernel/ipc/invocation.hpp"

#include "kernel/arch/klib.hpp"
#include "kernel/ipc/channel.hpp"
#include "kernel/mm/vm.hpp"
#include "kernel/syscall.hpp"
#include "kernel/task.hpp"
#include "kernel/usercopy.hpp"
#include "naos/generated/system/File.hpp"
#include "naos/generated/system/MemoryObject.hpp"
#include "naos/generated/system_uapi.h"
#include <limits>
#include <utility>

KLOG_MODULE(mm);

namespace naos::syscall
{
namespace
{
template <typename T> na_status_t copy_in(const T *source, T &destination)
{
    return usercopy::copy_versioned(destination, source);
}
} // namespace

na_status_t memory_map(na_memory_map_frame_t *frame)
{
    na_memory_map_frame_t values{};
    auto status = copy_in(frame, values);
    if (status != NA_STATUS_OK)
        return status;
    constexpr u32 normal_flags = NA_MEMORY_MAP_READ | NA_MEMORY_MAP_WRITE | NA_MEMORY_MAP_EXEC | NA_MEMORY_MAP_SHARED;
    constexpr u32 supported_flags = normal_flags | NA_MEMORY_MAP_COMMIT | NA_MEMORY_MAP_RESERVED |
                                    NA_MEMORY_MAP_IMMUTABLE | NA_MEMORY_MAP_JIT | NA_MEMORY_MAP_WRITE_COMBINING |
                                    NA_MEMORY_MAP_POPULATE;
    const bool reserved_map = (values.flags & NA_MEMORY_MAP_RESERVED) != 0;
    const bool immutable_map = (values.flags & NA_MEMORY_MAP_IMMUTABLE) != 0;
    const bool jit_map = (values.flags & NA_MEMORY_MAP_JIT) != 0;
    const bool wc_map = (values.flags & NA_MEMORY_MAP_WRITE_COMBINING) != 0;
    const bool populate_map = (values.flags & NA_MEMORY_MAP_POPULATE) != 0;
    if (values.struct_size != sizeof(values) || values.flags & ~supported_flags ||
        (values.flags & (NA_MEMORY_MAP_WRITE | NA_MEMORY_MAP_EXEC)) == (NA_MEMORY_MAP_WRITE | NA_MEMORY_MAP_EXEC) ||
        (values.object == NA_HANDLE_INVALID && values.offset != 0) || values.length == 0 || values.address != 0 ||
        values.data_offset != 0 || (!reserved_map && values.reserved0 != 0) || values.reserved1 != 0 ||
        (reserved_map && (values.reserved0 == 0 || values.hint == 0)) ||
        (values.hint != 0 && (!is_user_space_pointer(values.hint) || (values.hint & (memory::page_size - 1)) != 0)) ||
        values.length > NA_MEMORY_MAP_MAX_BYTES)
        return NA_STATUS_INVALID_ARGUMENT;
    if (immutable_map && (values.object == NA_HANDLE_INVALID || values.pager != NA_HANDLE_INVALID ||
                          (values.flags & (NA_MEMORY_MAP_SHARED | NA_MEMORY_MAP_WRITE)) != NA_MEMORY_MAP_SHARED))
        return NA_STATUS_INVALID_ARGUMENT;
    if (wc_map && (values.object == NA_HANDLE_INVALID || values.pager != NA_HANDLE_INVALID || immutable_map ||
                   jit_map || (values.flags & NA_MEMORY_MAP_SHARED) == 0 || (values.flags & NA_MEMORY_MAP_EXEC) != 0))
        return NA_STATUS_INVALID_ARGUMENT;
    if (jit_map)
    {
        if (values.flags != (NA_MEMORY_MAP_READ | NA_MEMORY_MAP_WRITE | NA_MEMORY_MAP_JIT) ||
            values.object != NA_HANDLE_INVALID || values.pager != NA_HANDLE_INVALID || values.offset != 0)
            return NA_STATUS_INVALID_ARGUMENT;
        if (!task::current_thread_jit_authorized())
            return NA_STATUS_ACCESS_DENIED;
    }

    const bool commit = (values.flags & NA_MEMORY_MAP_COMMIT) != 0;
    if (reserved_map && (commit || values.object == NA_HANDLE_INVALID))
        return NA_STATUS_INVALID_ARGUMENT;
    if (commit)
    {
        if (values.flags != NA_MEMORY_MAP_COMMIT || values.object != NA_HANDLE_INVALID || values.offset != 0 ||
            values.hint == 0 || (values.length & (memory::page_size - 1)) != 0)
            return NA_STATUS_INVALID_ARGUMENT;
        auto *vm_info = reinterpret_cast<memory::vm::info_t *>(task::current_process()->mm_info);
        if (!vm_info->commit(values.hint, values.length))
            return NA_STATUS_INVALID_ARGUMENT;
        values.address = values.hint;
        status = usercopy::copy_to(reinterpret_cast<u64>(frame), &values, sizeof(values));
        return status;
    }

    naos::data_plane::memory_object *memory_object = nullptr;
    khandle backing;
    capability::metadata object_meta;
    bool physical_write_authorized = false;
    if (values.object != NA_HANDLE_INVALID)
    {
        capability::entry entry;
        if (!task::current_process()->resource.lookup_native(values.object, entry) || !entry.object)
            return NA_STATUS_INVALID_HANDLE;
        object_meta = entry.meta;
        if (entry.meta.binding == NA_BINDING_MEMORY_OBJECT && entry.meta.scope == NA_SCOPE_MEMORY_OBJECT)
        {
            if ((entry.meta.protocol_rights & NA_MEMORY_RIGHT_MAP) == 0)
                return NA_STATUS_ACCESS_DENIED;
            if (((values.flags & NA_MEMORY_MAP_READ) != 0 || immutable_map) &&
                (entry.meta.protocol_rights & NA_MEMORY_RIGHT_READ) == 0)
                return NA_STATUS_ACCESS_DENIED;
            const bool shared_mapping = (values.flags & NA_MEMORY_MAP_SHARED) != 0;
            // Private writable mappings populate process-owned pages on
            // fault. WRITE authority is required only when writes can reach
            // the shared MemoryObject itself.
            memory_object = entry.object->get<naos::data_plane::memory_object>();
            if (memory_object == nullptr)
                return NA_STATUS_INVALID_ARGUMENT;
            if (entry.meta.dynamic_view)
            {
                object_meta.view_offset = 0;
                object_meta.view_length = memory_object->size();
            }
            if (values.offset > object_meta.view_length || values.length > object_meta.view_length - values.offset)
                return NA_STATUS_INVALID_ARGUMENT;
            if ((values.flags & NA_MEMORY_MAP_WRITE) != 0 &&
                (shared_mapping || memory_object->physical().get() != nullptr))
            {
                physical_write_authorized = (entry.meta.protocol_rights & NA_MEMORY_RIGHT_WRITE) != 0;
                if (!physical_write_authorized)
                    return NA_STATUS_ACCESS_DENIED;
            }
            if (!naos::data_plane::memory_object_device_mmio_mapping_is_allowed(memory_object->flags(), values.flags))
                return NA_STATUS_ACCESS_DENIED;
            if (wc_map && memory_object->physical().get() == nullptr)
                return NA_STATUS_INVALID_ARGUMENT;
            if (immutable_map && !memory_object->immutable())
                return NA_STATUS_ACCESS_DENIED;
            backing = entry.object;
        }
        else
            return NA_STATUS_WRONG_BINDING;
    }
    if (values.pager != NA_HANDLE_INVALID)
    {
        if (memory_object == nullptr)
            return NA_STATUS_INVALID_ARGUMENT;
        capability::entry pager_entry;
        auto &resources = task::current_process()->resource;
        if (!resources.lookup_native(values.pager, pager_entry) || !pager_entry.object ||
            pager_entry.meta.binding != NA_BINDING_CLIENT_END || pager_entry.meta.scope != NA_SCOPE_FILE ||
            (pager_entry.meta.protocol_rights & NA_PROTOCOL_RIGHT_INVOKE) == 0 ||
            memcmp(pager_entry.meta.protocol_uuid.bytes, naos::system::File::protocol_uuid.bytes,
                   sizeof(pager_entry.meta.protocol_uuid.bytes)) != 0)
            return NA_STATUS_WRONG_BINDING;
        const auto pager_status = memory_object->attach_pager(khandle(pager_entry.object));
        if (pager_status != NA_STATUS_OK)
            return pager_status;
    }
    flag_t vm_flags = 0;
    if ((values.flags & NA_MEMORY_MAP_READ) != 0)
        vm_flags |= memory::vm::flags::readable;
    if ((values.flags & NA_MEMORY_MAP_WRITE) != 0)
        vm_flags |= memory::vm::flags::writeable;
    if ((values.flags & NA_MEMORY_MAP_EXEC) != 0)
        vm_flags |= memory::vm::flags::executeable;
    if ((values.flags & NA_MEMORY_MAP_SHARED) != 0)
        vm_flags |= memory::vm::flags::shared;
    if (jit_map)
        vm_flags |= memory::vm::flags::jit | memory::vm::flags::dont_fork;
    if (wc_map)
        vm_flags |= memory::vm::flags::write_combining;
    auto *vm_info = reinterpret_cast<memory::vm::info_t *>(task::current_process()->mm_info);
    u64 object_offset = values.offset;
    u64 data_offset = 0;
    u64 map_length = values.length;
    if (memory_object != nullptr)
    {
        if (object_meta.view_offset > memory_object->size() ||
            object_offset > memory_object->size() - object_meta.view_offset)
            return NA_STATUS_INVALID_ARGUMENT;
        if (object_meta.view_offset > std::numeric_limits<u64>::max() - object_offset)
            return NA_STATUS_INVALID_ARGUMENT;
        object_offset += object_meta.view_offset;
        const u64 aligned_offset = object_offset & ~(memory::page_size - 1);
        const u64 delta = object_offset - aligned_offset;
        if (immutable_map && (delta != 0 || ((values.length & (memory::page_size - 1)) != 0 &&
                                             values.length != memory_object->size() - object_offset)))
            return NA_STATUS_INVALID_ARGUMENT;
        if (values.length > std::numeric_limits<u64>::max() - delta)
            return NA_STATUS_INVALID_ARGUMENT;
        if (immutable_map && !memory_object->page_backed())
        {
            const auto publish_status = memory_object->publish_shared_pages(true);
            if (publish_status != NA_STATUS_OK)
                return publish_status;
        }
        map_length = values.length + delta;
        data_offset = delta;
        object_offset = aligned_offset;
    }
    // Never inspect ELF notes outside the authority that installed this VMA.
    // Sealing an object after a private mapping faulted must not retroactively
    // ascribe the sealed file's identity to those older pages.
    if (memory_object && (vm_flags & memory::vm::flags::executeable) && memory_object->immutable() &&
        (object_meta.protocol_rights & NA_MEMORY_RIGHT_READ) && object_meta.view_offset == 0 &&
        object_meta.view_length == memory_object->size())
        vm_flags |= memory::vm::flags::image_source;
    const memory::vm::vm_t *vm = nullptr;
    na_status_t map_failure = reserved_map ? NA_STATUS_INVALID_ARGUMENT : NA_STATUS_RESOURCE_EXHAUSTED;
    if (reserved_map)
    {
        if (memory_object == nullptr ||
            !vm_info->map_memory_object_reserved(values.reserved0, values.hint, std::move(backing), memory_object,
                                                 object_offset, data_offset, values.length, map_length, vm_flags,
                                                 &map_failure, physical_write_authorized))
            return map_failure;
        values.address = values.hint;
    }
    else
    {
        constexpr u64 large_page = arch::paging::frame_size::size_2mb;
        // A matching anonymous mapping with an aligned address hint may use
        // a large page. Ordinary anonymous and small mappings retain demand
        // paging at 4 KiB granularity, and allocation can fall back to 4 KiB.
        const bool prefer_large = memory_object == nullptr && values.length == large_page && values.hint != 0 &&
                                  (values.hint & (large_page - 1)) == 0 &&
                                  (values.flags == (NA_MEMORY_MAP_READ | NA_MEMORY_MAP_WRITE));
        if (prefer_large)
            vm_flags |= memory::vm::flags::big_page;
        vm = memory_object != nullptr
                 ? vm_info->map_memory_object(values.hint, std::move(backing), memory_object, object_offset,
                                              data_offset, values.length, map_length, vm_flags, &map_failure,
                                              physical_write_authorized)
                 : vm_info->vma().allocate_map(
                       (values.length + memory::page_size - 1) & ~(memory::page_size - 1),
                       vm_flags | memory::vm::flags::lock | memory::vm::flags::user_mode | memory::vm::flags::expand,
                       memory::vm::page_fault_method::common, 0, prefer_large ? large_page : memory::page_size);
        if (vm == nullptr)
            return map_failure;
        values.address = vm->start;
    }
    if (populate_map && memory_object != nullptr && (values.flags & NA_MEMORY_MAP_SHARED) != 0)
    {
        const u64 aligned_len = (map_length + memory::page_size - 1) & ~(memory::page_size - 1);
        vm_info->prefault_shared_memory_object(values.address, aligned_len);
    }
    values.data_offset = data_offset;
    status = usercopy::copy_to(reinterpret_cast<u64>(frame), &values, sizeof(values));
    if (status != NA_STATUS_OK)
    {
        if (reserved_map)
            vm_info->release_span_persistent(values.reserved0);
        else
            vm_info->unmap(vm->start, vm->end - vm->start);
        return status;
    }
    return NA_STATUS_OK;
}

na_status_t memory_reserve(na_memory_reserve_frame_t *frame)
{
    na_memory_reserve_frame_t values{};
    auto status = copy_in(frame, values);
    if (status != NA_STATUS_OK)
        return status;
    if (values.struct_size != sizeof(values) || (values.flags & ~NA_MEMORY_RESERVE_INHERIT) != 0 ||
        values.length == 0 || (values.length & (memory::page_size - 1)) != 0 ||
        values.length > NA_MEMORY_MAP_MAX_BYTES || values.address != 0 || values.token != 0 || values.reserved0 != 0 ||
        values.reserved1 != 0 ||
        (values.hint != 0 && ((values.hint & (memory::page_size - 1)) != 0 ||
                              !is_user_space_range(reinterpret_cast<const void *>(values.hint), values.length))))
        return NA_STATUS_INVALID_ARGUMENT;

    auto *vm_info = reinterpret_cast<memory::vm::info_t *>(task::current_process()->mm_info);
    if (!vm_info->vma().reserve_span_persistent(
            values.hint, values.length, (values.flags & NA_MEMORY_RESERVE_INHERIT) != 0, values.address, values.token))
        return values.hint == 0 ? NA_STATUS_RESOURCE_EXHAUSTED : NA_STATUS_INVALID_ARGUMENT;
    status = usercopy::copy_to(reinterpret_cast<u64>(frame), &values, sizeof(values));
    if (status != NA_STATUS_OK)
        vm_info->release_span_persistent(values.token);
    return status;
}

na_status_t memory_release_reservation(na_memory_release_reservation_frame_t *frame)
{
    na_memory_release_reservation_frame_t values{};
    auto status = copy_in(frame, values);
    if (status != NA_STATUS_OK)
        return status;
    if (values.struct_size != sizeof(values) || values.flags != 0 || values.token == 0 || values.reserved0 != 0 ||
        values.reserved1 != 0)
        return NA_STATUS_INVALID_ARGUMENT;
    auto *vm_info = reinterpret_cast<memory::vm::info_t *>(task::current_process()->mm_info);
    return vm_info->release_span_persistent(values.token) ? NA_STATUS_OK : NA_STATUS_INVALID_ARGUMENT;
}

na_status_t memory_unmap(na_memory_unmap_frame_t *frame)
{
    na_memory_unmap_frame_t values{};
    auto status = copy_in(frame, values);
    if (status != NA_STATUS_OK)
        return status;
    if (values.struct_size != sizeof(values) || values.flags & ~NA_MEMORY_UNMAP_DECOMMIT || values.address == 0 ||
        values.length == 0 || values.reserved0 != 0 || values.reserved1 != 0 ||
        (values.address & (memory::page_size - 1)) != 0 || values.length > NA_MEMORY_MAP_MAX_BYTES)
        return NA_STATUS_INVALID_ARGUMENT;
    const bool decommit = (values.flags & NA_MEMORY_UNMAP_DECOMMIT) != 0;
    if (decommit && (values.length & (memory::page_size - 1)) != 0)
        return NA_STATUS_INVALID_ARGUMENT;
    const auto rounded = (values.length + memory::page_size - 1) & ~(memory::page_size - 1);
    if (rounded < values.length)
        return NA_STATUS_INVALID_ARGUMENT;
    auto *vm_info = reinterpret_cast<memory::vm::info_t *>(task::current_process()->mm_info);
    const bool unmapped =
        decommit ? vm_info->decommit(values.address, values.length) : vm_info->unmap(values.address, rounded);
    if (!unmapped)
        KLOG_WARN("memory {} failed pid {} address {} length {}", decommit ? "decommit" : "unmap",
                  task::current_process()->pid, log::hex(values.address), log::hex(rounded));
    return unmapped ? NA_STATUS_OK : NA_STATUS_INVALID_ARGUMENT;
}

na_status_t memory_protect(na_memory_protect_frame_t *frame)
{
    na_memory_protect_frame_t values{};
    auto status = copy_in(frame, values);
    if (status != NA_STATUS_OK)
        return status;
    constexpr u32 permission_flags = NA_MEMORY_PROTECT_READ | NA_MEMORY_PROTECT_WRITE | NA_MEMORY_PROTECT_EXEC;
    constexpr u32 supported_flags = permission_flags | NA_MEMORY_PROTECT_RESERVED;
    const bool reserved_protect = (values.flags & NA_MEMORY_PROTECT_RESERVED) != 0;
    if (values.struct_size != sizeof(values) || (values.flags & ~supported_flags) != 0 || values.address == 0 ||
        values.length == 0 || values.length > NA_MEMORY_MAP_MAX_BYTES || (!reserved_protect && values.reserved0 != 0) ||
        (reserved_protect && values.reserved0 == 0) || values.reserved1 != 0 ||
        (values.address & (memory::page_size - 1)) != 0 ||
        (values.flags & (NA_MEMORY_PROTECT_WRITE | NA_MEMORY_PROTECT_EXEC)) ==
            (NA_MEMORY_PROTECT_WRITE | NA_MEMORY_PROTECT_EXEC))
        return NA_STATUS_INVALID_ARGUMENT;

    if (values.length > std::numeric_limits<u64>::max() - (memory::page_size - 1))
        return NA_STATUS_INVALID_ARGUMENT;
    const auto rounded = (values.length + memory::page_size - 1) & ~(memory::page_size - 1);
    if (!is_user_space_range(reinterpret_cast<const void *>(values.address), rounded))
        return NA_STATUS_INVALID_ARGUMENT;

    flag_t access = 0;
    if ((values.flags & NA_MEMORY_PROTECT_READ) != 0)
        access |= memory::vm::flags::readable;
    if ((values.flags & NA_MEMORY_PROTECT_WRITE) != 0)
        access |= memory::vm::flags::writeable;
    if ((values.flags & NA_MEMORY_PROTECT_EXEC) != 0)
        access |= memory::vm::flags::executeable;
    auto *vm_info = reinterpret_cast<memory::vm::info_t *>(task::current_process()->mm_info);
    na_status_t failure = NA_STATUS_INVALID_ARGUMENT;
    const bool protected_range =
        reserved_protect
            ? vm_info->protect_reserved(values.reserved0, values.address, rounded, access)
            : vm_info->protect(values.address, rounded, access, task::current_thread_jit_authorized(), &failure);
    return protected_range ? NA_STATUS_OK : failure;
}

na_status_t memory_create(u64 size, u64 flags, na_handle_t *result)
{
    if (result == nullptr || !is_user_space_range(result, sizeof(*result)))
        return NA_STATUS_FAULT;

    constexpr u64 allowed_flags =
        NA_MEMORY_FLAG_READ_ONLY | NA_MEMORY_FLAG_SEALABLE | NA_MEMORY_FLAG_LOADER_IMAGE | NA_MEMORY_FLAG_RESIZABLE;
    if ((flags & ~allowed_flags) != 0 ||
        ((flags & NA_MEMORY_FLAG_LOADER_IMAGE) != 0 && (flags & NA_MEMORY_FLAG_SEALABLE) == 0))
        return NA_STATUS_INVALID_ARGUMENT;
    // Oversized requests are the EFBIG-equivalent negative path
    // (USERSPACE_FILESYSTEM_ADR §5.3.2); the global cap is never raised here.
    if (size > NA_MEMORY_OBJECT_MAX_BYTES || (size == 0 && (flags & NA_MEMORY_FLAG_RESIZABLE) == 0))
        return NA_STATUS_INVALID_ARGUMENT;

    auto object = handle_t<data_plane::memory_object>::make(size, static_cast<u32>(flags));
    if (!object || object->size() != size)
        return NA_STATUS_RESOURCE_EXHAUSTED;

    capability::metadata metadata;
    metadata.binding = NA_BINDING_MEMORY_OBJECT;
    metadata.protocol_uuid = naos::system::MemoryObject::protocol_uuid;
    metadata.scope = NA_SCOPE_MEMORY_OBJECT;
    metadata.revision = naos::system::MemoryObject::revision;
    metadata.meta_rights = NA_RIGHT_DUPLICATE | NA_RIGHT_TRANSFER | NA_RIGHT_WAIT | NA_RIGHT_INSPECT;
    metadata.view_offset = 0;
    metadata.view_length = size;
    metadata.dynamic_view = (flags & NA_MEMORY_FLAG_RESIZABLE) != 0;
    // Creators get read/map/info plus write unless the object is read-only.
    // INVOKE admits the object into the kernel dispatch path so callers can
    // fill/read buffers via MemoryObject.read/write invocations.
    metadata.protocol_rights = NA_PROTOCOL_RIGHT_INVOKE | NA_MEMORY_RIGHT_READ | NA_MEMORY_RIGHT_MAP |
                               NA_MEMORY_RIGHT_INFO |
                               ((flags & NA_MEMORY_FLAG_READ_ONLY) != 0 ? 0 : NA_MEMORY_RIGHT_WRITE);
    if ((flags & NA_MEMORY_FLAG_SEALABLE) != 0)
        metadata.protocol_rights |= NA_MEMORY_RIGHT_SEAL;
    if ((flags & NA_MEMORY_FLAG_LOADER_IMAGE) != 0)
        metadata.protocol_rights |= NA_MEMORY_RIGHT_LOAD_IMAGE;

    auto &resources = task::current_process()->resource;
    const auto handle_out = resources.install_native(std::move(object), metadata);
    if (handle_out == NA_HANDLE_INVALID)
        return NA_STATUS_RESOURCE_EXHAUSTED;

    const auto out_status = usercopy::copy_to(reinterpret_cast<u64>(result), &handle_out, sizeof(handle_out));
    if (out_status != NA_STATUS_OK)
    {
        resources.close_native(handle_out);
        return out_status;
    }
    return NA_STATUS_OK;
}

na_status_t memory_resize(na_handle_t handle, u64 size)
{
    auto *process = task::current_process();
    if (process == nullptr)
        return NA_STATUS_INVALID_ARGUMENT;
    capability::entry entry;
    if (!process->resource.lookup_native(handle, entry) || !entry.object)
        return NA_STATUS_INVALID_HANDLE;
    if (entry.meta.binding != NA_BINDING_MEMORY_OBJECT || entry.meta.scope != NA_SCOPE_MEMORY_OBJECT)
        return NA_STATUS_WRONG_BINDING;
    if ((entry.meta.protocol_rights & NA_MEMORY_RIGHT_WRITE) == 0)
        return NA_STATUS_ACCESS_DENIED;
    auto *object = entry.object->get<naos::data_plane::memory_object>();
    if (object == nullptr)
        return NA_STATUS_WRONG_BINDING;
    return object->resize(size);
}

BEGIN_SYSCALL
SYSCALL(NA_SYSCALL_MEMORY_MAP, memory_map)
SYSCALL(NA_SYSCALL_MEMORY_UNMAP, memory_unmap)
SYSCALL(NA_SYSCALL_MEMORY_CREATE, memory_create)
SYSCALL(NA_SYSCALL_MEMORY_PROTECT, memory_protect)
SYSCALL(NA_SYSCALL_MEMORY_RESERVE, memory_reserve)
SYSCALL(NA_SYSCALL_MEMORY_RELEASE_RESERVATION, memory_release_reservation)
SYSCALL(NA_SYSCALL_MEMORY_RESIZE, memory_resize)
END_SYSCALL
} // namespace naos::syscall
