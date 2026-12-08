#include "invocation_handlers.hpp"
#include "invocation_region_support.hpp"
#include "kernel/arch/klib.hpp"
#include "kernel/boot_elf_validation.hpp"
#include "kernel/boot_launch_control.hpp"
#include "kernel/boot_managed.hpp"
#include "kernel/errno.hpp"
#include "kernel/ipc/channel.hpp"
#include "kernel/ipc/invocation.hpp"
#include "kernel/log.hpp"
#include "kernel/mm/data_plane.hpp"
#include "kernel/mm/memory.hpp"
#include "kernel/mm/memory_intrinsic.hpp"
#include "kernel/mm/new.hpp"
#include "kernel/service_directory.hpp"
#include "kernel/service_directory_policy.hpp"
#include "kernel/system_status.hpp"
#include "kernel/task.hpp"
#include "kernel/timer.hpp"
#include "kernel/ucontext.hpp"
#include "kernel/usercopy.hpp"
#include "naos/generated/system/BootLaunchControl.hpp"
#include "naos/generated/system/BootLaunchControl_kernel_dispatch.hpp"
#include "naos/generated/system/Directory.hpp"
#include "naos/generated/system/MemoryObject.hpp"
#include "naos/generated/system/Process.hpp"
#include "naos/generated/system/ServiceDirectory.hpp"
#include "naos/generated/system/ServiceDirectory_kernel_dispatch.hpp"
#include "naos/generated/system/Stream.hpp"
#include "naos/generated/system/SystemStatus.hpp"
#include "naos/generated/system/SystemStatus_kernel_dispatch.hpp"
#include "naos/generated/system/TerminalSlave.hpp"
#include "naos/generated/system_uapi.h"
#include <limits>

KLOG_MODULE(ipc);

namespace naos::ipc::dispatch_detail
{
std::atomic_uint64_t status_sample_sequence{0};
}

namespace naos::ipc
{
namespace
{
using dispatch_detail::decode_message;
using dispatch_detail::empty_bytes;
using dispatch_detail::empty_resources;
using dispatch_detail::encode_message;
using dispatch_detail::kernel_view_metadata;
using dispatch_detail::max_kernel_payload;
using dispatch_detail::request_region_object;
using dispatch_detail::status_sample_sequence;

bool service_directory_mutation_allowed(const service::directory &directory, const char *data, u32 size,
                                        u64 protocol_rights)
{
    if (directory.is_typed_view() && directory.allows_provider_publish(data, size))
        return true;
    if ((protocol_rights & NA_SERVICE_DIRECTORY_RIGHT_LOCAL_REGISTER) != 0 && directory.allows_local_registration())
        return true;
    if ((protocol_rights & NA_SERVICE_DIRECTORY_RIGHT_PROVIDER) != 0 && directory.allows_provider_publish(data, size))
        return true;

    constexpr char system_prefix[] = "naos://system/";
    constexpr char service_prefix[] = "naos://service/";
    const bool system_namespace =
        size >= sizeof(system_prefix) - 1 && memcmp(data, system_prefix, sizeof(system_prefix) - 1) == 0;
    const bool service_namespace =
        size >= sizeof(service_prefix) - 1 && memcmp(data, service_prefix, sizeof(service_prefix) - 1) == 0;
    if (system_namespace || service_namespace)
        return (protocol_rights & NA_SERVICE_DIRECTORY_RIGHT_SYSTEM_MANAGER) != 0;
    return (protocol_rights & NA_SERVICE_DIRECTORY_RIGHT_ADMIN) != 0;
}

struct service_directory_kernel_handler
{
    invocation_state &state;
    service::directory &directory;
    const handle_t<service::directory> &directory_handle;
    u64 protocol_rights;
    u64 meta_rights;
    task::process_t *caller;

    struct watch_context
    {
        handle_t<invocation_state> state;

        explicit watch_context(const handle_t<invocation_state> &state)
            : state(state)
        {
        }
    };

    static void cancel_watch(void *opaque, u64 token, void *cancel_context)
    {
        auto *context = static_cast<watch_context *>(opaque);
        if (context == nullptr)
            return;
        context->state->clear_deferred_cancel(cancel_context, token);
        if (context->state->cancellation_requested())
            context->state->complete_failure(NA_EXECUTION_OUTCOME_UNKNOWN, NA_OUTCOME_REASON_CANCEL_REQUESTED, 0);
        memory::Delete<>(memory::KernelCommonAllocatorV, context);
    }

    static void notify_watch(void *opaque, u64 token, void *cancel_context,
                             const service::directory::publication_snapshot &snapshot)
    {
        auto *context = static_cast<watch_context *>(opaque);
        if (context == nullptr || !context->state)
        {
            memory::Delete<>(memory::KernelCommonAllocatorV, context);
            return;
        }
        auto state = context->state;
        state->clear_deferred_cancel(cancel_context, token);
        naos::system::ServiceDirectory::watch_publication_response response{};
        response.value.publication_id = snapshot.publication_id;
        response.value.kind = snapshot.kind;
        response.value.binding = snapshot.binding;
        memory::intrinsic::copy(response.value.protocol_uuid.data(), snapshot.protocol_uuid.bytes,
                                sizeof(snapshot.protocol_uuid.bytes));
        response.value.revision = snapshot.revision;
        response.value.features = snapshot.features;
        response.value.owner_pid = snapshot.owner_pid;
        response.value.owner_instance = snapshot.owner_instance;
        freelibcxx::vector<byte> bytes(memory::MemoryAllocatorV);
        u64 written = 0;
        bool encoded = naos::system::ServiceDirectory::encode_watch_publication_response(nullptr, 0, response, written);
        if ((!encoded && written == 0) || written > NA_CHANNEL_MAX_MESSAGE_BYTES)
            encoded = false;
        else
        {
            encoded = true;
            bytes.ensure(written);
            if (bytes.capacity() >= written)
            {
                bytes.resize(written, byte{});
                const u64 capacity = written;
                encoded = naos::system::ServiceDirectory::encode_watch_publication_response(
                    reinterpret_cast<u8 *>(bytes.data()), capacity, response, written);
            }
            else
                encoded = false;
        }
        capability::transfer_record_list resources(memory::KernelCommonAllocatorV);
        if (!encoded || !state->complete_reply(std::move(bytes), std::move(resources)))
        {
            freelibcxx::vector<byte> empty_bytes(memory::MemoryAllocatorV);
            capability::transfer_record_list empty_resources(memory::KernelCommonAllocatorV);
            state->complete_reply(std::move(empty_bytes), std::move(empty_resources), ENOMEM);
        }
        memory::Delete<>(memory::KernelCommonAllocatorV, context);
    }

    na_status_t invalid_request() { return NA_STATUS_INVALID_MESSAGE; }

    kernel_dispatch::method_result register_(const naos::system::ServiceDirectory::register_request &request,
                                             naos::system::ServiceDirectory::register_response &,
                                             capability::transfer_record_list &resources,
                                             capability::transfer_record_list &)
    {
        if (request.service.value >= resources.size())
            return kernel_dispatch::method_result::error(EINVAL);
        if (!service_directory_mutation_allowed(directory, request.uri.data, request.uri.size, protocol_rights))
            return kernel_dispatch::method_result::error(EACCES);
        const auto result =
            directory.register_service(reinterpret_cast<const char *>(request.uri.data), request.uri.size,
                                       resources.at(request.service.value), false, caller->pid);
        return result == 0 ? kernel_dispatch::method_result::success() : kernel_dispatch::method_result::error(result);
    }

    kernel_dispatch::method_result resolve(const naos::system::ServiceDirectory::resolve_request &request,
                                           naos::system::ServiceDirectory::resolve_response &response,
                                           const capability::transfer_record_list &,
                                           capability::transfer_record_list &response_resources)
    {
        capability::transferred_resource resource;
        const auto *uri = reinterpret_cast<const char *>(request.uri.data);
        const auto expected = boot::expected_publication(caller, uri, request.uri.size);
        const auto result = directory.resolve_service(uri, request.uri.size, resource, expected);
        if (result != 0)
            return kernel_dispatch::method_result::error(result);
        response.service.value = 0;
        response_resources.push_back(capability::transfer_record(NA_HANDLE_INVALID, true, std::move(resource)));
        return kernel_dispatch::method_result::success();
    }

