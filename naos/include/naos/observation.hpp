#pragma once

#include <naos/generated/system/AddressRegion_client.hpp>
#include <naos/generated/system/AddressSpace_client.hpp>
#include <naos/generated/system/DebugSession_client.hpp>
#include <naos/generated/system/EventReader_client.hpp>
#include <naos/generated/system/ImageSnapshot_client.hpp>
#include <naos/generated/system/ManagedThread_client.hpp>
#include <naos/generated/system/ProcessObservation_client.hpp>
#include <naos/generated/system/Process_client.hpp>
#include <naos/generated/system/ProfileSession_client.hpp>
#include <naos/libnao.hpp>
#include <naos/service_directory.hpp>

namespace nao::observation
{
namespace policy = naos::system::ProcessObservation;
namespace process = naos::system::Process;
namespace images = naos::system::ImageSnapshot;
namespace debug = naos::system::DebugSession;
namespace reader = naos::system::EventReader;
namespace addr_space = naos::system::AddressSpace;
namespace addr_region = naos::system::AddressRegion;
namespace mthread = naos::system::ManagedThread;
namespace profile = naos::system::ProfileSession;

inline constexpr uint32_t grant_debug_observe = 1u << 0;
inline constexpr uint32_t grant_load_module = 1u << 1;
inline constexpr uint32_t grant_jit_authorize = 1u << 2;
inline constexpr uint32_t grant_attach_all = grant_debug_observe | grant_load_module | grant_jit_authorize;
inline constexpr uint32_t grant_profile_user = 1u << 0;
inline constexpr uint32_t grant_profile_kernel = 1u << 1;
inline constexpr uint32_t grant_profile_all = grant_profile_user | grant_profile_kernel;

inline naoidl::native_transport transport()
{
    naoidl::native_transport_api api{};
    api.handle_close = [](void *, na_handle_t h) { return _na_handle_close(h); };
    api.handle_get_info = [](void *, na_handle_t h, na_handle_info_t *info) { return _na_handle_get_info(h, info); };
    api.invoke_submit = [](void *, na_handle_t target, const na_submit_frame_t *frame, na_handle_t *invocation) {
        return _na_invoke_submit(target, frame, invocation);
    };
    api.invocation_take_result = [](void *, na_handle_t h, na_result_frame_t *frame) {
        return _na_invocation_take_result(h, frame);
    };
    return naoidl::native_transport(api);
}

// Positive values are transport errors. Negative values are protocol errno.
template <class Client, class Submit, class Take, class Request, class Response>
int call_resources(const handle &target, Submit submit, Take take, const Request &request, Response &response,
                   const na_resource_disposition_t *in_res, size_t in_count, handle *returned = nullptr)
{
    auto native = transport();
    Client client(native.async(), target.get());
    uint8_t wire[4608]{};
    na_handle_t pending = NA_HANDLE_INVALID;
    auto status = (client.*submit)(request, in_res, in_count, &pending, wire, sizeof(wire), 0);
    if (status != NA_STATUS_OK)
        return status;
    handle invocation(pending);
    status = event_loop::wait_invocation(pending);
    if (status != NA_STATUS_OK)
        return status;
    na_result_frame_t result{};
    na_handle_t value = NA_HANDLE_INVALID;
    status =
        (client.*take)(pending, response, wire, sizeof(wire), returned ? &value : nullptr, returned ? 1 : 0, result);
    if (status != NA_STATUS_OK)
        return status;
    if (result.execution_outcome != NA_EXECUTION_NONE || result.protocol_error)
    {
        if (value != NA_HANDLE_INVALID)
            _na_handle_close(value);
        return result.protocol_error ? int(result.protocol_error) : NA_STATUS_IO_ERROR;
    }
    if (returned)
        returned->reset(value);
    return 0;
}

template <class Client, class Submit, class Take, class Request, class Response>
int call(const handle &target, Submit submit, Take take, const Request &request, Response &response,
         handle *returned = nullptr)
{
    return call_resources<Client>(target, submit, take, request, response, nullptr, 0, returned);
}

inline int open(handle &root)
{
    na_handle_t value = NA_HANDLE_INVALID;
    int error = naos_service_resolve(NAOS_SERVICE_PROCESS_OBSERVATION, &value);
    if (!error)
        root.reset(value);
    return error;
}

inline int grant(const handle &root, uint64_t observer, uint64_t duration_ns, handle &control)
{
    policy::grant_images_response reply{};
    return call<policy::client>(root, &policy::client::submit_grant_images, &policy::client::take_grant_images,
                                policy::grant_images_request{observer, duration_ns}, reply, &control);
}

inline int revoke(const handle &control)
{
    policy::revoke_response reply{};
    return call<policy::client>(control, &policy::client::submit_revoke, &policy::client::take_revoke,
                                policy::revoke_request{}, reply);
}

inline int claim(const handle &root, uint64_t instance, handle &view)
{
    policy::claim_images_response reply{};
    return call<policy::client>(root, &policy::client::submit_claim_images, &policy::client::take_claim_images,
                                policy::claim_images_request{instance}, reply, &view);
}

inline int capture(const handle &view, process::snapshot_images_response &header, handle &snapshot)
{
    return call<process::client>(view, &process::client::submit_snapshot_images, &process::client::take_snapshot_images,
                                 process::snapshot_images_request{}, header, &snapshot);
}

inline int read_page(const handle &snapshot, uint32_t cursor, uint32_t limit, images::read_page_response &page)
{
    return call<images::client>(snapshot, &images::client::submit_read_page, &images::client::take_read_page,
                                images::read_page_request{cursor, limit}, page);
}

inline int grant_attach(const handle &root, uint64_t observer, uint64_t duration_ns, uint32_t flags, handle &control)
{
    policy::grant_attach_response reply{};
    return call<policy::client>(root, &policy::client::submit_grant_attach, &policy::client::take_grant_attach,
                                policy::grant_attach_request{observer, duration_ns, flags}, reply, &control);
}

inline int claim_attach(const handle &root, uint64_t instance, handle &view)
{
    policy::claim_attach_response reply{};
    return call<policy::client>(root, &policy::client::submit_claim_attach, &policy::client::take_claim_attach,
                                policy::claim_attach_request{instance}, reply, &view);
}

inline int open_debug(const handle &view, uint64_t exec_gen, uint32_t queue_cap, uint64_t lease_ns, handle &session)
{
    process::open_debug_response reply{};
    return call<process::client>(view, &process::client::submit_open_debug, &process::client::take_open_debug,
                                 process::open_debug_request{exec_gen, queue_cap, lease_ns}, reply, &session);
}

inline int take_event_reader(const handle &session, handle &out)
{
    debug::take_event_reader_response reply{};
    return call<debug::client>(session, &debug::client::submit_take_event_reader,
                               &debug::client::take_take_event_reader, debug::take_event_reader_request{}, reply, &out);
}

inline int add_exec_breakpoint(const handle &session, const debug::add_exec_breakpoint_request &req, uint64_t &bp_id)
{
    debug::add_exec_breakpoint_response reply{};
    int err = call<debug::client>(session, &debug::client::submit_add_exec_breakpoint,
                                  &debug::client::take_add_exec_breakpoint, req, reply);
    if (!err)
        bp_id = reply.breakpoint_id;
    return err;
}

inline int remove_breakpoint(const handle &session, uint64_t bp_id)
{
    debug::remove_breakpoint_response reply{};
    return call<debug::client>(session, &debug::client::submit_remove_breakpoint,
                               &debug::client::take_remove_breakpoint, debug::remove_breakpoint_request{bp_id}, reply);
}

inline int detach_debug(const handle &session)
{
    debug::detach_response reply{};
    return call<debug::client>(session, &debug::client::submit_detach, &debug::client::take_detach,
                               debug::detach_request{}, reply);
}

inline int debug_status(const handle &session, debug::status_response &reply)
{
    return call<debug::client>(session, &debug::client::submit_status, &debug::client::take_status,
                               debug::status_request{}, reply);
}

inline int open_address_space(const handle &view, uint64_t exec_gen, handle &space)
{
    process::open_address_space_response reply{};
    return call<process::client>(view, &process::client::submit_open_address_space,
                                 &process::client::take_open_address_space,
                                 process::open_address_space_request{exec_gen}, reply, &space);
}

inline int reserve_region(const handle &space, uint64_t size, uint64_t align, handle &region, uint64_t &base)
{
    addr_space::reserve_response reply{};
    int err = call<addr_space::client>(space, &addr_space::client::submit_reserve, &addr_space::client::take_reserve,
                                       addr_space::reserve_request{size, align}, reply, &region);
    if (!err)
        base = reply.base_address;
    return err;
}

inline int region_write(const handle &region, uint64_t offset, const uint8_t *bytes, uint32_t count)
{
    addr_region::write_request req{};
    req.offset = offset;
    req.data.data = const_cast<uint8_t *>(bytes);
    req.data.count = count;
    addr_region::write_response reply{};
    return call<addr_region::client>(region, &addr_region::client::submit_write, &addr_region::client::take_write, req,
                                     reply);
}

inline int prepare_thread(const handle &view, uint64_t exec_gen, uint64_t entry, uint64_t stack_top, uint64_t tp,
                          uint64_t start_arg, na_handle_t agent_mod, na_handle_t bpf_obj, na_handle_t ev_reader,
                          na_handle_t result_ch, handle &thread_out)
{
    na_resource_disposition_t res[4]{};
    res[0] = {agent_mod, NA_RESOURCE_DUPLICATE, 0, 0, NA_SCOPE_MEMORY_OBJECT};
    res[1] = {bpf_obj, NA_RESOURCE_DUPLICATE, 0, 0, NA_SCOPE_MEMORY_OBJECT};
    res[2] = {ev_reader, NA_RESOURCE_MOVE, 0, 0, NA_SCOPE_EVENT_READER};
    res[3] = {result_ch, NA_RESOURCE_MOVE, 0, 0, 0};
    process::prepare_thread_request req{};
    req.exec_generation = exec_gen;
    req.entry = entry;
    req.stack_top = stack_top;
    req.thread_pointer = tp;
    req.start_arg = start_arg;
    req.agent_module.value = 0;
    req.bpf_object.value = 1;
    req.event_reader.value = 2;
    req.result_channel.value = 3;
    process::prepare_thread_response reply{};
    return call_resources<process::client>(view, &process::client::submit_prepare_thread,
                                           &process::client::take_prepare_thread, req, reply, res, 4, &thread_out);
}

inline int thread_start(const handle &thread, uint64_t &tid)
{
    mthread::start_response reply{};
    int err = call<mthread::client>(thread, &mthread::client::submit_start, &mthread::client::take_start,
                                    mthread::start_request{}, reply);
    if (!err)
        tid = reply.tid;
    return err;
}

inline int thread_status(const handle &thread, mthread::status_response &reply)
{
    return call<mthread::client>(thread, &mthread::client::submit_status, &mthread::client::take_status,
                                 mthread::status_request{}, reply);
}

inline int thread_stop(const handle &thread)
{
    mthread::stop_response reply{};
    return call<mthread::client>(thread, &mthread::client::submit_stop, &mthread::client::take_stop,
                                 mthread::stop_request{}, reply);
}

inline int grant_profile(const handle &root, uint64_t observer, uint64_t duration_ns, uint32_t flags, handle &control)
{
    policy::grant_profile_response reply{};
    return call<policy::client>(root, &policy::client::submit_grant_profile, &policy::client::take_grant_profile,
                                policy::grant_profile_request{observer, duration_ns, flags}, reply, &control);
}

inline int claim_profile(const handle &root, uint64_t target, handle &view)
{
    policy::claim_profile_response reply{};
    return call<policy::client>(root, &policy::client::submit_claim_profile, &policy::client::take_claim_profile,
                                policy::claim_profile_request{target}, reply, &view);
}

inline int open_profile(const handle &view, const process::open_profile_request &req,
                        process::open_profile_response &reply, handle &session)
{
    return call<process::client>(view, &process::client::submit_open_profile, &process::client::take_open_profile, req,
                                 reply, &session);
}

inline int read_profile_batch(const handle &session, na_handle_t buffer_mobj, uint64_t offset, uint64_t capacity_bytes,
                              profile::read_batch_response &reply)
{
    na_resource_disposition_t res{};
    res = {buffer_mobj, NA_RESOURCE_DUPLICATE, 0, 0, NA_SCOPE_MEMORY_OBJECT};
    profile::read_batch_request req{};
    req.buffer.value = 0;
    req.offset = offset;
    req.capacity_bytes = capacity_bytes;
    return call_resources<profile::client>(session, &profile::client::submit_read_batch,
                                           &profile::client::take_read_batch, req, reply, &res, 1);
}

inline int stop_profile(const handle &session, uint8_t &stop_reason)
{
    profile::stop_response reply{};
    int err = call<profile::client>(session, &profile::client::submit_stop, &profile::client::take_stop,
                                    profile::stop_request{}, reply);
    if (!err)
        stop_reason = reply.stop_reason;
    return err;
}

inline int profile_status(const handle &session, profile::status_response &reply)
{
    return call<profile::client>(session, &profile::client::submit_status, &profile::client::take_status,
                                 profile::status_request{}, reply);
}
} // namespace nao::observation
