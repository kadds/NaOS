#include "invocation_handlers.hpp"
#include "invocation_region_support.hpp"
#include "kernel/accounting.hpp"
#include "kernel/arch/acpi/acpi.hpp"
#include "kernel/arch/cpu.hpp"
#include "kernel/arch/cpu_info.hpp"
#include "kernel/arch/io_apic.hpp"
#include "kernel/arch/klib.hpp"
#include "kernel/arch/local_apic.hpp"
#include "kernel/arch/pmu.hpp"
#include "kernel/boot_elf_validation.hpp"
#include "kernel/boot_launch_control.hpp"
#include "kernel/boot_managed.hpp"
#include "kernel/cpu.hpp"
#include "kernel/errno.hpp"
#include "kernel/firmware_version.hpp"
#include "kernel/ipc/channel.hpp"
#include "kernel/ipc/invocation.hpp"
#include "kernel/kernel.hpp"
#include "kernel/lock.hpp"
#include "kernel/log.hpp"
#include "kernel/mm/data_plane.hpp"
#include "kernel/mm/memory.hpp"
#include "kernel/mm/memory_intrinsic.hpp"
#include "kernel/mm/new.hpp"
#include "kernel/pci/topology_lifecycle.hpp"
#include "kernel/scheduler.hpp"
#include "kernel/service_directory.hpp"
#include "kernel/service_directory_policy.hpp"
#include "kernel/system_info.hpp"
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
#include "naos/generated/system/SystemInfo.hpp"
#include "naos/generated/system/SystemInfo_kernel_dispatch.hpp"
#include "naos/generated/system/SystemStatus.hpp"
#include "naos/generated/system/SystemStatus_kernel_dispatch.hpp"
#include "naos/generated/system/TerminalSlave.hpp"
#include "naos/generated/system_uapi.h"
#include <limits>

extern "C" const u8 __kernel_build_id_start[];
extern "C" const u8 __kernel_build_id_end[];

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

struct system_info_platform_snapshot
{
    pci::platform_generation_lineage lineage{};
    u32 firmware_kind = 0;
    u32 acpi_revision = 0;
    u32 platform_health = 0;
    u32 pci_root_count = 0;
    bool valid = false;
};

lock::rw_lock_t system_info_platform_lock;
system_info_platform_snapshot system_info_platform{};

bool read_kernel_build_id(u8 *output, u32 capacity, u32 &written)
{
    written = 0;
    if (output == nullptr || capacity < 20)
        return false;
    const auto start = reinterpret_cast<uintptr_t>(__kernel_build_id_start);
    const auto end = reinterpret_cast<uintptr_t>(__kernel_build_id_end);
    if (end < start || end - start < 16)
        return false;
    const auto *note = reinterpret_cast<const u8 *>(start);
    const auto read_u32 = [](const u8 *bytes) {
        return static_cast<u32>(bytes[0]) | static_cast<u32>(bytes[1]) << 8 | static_cast<u32>(bytes[2]) << 16 |
               static_cast<u32>(bytes[3]) << 24;
    };
    const u32 name_bytes = read_u32(note);
    const u32 description_bytes = read_u32(note + 4);
    const u32 type = read_u32(note + 8);
    constexpr u32 name_offset = 12;
    constexpr u32 description_offset = 16;
    if (name_bytes != 4 || description_bytes != 20 || type != 3 || end - start < description_offset + 20 ||
        note[name_offset] != 'G' || note[name_offset + 1] != 'N' || note[name_offset + 2] != 'U' ||
        note[name_offset + 3] != '\0')
        return false;
    memcpy(output, note + description_offset, 20);
    written = 20;
    return true;
}