    kernel_dispatch::method_result
    resolve_expected(const naos::system::ServiceDirectory::resolve_expected_request &request,
                     naos::system::ServiceDirectory::resolve_expected_response &response,
                     const capability::transfer_record_list &, capability::transfer_record_list &response_resources)
    {
        capability::transferred_resource resource;
        const auto *uri = reinterpret_cast<const char *>(request.uri.data);
        const auto expected = boot::expected_publication(caller, uri, request.uri.size);
        if (expected != 0 && expected != request.expected_publication_id)
            return kernel_dispatch::method_result::error(ESTALE);
        const auto result = directory.resolve_service(uri, request.uri.size, resource, request.expected_publication_id);
        if (result != 0)
            return kernel_dispatch::method_result::error(result);
        response.service.value = 0;
        response_resources.push_back(capability::transfer_record(NA_HANDLE_INVALID, true, std::move(resource)));
        return kernel_dispatch::method_result::success();
    }

    kernel_dispatch::method_result unregister(const naos::system::ServiceDirectory::unregister_request &request,
                                              naos::system::ServiceDirectory::unregister_response &,
                                              const capability::transfer_record_list &,
                                              capability::transfer_record_list &)
    {
        if (!service_directory_mutation_allowed(directory, request.uri.data, request.uri.size, protocol_rights))
            return kernel_dispatch::method_result::error(EACCES);
        const auto result = directory.unregister_service(reinterpret_cast<const char *>(request.uri.data),
                                                         request.uri.size, caller->pid);
        return result == 0 ? kernel_dispatch::method_result::success() : kernel_dispatch::method_result::error(result);
    }

    kernel_dispatch::method_result list(const naos::system::ServiceDirectory::list_request &request,
                                        naos::system::ServiceDirectory::list_response &response,
                                        capability::transfer_record_list &resources, capability::transfer_record_list &)
    {
        if (request.requested_bytes > max_kernel_payload)
            return kernel_dispatch::method_result::error(EINVAL);
        u64 region_offset = 0;
        auto *region =
            request_region_object(resources, request.buffer.value, NA_MEMORY_RIGHT_MAP | NA_MEMORY_RIGHT_WRITE, 0,
                                  request.requested_bytes, region_offset);
        if (region == nullptr || !region->writable(region_offset, request.requested_bytes))
            return kernel_dispatch::method_result::error(EINVAL);

        freelibcxx::vector<byte> records(memory::MemoryAllocatorV);
        u64 next = 0;
        u64 count = 0;
        const auto result =
            directory.list_services(nullptr, 0, request.offset, request.requested_bytes, records, next, count);
        if (result != 0)
            return kernel_dispatch::method_result::error(result);
        u64 written_bytes = 0;
        if (region->write(region_offset, records.data(), records.size(), written_bytes) != NA_STATUS_OK)
            return kernel_dispatch::method_result::error(EINVAL);
        response.next = next;
        response.count = count;
        response.bytes = written_bytes;
        return kernel_dispatch::method_result::success();
    }

    kernel_dispatch::method_result list_prefix(const naos::system::ServiceDirectory::list_prefix_request &request,
                                               naos::system::ServiceDirectory::list_prefix_response &response,
                                               capability::transfer_record_list &resources,
                                               capability::transfer_record_list &)
    {
        if (request.requested_bytes > max_kernel_payload)
            return kernel_dispatch::method_result::error(EINVAL);
        u64 region_offset = 0;
        auto *region =
            request_region_object(resources, request.buffer.value, NA_MEMORY_RIGHT_MAP | NA_MEMORY_RIGHT_WRITE, 0,
                                  request.requested_bytes, region_offset);
        if (region == nullptr || !region->writable(region_offset, request.requested_bytes))
            return kernel_dispatch::method_result::error(EINVAL);

        freelibcxx::vector<byte> records(memory::MemoryAllocatorV);
        u64 next = 0;
        u64 count = 0;
        const auto result =
            directory.list_services(reinterpret_cast<const char *>(request.prefix.data), request.prefix.size,
                                    request.offset, request.requested_bytes, records, next, count);
        if (result != 0)
            return kernel_dispatch::method_result::error(result);
        u64 written_bytes = 0;
        if (region->write(region_offset, records.data(), records.size(), written_bytes) != NA_STATUS_OK)
            return kernel_dispatch::method_result::error(EINVAL);
        response.next = next;
        response.count = count;
        response.bytes = written_bytes;
        return kernel_dispatch::method_result::success();
    }

    kernel_dispatch::method_result listen(const naos::system::ServiceDirectory::listen_request &request,
                                          naos::system::ServiceDirectory::listen_response &,
                                          capability::transfer_record_list &resources,
                                          capability::transfer_record_list &)
    {
        if (request.listener.value >= resources.size() || request.descriptor.value >= resources.size() ||
            request.listener.value == request.descriptor.value)
            return kernel_dispatch::method_result::error(EINVAL);
        if (!service_directory_mutation_allowed(directory, request.uri.data, request.uri.size, protocol_rights))
            return kernel_dispatch::method_result::error(EACCES);
        khandle send_endpoint = resources.at(request.listener.value).resource.take_object_to_table();
        khandle descriptor = resources.at(request.descriptor.value).resource.take_object_to_table();
        const auto result =
            directory.listen_service(reinterpret_cast<const char *>(request.uri.data), request.uri.size,
                                     std::move(send_endpoint), std::move(descriptor), request.max_pending, caller->pid);
        return result == 0 ? kernel_dispatch::method_result::success() : kernel_dispatch::method_result::error(result);
    }

    kernel_dispatch::method_result connect(const naos::system::ServiceDirectory::connect_request &request,
                                           naos::system::ServiceDirectory::connect_response &response,
                                           const capability::transfer_record_list &,
                                           capability::transfer_record_list &response_resources)
    {
        na_uuid_t expected_uuid{};
        memory::intrinsic::copy(expected_uuid.bytes, request.expected_uuid.data(), sizeof(expected_uuid.bytes));
        capability::transferred_resource client_resource;
        response.client.value = 0;
        const auto *uri = reinterpret_cast<const char *>(request.uri.data);
        const auto expected = boot::expected_publication(caller, uri, request.uri.size);
        const auto result = directory.connect_service(uri, request.uri.size, expected_uuid, request.requested_rights,
                                                      request.requested_revision, request.requested_features, caller,
                                                      client_resource, response.revision, response.features, expected);
        if (result != 0)
            return kernel_dispatch::method_result::error(result);
        response_resources.push_back(capability::transfer_record(NA_HANDLE_INVALID, true, std::move(client_resource)));
        return kernel_dispatch::method_result::success();
    }

    kernel_dispatch::method_result
    connect_expected(const naos::system::ServiceDirectory::connect_expected_request &request,
                     naos::system::ServiceDirectory::connect_expected_response &response,
                     const capability::transfer_record_list &, capability::transfer_record_list &response_resources)
    {
        na_uuid_t expected_uuid{};
        memory::intrinsic::copy(expected_uuid.bytes, request.expected_uuid.data(), sizeof(expected_uuid.bytes));
        capability::transferred_resource client_resource;
        response.client.value = 0;
        const auto *uri = reinterpret_cast<const char *>(request.uri.data);
        const auto expected = boot::expected_publication(caller, uri, request.uri.size);
        if (expected != 0 && expected != request.expected_publication_id)
            return kernel_dispatch::method_result::error(ESTALE);
        const auto result =
            directory.connect_service(uri, request.uri.size, expected_uuid, request.requested_rights,
                                      request.requested_revision, request.requested_features, caller, client_resource,
                                      response.revision, response.features, request.expected_publication_id);
        if (result != 0)
            return kernel_dispatch::method_result::error(result);
        response_resources.push_back(capability::transfer_record(NA_HANDLE_INVALID, true, std::move(client_resource)));
        return kernel_dispatch::method_result::success();
    }

    kernel_dispatch::method_result
    inspect_publication(const naos::system::ServiceDirectory::inspect_publication_request &request,
                        naos::system::ServiceDirectory::inspect_publication_response &response,
                        const capability::transfer_record_list &, capability::transfer_record_list &)
    {
        service::directory::publication_snapshot snapshot{};
        const auto result =
            directory.inspect_publication(reinterpret_cast<const char *>(request.uri.data), request.uri.size, snapshot);
        if (result != 0)
            return kernel_dispatch::method_result::error(result);
        response.value.publication_id = snapshot.publication_id;
        response.value.kind = snapshot.kind;
        response.value.binding = snapshot.binding;
        memory::intrinsic::copy(response.value.protocol_uuid.data(), snapshot.protocol_uuid.bytes,
                                sizeof(snapshot.protocol_uuid.bytes));
        response.value.revision = snapshot.revision;
        response.value.features = snapshot.features;
        response.value.owner_pid = snapshot.owner_pid;
        response.value.owner_instance = snapshot.owner_instance;
        return kernel_dispatch::method_result::success();
    }

    kernel_dispatch::method_result
    watch_publication(const naos::system::ServiceDirectory::watch_publication_request &request,
                      naos::system::ServiceDirectory::watch_publication_response &response,
                      const capability::transfer_record_list &, capability::transfer_record_list &)
    {
        auto retained = state.retain_self();
        if (!retained)
            return kernel_dispatch::method_result::error(ENOMEM);
        auto *watch = memory::New<watch_context>(memory::KernelCommonAllocatorV, retained);
        if (watch == nullptr)
            return kernel_dispatch::method_result::error(ENOMEM);
        state.mark_dispatch_deferred();
        service::directory::publication_snapshot snapshot{};
        bool queued = false;
        const auto result =
            directory.watch_publication(reinterpret_cast<const char *>(request.uri.data), request.uri.size,
                                        request.observed_publication_id, caller == nullptr ? 0 : caller->pid, watch,
                                        notify_watch, cancel_watch, snapshot, queued, state, directory_handle);
        if (result != 0)
        {
            state.clear_dispatch_deferred();
            memory::Delete<>(memory::KernelCommonAllocatorV, watch);
            return kernel_dispatch::method_result::error(result);
        }
        if (!queued)
        {
            state.clear_dispatch_deferred();
            memory::Delete<>(memory::KernelCommonAllocatorV, watch);
            response.value.publication_id = snapshot.publication_id;
            response.value.kind = snapshot.kind;
            response.value.binding = snapshot.binding;
            memcpy(response.value.protocol_uuid.data(), snapshot.protocol_uuid.bytes,
                   sizeof(snapshot.protocol_uuid.bytes));
            response.value.revision = snapshot.revision;
            response.value.features = snapshot.features;
            response.value.owner_pid = snapshot.owner_pid;
            response.value.owner_instance = snapshot.owner_instance;
            return kernel_dispatch::method_result::success();
        }
        return kernel_dispatch::method_result::deferred_reply();
    }

    kernel_dispatch::method_result create_view(const naos::system::ServiceDirectory::create_view_request &request,
                                               naos::system::ServiceDirectory::create_view_response &response,
                                               const capability::transfer_record_list &,
                                               capability::transfer_record_list &response_resources)
    {
        if (directory.is_typed_view())
            return kernel_dispatch::method_result::error(ENOTSUP);
        if ((meta_rights & NA_RIGHT_TRANSFER) == 0)
            return kernel_dispatch::method_result::error(EACCES);
        if (request.uri.size == 0 || request.uri.size > 255)
            return kernel_dispatch::method_result::error(EINVAL);
        const auto *uri = reinterpret_cast<const char *>(request.uri.data);
        const auto validation = directory.validate_view_uri(uri, request.uri.size);
        if (validation != 0)
            return kernel_dispatch::method_result::error(validation);
        char scoped_uri[256]{};
        memcpy(scoped_uri, uri, request.uri.size);
        const char *scoped_uris[] = {scoped_uri};
        auto view = service::directory::make_scoped_view(directory_handle, scoped_uris, 1);
        if (!view)
            return kernel_dispatch::method_result::error(ENOMEM);
        auto metadata = kernel_view_metadata(
            NA_SCOPE_SERVICE_DIRECTORY, naos::system::ServiceDirectory::protocol_uuid,
            meta_rights & (NA_RIGHT_DUPLICATE | NA_RIGHT_TRANSFER | NA_RIGHT_WAIT | NA_RIGHT_INSPECT),
            protocol_rights & NA_SERVICE_DIRECTORY_RIGHT_CREATE_VIEW, naos::system::ServiceDirectory::revision,
            naos::system::ServiceDirectory::features);
        response.view.value = 0;
        response_resources.push_back(capability::transfer_record(
            NA_HANDLE_INVALID, true,
            capability::transferred_resource(handle_t<kobject>(view.get_control()), metadata)));
        return kernel_dispatch::method_result::success();
    }

    kernel_dispatch::method_result derive_view(const naos::system::ServiceDirectory::derive_view_request &request,
                                               naos::system::ServiceDirectory::derive_view_response &response,
                                               capability::transfer_record_list &resources,
                                               capability::transfer_record_list &response_resources)
    {
        constexpr u32 max_entries = 512;
        constexpr u32 max_table_bytes = 256 * 1024;
        constexpr u32 fixed_bytes = 60;
        if ((protocol_rights & NA_SERVICE_DIRECTORY_RIGHT_CREATE_VIEW) == 0 || (meta_rights & NA_RIGHT_TRANSFER) == 0)
            return kernel_dispatch::method_result::error(EACCES);
        if (request.entry_count > max_entries || request.table_bytes > max_table_bytes)
            return kernel_dispatch::method_result::error(E2BIG);
        if ((request.entry_count == 0) != (request.table_bytes == 0))
            return kernel_dispatch::method_result::error(EINVAL);
        if (request.table.count != (request.table_bytes == 0 ? 0U : 1U))
            return kernel_dispatch::method_result::error(EINVAL);
        freelibcxx::vector<byte> table(memory::MemoryAllocatorV);
        if (request.table_bytes != 0)
        {
            const auto slot = request.table.data[0].object.value;
            if (slot >= resources.size())
                return kernel_dispatch::method_result::error(EINVAL);
            auto &source = resources.at(slot).resource;
            auto object = source.object().as<data_plane::memory_object>();
            const auto &meta = source.meta();
            if (!object || !object->immutable() ||
                (meta.meta_rights & (NA_RIGHT_DUPLICATE | NA_RIGHT_TRANSFER)) !=
                    (NA_RIGHT_DUPLICATE | NA_RIGHT_TRANSFER) ||
                (meta.protocol_rights & (NA_MEMORY_RIGHT_READ | NA_MEMORY_RIGHT_MAP)) !=
                    (NA_MEMORY_RIGHT_READ | NA_MEMORY_RIGHT_MAP) ||
                meta.view_offset > object->size() || request.table_bytes != meta.view_length ||
                request.table_bytes > object->size() - meta.view_offset)
                return kernel_dispatch::method_result::error(EACCES);
            table.ensure(request.table_bytes);
            if (table.capacity() < request.table_bytes)
                return kernel_dispatch::method_result::error(ENOMEM);
            table.resize(request.table_bytes, byte{});
            u64 actual = 0;
            if (object->read(meta.view_offset, table.data(), request.table_bytes, actual) != NA_STATUS_OK ||
                actual != request.table_bytes)
                return kernel_dispatch::method_result::error(EINVAL);
        }
        auto read_u64 = [&table](u32 offset) -> u64 {
            u64 value = 0;
            for (u32 byte_index = 0; byte_index < 8; ++byte_index)
                value |= static_cast<u64>(static_cast<u8>(table[offset + byte_index])) << (byte_index * 8);
            return value;
        };
        freelibcxx::vector<service::directory::typed_grant> grants(memory::MemoryAllocatorV);
        grants.ensure(request.entry_count);
        if (grants.capacity() < request.entry_count)
            return kernel_dispatch::method_result::error(ENOMEM);
        u32 offset = 0;
        for (u32 index = 0; index < request.entry_count; ++index)
        {
            if (request.table_bytes - offset < fixed_bytes)
                return kernel_dispatch::method_result::error(EINVAL);
            const u16 uri_bytes = static_cast<u16>(static_cast<u8>(table[offset])) |
                                  (static_cast<u16>(static_cast<u8>(table[offset + 1])) << 8);
            const auto operation = static_cast<service::directory::grant_operation>(static_cast<u8>(table[offset + 2]));
            const u8 binding = static_cast<u8>(table[offset + 3]);
            na_uuid_t uuid{};
            memory::intrinsic::copy(uuid.bytes, table.data() + offset + 4, sizeof(uuid.bytes));
            const u32 fields = offset + 20;
            const u64 min_revision = read_u64(fields);
            const u64 max_revision = read_u64(fields + 8);
            const u64 features = read_u64(fields + 16);
            const u64 allowed_protocol_rights = read_u64(fields + 24);
            const u64 allowed_meta_rights = read_u64(fields + 32);
            offset += fixed_bytes;
            constexpr u64 supported_meta_rights =
                NA_RIGHT_WAIT | NA_RIGHT_INSPECT | NA_RIGHT_DUPLICATE | NA_RIGHT_TRANSFER;
            bool has_uuid = false;
            for (const auto byte : uuid.bytes)
                has_uuid |= byte != 0;
            if (uri_bytes == 0 || uri_bytes > 255 || request.table_bytes - offset < uri_bytes || min_revision == 0 ||
                min_revision > max_revision || !has_uuid || binding == NA_BINDING_NONE || binding > NA_BINDING_EPOLL ||
                (allowed_meta_rights & ~supported_meta_rights) != 0)
                return kernel_dispatch::method_result::error(EINVAL);
            if (operation < service::directory::grant_operation::observe ||
                operation > service::directory::grant_operation::register_service)
                return kernel_dispatch::method_result::error(EINVAL);
            const auto *uri = reinterpret_cast<const char *>(table.data() + offset);
            const auto uri_status = directory.validate_view_uri(uri, uri_bytes);
            if (uri_status != 0)
                return kernel_dispatch::method_result::error(uri_status);
            if (operation == service::directory::grant_operation::observe &&
                (protocol_rights & NA_SERVICE_DIRECTORY_RIGHT_OBSERVE) == 0)
                return kernel_dispatch::method_result::error(EACCES);
            if ((operation == service::directory::grant_operation::listen ||
                 operation == service::directory::grant_operation::register_service) &&
                !service_directory_mutation_allowed(directory, uri, uri_bytes, protocol_rights))
                return kernel_dispatch::method_result::error(EACCES);
            for (const auto &existing : grants)
                if (existing.operation == operation && existing.uri.size() == uri_bytes &&
                    memcmp(existing.uri.data(), uri, uri_bytes) == 0)
                    return kernel_dispatch::method_result::error(EINVAL);
            freelibcxx::string stored(memory::KernelCommonAllocatorV, uri, uri_bytes);
            if (stored.size() != uri_bytes)
                return kernel_dispatch::method_result::error(ENOMEM);
            grants.push_back(std::move(stored), operation, binding, uuid, min_revision, max_revision, features,
                             allowed_protocol_rights, allowed_meta_rights);
            offset += uri_bytes;
        }
        if (offset != request.table_bytes)
            return kernel_dispatch::method_result::error(EINVAL);
        bool has_observe = false;
        for (const auto &grant : grants)
            has_observe |= grant.operation == service::directory::grant_operation::observe;
        auto view = service::directory::make_typed_view(directory_handle, std::move(grants));
        if (!view)
            return kernel_dispatch::method_result::error(EACCES);
        u64 derived_protocol_rights =
            NA_PROTOCOL_RIGHT_INVOKE | (protocol_rights & NA_SERVICE_DIRECTORY_RIGHT_CREATE_VIEW);
        if (has_observe)
            derived_protocol_rights |= NA_SERVICE_DIRECTORY_RIGHT_OBSERVE;
        auto metadata = kernel_view_metadata(
            NA_SCOPE_SERVICE_DIRECTORY, naos::system::ServiceDirectory::protocol_uuid,
            meta_rights & (NA_RIGHT_DUPLICATE | NA_RIGHT_TRANSFER | NA_RIGHT_WAIT | NA_RIGHT_INSPECT),
            derived_protocol_rights, naos::system::ServiceDirectory::revision,
            naos::system::ServiceDirectory::features);
        response.view.value = 0;
        response_resources.push_back(capability::transfer_record(
            NA_HANDLE_INVALID, true,
            capability::transferred_resource(handle_t<kobject>(view.get_control()), metadata)));
        return kernel_dispatch::method_result::success();
    }
};

na_status_t publish_service_directory_call(invocation_state &state, service::directory &directory,
                                           const handle_t<service::directory> &directory_handle, u64 method_id,
                                           const freelibcxx::vector<byte> &request,
                                           capability::transfer_record_list &resources, u64 protocol_rights,
                                           u64 meta_rights, task::process_t *caller)
{
    service_directory_kernel_handler handler{state, directory, directory_handle, protocol_rights, meta_rights, caller};
    return naos::system::ServiceDirectory::ServiceDirectoryKernelDispatcher::dispatch(handler, state, method_id,
                                                                                      request, resources);
}

struct system_status_kernel_handler
{
    na_status_t invalid_request() { return NA_STATUS_INVALID_MESSAGE; }