naos::system::SystemStatus::CpuStatus snapshot_cpu_status(u32 index, bool shared_clock_domain)
{
    const auto &metrics = cpu::get(index).get_metrics();
    const auto times = accounting::snapshot_cpu_time(cpu::get(index));
    naos::system::SystemStatus::CpuStatus sample{};
    sample.cpu_id = index;
    sample.sample_time_ns = metrics.sample_time_ns.load(std::memory_order_relaxed);
    if (accounting::full_boundary_enabled() || sample.sample_time_ns == 0)
        sample.sample_time_ns = timer::get_high_resolution_time_ns();
    sample.clock_domain = shared_clock_domain ? 1 : 2 + index;
    sample.user_time_ns = times.user_ns;
    sample.kernel_time_ns = times.kernel_ns;
    sample.irq_time_ns = times.irq_ns;
    sample.idle_time_ns = times.idle_ns;
    sample.scheduler_time_ns = metrics.scheduler_time_ns.load(std::memory_order_relaxed);
    // Timer ticks classify an entire interval from the interrupted context.
    // Move any measured scheduler subinterval that landed in an idle/user
    // bucket back into kernel time, preserving total accounted CPU time.
    if (sample.scheduler_time_ns > sample.kernel_time_ns)
    {
        u64 missing_kernel_ns = sample.scheduler_time_ns - sample.kernel_time_ns;
        const u64 from_idle_ns = sample.idle_time_ns < missing_kernel_ns ? sample.idle_time_ns : missing_kernel_ns;
        sample.idle_time_ns -= from_idle_ns;
        missing_kernel_ns -= from_idle_ns;
        const u64 from_user_ns = sample.user_time_ns < missing_kernel_ns ? sample.user_time_ns : missing_kernel_ns;
        sample.user_time_ns -= from_user_ns;
        missing_kernel_ns -= from_user_ns;
        const u64 from_irq_ns = sample.irq_time_ns < missing_kernel_ns ? sample.irq_time_ns : missing_kernel_ns;
        sample.irq_time_ns -= from_irq_ns;
        missing_kernel_ns -= from_irq_ns;
        if (missing_kernel_ns == 0)
            sample.kernel_time_ns = sample.scheduler_time_ns;
    }
    sample.context_switches = metrics.context_switches.load(std::memory_order_relaxed);
    sample.preemptions = metrics.preemptions.load(std::memory_order_relaxed);
    sample.migrations_in = metrics.migrations_in.load(std::memory_order_relaxed);
    sample.migrations_out = metrics.migrations_out.load(std::memory_order_relaxed);
    sample.interrupts = metrics.interrupts.load(std::memory_order_relaxed);
    sample.ipis = metrics.ipis.load(std::memory_order_relaxed);
    sample.syscalls = metrics.syscalls.load(std::memory_order_relaxed);
    sample.page_faults = metrics.page_faults.load(std::memory_order_relaxed);
    sample.schedule_count = metrics.schedule_count.load(std::memory_order_relaxed);
    sample.voluntary_switches = metrics.voluntary_switches.load(std::memory_order_relaxed);
    sample.involuntary_switches = metrics.involuntary_switches.load(std::memory_order_relaxed);
    sample.idle_entries = metrics.idle_entries.load(std::memory_order_relaxed);
    sample.idle_exits = metrics.idle_exits.load(std::memory_order_relaxed);
    sample.wakeup_local = metrics.wakeup_local.load(std::memory_order_relaxed);
    sample.wakeup_remote = metrics.wakeup_remote.load(std::memory_order_relaxed);
    sample.reschedule_ipis = metrics.reschedule_ipis.load(std::memory_order_relaxed);
    sample.time_slice_expirations = metrics.time_slice_expirations.load(std::memory_order_relaxed);
    sample.runqueue_length = metrics.runqueue_length.load(std::memory_order_relaxed);
    sample.runqueue_wait_time_ns = metrics.runqueue_wait_time_ns.load(std::memory_order_relaxed);
    sample.load_balance_count = metrics.load_balance_count.load(std::memory_order_relaxed);
    sample.ipc_calls = metrics.ipc_calls.load(std::memory_order_relaxed);
    sample.ipc_replies = metrics.ipc_replies.load(std::memory_order_relaxed);
    sample.ipc_sends = metrics.ipc_sends.load(std::memory_order_relaxed);
    sample.ipc_receives = metrics.ipc_receives.load(std::memory_order_relaxed);
    sample.ipc_bytes_copied = metrics.ipc_bytes_copied.load(std::memory_order_relaxed);
    sample.ipc_capabilities_transferred = metrics.ipc_capabilities_transferred.load(std::memory_order_relaxed);
    sample.ipc_failures = metrics.ipc_failures.load(std::memory_order_relaxed);
    sample.ipc_timeouts = metrics.ipc_timeouts.load(std::memory_order_relaxed);
    sample.validity = NA_CPU_STATUS_VALIDITY_HAS_SCHEDULER_COUNTERS | NA_CPU_STATUS_VALIDITY_HAS_INTERRUPT_COUNTERS |
                      NA_CPU_STATUS_VALIDITY_HAS_RUNQUEUE | NA_CPU_STATUS_VALIDITY_HAS_WAKEUP_COUNTERS |
                      NA_CPU_STATUS_VALIDITY_HAS_IPC_COUNTERS | NA_CPU_STATUS_VALIDITY_HAS_TIME_SLICE_EXPIRATIONS;
    // The scheduler does not currently perform automatic load balancing, so
    // this measured counter remains zero and its capability state is known.
    sample.validity |= NA_CPU_STATUS_VALIDITY_HAS_AUTOMATIC_LOAD_BALANCING;
    // The per-CPU clock buckets are not valid until a timer interval has
    // actually been accounted. Scheduler time is only advertised when the
    // sampled kernel bucket can contain it, as required by the ABI contract.
    const bool cpu_time_available =
        times.valid || metrics.accounted_time_intervals.load(std::memory_order_relaxed) != 0;
    if (cpu_time_available)
        sample.validity |= NA_CPU_STATUS_VALIDITY_HAS_CPU_TIME;
    if (cpu_time_available && sample.schedule_count != 0 && sample.scheduler_time_ns <= sample.kernel_time_ns)
        sample.validity |= NA_CPU_STATUS_VALIDITY_HAS_SCHEDULER_TIME;
    arch::pmu::snapshot pmu_snap{};
    if (arch::pmu::read_cpu_snapshot(index, pmu_snap) && pmu_snap.valid)
    {
        sample.pmu_instructions_retired = pmu_snap.instructions_retired;
        sample.pmu_cpu_cycles = pmu_snap.cpu_cycles;
        sample.pmu_ref_cycles = pmu_snap.ref_cycles;
        sample.validity |= NA_CPU_STATUS_VALIDITY_HAS_PMU_COUNTERS;
    }
    return sample;
}