    kernel_dispatch::method_result list_processes(const naos::system::SystemStatus::list_processes_request &request,
                                                  naos::system::SystemStatus::list_processes_response &response,
                                                  const capability::transfer_record_list &,
                                                  capability::transfer_record_list &response_resources)
    {
        freelibcxx::vector<task::process_snapshot_entry> entries(memory::KernelCommonAllocatorV);
        process_id next_pid = 0;
        const auto status = task::open_process_snapshot(request.after_pid, 64, entries, next_pid);
        if (status != 0)
            return kernel_dispatch::method_result::error(status);

        response.next_after_pid = next_pid;
        response.processes.data = response.processes_storage.data();
        response.processes.count = static_cast<u32>(entries.size());
        for (u32 index = 0; index < response.processes.count; index++)
        {
            response.processes.data[index].pid = entries[index].pid;
            response.processes.data[index].process.value = index;
        }

        const auto process_meta = kernel_view_metadata(
            NA_SCOPE_PROCESS, naos::system::Process::protocol_uuid, NA_RIGHT_TRANSFER | NA_RIGHT_INSPECT,
            NA_PROCESS_RIGHT_INSPECT, naos::system::Process::revision, naos::system::Process::features);
        for (auto &entry : entries)
        {
            response_resources.push_back(capability::transfer_record(
                NA_HANDLE_INVALID, true, capability::transferred_resource(std::move(entry.object), process_meta)));
        }
        return kernel_dispatch::method_result::success();
    }

    kernel_dispatch::method_result get(const naos::system::SystemStatus::get_request &,
                                       naos::system::SystemStatus::get_response &response,
                                       const capability::transfer_record_list &, capability::transfer_record_list &)
    {
        const auto allocator = memory::allocator_status();
        task::memory_accounting_t accounting;
        task::get_system_memory_accounting(accounting);
        response.value.sample_sequence = status_sample_sequence.fetch_add(1, std::memory_order_relaxed) + 1;
        response.value.sample_time_us = timer::get_high_resolution_time();
        response.value.page_size = memory::page_size;
        response.value.physical_pages = allocator.physical_pages;
        response.value.usable_pages = allocator.usable_pages;
        response.value.reserved_pages = allocator.reserved_pages;
        response.value.free_pages = allocator.free_pages;
        response.value.available_pages = allocator.available_pages;
        response.value.anonymous_pages = accounting.anonymous_pages;
        response.value.file_cache_pages = accounting.file_cache_pages;
        response.value.shared_pages = accounting.shared_pages;
        response.value.reclaimable_pages = allocator.available_pages - allocator.free_pages;
        response.value.kernel_reclaimable_pages = 0;
        const u64 allocated_pages =
            allocator.usable_pages > allocator.free_pages ? allocator.usable_pages - allocator.free_pages : 0;
        // User mappings are currently reported as mapping counts, so this is a
        // conservative attribution rather than a unique-frame total when shared mappings exist.
        response.value.kernel_pages =
            allocated_pages > accounting.rss_pages ? allocated_pages - accounting.rss_pages : 0;
        response.value.kernel_unreclaimable_pages = response.value.kernel_pages;
        response.value.user_resident_pages = accounting.rss_pages;
        response.value.user_committed_pages = accounting.committed_pages;
        response.value.committed_pages = accounting.committed_pages;
        response.value.commit_limit_pages = allocator.usable_pages;
        // Swap is a deliberate ABI placeholder. NaOS has no swap backend yet.
        response.value.swap_total_pages = 0;
        response.value.swap_free_pages = 0;
        response.value.swap_used_pages = 0;
        response.value.process_count = accounting.process_count;
        response.value.thread_count = accounting.thread_count;
        response.value.vma_count = accounting.vma_count;
        response.value.page_faults = accounting.page_faults;
        response.value.allocation_failures = 0;
        response.value.flags = 0;
        return kernel_dispatch::method_result::success();
    }
};

struct boot_launch_handler
{
    boot::launch_control &authority;
    task::process_t *caller;
    u32 staged_generation = 0;

    na_status_t invalid_request() { return NA_STATUS_INVALID_MESSAGE; }

    static void finish_stage(void *context, bool committed)
    {
        auto &handler = *static_cast<boot_launch_handler *>(context);
        if (!committed)
            handler.authority.abort_staging(handler.staged_generation);
    }

    static bool valid_image_path(const u8 *path, u32 length)
    {
        if (path == nullptr || length < 2 || length > 4095 || path[0] != '/' || path[length - 1] == '/')
            return false;
        u32 segment = 1;
        for (u32 index = 1; index <= length; ++index)
        {
            if (index != length && path[index] != 0 && path[index] != '/')
                continue;
            if (index != length && path[index] == 0)
                return false;
            const u32 segment_length = index - segment;
            if (segment_length == 0)
                return false;
            if ((segment_length == 1 && path[segment] == '.') ||
                (segment_length == 2 && path[segment] == '.' && path[segment + 1] == '.'))
                return false;
            if (index != length)
                segment = index + 1;
        }
        return true;
    }