static_assert(sizeof(naos::system::SystemStatus::CpuStatus) == 40 * sizeof(u64));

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
        memory::Delete<>(memory::KernelAllocatorV, context);
    }

    static void notify_watch(void *opaque, u64 token, void *cancel_context,
                             const service::directory::publication_snapshot &snapshot)
    {
        auto *context = static_cast<watch_context *>(opaque);
        if (context == nullptr || !context->state)
        {
            memory::Delete<>(memory::KernelAllocatorV, context);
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
        freelibcxx::vector<byte> bytes(memory::KernelAllocatorV);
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
        capability::transfer_record_list resources(memory::KernelAllocatorV);
        if (!encoded || !state->complete_reply(std::move(bytes), std::move(resources)))
        {
            freelibcxx::vector<byte> empty_bytes(memory::KernelAllocatorV);
            capability::transfer_record_list empty_resources(memory::KernelAllocatorV);
            state->complete_reply(std::move(empty_bytes), std::move(empty_resources), ENOMEM);
        }
        memory::Delete<>(memory::KernelAllocatorV, context);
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

        freelibcxx::vector<byte> records(memory::KernelAllocatorV);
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

        freelibcxx::vector<byte> records(memory::KernelAllocatorV);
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
        auto *watch = memory::New<watch_context>(memory::KernelAllocatorV, retained);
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
            memory::Delete<>(memory::KernelAllocatorV, watch);
            return kernel_dispatch::method_result::error(result);
        }
        if (!queued)
        {
            state.clear_dispatch_deferred();
            memory::Delete<>(memory::KernelAllocatorV, watch);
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
        freelibcxx::vector<byte> table(memory::KernelAllocatorV);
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
        freelibcxx::vector<service::directory::typed_grant> grants(memory::KernelAllocatorV);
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
            freelibcxx::string stored(memory::KernelAllocatorV, uri, uri_bytes);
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
        freelibcxx::vector<task::process_snapshot_entry> entries(memory::KernelAllocatorV);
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

    kernel_dispatch::method_result read_cpus(const naos::system::SystemStatus::read_cpus_request &request,
                                             naos::system::SystemStatus::read_cpus_response &response,
                                             capability::transfer_record_list &resources,
                                             capability::transfer_record_list &)
    {
        u64 region_offset = 0;
        auto *region =
            request_region_object(resources, request.buffer.value, NA_MEMORY_RIGHT_MAP | NA_MEMORY_RIGHT_WRITE, 0,
                                  request.size, region_offset);
        if (region == nullptr || !region->writable(region_offset, request.size))
        {
            return kernel_dispatch::method_result::error(EINVAL);
        }

        const u64 cpu_count = cpu::count();
        response.required_bytes = cpu_count * sizeof(naos::system::SystemStatus::CpuStatus);
        response.sample_sequence = status_sample_sequence.fetch_add(1, std::memory_order_relaxed) + 1;
        response.sample_time_ns = timer::get_high_resolution_time_ns();
        response.clock_domain = timer::high_resolution_time_is_cross_cpu_monotonic() ? 1 : 2 + cpu::current().id();
        if (request.size < response.required_bytes)
            return kernel_dispatch::method_result::success();

        const bool shared_clock_domain = timer::high_resolution_time_is_cross_cpu_monotonic();
        for (u32 index = 0; index < cpu_count; ++index)
        {
            const auto sample = snapshot_cpu_status(index, shared_clock_domain);
            u64 written = 0;
            const auto offset = region_offset + index * sizeof(sample);
            const auto write_status =
                region->write(offset, reinterpret_cast<const byte *>(&sample), sizeof(sample), written);
            if (write_status != NA_STATUS_OK || written != sizeof(sample))
            {
                return kernel_dispatch::method_result::error(EINVAL);
            }
        }
        response.count = cpu_count;
        return kernel_dispatch::method_result::success();
    }

    kernel_dispatch::method_result
    read_process_snapshot(const naos::system::SystemStatus::read_process_snapshot_request &request,
                          naos::system::SystemStatus::read_process_snapshot_response &response,
                          capability::transfer_record_list &resources, capability::transfer_record_list &)
    {
        u64 region_offset = 0;
        auto *region =
            request_region_object(resources, request.buffer.value, NA_MEMORY_RIGHT_MAP | NA_MEMORY_RIGHT_WRITE, 0,
                                  request.size, region_offset);
        if (region == nullptr || !region->writable(region_offset, request.size))
            return kernel_dispatch::method_result::error(EINVAL);

        freelibcxx::vector<task::process_snapshot_entry> entries(memory::KernelAllocatorV);
        const auto snap_err = task::snapshot_all_processes(entries);
        if (snap_err != 0)
            return kernel_dispatch::method_result::error(snap_err);

        const u64 sample_seq = status_sample_sequence.fetch_add(1, std::memory_order_relaxed) + 1;
        const u64 sample_time_ns = timer::get_high_resolution_time_ns();
        const u64 clock_domain = timer::high_resolution_time_is_cross_cpu_monotonic() ? 1 : 2 + cpu::current().id();
        response.required_bytes =
            static_cast<u64>(entries.size()) * sizeof(naos::system::SystemStatus::SystemProcessSnapshotRecord);
        response.sample_sequence = sample_seq;
        response.sample_time_ns = sample_time_ns;
        response.clock_domain = clock_domain;
        if (request.size < response.required_bytes)
            return kernel_dispatch::method_result::success();

        for (u64 index = 0; index < entries.size(); ++index)
        {
            auto proc_obj = entries[index].object.as<task::process_object>();
            auto *process = proc_obj ? proc_obj->process() : nullptr;
            naos::system::SystemStatus::SystemProcessSnapshotRecord record{};
            task::memory_accounting_t accounting;
            task::get_process_memory_accounting(process, accounting);

            auto &encoded = record.status;
            encoded.sample_sequence = sample_seq;
            encoded.sample_time_ns = sample_time_ns;
            encoded.sample_time_us = sample_time_ns / 1000;
            encoded.clock_domain = clock_domain;
            encoded.page_size = memory::page_size;
            encoded.pid = process == nullptr ? 0 : process->pid;
            encoded.parent_pid = process == nullptr ? 0 : process->parent_pid;
            encoded.thread_count = accounting.thread_count;
            encoded.live_thread_count = accounting.live_thread_count;
            encoded.vma_count = accounting.vma_count;
            encoded.virtual_pages = accounting.virtual_pages;
            encoded.mapped_pages = accounting.mapped_pages;
            encoded.rss_pages = accounting.rss_pages;
            encoded.private_pages = accounting.private_pages;
            encoded.shared_pages = accounting.shared_pages;
            encoded.committed_pages = accounting.committed_pages;
            encoded.anonymous_pages = accounting.anonymous_pages;
            encoded.file_cache_pages = accounting.file_cache_pages;
            encoded.kernel_stack_pages = accounting.kernel_stack_pages;
            encoded.user_stack_pages = accounting.user_stack_pages;
            encoded.page_faults = accounting.page_faults;
            encoded.peak_rss_pages = accounting.peak_rss_pages;
            encoded.user_time_us = accounting.user_time_us;
            encoded.system_time_us = accounting.system_time_us;
            encoded.instance_id = process == nullptr ? 0 : process->pid;
            encoded.start_time_ns = process == nullptr ? 0 : process->start_time_ns;
            encoded.capability_count = process == nullptr ? 0 : process->resource.active_native_count();
            encoded.context_switches = accounting.context_switches;
            encoded.voluntary_context_switches = accounting.voluntary_context_switches;
            encoded.involuntary_context_switches = accounting.involuntary_context_switches;
            encoded.ipc_calls = task::process_ipc_calls(process);
            encoded.running_threads = accounting.running_threads;
            encoded.sleeping_threads = accounting.sleeping_threads;
            encoded.zombie_threads = accounting.zombie_threads;
            encoded.validity =
                NA_PROCESS_STATUS_VALIDITY_HAS_SAMPLE_TIME | NA_PROCESS_STATUS_VALIDITY_HAS_INSTANCE_ID |
                NA_PROCESS_STATUS_VALIDITY_HAS_START_TIME | NA_PROCESS_STATUS_VALIDITY_HAS_CAPABILITY_COUNT |
                NA_PROCESS_STATUS_VALIDITY_HAS_CONTEXT_SWITCHES | NA_PROCESS_STATUS_VALIDITY_HAS_IPC_CALLS |
                NA_PROCESS_STATUS_VALIDITY_HAS_THREAD_STATE_COUNTS;

            if (process != nullptr)
            {
                u64 name_len = 0;
                while (name_len < sizeof(process->name) && process->name[name_len] != '\0')
                    ++name_len;
                const u64 copy_len = name_len < sizeof(record.name) - 1 ? name_len : sizeof(record.name) - 1;
                memcpy(record.name.data(), process->name, copy_len);
                record.name[copy_len] = 0;
                encoded.name_bytes = copy_len + 1;
                encoded.name_required_bytes = name_len + 1;
            }
            record.cpu_affinity_mask = accounting.primary_cpu_affinity_mask;
            record.nice = accounting.primary_nice;
            record.primary_wait_reason = accounting.primary_wait_reason;
            record.last_cpu_id = accounting.primary_cpu_id;
            record.static_priority = accounting.primary_static_priority;

            u64 written = 0;
            const auto offset = region_offset + index * sizeof(record);
            const auto write_status =
                region->write(offset, reinterpret_cast<const byte *>(&record), sizeof(record), written);
            if (write_status != NA_STATUS_OK || written != sizeof(record))
                return kernel_dispatch::method_result::error(EINVAL);
        }
        response.count = entries.size();
        return kernel_dispatch::method_result::success();
    }

    kernel_dispatch::method_result
    open_process_control(const naos::system::SystemStatus::open_process_control_request &request,
                         naos::system::SystemStatus::open_process_control_response &response,
                         const capability::transfer_record_list &, capability::transfer_record_list &response_resources)
    {
        khandle object;
        const auto err = task::open_process_control_handle(request.pid, object);
        if (err != 0)
            return kernel_dispatch::method_result::error(err);
        response.process.value = 0;
        const auto process_meta = kernel_view_metadata(
            NA_SCOPE_PROCESS, naos::system::Process::protocol_uuid, NA_RIGHT_TRANSFER | NA_RIGHT_INSPECT,
            NA_PROCESS_RIGHT_INSPECT | NA_PROCESS_RIGHT_TERMINATE | NA_PROCESS_RIGHT_SCHED_CONTROL |
                NA_PROCESS_RIGHT_SCHED_ELEVATE,
            naos::system::Process::revision, naos::system::Process::features);
        response_resources.push_back(capability::transfer_record(
            NA_HANDLE_INVALID, true, capability::transferred_resource(std::move(object), process_meta)));
        return kernel_dispatch::method_result::success();
    }

    kernel_dispatch::method_result get(const naos::system::SystemStatus::get_request &,
                                       naos::system::SystemStatus::get_response &response,
                                       const capability::transfer_record_list &, capability::transfer_record_list &)
    {
        const auto allocator = memory::allocator_status();
        task::memory_accounting_t accounting;
        if (!task::get_system_memory_accounting(accounting))
            return kernel_dispatch::method_result::error(ENOMEM);
        response.value.sample_sequence = status_sample_sequence.fetch_add(1, std::memory_order_relaxed) + 1;
        response.value.sample_time_ns = timer::get_high_resolution_time_ns();
        response.value.sample_time_us = response.value.sample_time_ns / 1000;
        response.value.page_size = memory::page_size;
        response.value.physical_pages = allocator.physical_pages;
        response.value.usable_pages = allocator.usable_pages;
        response.value.reserved_pages = allocator.reserved_pages;
        response.value.free_pages = allocator.free_pages;
        response.value.available_pages = allocator.available_pages;
        response.value.anonymous_pages = accounting.anonymous_pages;
        response.value.file_cache_pages = accounting.file_cache_pages;
        response.value.shared_pages = accounting.shared_pages;
        response.value.reclaimable_pages = 0;
        response.value.kernel_reclaimable_pages = 0;
        const u64 allocated_pages =
            allocator.usable_pages > allocator.free_pages ? allocator.usable_pages - allocator.free_pages : 0;
        // User mappings are currently reported as mapping counts, so this is a
        // conservative attribution rather than a unique-frame total when shared mappings exist.
        const u64 unclassified_kernel_pages =
            allocated_pages > accounting.rss_pages ? allocated_pages - accounting.rss_pages : 0;
        response.value.kernel_pages = unclassified_kernel_pages > accounting.kernel_stack_pages
                                          ? unclassified_kernel_pages
                                          : accounting.kernel_stack_pages;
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
        response.value.clock_domain =
            timer::high_resolution_time_is_cross_cpu_monotonic() ? 1 : 2 + cpu::current().id();
        response.value.allocation_requests = allocator.allocation_requests;
        response.value.allocation_failures = allocator.allocation_failures;
        response.value.requested_pages = allocator.requested_pages;
        response.value.buddy_max_order = memory::allocator_status_t::buddy_order_count - 1;
        response.value.flags = NA_SYSTEM_STATUS_FLAG_HAS_ALLOCATION_FAILURES | NA_SYSTEM_STATUS_FLAG_HAS_BUDDY_STATS |
                               NA_SYSTEM_STATUS_FLAG_HAS_ALLOCATION_FAILURE_ORDERS |
                               NA_SYSTEM_STATUS_FLAG_HAS_VM_COUNTERS | NA_SYSTEM_STATUS_FLAG_HAS_IPC_COUNTERS |
                               NA_SYSTEM_STATUS_FLAG_HAS_KERNEL_PAGE_ESTIMATE;
        for (u32 order = 0; order < memory::allocator_status_t::buddy_order_count; ++order)
        {
            response.value.buddy_free_blocks[order] = allocator.buddy_free_blocks[order];
            response.value.buddy_allocations[order] = allocator.buddy_allocations[order];
            response.value.buddy_frees[order] = allocator.buddy_frees[order];
        }
        for (u32 order = 0; order < memory::allocator_status_t::buddy_failure_order_count; ++order)
            response.value.allocation_failures_by_order[order] = allocator.allocation_failures_by_order[order];
        const auto vm_counters = memory::vm_metrics();
        response.value.cow_faults = vm_counters.cow_faults;
        response.value.tlb_shootdowns = vm_counters.tlb_shootdowns;
        response.value.tlb_shootdown_cpus = vm_counters.tlb_shootdown_cpus;
        response.value.dma_mapped_pages = vm_counters.dma_mapped_pages;
        response.value.dma_unique_pinned_pages = vm_counters.dma_unique_pinned_pages;
        response.value.kernel_stack_pages = accounting.kernel_stack_pages;
        response.value.kernel_heap_pages =
            allocator.physical_category_pages[static_cast<u32>(memory::physical_page_category::kernel_heap)];
        response.value.kernel_stack_owned_pages =
            allocator.physical_category_pages[static_cast<u32>(memory::physical_page_category::kernel_stack)];
        response.value.page_table_pages =
            allocator.physical_category_pages[static_cast<u32>(memory::physical_page_category::page_tables)];
        response.value.user_anonymous_owned_pages =
            allocator.physical_category_pages[static_cast<u32>(memory::physical_page_category::user_anonymous)];
        response.value.shared_memory_owned_pages =
            allocator.physical_category_pages[static_cast<u32>(memory::physical_page_category::shared_memory)];
        response.value.kernel_other_pages =
            allocator.physical_category_pages[static_cast<u32>(memory::physical_page_category::kernel_other)];
        if (allocator.physical_categories_valid)
            response.value.flags |= NA_SYSTEM_STATUS_FLAG_HAS_PHYSICAL_PAGE_CATEGORIES;
        response.value.flags |= NA_SYSTEM_STATUS_FLAG_HAS_DMA_PINNED_PAGES;
        response.value.ipc_calls = 0;
        response.value.ipc_replies = 0;
        response.value.ipc_sends = 0;
        response.value.ipc_receives = 0;
        response.value.ipc_bytes_copied = 0;
        response.value.ipc_capabilities_transferred = 0;
        response.value.ipc_failures = 0;
        response.value.ipc_timeouts = 0;
        constexpr u32 slab_cache_capacity = 32;
        response.value.slab_cache_count = memory::visit_slab_cache_status(
            [](const memory::slab_cache_status_t &source, void *context) {
                auto &value = *static_cast<naos::system::SystemStatus::SystemStatus *>(context);
                const auto index = value.slab_cache_count++;
                auto &destination = value.slab_caches[index];
                for (u32 name_index = 0; name_index < sizeof(source.name); ++name_index)
                    destination.name[name_index] = static_cast<u8>(source.name[name_index]);
                destination.object_size = source.object_size;
                destination.active_objects = source.active_objects;
                destination.total_objects = source.total_objects;
                destination.empty_slabs = source.empty_slabs;
                destination.allocations = source.allocations;
                destination.frees = source.frees;
                destination.validity = source.validity;
                destination.allocation_failures = source.allocation_failures;
                destination.per_cpu_cache_objects = source.per_cpu_cache_objects;
            },
            &response.value, slab_cache_capacity);
        if (response.value.slab_cache_count != 0)
            response.value.flags |= NA_SYSTEM_STATUS_FLAG_HAS_SLAB_STATS;
        response.value.cpu_count = cpu::count();
        task::scheduler::get_load_average(response.value.load_avg_1m, response.value.load_avg_5m,
                                          response.value.load_avg_15m);
        response.value.flags |= NA_SYSTEM_STATUS_FLAG_HAS_LOAD_AVERAGE;
        const bool shared_clock_domain = timer::high_resolution_time_is_cross_cpu_monotonic();
        for (u32 index = 0; index < response.value.cpu_count; ++index)
        {
            const auto sample = snapshot_cpu_status(index, shared_clock_domain);
            response.value.ipc_calls += sample.ipc_calls;
            response.value.ipc_replies += sample.ipc_replies;
            response.value.ipc_sends += sample.ipc_sends;
            response.value.ipc_receives += sample.ipc_receives;
            response.value.ipc_bytes_copied += sample.ipc_bytes_copied;
            response.value.ipc_capabilities_transferred += sample.ipc_capabilities_transferred;
            response.value.ipc_failures += sample.ipc_failures;
            response.value.ipc_timeouts += sample.ipc_timeouts;
        }
        return kernel_dispatch::method_result::success();
    }
};

struct system_info_kernel_handler
{
    na_status_t invalid_request() { return NA_STATUS_INVALID_MESSAGE; }

    kernel_dispatch::method_result get(const naos::system::SystemInfo::get_request &,
                                       naos::system::SystemInfo::get_response &response,
                                       const capability::transfer_record_list &, capability::transfer_record_list &)
    {
        auto &info = response.value;
        const auto allocator = memory::allocator_status();
        const auto leaf1 = arch::cpu_info::read_boot_cpuid(1);
        const auto leaf7 = arch::cpu_info::read_boot_cpuid(7);
        const auto extended1 = arch::cpu_info::read_boot_cpuid(0x80000001);
        const u32 base_family = (leaf1.eax >> 8) & 0x0f;
        const u32 extended_family = (leaf1.eax >> 20) & 0xff;
        const u32 base_model = (leaf1.eax >> 4) & 0x0f;
        const u32 extended_model = (leaf1.eax >> 16) & 0x0f;

        info.validity = NA_SYSTEM_INFO_VALIDITY_HAS_CPU_IDENTITY | NA_SYSTEM_INFO_VALIDITY_HAS_CPU_FEATURES |
                        NA_SYSTEM_INFO_VALIDITY_HAS_MEMORY_TOTALS;
        if (read_kernel_build_id(info.build_id.data(), static_cast<u32>(info.build_id.size()), info.build_id_bytes))
            info.validity |= NA_SYSTEM_INFO_VALIDITY_HAS_BUILD_ID;
        info.boot_id = 0;
        if (arch::ACPI::get_boot_id(info.boot_id))
            info.validity |= NA_SYSTEM_INFO_VALIDITY_HAS_BOOT_ID;
        info.uptime_ns = timer::get_high_resolution_time_ns();
        if (info.uptime_ns != 0)
            info.validity |= NA_SYSTEM_INFO_VALIDITY_HAS_UPTIME;
        if (kernel_args != nullptr && kernel_args->command_line != 0)
        {
            const auto *arguments = memory::pa2va<const char *>(phy_addr_t::from(kernel_args->command_line));
            for (u32 index = 0; index < sizeof(info.boot_arguments); ++index)
            {
                const char value = arguments[index];
                if (value == '\0')
                    break;
                info.boot_arguments[index] = static_cast<u8>(value);
                info.boot_arguments_bytes++;
            }
            // The boot loader provides a NUL-terminated string but no length.
            // Treat a full buffer as possibly truncated instead of probing one
            // byte past the copied range.
            info.boot_arguments_truncated = info.boot_arguments_bytes == sizeof(info.boot_arguments) ? 1 : 0;
            info.validity |= NA_SYSTEM_INFO_VALIDITY_HAS_BOOT_ARGUMENTS;
        }
        info.cpu_count = cpu::count();
        info.page_size = memory::page_size;
        info.physical_pages = allocator.physical_pages;
        info.usable_pages = allocator.usable_pages;
        info.reserved_pages = allocator.reserved_pages;
        info.boot_cpu_family = base_family == 0x0f ? base_family + extended_family : base_family;
        info.boot_cpu_model =
            (base_family == 0x06 || base_family == 0x0f) ? (extended_model << 4) | base_model : base_model;
        info.boot_cpu_stepping = leaf1.eax & 0x0f;
        info.boot_cpu_cache_line_bytes = ((leaf1.ebx >> 8) & 0xff) * 8;
        info.boot_cpu_tsc_frequency_hz = arch::cpu_info::get_feature(arch::cpu_info::feature::tsc_frequency);
        info.boot_cpu_cpuid_1_ecx = leaf1.ecx;
        info.boot_cpu_cpuid_1_edx = leaf1.edx;
        info.boot_cpu_cpuid_7_ebx = leaf7.ebx;
        info.boot_cpu_cpuid_ext_1_ecx = extended1.ecx;
        info.boot_cpu_cpuid_ext_1_edx = extended1.edx;
        info.boot_cpu_max_basic_leaf = arch::cpu_info::max_basic_cpuid();
        info.boot_cpu_max_extended_leaf = arch::cpu_info::max_extended_cpuid();
        const char *vendor = arch::cpu_info::get_cpu_manufacturer();
        const char *brand = arch::cpu_info::get_cpu_brand_name();
        for (u32 index = 0; index < 12 && vendor[index] != '\0'; ++index)
            info.boot_cpu_vendor[index] = static_cast<u8>(vendor[index]);
        for (u32 index = 0; index < 32 && brand[index] != '\0'; ++index)
            info.boot_cpu_model_name[index] = static_cast<u8>(brand[index]);
        for (u32 index = 0; index < 16 && brand[index + 32] != '\0'; ++index)
            info.boot_cpu_model_name_tail[index] = static_cast<u8>(brand[index + 32]);
        if (info.boot_cpu_cache_line_bytes != 0)
            info.validity |= NA_SYSTEM_INFO_VALIDITY_HAS_CACHE_LINE;
        if (info.boot_cpu_tsc_frequency_hz != 0)
            info.validity |= NA_SYSTEM_INFO_VALIDITY_HAS_TSC_FREQUENCY;
        const auto cache_count = arch::cpu_info::boot_cpu_cache_count();
        const auto reported_cache_count =
            cache_count < info.boot_cpu_caches.size() ? cache_count : static_cast<u32>(info.boot_cpu_caches.size());
        info.boot_cpu_cache_count = 0;
        for (u32 index = 0; index < reported_cache_count; ++index)
        {
            arch::cpu_info::boot_cpu_cache_info cache{};
            if (!arch::cpu_info::read_boot_cpu_cache(index, cache))
                break;
            auto &record = info.boot_cpu_caches[index];
            record.level = cache.level;
            record.kind = cache.kind;
            record.line_bytes = cache.line_bytes;
            record.total_bytes = cache.total_bytes;
            record.ways = cache.ways;
            record.sets = cache.sets;
            record.shared_logical_processors = cache.shared_logical_processors;
            record.logical_cpu_id = 0;
            info.boot_cpu_cache_count++;
        }
        info.boot_cpu_cache_truncated = arch::cpu_info::boot_cpu_cache_truncated() ? 1 : 0;
        if (info.boot_cpu_cache_count != 0)
            info.validity |= NA_SYSTEM_INFO_VALIDITY_HAS_CPU_CACHE_TOPOLOGY;

        info.supported_page_size_count = 0;
        info.supported_page_sizes[info.supported_page_size_count++] = memory::page_size;
        if ((leaf1.edx & (1u << 3)) != 0)
            info.supported_page_sizes[info.supported_page_size_count++] = 2 * 1024 * 1024;
        if ((extended1.edx & (1u << 26)) != 0)
            info.supported_page_sizes[info.supported_page_size_count++] = 1024ULL * 1024 * 1024;
        if (info.supported_page_size_count != 0)
            info.validity |= NA_SYSTEM_INFO_VALIDITY_HAS_PAGE_SIZES;

        info.physical_memory_range_count = 0;
        info.physical_memory_ranges_truncated = 0;
        if (kernel_args != nullptr && kernel_args->mmap != 0 && kernel_args->mmap_count != 0)
        {
            const auto *ranges = memory::pa2va<const kernel_memory_map_item *>(phy_addr_t::from(kernel_args->mmap));
            const auto capacity = info.physical_memory_ranges.size();
            const auto reported_range_count = kernel_args->mmap_count < capacity ? kernel_args->mmap_count : capacity;
            for (u64 index = 0; index < reported_range_count; ++index)
            {
                auto &record = info.physical_memory_ranges[index];
                record.base = ranges[index].addr;
                record.length = ranges[index].len;
                record.kind = static_cast<u64>(ranges[index].map_type);
                info.physical_memory_range_count++;
            }
            info.physical_memory_ranges_truncated = kernel_args->mmap_count > capacity ? 1 : 0;
            if (info.physical_memory_range_count != 0)
                info.validity |= NA_SYSTEM_INFO_VALIDITY_HAS_MEMORY_RANGES;
        }
        u32 processors_copied = 0;
        u32 processor_total = 0;
        if (arch::ACPI::copy_local_apic_list(nullptr, 0, 0, processors_copied, processor_total))
        {
            info.processor_count = processor_total;
            info.validity |= NA_SYSTEM_INFO_VALIDITY_HAS_CPU_TOPOLOGY;
        }
        if (arch::cpu::has_init())
        {
            info.local_apic_features = (arch::cpu_info::has_feature(arch::cpu_info::feature::apic) ? 1u : 0u) |
                                       (arch::cpu_info::has_feature(arch::cpu_info::feature::x2apic) ? 2u : 0u);
            info.local_apic_state =
                (arch::APIC::local_apic_enabled() ? 1u : 0u) | (arch::APIC::local_x2apic_enabled() ? 2u : 0u);
            info.io_apic_count = arch::APIC::io_apic_count();
            info.io_apic_initialized = arch::APIC::io_is_initialized() ? 1u : 0u;
            if (!arch::ACPI::has_init())
                info.interrupt_remapping_state = 0;
            else if (arch::ACPI::interrupt_remapping_activation_uncertain())
                info.interrupt_remapping_state = 3;
            else if (arch::ACPI::interrupt_remapping_enabled())
                info.interrupt_remapping_state = 2;
            else if (arch::ACPI::interrupt_remapping_ready())
                info.interrupt_remapping_state = 1;
            info.validity |= NA_SYSTEM_INFO_VALIDITY_HAS_INTERRUPT_CONTROLLER_STATUS;
        }
        iommu::provider_initialization_report intel_iommu{};
        iommu::provider_initialization_report amd_iommu{};
        if (arch::ACPI::get_iommu_provider_report(iommu::provider_kind::intel_vtd, intel_iommu) &&
            arch::ACPI::get_iommu_provider_report(iommu::provider_kind::amd_vi, amd_iommu))
        {
            const iommu::provider_initialization_report reports[] = {intel_iommu, amd_iommu};
            for (u32 index = 0; index < sizeof(reports) / sizeof(reports[0]); ++index)
            {
                auto &destination = info.iommu_providers[index];
                destination.kind = index == 0 ? static_cast<u32>(iommu::provider_kind::intel_vtd)
                                              : static_cast<u32>(iommu::provider_kind::amd_vi);
                destination.status = reports[index].status;
                destination.state_uncertain = reports[index].state_uncertain ? 1u : 0u;
                destination.fault_delivery = static_cast<u32>(reports[index].fault_delivery);
                destination.selected_units = reports[index].selected_units;
                destination.active_units = reports[index].active_units;
                destination.invalidation_ready_units = reports[index].invalidation_ready_units;
                destination.interrupt_remapping_units = reports[index].interrupt_remapping_units;
                destination.default_deny_ready = reports[index].default_deny_ready ? 1u : 0u;
                destination.firmware_generation = reports[index].firmware_generation;
            }
            info.msi_routing_provider_count = iommu::kernel_provider_router().pci_msi_route_provider_count();
            info.validity |= NA_SYSTEM_INFO_VALIDITY_HAS_IOMMU_STATUS;
        }
        {
            uctx::RawReadLockUninterruptibleContext guard(system_info_platform_lock);
            if (system_info_platform.valid &&
                pci::topology_lifetime().is_platform_generation_current(system_info_platform.lineage))
            {
                const auto &platform = system_info_platform;
                info.firmware_kind = platform.firmware_kind;
                info.acpi_revision = platform.acpi_revision;
                info.firmware_generation = platform.lineage.firmware_generation;
                info.aml_namespace_generation = platform.lineage.aml_namespace_generation;
                info.platform_topology_generation = platform.lineage.platform_topology_generation;
                info.pci_fabric_generation = platform.lineage.pci_fabric_generation;
                info.platform_health = platform.platform_health;
                info.pci_root_count = platform.pci_root_count;
                info.platform_source = 1; // platformd
                info.validity |=
                    NA_SYSTEM_INFO_VALIDITY_HAS_PLATFORM_FIRMWARE | NA_SYSTEM_INFO_VALIDITY_HAS_PLATFORM_PCI_TOPOLOGY;
            }
        }
        return kernel_dispatch::method_result::success();
    }

    kernel_dispatch::method_result read_cpu_topology(const naos::system::SystemInfo::read_cpu_topology_request &request,
                                                     naos::system::SystemInfo::read_cpu_topology_response &response,
                                                     capability::transfer_record_list &resources,
                                                     capability::transfer_record_list &)
    {
        u64 region_offset = 0;
        auto *region =
            request_region_object(resources, request.buffer.value, NA_MEMORY_RIGHT_MAP | NA_MEMORY_RIGHT_WRITE, 0,
                                  request.size, region_offset);
        if (region == nullptr || !region->writable(region_offset, request.size))
            return kernel_dispatch::method_result::error(EINVAL);
        if (!arch::ACPI::has_init())
            return kernel_dispatch::method_result::error(ENOTSUP);

        u32 copied_count = 0;
        u32 total_count = 0;
        if (!arch::ACPI::copy_local_apic_list(nullptr, 0, 0, copied_count, total_count))
            return kernel_dispatch::method_result::error(ENOTSUP);
        const u64 topology_bytes = static_cast<u64>(total_count) * sizeof(naos::system::SystemInfo::CpuTopologyEntry);
        u64 total_cache_count = 0;
        constexpr u32 page_capacity = 16;
        arch::ACPI::lapic_info page[page_capacity]{};
        u32 start_index = 0;
        while (start_index < total_count)
        {
            u32 page_count = 0;
            u32 observed_total = 0;
            if (!arch::ACPI::copy_local_apic_list(page, page_capacity, start_index, page_count, observed_total) ||
                observed_total != total_count || page_count == 0)
                return kernel_dispatch::method_result::error(ESTALE);
            for (u32 index = 0; index < page_count; ++index)
            {
                for (u32 cpu_index = 0; cpu_index < arch::cpu::count(); ++cpu_index)
                {
                    if (arch::cpu::get(cpu_index).get_apic_id() != page[index].apic_id)
                        continue;
                    if (const auto *local = arch::cpu_info::local_cpu_system_info_for(cpu_index))
                        total_cache_count += local->cache_count;
                    break;
                }
            }
            start_index += page_count;
        }
        constexpr u64 max_u64 = ~u64(0);
        if (total_cache_count > (max_u64 - topology_bytes) / sizeof(naos::system::SystemInfo::CpuCacheInfo))
            return kernel_dispatch::method_result::error(EOVERFLOW);
        const u64 cache_bytes = total_cache_count * sizeof(naos::system::SystemInfo::CpuCacheInfo);
        response.required_bytes = topology_bytes + cache_bytes;
        response.cache_record_count = total_cache_count;
        response.sample_sequence = status_sample_sequence.fetch_add(1, std::memory_order_relaxed) + 1;
        response.sample_time_ns = timer::get_high_resolution_time_ns();
        if (request.size < response.required_bytes)
            return kernel_dispatch::method_result::success();

        start_index = 0;
        u64 cache_cursor = 0;
        while (start_index < total_count)
        {
            u32 page_count = 0;
            u32 observed_total = 0;
            if (!arch::ACPI::copy_local_apic_list(page, page_capacity, start_index, page_count, observed_total) ||
                observed_total != total_count || page_count == 0)
                return kernel_dispatch::method_result::error(ESTALE);
            for (u32 index = 0; index < page_count; ++index)
            {
                const auto &source = page[index];
                naos::system::SystemInfo::CpuTopologyEntry entry{};
                entry.firmware_uid = source.processor_id;
                entry.apic_id = source.apic_id;
                entry.state = source.enabled ? 1u : 0u;
                entry.logical_cpu_id = ~u32(0);
                entry.numa_node_id = ~u32(0);
                entry.package_id = ~u32(0);
                entry.core_id = ~u32(0);
                entry.thread_id = ~u32(0);
                entry.cache_offset = topology_bytes + cache_cursor * sizeof(naos::system::SystemInfo::CpuCacheInfo);
                (void)arch::ACPI::get_numa_domain(source.apic_id, entry.numa_node_id);
                for (u32 cpu_index = 0; cpu_index < arch::cpu::count(); ++cpu_index)
                {
                    if (arch::cpu::get(cpu_index).get_apic_id() == source.apic_id)
                    {
                        entry.state |= 2u;
                        entry.logical_cpu_id = cpu_index;
                        if (const auto *local = arch::cpu_info::local_cpu_system_info_for(cpu_index))
                        {
                            entry.cpuid_valid = 1;
                            entry.family = local->family;
                            entry.model = local->model;
                            entry.stepping = local->stepping;
                            entry.max_basic_leaf = local->max_basic_leaf;
                            entry.max_extended_leaf = local->max_extended_leaf;
                            entry.cpuid_1_ecx = local->cpuid_1_ecx;
                            entry.cpuid_1_edx = local->cpuid_1_edx;
                            entry.cpuid_7_ebx = local->cpuid_7_ebx;
                            entry.cpuid_ext_1_ecx = local->cpuid_ext_1_ecx;
                            entry.cpuid_ext_1_edx = local->cpuid_ext_1_edx;
                            for (u32 byte = 0; byte < sizeof(local->vendor); ++byte)
                                entry.vendor[byte] = static_cast<u8>(local->vendor[byte]);
                            for (u32 byte = 0; byte < sizeof(local->brand); ++byte)
                                entry.brand[byte] = static_cast<u8>(local->brand[byte]);
                            if (local->topology_valid)
                            {
                                entry.topology_valid = 1;
                                entry.package_id = local->package_id;
                                entry.core_id = local->core_id;
                                entry.thread_id = local->thread_id;
                            }
                            entry.cache_truncated = local->cache_truncated ? 1u : 0u;
                            entry.cache_count = local->cache_count;
                            for (u32 cache_index = 0; cache_index < local->cache_count; ++cache_index)
                            {
                                const auto &cache = local->caches[cache_index];
                                naos::system::SystemInfo::CpuCacheInfo record{};
                                record.level = cache.level;
                                record.kind = cache.kind;
                                record.line_bytes = cache.line_bytes;
                                record.total_bytes = cache.total_bytes;
                                record.ways = cache.ways;
                                record.sets = cache.sets;
                                record.shared_logical_processors = cache.shared_logical_processors;
                                record.logical_cpu_id = cpu_index;
                                u64 cache_written = 0;
                                const u64 cache_offset = region_offset + topology_bytes + cache_cursor * sizeof(record);
                                if (region->write(cache_offset, reinterpret_cast<const byte *>(&record), sizeof(record),
                                                  cache_written) != NA_STATUS_OK ||
                                    cache_written != sizeof(record))
                                    return kernel_dispatch::method_result::error(EINVAL);
                                cache_cursor++;
                            }
                        }
                        break;
                    }
                }
                u64 written = 0;
                const u64 output_offset = region_offset + static_cast<u64>(start_index + index) * sizeof(entry);
                if (region->write(output_offset, reinterpret_cast<const byte *>(&entry), sizeof(entry), written) !=
                        NA_STATUS_OK ||
                    written != sizeof(entry))
                    return kernel_dispatch::method_result::error(EINVAL);
            }
            start_index += page_count;
        }
        response.count = total_count;
        if (cache_cursor != total_cache_count)
            return kernel_dispatch::method_result::error(ESTALE);
        return kernel_dispatch::method_result::success();
    }

    kernel_dispatch::method_result publish_platform(const naos::system::SystemInfo::publish_platform_request &decoded,
                                                    naos::system::SystemInfo::publish_platform_response &,
                                                    const capability::transfer_record_list &,
                                                    capability::transfer_record_list &)
    {
        u64 boot_epoch = 0;
        u64 firmware_generation = 0;
        if (decoded.firmware_kind != 1 || decoded.pci_root_count > 64 ||
            !firmware::decode_version(decoded.firmware_version, boot_epoch, firmware_generation))
            return kernel_dispatch::method_result::error(EINVAL);

        pci::platform_generation_lineage lineage{};
        if (!pci::topology_lifetime().get_platform_generation_lineage(lineage) ||
            !pci::topology_lifetime().is_platform_generation_current(lineage) || lineage.boot_epoch != boot_epoch ||
            lineage.firmware_generation != firmware_generation ||
            lineage.aml_namespace_generation != decoded.aml_namespace_generation ||
            lineage.platform_topology_generation != decoded.platform_topology_generation ||
            lineage.pci_fabric_generation != decoded.pci_fabric_generation)
            return kernel_dispatch::method_result::error(ESTALE);

        uctx::RawWriteLockUninterruptibleContext guard(system_info_platform_lock);
        system_info_platform.lineage = lineage;
        system_info_platform.firmware_kind = decoded.firmware_kind;
        system_info_platform.acpi_revision = decoded.acpi_revision;
        system_info_platform.platform_health = decoded.platform_health;
        system_info_platform.pci_root_count = decoded.pci_root_count;
        system_info_platform.valid = true;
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
               (((resource.meta().binding == NA_BINDING_KERNEL_VIEW ||
                  resource.meta().binding == NA_BINDING_CLIENT_END) &&
                 resource.meta().scope == NA_SCOPE_STREAM &&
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
        freelibcxx::vector<byte> table(memory::KernelAllocatorV);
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
            freelibcxx::string stored(memory::KernelAllocatorV, uri, uri_bytes);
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
        freelibcxx::vector<service::directory::typed_grant> grants(memory::KernelAllocatorV);
        i64 result = 0;
        if (request.grants.count != 0)
        {
            const auto &grant_table = resources.at(request.grants.data[0].object.value).resource;
            result = read_grants(grant_table, request.grant_count, grants);
            if (result != 0)
                return kernel_dispatch::method_result::error(result);
        }
        freelibcxx::vector<boot::expected_dependency> dependencies(memory::KernelAllocatorV);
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
        auto meta = kernel_view_metadata(NA_SCOPE_PROCESS, naos::system::Process::protocol_uuid,
                                         NA_RIGHT_WAIT | NA_RIGHT_INSPECT | NA_RIGHT_DUPLICATE | NA_RIGHT_TRANSFER,
                                         NA_PROTOCOL_RIGHT_INVOKE | NA_PROCESS_RIGHT_WAIT | NA_PROCESS_RIGHT_INSPECT |
                                             NA_PROCESS_RIGHT_JOB_CONTROL | NA_PROCESS_RIGHT_START |
                                             NA_PROCESS_RIGHT_TERMINATE | NA_PROCESS_RIGHT_SCHED_CONTROL |
                                             NA_PROCESS_RIGHT_SCHED_ELEVATE,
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
        freelibcxx::vector<service::directory::typed_grant> grants(memory::KernelAllocatorV);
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
        if (request.profile_kind < 1 || request.profile_kind > 4 || request.root_mode > 1 || request.stdin_source < 1 ||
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
        const auto elf_status = boot::validate_sealed_elf(elf);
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
        freelibcxx::vector<boot::expected_dependency> dependencies(memory::KernelAllocatorV);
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
        result = authority.claim_profile_slot(request.generation, request.policy_id, initd);
        if (result != 0)
            return kernel_dispatch::method_result::error(result);
        auto loader = boot::make_boot_interpreter_image();
        if (!loader)
        {
            authority.cancel_profile_claim(request.policy_id);
            return kernel_dispatch::method_result::error(ENOEXEC);
        }
        khandle loader_backing(loader.get_control());
        auto *child = task::create_process(std::move(loader), std::move(loader_backing), std::move(arguments),
                                           flags | task::create_process_flags::interpreter_first, {}, initd);
        if (child == nullptr)
        {
            authority.cancel_profile_claim(request.policy_id);
            return kernel_dispatch::method_result::error(ENOMEM);
        }
        child->managed_slot_release = &boot::launch_control::process_slot_release_callback;
        child->managed_slot_context = &authority;
        child->managed_policy_id = request.policy_id;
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
        child->managed_daemon = profile.profile_kind == 1 || profile.profile_kind == 4;
        child->managed_process_spawn = profile.profile_kind == 4;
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
        auto metadata = kernel_view_metadata(NA_SCOPE_PROCESS, naos::system::Process::protocol_uuid,
                                             NA_RIGHT_WAIT | NA_RIGHT_INSPECT | NA_RIGHT_DUPLICATE | NA_RIGHT_TRANSFER,
                                             NA_PROTOCOL_RIGHT_INVOKE | NA_PROCESS_RIGHT_WAIT |
                                                 NA_PROCESS_RIGHT_INSPECT | NA_PROCESS_RIGHT_JOB_CONTROL |
                                                 NA_PROCESS_RIGHT_START | NA_PROCESS_RIGHT_TERMINATE |
                                                 NA_PROCESS_RIGHT_SCHED_CONTROL | NA_PROCESS_RIGHT_SCHED_ELEVATE,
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
                                       const freelibcxx::vector<byte> &request,
                                       capability::transfer_record_list &resources)
{
    system_status_kernel_handler handler;
    return naos::system::SystemStatus::SystemStatusKernelDispatcher::dispatch(handler, state, method_id, request,
                                                                              resources);
}

na_status_t publish_system_info_call(invocation_state &state, system_info_service::object &, u64 method_id,
                                     const freelibcxx::vector<byte> &request,
                                     capability::transfer_record_list &resources)
{
    system_info_kernel_handler handler;
    return naos::system::SystemInfo::SystemInfoKernelDispatcher::dispatch(handler, state, method_id, request,
                                                                          resources);
}

} // namespace

namespace
{
na_status_t dispatch_system_status(kernel_dispatch::kernel_view_context &context, system_status_service::object &object)
{
    return publish_system_status_call(context.state, object, context.method_id, context.request, context.resources);
}

na_status_t dispatch_system_info(kernel_dispatch::kernel_view_context &context, system_info_service::object &object)
{
    return publish_system_info_call(context.state, object, context.method_id, context.request, context.resources);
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
        NA_SCOPE_SYSTEM_STATUS, naos::system::SystemStatus::descriptor,
        kernel_dispatch::kernel_dispatch_mode::inline_nonblocking),
    kernel_dispatch::make_kernel_view_route<system_info_service::object, dispatch_system_info>(
        NA_SCOPE_SYSTEM_INFO, naos::system::SystemInfo::descriptor,
        kernel_dispatch::kernel_dispatch_mode::inline_nonblocking),
    kernel_dispatch::make_kernel_view_route<service::directory, dispatch_service_directory>(
        NA_SCOPE_SERVICE_DIRECTORY, naos::system::ServiceDirectory::descriptor,
        kernel_dispatch::kernel_dispatch_mode::inline_nonblocking),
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