    static bool valid_directory_resource(const capability::transferred_resource &resource)
    {
        return resource.valid() && resource.meta().binding == NA_BINDING_CLIENT_END &&
               resource.meta().scope == NA_SCOPE_DIRECTORY &&
               memcmp(resource.meta().protocol_uuid.bytes, naos::system::Directory::protocol_uuid.bytes,
                      sizeof(na_uuid_t)) == 0;
    }

    static bool valid_stream_resource(const capability::transferred_resource &resource)
    {
        return resource.valid() &&
               ((resource.meta().binding == NA_BINDING_KERNEL_VIEW && resource.meta().scope == NA_SCOPE_STREAM &&
                 memcmp(resource.meta().protocol_uuid.bytes, naos::system::Stream::protocol_uuid.bytes,
                        sizeof(na_uuid_t)) == 0) ||
                (resource.meta().binding == NA_BINDING_CLIENT_END && resource.meta().scope == NA_SCOPE_TERMINAL_SLAVE &&
                 memcmp(resource.meta().protocol_uuid.bytes, naos::system::TerminalSlave::protocol_uuid.bytes,
                        sizeof(na_uuid_t)) == 0));
    }

    static naos::data_plane::memory_object *validate_immutable_memory(const capability::transferred_resource &resource,
                                                                      u64 required_rights)
    {
        auto object_handle = resource.object().as<naos::data_plane::memory_object>();
        auto *object = object_handle ? &*object_handle : nullptr;
        const auto &meta = resource.meta();
        if (object == nullptr || meta.binding != NA_BINDING_MEMORY_OBJECT || meta.scope != NA_SCOPE_MEMORY_OBJECT ||
            (meta.meta_rights & NA_RIGHT_DUPLICATE) == 0 ||
            (meta.protocol_rights & required_rights) != required_rights || !object->immutable() ||
            meta.view_offset != 0 || (meta.view_length != 0 && meta.view_length != object->size()))
            return nullptr;
        return object;
    }

    static i64 read_grants(const capability::transferred_resource &resource, u32 grant_count,
                           freelibcxx::vector<service::directory::typed_grant> &grants)
    {
        constexpr u32 max_entries = 512;
        constexpr u32 fixed_bytes = 60;
        if (grant_count > max_entries)
            return E2BIG;
        auto *object = validate_immutable_memory(resource, NA_MEMORY_RIGHT_READ | NA_MEMORY_RIGHT_MAP);
        if (object == nullptr)
            return EACCES;
        const u64 table_bytes = resource.meta().view_length == 0 ? object->size() : resource.meta().view_length;
        if (table_bytes > 256 * 1024)
            return E2BIG;
        if ((grant_count == 0) != (table_bytes == 0))
            return EINVAL;
        freelibcxx::vector<byte> table(memory::MemoryAllocatorV);
        if (!table.ensure(table_bytes) || table.capacity() < table_bytes)
            return ENOMEM;
        table.resize(table_bytes, byte{});
        u64 actual = 0;
        if (table_bytes != 0 && (object->read(resource.meta().view_offset, table.data(), table_bytes, actual,
                                              resource.object()) != NA_STATUS_OK ||
                                 actual != table_bytes))
            return EIO;
        if (!grants.ensure(grant_count) || grants.capacity() < grant_count)
            return ENOMEM;
        auto read_u64 = [&table](u32 offset) {
            u64 value = 0;
            for (u32 index = 0; index < 8; ++index)
                value |= static_cast<u64>(static_cast<u8>(table[offset + index])) << (index * 8);
            return value;
        };
        u32 offset = 0;
        for (u32 index = 0; index < grant_count; ++index)
        {
            if (table_bytes - offset < fixed_bytes)
                return EINVAL;
            const u16 uri_bytes = static_cast<u16>(static_cast<u8>(table[offset])) |
                                  (static_cast<u16>(static_cast<u8>(table[offset + 1])) << 8);
            const auto operation = static_cast<service::directory::grant_operation>(static_cast<u8>(table[offset + 2]));
            const u8 binding = static_cast<u8>(table[offset + 3]);
            na_uuid_t uuid{};
            memory::intrinsic::copy(uuid.bytes, table.data() + offset + 4, sizeof(uuid.bytes));
            const u32 fields = offset + 20;
            const u64 min_revision = read_u64(fields);
            const u64 max_revision = read_u64(fields + 8);
            const u64 features = read_u64(fields + 16);
            const u64 protocol_rights = read_u64(fields + 24);
            const u64 meta_rights = read_u64(fields + 32);
            offset += fixed_bytes;
            if (uri_bytes == 0 || uri_bytes > 255 || table_bytes - offset < uri_bytes || min_revision == 0 ||
                binding < NA_BINDING_CLIENT_END || binding > NA_BINDING_EPOLL || min_revision > max_revision ||
                operation < service::directory::grant_operation::observe ||
                operation > service::directory::grant_operation::register_service)
                return EINVAL;
            bool has_protocol_uuid = false;
            for (const auto uuid_byte : uuid.bytes)
                has_protocol_uuid |= uuid_byte != 0;
            if (!has_protocol_uuid)
                return EINVAL;
            const auto *uri = reinterpret_cast<const char *>(table.data() + offset);
            if (!service::directory::is_canonical_uri(uri, uri_bytes))
                return EINVAL;
            for (const auto &existing : grants)
                if (existing.operation == operation && existing.uri.size() == uri_bytes &&
                    memcmp(existing.uri.data(), uri, uri_bytes) == 0)
                    return EINVAL;
            freelibcxx::string stored(memory::KernelCommonAllocatorV, uri, uri_bytes);
            if (stored.size() != uri_bytes)
                return ENOMEM;
            grants.push_back(std::move(stored), operation, binding, uuid, min_revision, max_revision, features,
                             protocol_rights, meta_rights);
            offset += uri_bytes;
        }
        return offset == table_bytes ? 0 : EINVAL;
    }

    static bool matches_dependencies(const freelibcxx::vector<boot::expected_dependency> &staged,
                                     const freelibcxx::vector<boot::expected_dependency> &requested)
    {
        for (const auto &expected : staged)
        {
            bool found = false;
            for (const auto &actual : requested)
                if (expected.uri.size() == actual.uri.size() &&
                    memcmp(expected.uri.data(), actual.uri.data(), expected.uri.size()) == 0 &&
                    actual.publication_id != 0)
                {
                    found = true;
                    break;
                }
            if (!found && expected.publication_id == 0)
                return false;
        }
        for (const auto &actual : requested)
        {
            bool found = false;
            for (const auto &expected : staged)
                if (expected.uri.size() == actual.uri.size() &&
                    memcmp(expected.uri.data(), actual.uri.data(), expected.uri.size()) == 0)
                {
                    found = true;
                    break;
                }
            if (!found)
                return false;
        }
        return true;
    }
    kernel_dispatch::method_result prepare_early(const naos::system::BootLaunchControl::prepare_early_request &request,
                                                 naos::system::BootLaunchControl::prepare_early_response &response,
                                                 const capability::transfer_record_list &resources,
                                                 capability::transfer_record_list &reply)
    {
        if (!authority.authorizes(caller))
            return kernel_dispatch::method_result::error(EACCES);
        if (request.argv_env.value >= resources.size() || request.stdin_stream.value >= resources.size() ||
            request.stdout_stream.value >= resources.size() || request.stderr_stream.value >= resources.size() ||
            request.derive_views > 1 || request.allow_process_spawn > 1 ||
            request.grants.count != (request.grant_count == 0 ? 0U : 1U) ||
            (request.grants.count != 0 && request.grants.data[0].object.value >= resources.size()))
            return kernel_dispatch::method_result::error(EINVAL);
        if (!reply.ensure(1))
            return kernel_dispatch::method_result::error(ENOMEM);
        freelibcxx::vector<service::directory::typed_grant> grants(memory::MemoryAllocatorV);
        i64 result = 0;
        if (request.grants.count != 0)
        {
            const auto &grant_table = resources.at(request.grants.data[0].object.value).resource;
            result = read_grants(grant_table, request.grant_count, grants);
            if (result != 0)
                return kernel_dispatch::method_result::error(result);
        }
        freelibcxx::vector<boot::expected_dependency> dependencies(memory::MemoryAllocatorV);
        result = boot::decode_dependencies(reinterpret_cast<const u8 *>(request.dependencies.data),
                                           request.dependencies.size, request.dependency_count, dependencies);
        if (result != 0)
            return kernel_dispatch::method_result::error(result);
        const boot::bootstrap_resources inherited{nullptr, nullptr, &resources.at(request.stdin_stream.value).resource,
                                                  &resources.at(request.stdout_stream.value).resource,
                                                  &resources.at(request.stderr_stream.value).resource};
        boot::fixed_stdio fixed;
        boot::bootstrap_resources bootstrap;
        const auto stdio = boot::choose_stdio(request.stdin_source, request.stdout_source, request.stderr_source,
                                              inherited, fixed, bootstrap);
        if (stdio != NA_STATUS_OK)
            return kernel_dispatch::method_result::error(stdio == NA_STATUS_RESOURCE_EXHAUSTED ? ENOMEM : EINVAL);
        task::process_t *child = nullptr;
        const auto prepared = boot::prepare_early_role(
            request.role, *caller, resources.at(request.argv_env.value).resource, bootstrap, std::move(grants),
            request.derive_views != 0, request.allow_process_spawn != 0, child);
        if (prepared != NA_STATUS_OK)
        {
            switch (prepared)
            {
                case NA_STATUS_ACCESS_DENIED:
                    return kernel_dispatch::method_result::error(EACCES);
                case NA_STATUS_ALREADY_CONSUMED:
                    return kernel_dispatch::method_result::error(EBUSY);
                case NA_STATUS_RESOURCE_EXHAUSTED:
                    return kernel_dispatch::method_result::error(ENOMEM);
                case NA_STATUS_IO_ERROR:
                    return kernel_dispatch::method_result::error(EIO);
                default:
                    return kernel_dispatch::method_result::error(EINVAL);
            }
        }
        result = boot::bind_dependencies(*child, std::move(dependencies));
        if (result != 0)
        {
            task::abort_unstarted_process(child);
            return kernel_dispatch::method_result::error(result);
        }
        auto object = handle_t<task::process_object>::make(child);
        if (!object)
        {
            task::abort_unstarted_process(child);
            return kernel_dispatch::method_result::error(ENOMEM);
        }
        auto meta =
            kernel_view_metadata(NA_SCOPE_PROCESS, naos::system::Process::protocol_uuid,
                                 NA_RIGHT_WAIT | NA_RIGHT_INSPECT | NA_RIGHT_DUPLICATE | NA_RIGHT_TRANSFER,
                                 NA_PROTOCOL_RIGHT_INVOKE | NA_PROCESS_RIGHT_WAIT | NA_PROCESS_RIGHT_INSPECT |
                                     NA_PROCESS_RIGHT_JOB_CONTROL | NA_PROCESS_RIGHT_START | NA_PROCESS_RIGHT_TERMINATE,
                                 naos::system::Process::revision, naos::system::Process::features);
        response.process.value = 0;
        response.pid = child->pid;
        response.instance_id = child->pid;
        reply.push_back(capability::transfer_record(
            NA_HANDLE_INVALID, true, capability::transferred_resource(khandle(object.get_control()), meta)));
        return kernel_dispatch::method_result::success();
    }
    kernel_dispatch::method_result
    activate_boot_manager(const naos::system::BootLaunchControl::activate_boot_manager_request &request,
                          naos::system::BootLaunchControl::activate_boot_manager_response &response,
                          const capability::transfer_record_list &resources, capability::transfer_record_list &reply)
    {
        if (!authority.authorizes(caller))
            return kernel_dispatch::method_result::error(EACCES);
        if (request.derive_views > 1 || request.grants.count != (request.grant_count == 0 ? 0U : 1U) ||
            (request.grants.count != 0 && request.grants.data[0].object.value >= resources.size()))
            return kernel_dispatch::method_result::error(EINVAL);
        if (!reply.ensure(1))
            return kernel_dispatch::method_result::error(ENOMEM);
        freelibcxx::vector<service::directory::typed_grant> grants(memory::MemoryAllocatorV);
        if (request.grants.count != 0)
        {
            const auto &grant_table = resources.at(request.grants.data[0].object.value).resource;
            const auto result = read_grants(grant_table, request.grant_count, grants);
            if (result != 0)
                return kernel_dispatch::method_result::error(result);
        }
        auto parent = service::directory::make_boot_manager_view(service::get_global_service_directory());
        if (!parent)
            return kernel_dispatch::method_result::error(ENOMEM);
        bool has_observe_grant = false;
        for (const auto &grant : grants)
            has_observe_grant |= grant.operation == service::directory::grant_operation::observe;
        auto view = service::directory::make_typed_view(parent, std::move(grants));
        if (!view)
            return kernel_dispatch::method_result::error(EACCES);
        const u64 protocol_rights = NA_PROTOCOL_RIGHT_INVOKE |
                                    (has_observe_grant ? NA_SERVICE_DIRECTORY_RIGHT_OBSERVE : 0) |
                                    (request.derive_views != 0 ? NA_SERVICE_DIRECTORY_RIGHT_CREATE_VIEW : 0);
        const u64 meta_rights = service::bootstrap_service_directory_meta_rights(request.derive_views != 0);
        auto metadata = kernel_view_metadata(NA_SCOPE_SERVICE_DIRECTORY, naos::system::ServiceDirectory::protocol_uuid,
                                             meta_rights, protocol_rights, naos::system::ServiceDirectory::revision,
                                             naos::system::ServiceDirectory::features);
        response.directory.value = 0;
        reply.push_back(capability::transfer_record(
            NA_HANDLE_INVALID, true,
            capability::transferred_resource(handle_t<kobject>(view.get_control()), metadata)));
        return kernel_dispatch::method_result::success();
    }
    kernel_dispatch::method_result stage_profile(const naos::system::BootLaunchControl::stage_profile_request &request,
                                                 naos::system::BootLaunchControl::stage_profile_response &,
                                                 const capability::transfer_record_list &resources,
                                                 capability::transfer_record_list &)
    {
        if (!authority.authorizes(caller))
            return kernel_dispatch::method_result::error(EACCES);
        const auto fail_stage = [this, &request](i64 error) {
            if (request.profile_kind != 3)
                authority.abort_staging(request.generation);
            return kernel_dispatch::method_result::error(error);
        };
        if (request.profile_kind < 1 || request.profile_kind > 3 || request.root_mode > 1 || request.stdin_source < 1 ||
            request.stdin_source > 2 || request.stdout_source < 1 || request.stdout_source > 2 ||
            request.stderr_source < 1 || request.stderr_source > 2 ||
            !valid_image_path(reinterpret_cast<const u8 *>(request.image_path.data), request.image_path.size) ||
            request.image_path_size != request.image_path.size || request.sealed_elf.value >= resources.size() ||
            request.argv_env.value >= resources.size() ||
            request.grants.count != (request.grant_count == 0 ? 0U : 1U) ||
            (request.grants.count != 0 && request.grants.data[0].object.value >= resources.size()))
            return fail_stage(EINVAL);
        const auto &elf = resources.at(request.sealed_elf.value).resource;
        const auto &arguments = resources.at(request.argv_env.value).resource;
        auto *elf_object = validate_immutable_memory(elf, NA_MEMORY_RIGHT_READ | NA_MEMORY_RIGHT_MAP);
        auto *argument_object = validate_immutable_memory(arguments, NA_MEMORY_RIGHT_READ | NA_MEMORY_RIGHT_MAP);
        if (elf_object == nullptr || argument_object == nullptr || elf_object->size() == 0 ||
            elf_object->size() > 64 * 1024 * 1024 || argument_object->size() > 65536)
            return fail_stage(EACCES);
        bool loader_first = false;
        const auto elf_status = boot::validate_sealed_elf(elf, loader_first);
        if (elf_status != NA_STATUS_OK)
            return fail_stage(elf_status == NA_STATUS_RESOURCE_EXHAUSTED ? ENOMEM
                              : elf_status == NA_STATUS_IO_ERROR         ? EIO
                              : elf_status == NA_STATUS_NOT_SUPPORTED    ? ENOTSUP
                                                                         : ENOEXEC);
        boot::staged_profile profile;
        profile.policy_id = request.policy_id;
        profile.profile_kind = request.profile_kind;
        profile.root_mode = request.root_mode;
        profile.stdin_source = request.stdin_source;
        profile.stdout_source = request.stdout_source;
        profile.stderr_source = request.stderr_source;
        profile.loader_first = loader_first;
        memcpy(profile.image_path, request.image_path.data, request.image_path.size);
        profile.image_path[request.image_path.size] = '\0';
        profile.elf = elf.object();
        profile.elf_meta = elf.meta();
        if (profile.elf_meta.view_length == 0)
            profile.elf_meta.view_length = elf_object->size();
        profile.arguments = arguments.object();
        profile.arguments_meta = arguments.meta();
        if (profile.arguments_meta.view_length == 0)
            profile.arguments_meta.view_length = argument_object->size();
        task::process_args_ptr validated_arguments;
        const auto argument_status = boot::decode_arguments(
            profile.image_path, capability::transferred_resource(profile.arguments, profile.arguments_meta),
            validated_arguments);
        if (argument_status != NA_STATUS_OK)
            return fail_stage(argument_status == NA_STATUS_RESOURCE_EXHAUSTED ? ENOMEM : EINVAL);
        auto decoded =
            boot::decode_dependencies(reinterpret_cast<const u8 *>(request.dependencies.data),
                                      request.dependencies.size, request.dependency_count, profile.dependencies, true);
        if (decoded != 0)
            return fail_stage(decoded);
        if (request.grants.count != 0)
        {
            const auto &grant_table = resources.at(request.grants.data[0].object.value).resource;
            decoded = read_grants(grant_table, request.grant_count, profile.grants);
            if (decoded != 0)
                return fail_stage(decoded);
        }
        for (const auto &grant : profile.grants)
            profile.has_observe_grant |= grant.operation == service::directory::grant_operation::observe;
        auto global_directory = service::get_global_service_directory();
        if (!global_directory)
            return fail_stage(EIO);
        profile.service_view = service::directory::make_typed_view(global_directory, std::move(profile.grants));
        if (!profile.service_view)
            return fail_stage(EACCES);
        decoded = authority.stage(request.generation, std::move(profile));
        if (decoded != 0)
        {
            if (request.profile_kind != 3)
                authority.abort_staging(request.generation);
            return kernel_dispatch::method_result::error(decoded);
        }
        staged_generation = request.generation;
        return kernel_dispatch::method_result::success_with_completion(this, finish_stage);
    }
    kernel_dispatch::method_result
    commit_profiles(const naos::system::BootLaunchControl::commit_profiles_request &request,
                    naos::system::BootLaunchControl::commit_profiles_response &,
                    const capability::transfer_record_list &resources, capability::transfer_record_list &)
    {
        if (!authority.authorizes(caller))
            return kernel_dispatch::method_result::error(EACCES);
        const auto fail_commit = [this, &request](i64 error) {
            authority.abort_staging(request.generation);
            return kernel_dispatch::method_result::error(error);
        };
        if (request.initd.value >= resources.size())
            return fail_commit(EINVAL);
        const auto &resource = resources.at(request.initd.value).resource;
        auto object_handle = resource.object().as<task::process_object>();
        auto *object = object_handle ? &*object_handle : nullptr;
        if (object == nullptr || resource.meta().binding != NA_BINDING_KERNEL_VIEW ||
            resource.meta().scope != NA_SCOPE_PROCESS ||
            memcmp(resource.meta().protocol_uuid.bytes, naos::system::Process::protocol_uuid.bytes,
                   sizeof(na_uuid_t)) != 0 ||
            (resource.meta().meta_rights & (NA_RIGHT_INSPECT | NA_RIGHT_DUPLICATE)) !=
                (NA_RIGHT_INSPECT | NA_RIGHT_DUPLICATE) ||
            (resource.meta().protocol_rights & NA_PROCESS_RIGHT_INSPECT) == 0)
            return fail_commit(EACCES);
        const auto result = authority.commit(request.generation, object->process(), request.profile_count, caller);
        if (result != 0)
            authority.abort_staging(request.generation);
        return result == 0 ? kernel_dispatch::method_result::success() : kernel_dispatch::method_result::error(result);
    }
    kernel_dispatch::method_result
    prepare_system(const naos::system::BootLaunchControl::prepare_system_request &request,
                   naos::system::BootLaunchControl::prepare_system_response &response,
                   const capability::transfer_record_list &resources, capability::transfer_record_list &reply)
    {
        if (!authority.authorizes(caller))
            return kernel_dispatch::method_result::error(EACCES);
        if (request.initd.value >= resources.size() || request.roots.count > 1 || request.stdio.count > 3 ||
            !reply.ensure(1))
            return kernel_dispatch::method_result::error(EINVAL);
        const auto &initd_resource = resources.at(request.initd.value).resource;
        auto initd_object_handle = initd_resource.object().as<task::process_object>();
        auto *initd_object = initd_object_handle ? &*initd_object_handle : nullptr;
        if (initd_object == nullptr || initd_resource.meta().binding != NA_BINDING_KERNEL_VIEW ||
            initd_resource.meta().scope != NA_SCOPE_PROCESS ||
            memcmp(initd_resource.meta().protocol_uuid.bytes, naos::system::Process::protocol_uuid.bytes,
                   sizeof(na_uuid_t)) != 0 ||
            (initd_resource.meta().meta_rights & (NA_RIGHT_INSPECT | NA_RIGHT_DUPLICATE)) !=
                (NA_RIGHT_INSPECT | NA_RIGHT_DUPLICATE) ||
            (initd_resource.meta().protocol_rights & NA_PROCESS_RIGHT_INSPECT) == 0)
            return kernel_dispatch::method_result::error(EACCES);
        auto *initd = initd_object->process();
        boot::staged_profile profile;
        const auto copied = authority.copy_committed_profile(request.generation, request.policy_id, initd, profile);
        if (copied != 0)
            return kernel_dispatch::method_result::error(copied);
        if (request.profile_kind != profile.profile_kind || request.root_mode != profile.root_mode ||
            request.stdin_source != profile.stdin_source || request.stdout_source != profile.stdout_source ||
            request.stderr_source != profile.stderr_source)
            return kernel_dispatch::method_result::error(EACCES);
        const capability::transferred_resource *root = nullptr;
        const capability::transferred_resource *cwd = nullptr;
        if (profile.root_mode == 1)
        {
            if (request.roots.count != 1 || request.roots.data[0].root.value >= resources.size() ||
                request.roots.data[0].cwd.value >= resources.size())
                return kernel_dispatch::method_result::error(EINVAL);
            root = &resources.at(request.roots.data[0].root.value).resource;
            cwd = &resources.at(request.roots.data[0].cwd.value).resource;
            if (!valid_directory_resource(*root) || !valid_directory_resource(*cwd) ||
                root->object().get_control() == cwd->object().get_control())
                return kernel_dispatch::method_result::error(EACCES);
        }
        else if (request.roots.count != 0)
            return kernel_dispatch::method_result::error(EINVAL);

        const capability::transferred_resource *inherited_streams[3]{};
        bool used_stdio[3]{};
        for (u32 index = 0; index < request.stdio.count; ++index)
        {
            const u32 resource_index = request.stdio.data[index].stream.value;
            if (resource_index >= resources.size())
                return kernel_dispatch::method_result::error(EINVAL);
            const auto &stream = resources.at(resource_index).resource;
            if (!valid_stream_resource(stream))
                return kernel_dispatch::method_result::error(EACCES);
        }
        for (u32 slot = 0; slot < 3; ++slot)
        {
            const u8 index = request.stdio_index[slot];
            const u8 source = slot == 0   ? request.stdin_source
                              : slot == 1 ? request.stdout_source
                                          : request.stderr_source;
            if (index == 255)
            {
                if (source != 1)
                    return kernel_dispatch::method_result::error(EINVAL);
                continue;
            }
            if (source != 2 || index >= request.stdio.count)
                return kernel_dispatch::method_result::error(EINVAL);
            used_stdio[index] = true;
            inherited_streams[slot] = &resources.at(request.stdio.data[index].stream.value).resource;
        }
        for (u32 index = 0; index < request.stdio.count; ++index)
            if (!used_stdio[index])
                return kernel_dispatch::method_result::error(EINVAL);
        if (profile.profile_kind == 2)
        {
            if (request.stdio.count != 1 || request.stdin_source != 2 || request.stdout_source != 2 ||
                request.stderr_source != 2 || request.stdio_index[0] != 0 || request.stdio_index[1] != 0 ||
                request.stdio_index[2] != 0 || inherited_streams[0]->meta().binding != NA_BINDING_CLIENT_END ||
                inherited_streams[0]->meta().scope != NA_SCOPE_TERMINAL_SLAVE ||
                memcmp(inherited_streams[0]->meta().protocol_uuid.bytes,
                       naos::system::TerminalSlave::protocol_uuid.bytes, sizeof(na_uuid_t)) != 0)
                return kernel_dispatch::method_result::error(EACCES);
        }
        freelibcxx::vector<boot::expected_dependency> dependencies(memory::MemoryAllocatorV);
        auto result = boot::decode_dependencies(reinterpret_cast<const u8 *>(request.dependencies.data),
                                                request.dependencies.size, request.dependency_count, dependencies);
        if (result != 0)
            return kernel_dispatch::method_result::error(result);
        if (!matches_dependencies(profile.dependencies, dependencies))
            return kernel_dispatch::method_result::error(ESTALE);
        const boot::bootstrap_resources inherited{root, cwd, inherited_streams[0], inherited_streams[1],
                                                  inherited_streams[2]};
        boot::fixed_stdio owned_stdio;
        boot::bootstrap_resources selected_stdio;
        const auto stdio_status = boot::choose_stdio(profile.stdin_source, profile.stdout_source, profile.stderr_source,
                                                     inherited, owned_stdio, selected_stdio);
        if (stdio_status != NA_STATUS_OK)
            return kernel_dispatch::method_result::error(stdio_status == NA_STATUS_RESOURCE_EXHAUSTED ? ENOMEM
                                                                                                      : EACCES);
        task::process_args_ptr arguments;
        const auto decoded = boot::decode_arguments(
            profile.image_path, capability::transferred_resource(profile.arguments, profile.arguments_meta), arguments);
        if (decoded != NA_STATUS_OK)
            return kernel_dispatch::method_result::error(decoded == NA_STATUS_RESOURCE_EXHAUSTED ? ENOMEM : EINVAL);
        auto flags = task::create_process_flags::deferred_start | task::create_process_flags::no_shared_root |
                     task::create_process_flags::no_shared_work_dir | task::create_process_flags::no_shared_files |
                     task::create_process_flags::no_shared_stdin | task::create_process_flags::no_shared_stdout |
                     task::create_process_flags::no_shared_stderror;
        if (profile.loader_first)
            flags |= task::create_process_flags::loader_first;
        result = authority.claim_profile_slot(request.generation, request.policy_id, initd);
        if (result != 0)
            return kernel_dispatch::method_result::error(result);
        handle_t<naos::data_plane::memory_object> image(profile.elf.get_control());
        task::process_t *child =
            task::create_process(std::move(image), profile.elf, std::move(arguments), flags, {}, initd);
        if (child == nullptr)
        {
            authority.cancel_profile_claim(request.policy_id);
            return kernel_dispatch::method_result::error(ENOMEM);
        }
        child->managed_slot_release = &boot::launch_control::process_slot_release_callback;
        child->managed_slot_context = &authority;
        child->managed_policy_id = request.policy_id;
        if (profile.loader_first)
        {
            child->managed_main_image = profile.elf;
            auto target_meta = profile.elf_meta;
            target_meta.meta_rights &= NA_RIGHT_INSPECT;
            target_meta.protocol_rights &= NA_MEMORY_RIGHT_READ | NA_MEMORY_RIGHT_MAP | NA_MEMORY_RIGHT_INFO;
            child->pending_loader_target = child->resource.install_native(profile.elf, target_meta);
            if (child->pending_loader_target == NA_HANDLE_INVALID)
            {
                task::abort_unstarted_process(child);
                authority.cancel_profile_claim(request.policy_id);
                return kernel_dispatch::method_result::error(ENOMEM);
            }
        }
        result = authority.bind_profile_slot(request.policy_id, child->pid);
        if (result != 0)
        {
            child->managed_slot_release = nullptr;
            child->managed_slot_context = nullptr;
            task::abort_unstarted_process(child);
            authority.cancel_profile_claim(request.policy_id);
            return kernel_dispatch::method_result::error(result);
        }
        child->managed_daemon = profile.profile_kind == 1;
        result = boot::bind_dependencies(*child, std::move(dependencies));
        if (result != 0)
        {
            task::abort_unstarted_process(child);
            return kernel_dispatch::method_result::error(result);
        }
        const boot::bootstrap_resources bootstrap{root, cwd, selected_stdio.stdin_stream, selected_stdio.stdout_stream,
                                                  selected_stdio.stderr_stream};
        const u64 directory_protocol_rights =
            NA_PROTOCOL_RIGHT_INVOKE | (profile.has_observe_grant ? NA_SERVICE_DIRECTORY_RIGHT_OBSERVE : 0);
        const u64 directory_meta_rights =
            NA_RIGHT_WAIT | NA_RIGHT_INSPECT | NA_RIGHT_DUPLICATE | (profile.profile_kind == 1 ? 0 : NA_RIGHT_TRANSFER);
        const auto installed = boot::install_managed_bootstrap(
            *child, std::move(profile.service_view), directory_protocol_rights, directory_meta_rights, bootstrap);
        if (installed != NA_STATUS_OK)
        {
            task::abort_unstarted_process(child);
            return kernel_dispatch::method_result::error(installed == NA_STATUS_RESOURCE_EXHAUSTED ? ENOMEM : EACCES);
        }
        auto process = handle_t<task::process_object>::make(child);
        if (!process)
        {
            task::abort_unstarted_process(child);
            return kernel_dispatch::method_result::error(ENOMEM);
        }
        auto metadata =
            kernel_view_metadata(NA_SCOPE_PROCESS, naos::system::Process::protocol_uuid,
                                 NA_RIGHT_WAIT | NA_RIGHT_INSPECT | NA_RIGHT_DUPLICATE | NA_RIGHT_TRANSFER,
                                 NA_PROTOCOL_RIGHT_INVOKE | NA_PROCESS_RIGHT_WAIT | NA_PROCESS_RIGHT_INSPECT |
                                     NA_PROCESS_RIGHT_JOB_CONTROL | NA_PROCESS_RIGHT_START | NA_PROCESS_RIGHT_TERMINATE,
                                 naos::system::Process::revision, naos::system::Process::features);
        response.process.value = 0;
        response.pid = child->pid;
        response.instance_id = child->pid;
        reply.push_back(capability::transfer_record(
            NA_HANDLE_INVALID, true, capability::transferred_resource(khandle(process.get_control()), metadata)));
        return kernel_dispatch::method_result::success();
    }
};

na_status_t dispatch_boot_launch_control(kernel_dispatch::kernel_view_context &context, boot::launch_control &authority)
{
    boot_launch_handler handler{authority, context.caller};
    return naos::system::BootLaunchControl::BootLaunchControlKernelDispatcher::dispatch(
        handler, context.state, context.method_id, context.request, context.resources);
}

na_status_t publish_system_status_call(invocation_state &state, system_status_service::object &, u64 method_id,
                                       const freelibcxx::vector<byte> &request)
{
    capability::transfer_record_list resources(memory::KernelCommonAllocatorV);
    system_status_kernel_handler handler;
    return naos::system::SystemStatus::SystemStatusKernelDispatcher::dispatch(handler, state, method_id, request,
                                                                              resources);
}

} // namespace

namespace
{
na_status_t dispatch_system_status(kernel_dispatch::kernel_view_context &context, system_status_service::object &object)
{
    return publish_system_status_call(context.state, object, context.method_id, context.request);
}

na_status_t dispatch_service_directory(kernel_dispatch::kernel_view_context &context, service::directory &object)
{
    const handle_t<service::directory> directory_handle(context.target.object.get_control());
    return publish_service_directory_call(context.state, object, directory_handle, context.method_id, context.request,
                                          context.resources, context.target.meta.protocol_rights,
                                          context.target.meta.meta_rights, context.caller);
}

constexpr kernel_dispatch::kernel_view_route service_kernel_view_route_entries[] = {
    kernel_dispatch::make_kernel_view_route<system_status_service::object, dispatch_system_status>(
        NA_SCOPE_SYSTEM_STATUS, naos::system::SystemStatus::descriptor),
    kernel_dispatch::make_kernel_view_route<service::directory, dispatch_service_directory>(
        NA_SCOPE_SERVICE_DIRECTORY, naos::system::ServiceDirectory::descriptor),
};
constexpr kernel_dispatch::kernel_view_route boot_launch_control_route_entries[] = {
    kernel_dispatch::make_kernel_view_route<boot::launch_control, dispatch_boot_launch_control>(
        44, naos::system::BootLaunchControl::descriptor),
};
} // namespace

kernel_dispatch::kernel_view_route_table service_kernel_view_routes() noexcept
{
    return {service_kernel_view_route_entries,
            sizeof(service_kernel_view_route_entries) / sizeof(service_kernel_view_route_entries[0])};
}

kernel_dispatch::kernel_view_route_table boot_launch_control_kernel_view_routes() noexcept
{
    return {boot_launch_control_route_entries, 1};
}
} // namespace naos::ipc
