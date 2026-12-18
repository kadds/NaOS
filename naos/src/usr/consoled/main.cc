#include "key_input.hpp"
#include "vga_font.hpp"

#include <abi-bits/ioctls.h>
#include <cstdio>
#include <cstring>
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <sched.h>
#include <stdint.h>
#include <stdlib.h>
#include <termios.h>
#include <time.h>
#include <unistd.h>
#include <utility>

#include <naos/abi.h>
#include <naos/generated/system/ConsoleFrontend.hpp>
#include <naos/generated/system/ConsoleFrontend_server.hpp>
#include <naos/generated/system/Framebuffer.hpp>
#include <naos/generated/system/Framebuffer_client.hpp>
#include <naos/generated/system/InputEventSource.hpp>
#include <naos/generated/system/InputEventSource_client.hpp>
#include <naos/generated/system/TerminalManager.hpp>
#include <naos/generated/system/TerminalManager_client.hpp>
#include <naos/generated/system/TerminalMaster.hpp>
#include <naos/generated/system/TerminalMaster_client.hpp>
#include <naos/generated/system/VirtioDeviceAccess.hpp>
#include <naos/generated/system/VirtioDeviceAccess_client.hpp>
#include <naos/libnao.hpp>
#include <naos/outcome.hpp>
#include <naos/service_directory.hpp>
#include <naos/syscall.h>
#include <vterm.h>

[[gnu::weak]] void *__dso_handle;

extern "C" int naos_resolve_input_event_source(na_handle_t *handle);
extern "C" int ioctl(int fd, unsigned long request, ...);

namespace
{
void log_to_stdout(const char *message)
{
    std::printf("%s", message);
    std::fflush(stdout);
}

std::uint64_t monotonic_micros()
{
    struct timespec now{};
    if (clock_gettime(CLOCK_MONOTONIC, &now) != 0)
        return 0;
    return static_cast<std::uint64_t>(now.tv_sec) * 1'000'000 + static_cast<std::uint64_t>(now.tv_nsec) / 1'000;
}

std::uint64_t monotonic_millis() { return monotonic_micros() / 1'000; }

na_handle_t input_event_source = NA_HANDLE_INVALID;

constexpr std::uint64_t max_frontend_clients = 16;
constexpr std::uint64_t max_wait_handles = 24;
constexpr const char *console_frontend_uri = "naos://system/console";
na_handle_t frontend_listener = NA_HANDLE_INVALID;
na_handle_t frontend_clients[max_frontend_clients]{};
std::uint64_t frontend_client_count = 0;

bool valid_frontend_server(na_handle_t endpoint)
{
    na_handle_info_t info{};
    info.struct_size = sizeof(info);
    return _na_handle_get_info(endpoint, &info) == NA_STATUS_OK && info.binding == NA_BINDING_SERVER_END &&
           info.scope == naos::system::ConsoleFrontend::protocol_scope &&
           info.revision == naos::system::ConsoleFrontend::revision &&
           info.features == naos::system::ConsoleFrontend::features &&
           std::memcmp(info.protocol_uuid.bytes, naos::system::ConsoleFrontend::protocol_uuid.bytes,
                       sizeof(info.protocol_uuid.bytes)) == 0 &&
           (info.meta_rights & (NA_RIGHT_TRANSFER | NA_RIGHT_WAIT | NA_RIGHT_INSPECT)) ==
               (NA_RIGHT_TRANSFER | NA_RIGHT_WAIT | NA_RIGHT_INSPECT) &&
           (info.protocol_rights & NA_PROTOCOL_RIGHT_INVOKE) != 0;
}

int publish_frontend_listener()
{
    na_handle_t provider = NA_HANDLE_INVALID;
    na_handle_t peer = NA_HANDLE_INVALID;
    na_handle_t descriptor = NA_HANDLE_INVALID;
    auto status = _na_channel_create(nullptr, &provider, &peer);
    if (status != NA_STATUS_OK)
        return static_cast<int>(status);
    status = _na_protocol_descriptor_create(&naos::system::ConsoleFrontend::descriptor, &descriptor);
    if (status != NA_STATUS_OK)
    {
        (void)naos_handle_close(provider);
        (void)naos_handle_close(peer);
        return static_cast<int>(status);
    }
    const int error = naos_service_listen(console_frontend_uri, peer, descriptor, max_frontend_clients);
    if (error != 0)
    {
        (void)naos_handle_close(provider);
        (void)naos_handle_close(peer);
        (void)naos_handle_close(descriptor);
        return error;
    }
    frontend_listener = provider;
    return 0;
}

class console_frontend_handler
{
  public:
    console_frontend_handler(std::uint32_t rows, std::uint32_t columns, bool display_online, bool input_online)
        : rows_(rows)
        , columns_(columns)
        , display_online_(display_online)
        , input_online_(input_online)
    {
    }

    void set_dispatch_context(na_handle_t, na_resource_disposition_t *, std::uint64_t, const na_handle_t *,
                              std::uint64_t, std::uint64_t)
    {
    }

    naoidl::dispatch_outcome dispatch_outcome() const { return naoidl::dispatch_outcome::failed; }
    na_outcome_reason_t dispatch_failure_reason() const { return NA_OUTCOME_REASON_PROTOCOL_VIOLATION; }
    std::int64_t dispatch_failure_error() const { return 0; }
    void rollback_dispatch() {}
    void commit_dispatch() {}

    bool get_status(const naos::system::ConsoleFrontend::get_status_request &,
                    naos::system::ConsoleFrontend::get_status_response &response)
    {
        response.rows = rows_;
        response.columns = columns_;
        response.display_online = display_online_ ? 1 : 0;
        response.input_online = input_online_ ? 1 : 0;
        return true;
    }

  private:
    std::uint32_t rows_;
    std::uint32_t columns_;
    bool display_online_;
    bool input_online_;
};

void reject_frontend_request(na_handle_t endpoint, na_handle_t responder)
{
    if (responder != NA_HANDLE_INVALID)
    {
        na_fail_frame_t failure{};
        failure.struct_size = sizeof(failure);
        failure.execution_outcome = NA_EXECUTION_NOT_DELIVERED;
        failure.outcome_reason = NA_OUTCOME_REASON_PROTOCOL_VIOLATION;
        (void)_na_responder_fail(responder, &failure);
    }
    (void)naos_handle_close(endpoint);
}

int dispatch_frontend_request(na_handle_t endpoint, na_channel_receive_frame_t &frame, const std::uint8_t *request,
                              std::uint8_t *response, std::uint32_t rows, std::uint32_t columns, bool display_online,
                              bool input_online)
{
    if (!valid_frontend_server(endpoint))
    {
        reject_frontend_request(endpoint, frame.responder);
        return static_cast<int>(NA_STATUS_WRONG_BINDING);
    }
    naoidl::native_transport_api api{};
    api.handle_close = [](void *, na_handle_t handle) { return static_cast<na_status_t>(_na_handle_close(handle)); };
    api.handle_get_info = [](void *, na_handle_t handle, na_handle_info_t *info) {
        return static_cast<na_status_t>(_na_handle_get_info(handle, info));
    };
    api.responder_reply = [](void *, na_handle_t responder, const na_reply_frame_t *reply) {
        return static_cast<na_status_t>(_na_responder_reply(responder, reply));
    };
    api.responder_fail = [](void *, na_handle_t responder, const na_fail_frame_t *failure) {
        return static_cast<na_status_t>(_na_responder_fail(responder, failure));
    };
    naoidl::native_transport transport(api);
    console_frontend_handler handler(rows, columns, display_online, input_online);
    return naos::system::ConsoleFrontend::server::dispatch(
        handler, transport.responder(), endpoint, frame.responder, frame.method_id, request, frame.actual_bytes,
        nullptr, 0, response, NA_CHANNEL_MAX_MESSAGE_BYTES, nullptr, 0, frame.caller_pid);
}

struct framebuffer_state
{
    nao::memory_object memory;
    nao::mapped_memory mapping;
    naos::system::Framebuffer::FramebufferInfo info{};

    void reset()
    {
        mapping.reset();
        memory = {};
        info = {};
    }
};

naoidl::native_transport make_transport()
{
    naoidl::native_transport_api api{};
    api.handle_close = [](void *, na_handle_t handle) { return static_cast<na_status_t>(_na_handle_close(handle)); };
    api.handle_get_info = [](void *, na_handle_t handle, na_handle_info_t *info) {
        return static_cast<na_status_t>(_na_handle_get_info(handle, info));
    };
    api.invoke_submit = [](void *, na_handle_t target, const na_submit_frame_t *frame, na_handle_t *invocation) {
        return static_cast<na_status_t>(_na_invoke_submit(target, frame, invocation));
    };
    api.invocation_take_result = [](void *, na_handle_t invocation, na_result_frame_t *frame) {
        return static_cast<na_status_t>(_na_invocation_take_result(invocation, frame));
    };
    return naoidl::native_transport(api);
}

int wait_invocation(na_handle_t invocation)
{
    const auto status = nao::event_loop::wait_invocation(invocation);
    return status == NA_STATUS_OK ? 0 : static_cast<int>(status);
}

int invocation_error(const na_result_frame_t &result) { return naos::result_errno(result); }

void close_result_resources(na_handle_t *resources, std::uint64_t count)
{
    if (resources == nullptr)
        return;
    count = count > NA_CHANNEL_MAX_RESOURCES ? NA_CHANNEL_MAX_RESOURCES : count;
    for (std::uint64_t i = 0; i < count; i++)
    {
        if (resources[i] != NA_HANDLE_INVALID)
            (void)naos_handle_close(resources[i]);
        resources[i] = NA_HANDLE_INVALID;
    }
}

int acquire_framebuffer(framebuffer_state &state)
{
    state.reset();
    na_handle_t service = NA_HANDLE_INVALID;
    int error = naos_service_resolve(NAOS_SERVICE_FRAMEBUFFER, &service);
    if (error != 0 || service == NA_HANDLE_INVALID)
        return error != 0 ? error : EIO;

    auto transport = make_transport();
    auto client = naos::system::Framebuffer::FramebufferClient(transport.async(), service);
    naos::system::Framebuffer::get_request request{};
    na_handle_t invocation = NA_HANDLE_INVALID;
    std::uint8_t wire[NA_CHANNEL_MAX_MESSAGE_BYTES]{};
    auto status = client.submit_get(request, nullptr, 0, &invocation, wire, sizeof(wire));
    if (status != NA_STATUS_OK)
    {
        (void)naos_handle_close(service);
        return static_cast<int>(status);
    }
    error = wait_invocation(invocation);
    if (error != 0)
    {
        (void)_na_invocation_cancel(invocation);
        (void)naos_handle_close(invocation);
        (void)naos_handle_close(service);
        return error;
    }

    naos::system::Framebuffer::get_response response{};
    na_handle_t resources[NA_CHANNEL_MAX_RESOURCES]{};
    na_result_frame_t result{};
    status = client.take_get(invocation, response, wire, sizeof(wire), resources, NA_CHANNEL_MAX_RESOURCES, result);
    (void)naos_handle_close(invocation);
    (void)naos_handle_close(service);
    if (status != NA_STATUS_OK)
    {
        close_result_resources(resources, result.actual_resources);
        return static_cast<int>(status);
    }
    if (const int result_error = invocation_error(result); result_error != 0)
    {
        close_result_resources(resources, result.actual_resources);
        return result_error;
    }
    if (result.actual_resources != 1 || response.framebuffer.value >= result.actual_resources)
    {
        close_result_resources(resources, result.actual_resources);
        return EIO;
    }

    const auto info = response.info;
    const std::uint64_t visible_bytes = info.pitch * info.height;
    if (info.bpp != 32 || info.width < 8 || info.height < 16 || info.pitch < info.width * sizeof(std::uint32_t) ||
        info.smem_bytes < visible_bytes || info.smem_bytes == 0 || (info.smem_bytes & 4095) != 0)
    {
        close_result_resources(resources, result.actual_resources);
        return ENOTSUP;
    }

    const na_handle_t object = resources[response.framebuffer.value];
    resources[response.framebuffer.value] = NA_HANDLE_INVALID;
    close_result_resources(resources, result.actual_resources);
    state.memory = nao::memory_object(nao::handle(object));
    state.mapping = state.memory.map(info.smem_bytes);
    if (!state.mapping)
    {
        state.reset();
        return EIO;
    }
    state.info = info;
    return 0;
}

int connect_master(na_handle_t &master)
{
    na_handle_t manager = NA_HANDLE_INVALID;
    int error = naos_service_connect_versioned("naos://system/terminal", &naos::system::TerminalManager::protocol_uuid,
                                               NA_PROTOCOL_RIGHT_INVOKE | NA_TERMINAL_RIGHT_CONSOLE_MASTER,
                                               naos::system::TerminalManager::revision,
                                               naos::system::TerminalManager::features, &manager);
    if (error != 0)
        return error;

    auto transport = make_transport();
    auto client = naos::system::TerminalManager::TerminalManagerClient(transport.async(), manager);
    std::uint8_t wire[NA_CHANNEL_MAX_MESSAGE_BYTES]{};
    naos::system::TerminalManager::open_console_master_request request{};
    request.mode = 1 | 2;
    na_handle_t invocation = NA_HANDLE_INVALID;
    auto status = client.submit_open_console_master(request, nullptr, 0, &invocation, wire, sizeof(wire));
    if (status != NA_STATUS_OK)
    {
        (void)naos_handle_close(manager);
        return static_cast<int>(status);
    }
    error = wait_invocation(invocation);
    if (error != 0)
    {
        (void)_na_invocation_cancel(invocation);
        (void)naos_handle_close(invocation);
        (void)naos_handle_close(manager);
        return error;
    }
    naos::system::TerminalManager::open_console_master_response response{};
    na_handle_t resources[NA_CHANNEL_MAX_RESOURCES]{};
    na_result_frame_t result{};
    status = client.take_open_console_master(invocation, response, wire, sizeof(wire), resources,
                                             NA_CHANNEL_MAX_RESOURCES, result);
    (void)naos_handle_close(invocation);
    (void)naos_handle_close(manager);
    if (status != NA_STATUS_OK)
    {
        close_result_resources(resources, result.actual_resources);
        return static_cast<int>(status);
    }
    if (const int result_error = invocation_error(result); result_error != 0)
    {
        close_result_resources(resources, result.actual_resources);
        return result_error;
    }
    if (result.actual_resources != 2)
    {
        close_result_resources(resources, result.actual_resources);
        return EIO;
    }
    if (response.master.value >= result.actual_resources || response.job_control.value >= result.actual_resources ||
        response.master.value == response.job_control.value)
    {
        close_result_resources(resources, result.actual_resources);
        return EIO;
    }
    master = resources[response.master.value];
    resources[response.master.value] = NA_HANDLE_INVALID;
    if (response.job_control.value < result.actual_resources)
        (void)naos_handle_close(resources[response.job_control.value]);
    resources[response.job_control.value] = NA_HANDLE_INVALID;
    close_result_resources(resources, result.actual_resources);
    return 0;
}

// The console master owns one bulk region per outstanding request: ttyd maps
// the region for the duration of an invocation, so a per-call scratch buffer
// would only add copies the wire no longer needs (C2).
struct master_bulk_region
{
    nao::memory_object object;
    nao::mapped_memory mapping;

    bool ensure(std::size_t bytes)
    {
        if (bytes == 0)
            return false;
        if (mapping && mapping.size() >= bytes)
            return true;
        constexpr std::size_t page_bytes = 4096;
        if (bytes > SIZE_MAX - (page_bytes - 1))
            return false;
        const std::size_t allocation = (bytes + page_bytes - 1) & ~(page_bytes - 1);
        mapping.reset();
        object = nao::memory_object();
        na_handle_t handle = NA_HANDLE_INVALID;
        if (_na_memory_create(allocation, 0, &handle) != NA_STATUS_OK)
            return false;
        object = nao::memory_object(nao::handle(handle));
        mapping = object.map(allocation);
        if (!mapping)
        {
            object = nao::memory_object();
            return false;
        }
        return true;
    }

    std::uint8_t *data() { return static_cast<std::uint8_t *>(mapping.data()); }
    na_handle_t handle() const { return object.get(); }
};

enum class master_async_kind : std::uint8_t
{
    none,
    read,
    read_watch,
    write,
    write_watch,
};

struct master_async_request
{
    master_async_kind kind = master_async_kind::none;
    na_handle_t invocation = NA_HANDLE_INVALID;
    std::uint8_t wire[4096]{};
    std::size_t requested = 0;
    std::uint64_t generation = 0;
    master_bulk_region region{};
};

constexpr std::uint64_t terminal_readable = 0x001;
constexpr std::uint64_t terminal_writable = 0x004;
constexpr std::uint64_t terminal_hangup = 0x010;

void close_master_async_request(master_async_request &request)
{
    if (request.invocation != NA_HANDLE_INVALID)
        (void)naos_handle_close(request.invocation);
    // `wire` and `region` are per-request scratch that is reused across
    // requests, so only the invocation state is cleared here.
    request.kind = master_async_kind::none;
    request.invocation = NA_HANDLE_INVALID;
    request.requested = 0;
    request.generation = 0;
}

int submit_master_read(na_handle_t master, master_async_request &request)
{
    if (request.kind != master_async_kind::none)
        return EBUSY;
    constexpr std::size_t read_bytes = 1024;
    if (!request.region.ensure(read_bytes))
        return ENOMEM;
    auto transport = make_transport();
    auto client = naos::system::TerminalMaster::TerminalMasterClient(transport.async(), master);
    naos::system::TerminalMaster::read_request message{};
    message.size = read_bytes;
    // Let ttyd retain this invocation while output is unavailable.  A
    // non-blocking EAGAIN is represented as a failed RPC by the generic
    // server dispatcher, which would close the terminal endpoint.
    message.flags = 0;
    message.buffer.value = 0;
    na_resource_disposition_t resource{};
    resource.handle = request.region.handle();
    resource.operation = NA_RESOURCE_DUPLICATE;
    resource.scope = NA_SCOPE_MEMORY_OBJECT;
    const auto status =
        client.submit_read(message, &resource, 1, &request.invocation, request.wire, sizeof(request.wire));
    if (status != NA_STATUS_OK)
    {
        request.invocation = NA_HANDLE_INVALID;
        return EIO;
    }
    request.kind = master_async_kind::read;
    request.requested = message.size;
    return 0;
}

int submit_master_watch(na_handle_t master, master_async_request &request, std::uint64_t mask)
{
    if (request.kind != master_async_kind::none)
        return EBUSY;
    auto transport = make_transport();
    auto client = naos::system::TerminalMaster::TerminalMasterClient(transport.async(), master);
    naos::system::TerminalMaster::watch_request message{};
    message.mask = mask;
    message.observed_generation = request.generation;
    const auto status =
        client.submit_watch(message, nullptr, 0, &request.invocation, request.wire, sizeof(request.wire));
    if (status != NA_STATUS_OK)
    {
        request.invocation = NA_HANDLE_INVALID;
        return EIO;
    }
    request.kind = mask == terminal_writable ? master_async_kind::write_watch : master_async_kind::read_watch;
    return 0;
}

int submit_master_write(na_handle_t master, master_async_request &request, const std::uint8_t *data, std::size_t size)
{
    if (request.kind != master_async_kind::none || size == 0 || size > sizeof(request.wire) / 2)
        return EINVAL;
    if (!request.region.ensure(sizeof(request.wire) / 2))
        return ENOMEM;
    std::memcpy(request.region.data(), data, size);
    auto transport = make_transport();
    auto client = naos::system::TerminalMaster::TerminalMasterClient(transport.async(), master);
    naos::system::TerminalMaster::write_request message{};
    message.size = size;
    // A full terminal input queue is represented by a pending async write;
    // using non-blocking EAGAIN here would make the server dispatcher close
    // the otherwise healthy endpoint.
    message.flags = 0;
    message.buffer.value = 0;
    na_resource_disposition_t resource{};
    resource.handle = request.region.handle();
    resource.operation = NA_RESOURCE_DUPLICATE;
    resource.scope = NA_SCOPE_MEMORY_OBJECT;
    const auto status =
        client.submit_write(message, &resource, 1, &request.invocation, request.wire, sizeof(request.wire));
    if (status != NA_STATUS_OK)
    {
        if (status == NA_STATUS_WOULD_BLOCK)
        {
            request.invocation = NA_HANDLE_INVALID;
            return EAGAIN;
        }
        switch (status)
        {
            case NA_STATUS_ACCESS_DENIED:
                log_to_stdout("consoled: master write access denied\n");
                break;
            case NA_STATUS_INVALID_MESSAGE:
                log_to_stdout("consoled: master write invalid message\n");
                break;
            case NA_STATUS_INVALID_HANDLE:
                log_to_stdout("consoled: master write invalid handle\n");
                break;
            default: {
                char message[96]{};
                snprintf(message, sizeof(message), "consoled: master write submit status=%d\n",
                         static_cast<int>(status));
                log_to_stdout(message);
                break;
            }
        }
        request.invocation = NA_HANDLE_INVALID;
        return EIO;
    }
    request.kind = master_async_kind::write;
    request.requested = size;
    return 0;
}

int complete_master_read(na_handle_t master, master_async_request &request, std::uint8_t *buffer, std::size_t capacity,
                         std::size_t &read, bool &hangup, bool &readable)
{
    read = 0;
    hangup = false;
    readable = false;
    auto transport = make_transport();
    na_result_frame_t result{};
    if (request.kind == master_async_kind::read_watch)
    {
        naos::system::TerminalMaster::watch_response response{};
        auto client = naos::system::TerminalMaster::TerminalMasterClient(transport.async(), master);
        const auto status =
            client.take_watch(request.invocation, response, request.wire, sizeof(request.wire), nullptr, 0, result);
        const auto generation = response.readiness.generation;
        close_master_async_request(request);
        if (status != NA_STATUS_OK)
            return EIO;
        const int error = invocation_error(result);
        if (error != 0)
            return error;
        hangup = (response.readiness.hangup_mask & terminal_hangup) != 0;
        readable = (response.readiness.ready_mask & terminal_readable) != 0;
        request.generation = generation;
        return 0;
    }
    if (request.kind != master_async_kind::read)
        return EINVAL;
    naos::system::TerminalMaster::read_response response{};
    auto client = naos::system::TerminalMaster::TerminalMasterClient(transport.async(), master);
    const auto status =
        client.take_read(request.invocation, response, request.wire, sizeof(request.wire), nullptr, 0, result);
    if (status != NA_STATUS_OK)
    {
        close_master_async_request(request);
        return EIO;
    }
    const int error = invocation_error(result);
    if (error != 0)
    {
        close_master_async_request(request);
        return error;
    }
    if (response.count > capacity || response.count > request.region.mapping.size())
    {
        close_master_async_request(request);
        return EOVERFLOW;
    }
    // The service wrote the payload into the region this request owns; the
    // region stays mapped until the client copies the bytes out.
    std::memcpy(buffer, request.region.data(), static_cast<std::size_t>(response.count));
    read = static_cast<std::size_t>(response.count);
    close_master_async_request(request);
    readable = read != 0;
    return 0;
}

int complete_master_write(na_handle_t master, master_async_request &request, std::size_t &written, bool &would_block)
{
    written = 0;
    would_block = false;
    if (request.kind == master_async_kind::write_watch)
    {
        auto transport = make_transport();
        auto client = naos::system::TerminalMaster::TerminalMasterClient(transport.async(), master);
        naos::system::TerminalMaster::watch_response response{};
        na_result_frame_t result{};
        const auto status =
            client.take_watch(request.invocation, response, request.wire, sizeof(request.wire), nullptr, 0, result);
        close_master_async_request(request);
        if (status != NA_STATUS_OK)
            return EIO;
        return invocation_error(result);
    }
    if (request.kind != master_async_kind::write)
        return EINVAL;
    const std::size_t requested = request.requested;
    auto transport = make_transport();
    auto client = naos::system::TerminalMaster::TerminalMasterClient(transport.async(), master);
    naos::system::TerminalMaster::write_response response{};
    na_result_frame_t result{};
    const auto status =
        client.take_write(request.invocation, response, request.wire, sizeof(request.wire), nullptr, 0, result);
    close_master_async_request(request);
    if (status != NA_STATUS_OK)
        return EIO;
    const int error = invocation_error(result);
    if (error == EAGAIN)
    {
        would_block = true;
        return 0;
    }
    if (error != 0)
        return error;
    if (response.count > requested)
        return EOVERFLOW;
    written = response.count;
    return 0;
}

int master_set_winsize(na_handle_t master, int rows, int cols, std::uint32_t width, std::uint32_t height)
{
    auto transport = make_transport();
    auto client = naos::system::TerminalMaster::TerminalMasterClient(transport.async(), master);
    std::uint8_t wire[256]{};
    naos::system::TerminalMaster::set_winsize_request request{};
    request.size.rows = static_cast<std::uint16_t>(rows);
    request.size.columns = static_cast<std::uint16_t>(cols);
    request.size.x_pixels = static_cast<std::uint16_t>(width);
    request.size.y_pixels = static_cast<std::uint16_t>(height);
    na_handle_t invocation = NA_HANDLE_INVALID;
    auto status = client.submit_set_winsize(request, nullptr, 0, &invocation, wire, sizeof(wire));
    if (status != NA_STATUS_OK)
        return static_cast<int>(status);
    const int error = wait_invocation(invocation);
    if (error != 0)
    {
        (void)naos_handle_close(invocation);
        return error;
    }
    naos::system::TerminalMaster::set_winsize_response response{};
    na_result_frame_t result{};
    status = client.take_set_winsize(invocation, response, wire, sizeof(wire), nullptr, 0, result);
    (void)naos_handle_close(invocation);
    if (status != NA_STATUS_OK)
        return static_cast<int>(status);
    return invocation_error(result);
}

int subscribe_input_source(na_handle_t source, na_handle_t &receiver)
{
    auto transport = make_transport();
    auto client = naos::system::InputEventSource::InputEventSourceClient(transport.async(), source);
    std::uint8_t wire[NA_CHANNEL_MAX_MESSAGE_BYTES]{};
    naos::system::InputEventSource::subscribe_request request{};
    request.max_events = 64;
    na_handle_t invocation = NA_HANDLE_INVALID;
    auto status = client.submit_subscribe(request, nullptr, 0, &invocation, wire, sizeof(wire));
    if (status != NA_STATUS_OK)
        return static_cast<int>(status);

    const int error = wait_invocation(invocation);
    if (error != 0)
    {
        (void)_na_invocation_cancel(invocation);
        (void)naos_handle_close(invocation);
        return error;
    }
    naos::system::InputEventSource::subscribe_response response{};
    na_handle_t resources[NA_CHANNEL_MAX_RESOURCES]{};
    na_result_frame_t result{};
    status =
        client.take_subscribe(invocation, response, wire, sizeof(wire), resources, NA_CHANNEL_MAX_RESOURCES, result);
    (void)naos_handle_close(invocation);
    if (status != NA_STATUS_OK)
    {
        close_result_resources(resources, result.actual_resources);
        return static_cast<int>(status);
    }
    if (invocation_error(result) != 0 || result.actual_resources != 1 ||
        response.receiver.value >= result.actual_resources)
    {
        close_result_resources(resources, result.actual_resources);
        return EIO;
    }
    receiver = resources[response.receiver.value];
    resources[response.receiver.value] = NA_HANDLE_INVALID;
    return 0;
}

int subscribe_input(na_handle_t &receiver)
{
    if (input_event_source == NA_HANDLE_INVALID)
    {
        const int error = naos_resolve_input_event_source(&input_event_source);
        if (error != 0)
            return error;
    }
    return subscribe_input_source(input_event_source, receiver);
}

int subscribe_virtio_input(na_handle_t &source, na_handle_t &receiver)
{
    if (source == NA_HANDLE_INVALID)
    {
        na_handle_t broker = NA_HANDLE_INVALID;
        const int connect_error = naos_service_connect_versioned(
            "naos://system/pci/input", &naos::system::VirtioDeviceAccess::protocol_uuid, NA_PROTOCOL_RIGHT_INVOKE,
            naos::system::VirtioDeviceAccess::revision, naos::system::VirtioDeviceAccess::features, &broker);
        if (connect_error != 0)
            return connect_error;

        auto transport = make_transport();
        auto client = naos::system::VirtioDeviceAccess::VirtioDeviceAccessClient(transport.async(), broker);
        std::uint8_t wire[NA_CHANNEL_MAX_MESSAGE_BYTES]{};
        naos::system::VirtioDeviceAccess::open_request request{};
        request.index = 0;
        na_handle_t invocation = NA_HANDLE_INVALID;
        auto status = client.submit_open(request, nullptr, 0, &invocation, wire, sizeof(wire));
        if (status != NA_STATUS_OK)
        {
            (void)naos_handle_close(broker);
            return static_cast<int>(status);
        }
        const int wait_error = wait_invocation(invocation);
        if (wait_error != 0)
        {
            (void)_na_invocation_cancel(invocation);
            (void)naos_handle_close(invocation);
            (void)naos_handle_close(broker);
            return wait_error;
        }
        naos::system::VirtioDeviceAccess::open_response response{};
        na_handle_t resources[NA_CHANNEL_MAX_RESOURCES]{};
        na_result_frame_t result{};
        status =
            client.take_open(invocation, response, wire, sizeof(wire), resources, NA_CHANNEL_MAX_RESOURCES, result);
        (void)naos_handle_close(invocation);
        (void)naos_handle_close(broker);
        if (status != NA_STATUS_OK)
        {
            close_result_resources(resources, result.actual_resources);
            return static_cast<int>(status);
        }
        if (invocation_error(result) != 0 || result.actual_resources != 1 ||
            response.endpoint.value >= result.actual_resources)
        {
            close_result_resources(resources, result.actual_resources);
            return EIO;
        }
        source = resources[response.endpoint.value];
        resources[response.endpoint.value] = NA_HANDLE_INVALID;
    }
    const int sub_error = subscribe_input_source(source, receiver);
    if (sub_error != 0)
    {
        (void)naos_handle_close(source);
        source = NA_HANDLE_INVALID;
    }
    return sub_error;
}

using consoled::console_key;

const char console_key_char_table[256] = {
    0,   0,   '1', '2', '3', '4', '5',  '6', '7', '8', '9', '0', '-', '=', '\b', '\t', 'q', 'w', 'e',  'r', 't',  'y',
    'u', 'i', 'o', 'p', '[', ']', '\n', 0,   'a', 's', 'd', 'f', 'g', 'h', 'j',  'k',  'l', ';', '\'', '`', 0,    '\\',
    'z', 'x', 'c', 'v', 'b', 'n', 'm',  ',', '.', '/', 0,   '*', 0,   ' ', 0,    0,    0,   0,   0,    0,   0,    0,
    0,   0,   0,   0,   0,   '7', '8',  '9', '-', '4', '5', '6', '+', '1', '2',  '3',  '0', '.', 0,    0,   0,    0,
    0,   0,   0,   0,   0,   0,   0,    0,   0,   0,   0,   0,   0,   0,   0,    0,    0,   0,   0,    0,   '\n', 0};

const char console_key_char_table2[256] = {
    0,   0,   '!', '@', '#', '$', '%',  '^', '&', '*', '(', ')', '_', '+', 0,   0,   'Q', 'W', 'E', 'R', 'T',  'Y',
    'U', 'I', 'O', 'P', '{', '}', '\n', 0,   'A', 'S', 'D', 'F', 'G', 'H', 'J', 'K', 'L', ':', '"', '~', 0,    '|',
    'Z', 'X', 'C', 'V', 'B', 'N', 'M',  '<', '>', '?', 0,   '*', 0,   ' ', 0,   0,   0,   0,   0,   0,   0,    0,
    0,   0,   0,   0,   0,   '7', '8',  '9', '-', '4', '5', '6', '+', '1', '2', '3', '0', '.', 0,   0,   0,    0,
    0,   0,   0,   0,   0,   0,   0,    0,   0,   0,   0,   0,   0,   0,   0,   0,   0,   0,   0,   0,   '\n', 0};

bool console_capslock = false;
bool console_numlock = false;
bool console_scrolllock = false;
bool console_compose_pending = false;
bool console_pressed[256]{};
std::uint8_t console_modifier_state = 0;

bool is_modifier_key(console_key key, std::uint8_t &mask)
{
    switch (key)
    {
        case console_key::left_control:
        case console_key::right_control:
            mask = 1;
            return true;
        case console_key::left_alt:
        case console_key::right_alt:
            mask = 2;
            return true;
        case console_key::left_shift:
        case console_key::right_shift:
            mask = 4;
            return true;
        default:
            mask = 0;
            return false;
    }
}

VTermModifier key_modifiers(const naos::system::InputEventSource::KeyEvent &event)
{
    VTermModifier modifiers = VTERM_MOD_NONE;
    const auto event_modifiers = static_cast<std::uint8_t>(event.modifiers) | console_modifier_state;
    if ((event_modifiers & 1) != 0)
        modifiers = static_cast<VTermModifier>(modifiers | VTERM_MOD_CTRL);
    if ((event_modifiers & 2) != 0)
        modifiers = static_cast<VTermModifier>(modifiers | VTERM_MOD_ALT);
    if ((event_modifiers & 4) != 0)
        modifiers = static_cast<VTermModifier>(modifiers | VTERM_MOD_SHIFT);
    return modifiers;
}

using consoled::key_to_vterm;

void emit_key_event(VTerm *vt, const naos::system::InputEventSource::KeyEvent &event)
{
    const auto k = static_cast<console_key>(event.key_code);
    if (event.kind != NA_INPUT_EVENT_KIND_REPEAT && k == console_key::capslock)
    {
        console_capslock = !console_capslock;
        return;
    }
    if (event.kind != NA_INPUT_EVENT_KIND_REPEAT && k == console_key::numlock)
    {
        console_numlock = !console_numlock;
        return;
    }
    if (event.kind != NA_INPUT_EVENT_KIND_REPEAT && k == console_key::scrolllock)
    {
        console_scrolllock = !console_scrolllock;
        return;
    }
    const bool ctrl = (event.modifiers & 1) != 0;
    const bool alt = (event.modifiers & 2) != 0;
    const bool shift = (event.modifiers & 4) != 0;
    if (ctrl && alt && k == console_key::f12)
        return;

    const auto modifiers = key_modifiers(event);
    VTermKey key = VTERM_KEY_NONE;
    if (!console_numlock)
    {
        switch (k)
        {
            case console_key::pad_8:
                key = VTERM_KEY_UP;
                break;
            case console_key::pad_2:
                key = VTERM_KEY_DOWN;
                break;
            case console_key::pad_4:
                key = VTERM_KEY_LEFT;
                break;
            case console_key::pad_6:
                key = VTERM_KEY_RIGHT;
                break;
            case console_key::pad_7:
                key = VTERM_KEY_HOME;
                break;
            case console_key::pad_1:
                key = VTERM_KEY_END;
                break;
            case console_key::pad_9:
                key = VTERM_KEY_PAGEUP;
                break;
            case console_key::pad_3:
                key = VTERM_KEY_PAGEDOWN;
                break;
            default:
                break;
        }
        if (key != VTERM_KEY_NONE)
        {
            vterm_keyboard_key(vt, key, modifiers);
            return;
        }
    }
    if (key_to_vterm(k, key))
    {
        vterm_keyboard_key(vt, key, modifiers);
        return;
    }
    if (k >= console_key::f1 && k <= console_key::f12)
    {
        const auto index = static_cast<int>(k) - static_cast<int>(console_key::f1) + 1;
        vterm_keyboard_key(vt, static_cast<VTermKey>(VTERM_KEY_FUNCTION(index)), modifiers);
        return;
    }

    std::uint32_t d = static_cast<unsigned char>(console_key_char_table[static_cast<unsigned>(event.key_code) & 0xff]);
    if (shift)
        d = static_cast<unsigned char>(console_key_char_table2[static_cast<unsigned>(event.key_code) & 0xff]);
    if (console_capslock)
    {
        if (d >= 'a' && d <= 'z')
            d = d - 'a' + 'A';
        else if (d >= 'A' && d <= 'Z')
            d = d - 'A' + 'a';
    }
    if (d == 0)
        return;
    if (k == console_key::back_tick && !ctrl && !alt)
    {
        console_compose_pending = true;
        return;
    }
    if (console_compose_pending)
    {
        console_compose_pending = false;
        if (d == 'a')
            d = 0x00e0; // grave-accent dead key + a
    }
    vterm_keyboard_unichar(vt, d, modifiers);
}

std::uint32_t color_to_u32(const VTermColor &color)
{
    return static_cast<std::uint32_t>(color.rgb.red) << 16 | static_cast<std::uint32_t>(color.rgb.green) << 8 |
           static_cast<std::uint32_t>(color.rgb.blue);
}

struct scrollback_store
{
    static constexpr int capacity = 256;
    static constexpr int max_columns = 512;
    struct line
    {
        VTermScreenCell cells[max_columns]{};
    };

    line lines[capacity]{};
    int head = 0;
    int size = 0;

    int push(int columns, const VTermScreenCell *cells)
    {
        if (cells == nullptr || columns < 0 || columns > max_columns)
            return 0;
        const int index = (head + size) % capacity;
        std::memset(lines[index].cells, 0, sizeof(lines[index].cells));
        std::memcpy(lines[index].cells, cells, static_cast<std::size_t>(columns) * sizeof(VTermScreenCell));
        if (size == capacity)
            head = (head + 1) % capacity;
        else
            size++;
        return 1;
    }

    int pop(int columns, VTermScreenCell *cells)
    {
        if (cells == nullptr || columns < 0 || columns > max_columns)
            return 0;
        if (size == 0)
        {
            std::memset(cells, 0, static_cast<std::size_t>(columns) * sizeof(VTermScreenCell));
            return 0;
        }
        const int index = (head + size - 1) % capacity;
        std::memcpy(cells, lines[index].cells, static_cast<std::size_t>(columns) * sizeof(VTermScreenCell));
        size--;
        return 1;
    }

    int clear()
    {
        head = 0;
        size = 0;
        return 1;
    }
};

scrollback_store console_scrollback;

struct renderer
{
    int rows = 0;
    int cols = 0;
    int pitch_pixels = 0;
    std::uint32_t *backbuffer = nullptr;
    bool damaged = false;
    VTermRect damage{};
    bool cursor_visible = false;
    VTermPos cursor{};
    scrollback_store *scrollback = nullptr;
};

void add_damage(renderer &state, VTermRect rect)
{
    rect.start_row = rect.start_row < 0 ? 0 : rect.start_row;
    rect.start_col = rect.start_col < 0 ? 0 : rect.start_col;
    rect.end_row = rect.end_row > state.rows ? state.rows : rect.end_row;
    rect.end_col = rect.end_col > state.cols ? state.cols : rect.end_col;
    if (rect.start_row >= rect.end_row || rect.start_col >= rect.end_col)
        return;
    if (!state.damaged)
    {
        state.damage = rect;
        state.damaged = true;
        return;
    }
    state.damage.start_row = state.damage.start_row < rect.start_row ? state.damage.start_row : rect.start_row;
    state.damage.start_col = state.damage.start_col < rect.start_col ? state.damage.start_col : rect.start_col;
    state.damage.end_row = state.damage.end_row > rect.end_row ? state.damage.end_row : rect.end_row;
    state.damage.end_col = state.damage.end_col > rect.end_col ? state.damage.end_col : rect.end_col;
}

std::uint32_t brighten(std::uint32_t color)
{
    const auto component = [](std::uint32_t value) { return value + (0xffU - value) / 3; };
    return (component((color >> 16) & 0xffU) << 16) | (component((color >> 8) & 0xffU) << 8) | component(color & 0xffU);
}

void render_cell(VTermScreen *screen, renderer &state, int row, int col)
{
    VTermPos pos{};
    VTermScreenCell cell{};
    pos.row = row;
    pos.col = col;
    if (!vterm_screen_get_cell(screen, pos, &cell))
        return;
    vterm_screen_convert_color_to_rgb(screen, &cell.fg);
    vterm_screen_convert_color_to_rgb(screen, &cell.bg);
    std::uint32_t fg = color_to_u32(cell.fg);
    std::uint32_t bg = color_to_u32(cell.bg);
    if (cell.attrs.reverse || (state.cursor_visible && state.cursor.row == row && state.cursor.col == col))
    {
        const auto temp = fg;
        fg = bg;
        bg = temp;
    }
    if (cell.attrs.bold)
        fg = brighten(fg);
    if (cell.attrs.conceal || cell.width == 0)
        fg = bg;

    const std::uint32_t ch = cell.chars[0];
    // vterm uses U+0000 for an empty cell.  Keep it blank instead of sending
    // it through the replacement glyph path, otherwise the whole screen is
    // filled with visible garbage before the first output arrives.
    const std::uint32_t glyph = ch == 0 ? 0 : (ch >= 0x20 && ch <= 0x7e ? ch : 0x7f);
    // vga_font.hpp keeps the source file's codepoint marker before every
    // non-zero glyph.  The marker is not a scanline and must be skipped.
    const std::size_t font_offset = glyph == 0 ? 0 : glyph * 17 + 1;
    for (int y = 0; y < 16; y++)
    {
        const std::uint8_t bits = consoled::vga_font[font_offset + y];
        std::uint32_t *line = state.backbuffer + (row * 16 + y) * state.pitch_pixels + col * 8;
        for (int x = 0; x < 8; x++)
        {
            bool ink = (bits & (0x80 >> x)) != 0;
            if (cell.attrs.underline && y == 15)
                ink = true;
            if (cell.attrs.strike && y == 8)
                ink = true;
            line[x] = ink ? fg : bg;
        }
    }
}

void render_damage(VTermScreen *screen, renderer &state, std::uint32_t *scanout)
{
    if (!state.damaged)
        return;
    const auto rect = state.damage;
    for (int row = rect.start_row; row < rect.end_row; row++)
        for (int col = rect.start_col; col < rect.end_col; col++)
            render_cell(screen, state, row, col);

    const std::size_t start_pixel = static_cast<std::size_t>(rect.start_col) * 8;
    const std::size_t pixels = static_cast<std::size_t>(rect.end_col - rect.start_col) * 8;
    for (int y = rect.start_row * 16; y < rect.end_row * 16; y++)
    {
        auto *source = state.backbuffer + static_cast<std::size_t>(y) * state.pitch_pixels + start_pixel;
        auto *destination = scanout + static_cast<std::size_t>(y) * state.pitch_pixels + start_pixel;
        memcpy(destination, source, pixels * sizeof(std::uint32_t));
    }
    state.damaged = false;
}

int damage_callback(VTermRect rect, void *user)
{
    add_damage(*static_cast<renderer *>(user), rect);
    return 1;
}

int cursor_callback(VTermPos pos, VTermPos old_pos, int visible, void *user)
{
    auto &state = *static_cast<renderer *>(user);
    add_damage(state, {old_pos.row, old_pos.row + 1, old_pos.col, old_pos.col + 1});
    add_damage(state, {pos.row, pos.row + 1, pos.col, pos.col + 1});
    state.cursor = pos;
    state.cursor_visible = visible != 0;
    return 1;
}

int scrollback_pushline(int columns, const VTermScreenCell *cells, void *user)
{
    auto *state = static_cast<renderer *>(user);
    return state->scrollback == nullptr ? 0 : state->scrollback->push(columns, cells);
}

int scrollback_popline(int columns, VTermScreenCell *cells, void *user)
{
    auto *state = static_cast<renderer *>(user);
    return state->scrollback == nullptr ? 0 : state->scrollback->pop(columns, cells);
}

int scrollback_clear(void *user)
{
    auto *state = static_cast<renderer *>(user);
    return state->scrollback == nullptr ? 0 : state->scrollback->clear();
}
} // namespace

int main(int argc, char **argv)
{
    log_to_stdout("consoled: starting\n");
    nao::event_loop loop;
    int master_fd = -1;
    if (argc > 1)
        master_fd = atoi(argv[1]);
    framebuffer_state framebuffer;
    const int framebuffer_error = acquire_framebuffer(framebuffer);
    if (framebuffer_error != 0)
    {
        char message[128]{};
        snprintf(message, sizeof(message), "consoled: framebuffer service unavailable (%d)\n", framebuffer_error);
        log_to_stdout(message);
        return 1;
    }
    auto *scanout = static_cast<std::uint32_t *>(framebuffer.mapping.data());
    auto info = framebuffer.info;
    log_to_stdout("consoled: framebuffer service connected\n");
    int rows = static_cast<int>(info.height / 16);
    int cols = static_cast<int>(info.width / 8);
    int pitch_pixels = static_cast<int>(info.pitch / sizeof(std::uint32_t));
    auto *backbuffer =
        static_cast<std::uint32_t *>(calloc(static_cast<std::size_t>(rows * 16) * pitch_pixels, sizeof(std::uint32_t)));
    if (backbuffer == nullptr)
    {
        log_to_stdout("consoled: backbuffer alloc failed\n");
        return 1;
    }
    renderer render_state{rows, cols, pitch_pixels, backbuffer, false, {}, false, {}, &console_scrollback};
    bool framebuffer_enabled = true;

    VTerm *vt = vterm_new(rows, cols);
    if (vt == nullptr)
    {
        log_to_stdout("consoled: vterm_new failed\n");
        return 1;
    }
    VTermScreen *screen = vterm_obtain_screen(vt);
    VTermScreenCallbacks callbacks{};
    callbacks.damage = damage_callback;
    callbacks.movecursor = cursor_callback;
    callbacks.sb_pushline = scrollback_pushline;
    callbacks.sb_popline = scrollback_popline;
    callbacks.sb_clear = scrollback_clear;
    vterm_screen_set_callbacks(screen, &callbacks, &render_state);
    vterm_screen_set_damage_merge(screen, VTERM_DAMAGE_ROW);
    vterm_screen_reset(screen, 1);
    vterm_screen_enable_altscreen(screen, 1);
    vterm_set_utf8(vt, 1);
    add_damage(render_state, {0, rows, 0, cols});
    render_damage(screen, render_state, scanout);

    const auto render_terminal = [&]() {
        if (framebuffer_enabled)
            render_damage(screen, render_state, scanout);
    };

    na_handle_t master = NA_HANDLE_INVALID;
    if (master_fd < 0)
    {
        int connect_error = EAGAIN;
        for (int attempt = 0; attempt < 8 && connect_error == EAGAIN; attempt++)
        {
            connect_error = connect_master(master);
            if (connect_error == EAGAIN)
                sleep(1);
        }
        if (connect_error != 0)
        {
            char message[96]{};
            snprintf(message, sizeof(message), "consoled: cannot connect ttyd (%d)\n", connect_error);
            log_to_stdout(message);
            return 1;
        }
    }
    else if (fcntl(master_fd, F_SETFL, O_NONBLOCK) != 0)
    {
        char message[96]{};
        snprintf(message, sizeof(message), "consoled: cannot set nonblock errno=%d\n", errno);
        log_to_stdout(message);
        return 1;
    }
    struct winsize ws{};
    ws.ws_row = static_cast<unsigned short>(rows);
    ws.ws_col = static_cast<unsigned short>(cols);
    ws.ws_xpixel = static_cast<unsigned short>(info.width);
    ws.ws_ypixel = static_cast<unsigned short>(info.height);
    if (master_fd >= 0)
        (void)ioctl(master_fd, TIOCSWINSZ, &ws);
    else
        (void)master_set_winsize(master, rows, cols, info.width, info.height);

    na_handle_t input_receiver = NA_HANDLE_INVALID;
    na_handle_t virtio_input_source = NA_HANDLE_INVALID;
    na_handle_t virtio_input_receiver = NA_HANDLE_INVALID;
    std::uint64_t input_retry_after = 0;
    std::uint64_t input_retry_delay = 100;
    std::uint32_t input_retry_failures = 0;
    std::uint64_t virtio_input_retry_after = 0;
    std::uint32_t virtio_input_attempts = 0;
    int shutdown_status = 1;
    const int input_error = subscribe_input(input_receiver);
    if (input_error != 0)
    {
        char message[96]{};
        snprintf(message, sizeof(message), "consoled: input subscribe failed (%d)\n", input_error);
        log_to_stdout(message);
        return 1;
    }
    else
    {
        log_to_stdout("consoled: input subscribed\n");
    }
    if (subscribe_virtio_input(virtio_input_source, virtio_input_receiver) == 0)
        log_to_stdout("consoled: virtio input subscribed\n");
    else
        virtio_input_retry_after = monotonic_millis() + 500;
    const int frontend_error = publish_frontend_listener();
    if (frontend_error != 0)
    {
        char message[112]{};
        snprintf(message, sizeof(message), "consoled: ConsoleFrontend registration failed (%d)\n", frontend_error);
        log_to_stdout(message);
        if (input_receiver != NA_HANDLE_INVALID)
            (void)naos_handle_close(input_receiver);
        return 1;
    }
    log_to_stdout("consoled: ready service=naos://system/console\n");

    master_async_request master_read_request{};
    master_async_request master_write_request{};
    std::uint8_t pending_master_output[8192]{};
    std::size_t pending_master_output_size = 0;

    auto disable_framebuffer = [&]() {
        if (!framebuffer_enabled)
            return;
        framebuffer.reset();
        scanout = nullptr;
        framebuffer_enabled = false;
        log_to_stdout("consoled: framebuffer disabled\n");
    };

    auto enable_framebuffer = [&]() -> bool {
        if (framebuffer_enabled)
            return true;
        framebuffer_state replacement;
        if (acquire_framebuffer(replacement) != 0)
        {
            log_to_stdout("consoled: framebuffer service enable failed\n");
            return false;
        }
        const auto new_info = replacement.info;
        const int new_rows = static_cast<int>(new_info.height / 16);
        const int new_cols = static_cast<int>(new_info.width / 8);
        const int new_pitch_pixels = static_cast<int>(new_info.pitch / sizeof(std::uint32_t));
        const bool geometry_changed = new_rows != rows || new_cols != cols || new_pitch_pixels != pitch_pixels ||
                                      new_info.width != info.width || new_info.height != info.height;
        auto *new_backbuffer = backbuffer;
        if (geometry_changed)
        {
            new_backbuffer = static_cast<std::uint32_t *>(
                calloc(static_cast<std::size_t>(new_rows * 16) * new_pitch_pixels, sizeof(std::uint32_t)));
            if (new_backbuffer == nullptr)
            {
                replacement.reset();
                log_to_stdout("consoled: framebuffer enable backbuffer failed\n");
                return false;
            }
        }

        if (geometry_changed)
        {
            free(backbuffer);
            backbuffer = new_backbuffer;
            render_state.rows = new_rows;
            render_state.cols = new_cols;
            render_state.pitch_pixels = new_pitch_pixels;
            render_state.backbuffer = new_backbuffer;
            vterm_set_size(vt, new_rows, new_cols);
            rows = new_rows;
            cols = new_cols;
            pitch_pixels = new_pitch_pixels;
        }
        framebuffer = std::move(replacement);
        scanout = static_cast<std::uint32_t *>(framebuffer.mapping.data());
        info = framebuffer.info;
        framebuffer_enabled = true;

        struct winsize enable_ws{};
        enable_ws.ws_row = static_cast<unsigned short>(rows);
        enable_ws.ws_col = static_cast<unsigned short>(cols);
        enable_ws.ws_xpixel = static_cast<unsigned short>(info.width);
        enable_ws.ws_ypixel = static_cast<unsigned short>(info.height);
        if (master_fd >= 0)
            (void)ioctl(master_fd, TIOCSWINSZ, &enable_ws);
        else
            (void)master_set_winsize(master, rows, cols, info.width, info.height);

        add_damage(render_state, {0, rows, 0, cols});
        vterm_screen_flush_damage(screen);
        render_damage(screen, render_state, scanout);
        log_to_stdout("consoled: framebuffer enabled\n");
        return true;
    };

    for (;;)
    {
        const auto retry_now = monotonic_millis();
        if (input_receiver == NA_HANDLE_INVALID && retry_now >= input_retry_after)
        {
            na_handle_t replacement = NA_HANDLE_INVALID;
            const int retry_error = subscribe_input(replacement);
            if (retry_error == 0)
            {
                input_receiver = replacement;
                input_retry_delay = 100;
                input_retry_after = 0;
                input_retry_failures = 0;
                log_to_stdout("consoled: input receiver resubscribed\n");
            }
            else
            {
                input_retry_failures++;
                if (input_retry_failures >= 8)
                {
                    log_to_stdout("consoled: input receiver unavailable; shutting down\n");
                    goto shutdown;
                }
                input_retry_after = retry_now + input_retry_delay;
                input_retry_delay = input_retry_delay < 5000 ? input_retry_delay * 2 : 5000;
            }
        }
        if (virtio_input_receiver == NA_HANDLE_INVALID && virtio_input_attempts < 10 &&
            retry_now >= virtio_input_retry_after)
        {
            virtio_input_attempts++;
            if (subscribe_virtio_input(virtio_input_source, virtio_input_receiver) == 0)
            {
                virtio_input_attempts = 0;
                virtio_input_retry_after = 0;
                log_to_stdout("consoled: virtio input subscribed\n");
            }
            else
            {
                virtio_input_retry_after = retry_now + 500;
            }
        }
        if (master_fd < 0)
        {
            if (master_read_request.kind == master_async_kind::none &&
                submit_master_watch(master, master_read_request, terminal_readable | terminal_hangup) != 0)
            {
                log_to_stdout("consoled: cannot submit master read watch\n");
                goto shutdown;
            }
            if (master_write_request.kind == master_async_kind::none && pending_master_output_size != 0)
            {
                const std::size_t write_size = pending_master_output_size < sizeof(master_write_request.wire) / 2
                                                   ? pending_master_output_size
                                                   : sizeof(master_write_request.wire) / 2;
                const int submit_error =
                    submit_master_write(master, master_write_request, pending_master_output, write_size);
                if (submit_error != 0 && submit_error != EAGAIN)
                {
                    log_to_stdout("consoled: cannot submit master write\n");
                    goto shutdown;
                }
            }
        }

        constexpr std::uint64_t invalid_wait_index = static_cast<std::uint64_t>(-1);
        na_handle_t wait_handles[max_wait_handles]{};
        na_epoll_event_t wait_registrations[max_wait_handles]{};
        na_epoll_event_t returned_events[max_wait_handles]{};
        std::uint64_t frontend_client_wait_indices[max_frontend_clients]{};
        for (auto &index : frontend_client_wait_indices)
            index = invalid_wait_index;
        uint64_t wait_count = 0;
        const auto append_wait = [&](na_handle_t handle, uint64_t events) -> uint64_t {
            if (handle == NA_HANDLE_INVALID || events == 0)
                return invalid_wait_index;
            for (uint64_t index = 0; index < wait_count; index++)
            {
                if (wait_handles[index] == handle)
                {
                    wait_registrations[index].events |= events;
                    return index;
                }
            }
            if (wait_count == max_wait_handles)
                return invalid_wait_index;
            const auto index = wait_count++;
            wait_handles[index] = handle;
            wait_registrations[index] = {events, index};
            return index;
        };
        const std::uint64_t frontend_listener_wait_index =
            frontend_listener != NA_HANDLE_INVALID
                ? append_wait(frontend_listener, NA_EPOLL_EVENT_READABLE | NA_EPOLL_EVENT_HANGUP)
                : invalid_wait_index;
        for (std::uint64_t index = 0; index < frontend_client_count; index++)
        {
            frontend_client_wait_indices[index] =
                append_wait(frontend_clients[index], NA_EPOLL_EVENT_READABLE | NA_EPOLL_EVENT_HANGUP);
        }
        const uint64_t master_read_wait_index =
            master_fd < 0 && master_read_request.kind != master_async_kind::none ? wait_count : invalid_wait_index;
        if (master_read_wait_index != invalid_wait_index)
            (void)append_wait(master_read_request.invocation, NA_EPOLL_EVENT_READABLE | NA_EPOLL_EVENT_HANGUP);
        const uint64_t master_write_wait_index =
            master_fd < 0 && master_write_request.kind != master_async_kind::none ? wait_count : invalid_wait_index;
        if (master_write_wait_index != invalid_wait_index)
            (void)append_wait(master_write_request.invocation, NA_EPOLL_EVENT_READABLE | NA_EPOLL_EVENT_HANGUP);
        const uint64_t master_write_retry_index =
            master_fd < 0 && master_write_request.kind == master_async_kind::none && pending_master_output_size != 0
                ? wait_count
                : invalid_wait_index;
        if (master_write_retry_index != invalid_wait_index)
            (void)append_wait(master, NA_EPOLL_EVENT_WRITABLE | NA_EPOLL_EVENT_HANGUP);
        const uint64_t input_wait_index = input_receiver != NA_HANDLE_INVALID ? wait_count : invalid_wait_index;
        if (input_receiver != NA_HANDLE_INVALID)
            (void)append_wait(input_receiver, NA_EPOLL_EVENT_READABLE | NA_EPOLL_EVENT_HANGUP);
        const uint64_t virtio_input_wait_index =
            virtio_input_receiver != NA_HANDLE_INVALID ? wait_count : invalid_wait_index;
        if (virtio_input_receiver != NA_HANDLE_INVALID)
            (void)append_wait(virtio_input_receiver, NA_EPOLL_EVENT_READABLE | NA_EPOLL_EVENT_HANGUP);
        if (wait_count == 0)
        {
            log_to_stdout("consoled: no wait handles\n");
            break;
        }

        struct timespec deadline{};
        if (clock_gettime(CLOCK_MONOTONIC, &deadline) != 0)
        {
            log_to_stdout("consoled: clock_gettime failed\n");
            break;
        }
        const auto retry_deadline = input_receiver == NA_HANDLE_INVALID ? input_retry_after : 0;
        if (retry_deadline != 0)
        {
            const auto now_ms = static_cast<std::uint64_t>(deadline.tv_sec) * 1000 + deadline.tv_nsec / 1'000'000;
            if (retry_deadline < now_ms)
            {
                deadline.tv_sec = static_cast<time_t>(retry_deadline / 1000);
                deadline.tv_nsec = static_cast<long>((retry_deadline % 1000) * 1'000'000);
            }
            else
                deadline.tv_sec += 2;
        }
        else
            deadline.tv_sec += 2;
        na_handle_t epoll = NA_HANDLE_INVALID;
        if (loop.create(epoll) != NA_STATUS_OK)
            break;
        bool epoll_ready = true;
        for (uint64_t index = 0; index < wait_count; index++)
        {
            if (loop.control(epoll, NA_EPOLL_CTL_ADD, wait_handles[index], &wait_registrations[index]) != NA_STATUS_OK)
            {
                epoll_ready = false;
                break;
            }
        }
        if (!epoll_ready)
        {
            (void)naos_handle_close(epoll);
            break;
        }
        uint64_t returned_count = 0;
        const auto wait_status = loop.wait(epoll, returned_events, max_wait_handles, returned_count, &deadline);
        (void)naos_handle_close(epoll);
        if (wait_status == NA_STATUS_WAIT_TIMED_OUT)
            continue;
        if (wait_status != NA_STATUS_OK)
        {
            char message[96]{};
            snprintf(message, sizeof(message), "consoled: wait failed status=%d\n", static_cast<int>(wait_status));
            log_to_stdout(message);
            break;
        }
        uint64_t observed[max_wait_handles]{};
        for (uint64_t index = 0; index < returned_count; index++)
        {
            if (returned_events[index].data < wait_count)
                observed[returned_events[index].data] |= returned_events[index].events;
        }
        std::uint8_t frontend_request[NA_CHANNEL_MAX_MESSAGE_BYTES]{};
        std::uint8_t frontend_response[NA_CHANNEL_MAX_MESSAGE_BYTES]{};
        na_handle_t frontend_resources[NA_CHANNEL_MAX_RESOURCES]{};
        if (frontend_listener_wait_index != invalid_wait_index &&
            (observed[frontend_listener_wait_index] & (NA_EPOLL_EVENT_READABLE | NA_EPOLL_EVENT_HANGUP)) != 0)
        {
            if ((observed[frontend_listener_wait_index] & NA_EPOLL_EVENT_HANGUP) != 0)
            {
                log_to_stdout("consoled: ConsoleFrontend listener closed\n");
                goto shutdown;
            }
            na_channel_receive_frame_t accepted{};
            accepted.struct_size = sizeof(accepted);
            accepted.byte_capacity = NA_CHANNEL_MAX_MESSAGE_BYTES;
            accepted.resource_capacity = NA_CHANNEL_MAX_RESOURCES;
            accepted.bytes = reinterpret_cast<std::uint64_t>(frontend_request);
            accepted.resources = reinterpret_cast<std::uint64_t>(frontend_resources);
            const auto receive_status = _na_channel_receive(frontend_listener, &accepted);
            if (receive_status == NA_STATUS_OK)
            {
                const bool valid = accepted.actual_bytes == 0 && accepted.actual_resources == 1 &&
                                   accepted.responder == NA_HANDLE_INVALID &&
                                   valid_frontend_server(frontend_resources[0]);
                if (valid && frontend_client_count < max_frontend_clients)
                {
                    frontend_clients[frontend_client_count++] = frontend_resources[0];
                    frontend_resources[0] = NA_HANDLE_INVALID;
                }
                for (std::uint64_t index = 0; index < accepted.actual_resources && index < NA_CHANNEL_MAX_RESOURCES;
                     index++)
                {
                    if (frontend_resources[index] != NA_HANDLE_INVALID)
                        (void)naos_handle_close(frontend_resources[index]);
                }
            }
        }
        // Bound each turn to one accept and one request per active client. This
        // keeps frontend traffic from starving rendering and keyboard input.
        for (std::uint64_t index = 0; index < frontend_client_count;)
        {
            const auto wait_index = frontend_client_wait_indices[index];
            if (wait_index == invalid_wait_index ||
                (observed[wait_index] & (NA_EPOLL_EVENT_READABLE | NA_EPOLL_EVENT_HANGUP)) == 0)
            {
                index++;
                continue;
            }
            auto &client = frontend_clients[index];
            na_channel_receive_frame_t request{};
            request.struct_size = sizeof(request);
            request.byte_capacity = NA_CHANNEL_MAX_MESSAGE_BYTES;
            request.resource_capacity = NA_CHANNEL_MAX_RESOURCES;
            request.bytes = reinterpret_cast<std::uint64_t>(frontend_request);
            request.resources = reinterpret_cast<std::uint64_t>(frontend_resources);
            const auto receive_status = _na_channel_receive(client, &request);
            if (receive_status == NA_STATUS_PEER_CLOSED)
            {
                (void)naos_handle_close(client);
                frontend_clients[index] = frontend_clients[--frontend_client_count];
                frontend_client_wait_indices[index] = frontend_client_wait_indices[frontend_client_count];
                continue;
            }
            if (receive_status == NA_STATUS_OK)
            {
                const auto dispatch_status = dispatch_frontend_request(
                    client, request, frontend_request, frontend_response, static_cast<std::uint32_t>(rows),
                    static_cast<std::uint32_t>(cols), framebuffer_enabled, input_receiver != NA_HANDLE_INVALID);
                for (std::uint64_t resource_index = 0;
                     resource_index < request.actual_resources && resource_index < NA_CHANNEL_MAX_RESOURCES;
                     resource_index++)
                {
                    if (frontend_resources[resource_index] != NA_HANDLE_INVALID)
                        (void)naos_handle_close(frontend_resources[resource_index]);
                }
                if (dispatch_status != NA_STATUS_OK)
                {
                    (void)naos_handle_close(client);
                    frontend_clients[index] = frontend_clients[--frontend_client_count];
                    frontend_client_wait_indices[index] = frontend_client_wait_indices[frontend_client_count];
                    continue;
                }
            }
            index++;
        }
        if (master_write_retry_index != invalid_wait_index &&
            (observed[master_write_retry_index] & NA_EPOLL_EVENT_HANGUP) != 0)
        {
            log_to_stdout("consoled: master endpoint closed\n");
            goto shutdown;
        }

        std::uint8_t buffer[1024]{};
        if (master_read_wait_index != invalid_wait_index &&
            (observed[master_read_wait_index] & (NA_EPOLL_EVENT_READABLE | NA_EPOLL_EVENT_HANGUP)) != 0)
        {
            const auto kind = master_read_request.kind;
            std::size_t read_size = 0;
            bool hangup = false;
            bool readable = false;
            int read_error =
                complete_master_read(master, master_read_request, buffer, sizeof(buffer), read_size, hangup, readable);
            if (read_error == 0 && kind == master_async_kind::read_watch)
            {
                if (!readable && hangup)
                {
                    log_to_stdout("consoled: master hangup\n");
                    goto shutdown;
                }
                read_error = submit_master_read(master, master_read_request);
            }
            if (read_error != 0)
            {
                char message[96]{};
                snprintf(message, sizeof(message), "consoled: master read failed errno=%d\n", read_error);
                log_to_stdout(message);
                goto shutdown;
            }
            if (kind == master_async_kind::read && read_size != 0)
            {
                vterm_input_write(vt, reinterpret_cast<const char *>(buffer), read_size);
                vterm_screen_flush_damage(screen);
                render_terminal();
            }
            if (kind == master_async_kind::read && read_size == 0 && !hangup)
            {
                // A non-zero terminal read request has no EOF state on the
                // master side. Treat an empty completed invocation as a
                // transient protocol race and re-arm the readiness watch;
                // tearing down the frontend here hangs up the foreground
                // shell and turns the display black.
                log_to_stdout("consoled: empty master read; retrying\n");
                continue;
            }
        }

        if (master_write_wait_index != invalid_wait_index &&
            (observed[master_write_wait_index] & (NA_EPOLL_EVENT_READABLE | NA_EPOLL_EVENT_HANGUP)) != 0)
        {
            const auto kind = master_write_request.kind;
            std::size_t written = 0;
            bool would_block = false;
            int write_error = complete_master_write(master, master_write_request, written, would_block);
            if (write_error != 0)
            {
                char message[96]{};
                snprintf(message, sizeof(message), "consoled: master write failed errno=%d\n", write_error);
                log_to_stdout(message);
                goto shutdown;
            }
            if (kind == master_async_kind::write)
            {
                if (written > pending_master_output_size)
                {
                    log_to_stdout("consoled: invalid master write count\n");
                    goto shutdown;
                }
                if (written != 0)
                {
                    pending_master_output_size -= written;
                    std::memmove(pending_master_output, pending_master_output + written, pending_master_output_size);
                }
                if (would_block && pending_master_output_size != 0 &&
                    submit_master_watch(master, master_write_request, terminal_writable) != 0)
                {
                    log_to_stdout("consoled: cannot submit master write watch\n");
                    goto shutdown;
                }
            }
        }

        if (master_fd >= 0)
        {
            struct pollfd poll_item{master_fd, POLLIN | POLLHUP | POLLERR, 0};
            if (poll(&poll_item, 1, 0) > 0 && (poll_item.revents & (POLLHUP | POLLERR)) != 0)
                break;
            if (poll_item.revents & POLLIN)
            {
                for (;;)
                {
                    const int n = static_cast<int>(read(master_fd, buffer, sizeof(buffer)));
                    if (n > 0)
                    {
                        vterm_input_write(vt, reinterpret_cast<const char *>(buffer), static_cast<std::size_t>(n));
                        vterm_screen_flush_damage(screen);
                        render_terminal();
                        continue;
                    }
                    if (n < 0 && errno == EAGAIN)
                        break;
                    if (n == 0 || (n < 0 && errno != EAGAIN))
                        goto shutdown;
                }
            }
        }

        auto drain_input_receiver = [&](na_handle_t receiver) -> bool {
            for (;;)
            {
                na_channel_receive_frame_t frame{};
                frame.struct_size = sizeof(frame);
                frame.byte_capacity = sizeof(buffer);
                frame.resource_capacity = 0;
                frame.bytes = reinterpret_cast<std::uint64_t>(buffer);
                const auto receive_status = _na_channel_receive(receiver, &frame);
                if (receive_status != NA_STATUS_OK)
                    return true;

                naos::canonical::reader reader(buffer, frame.actual_bytes);
                naos::system::InputEventSource::KeyEvent event{};
                naos::system::InputEventSource::KeyEvent_decode(reader, event);
                if (!reader.good())
                    continue;
                if (event.kind == NA_INPUT_EVENT_KIND_FRAMEBUFFER_DISABLE)
                {
                    disable_framebuffer();
                    continue;
                }
                if (event.kind == NA_INPUT_EVENT_KIND_FRAMEBUFFER_ENABLE)
                {
                    (void)enable_framebuffer();
                    continue;
                }
                if (event.kind == NA_INPUT_EVENT_KIND_OVERRUN)
                {
                    console_capslock = false;
                    console_numlock = false;
                    console_scrolllock = false;
                    console_compose_pending = false;
                    console_modifier_state = 0;
                    std::memset(console_pressed, 0, sizeof(console_pressed));
                    log_to_stdout("consoled: input overrun; keyboard state reset\n");
                    continue;
                }
                const unsigned key_index = static_cast<unsigned>(event.key_code) & 0xff;
                const auto key = static_cast<console_key>(event.key_code);
                if (event.kind == NA_INPUT_EVENT_KIND_RELEASE)
                {
                    console_pressed[key_index] = false;
                    std::uint8_t modifier = 0;
                    if (is_modifier_key(key, modifier))
                        console_modifier_state = static_cast<std::uint8_t>(console_modifier_state & ~modifier);
                    continue;
                }
                const bool repeat = event.kind == NA_INPUT_EVENT_KIND_REPEAT;
                if (event.kind != NA_INPUT_EVENT_KIND_PRESS && !repeat)
                    continue;
                if (!repeat)
                {
                    console_pressed[key_index] = true;
                    std::uint8_t modifier = 0;
                    if (is_modifier_key(key, modifier))
                        console_modifier_state = static_cast<std::uint8_t>(console_modifier_state | modifier);
                }
                else if (!console_pressed[key_index])
                    continue;
                emit_key_event(vt, event);
                std::uint8_t mapped[128]{};
                const std::size_t mapped_size = vterm_output_read(vt, reinterpret_cast<char *>(mapped), sizeof(mapped));
                if (mapped_size != 0)
                {
                    if (master_fd >= 0)
                        (void)write(master_fd, mapped, mapped_size);
                    else
                    {
                        if (mapped_size > sizeof(pending_master_output) - pending_master_output_size)
                        {
                            log_to_stdout("consoled: master output queue full\n");
                            return false;
                        }
                        std::memcpy(pending_master_output + pending_master_output_size, mapped, mapped_size);
                        pending_master_output_size += mapped_size;
                    }
                }
            }
        };

        if (virtio_input_wait_index != invalid_wait_index &&
            (observed[virtio_input_wait_index] & (NA_EPOLL_EVENT_READABLE | NA_EPOLL_EVENT_HANGUP)) != 0)
        {
            if ((observed[virtio_input_wait_index] & NA_EPOLL_EVENT_HANGUP) != 0)
            {
                (void)naos_handle_close(virtio_input_receiver);
                virtio_input_receiver = NA_HANDLE_INVALID;
                if (virtio_input_source != NA_HANDLE_INVALID)
                {
                    (void)naos_handle_close(virtio_input_source);
                    virtio_input_source = NA_HANDLE_INVALID;
                }
                virtio_input_attempts = 0;
                virtio_input_retry_after = monotonic_millis() + 500;
                log_to_stdout("consoled: virtio input receiver closed\n");
            }
            else if (!drain_input_receiver(virtio_input_receiver))
            {
                goto shutdown;
            }
        }

        if (input_wait_index == invalid_wait_index ||
            (observed[input_wait_index] & (NA_EPOLL_EVENT_READABLE | NA_EPOLL_EVENT_HANGUP)) == 0)
            continue;
        if ((observed[input_wait_index] & NA_EPOLL_EVENT_HANGUP) != 0)
        {
            (void)naos_handle_close(input_receiver);
            input_receiver = NA_HANDLE_INVALID;
            console_capslock = false;
            console_numlock = false;
            console_scrolllock = false;
            console_compose_pending = false;
            console_modifier_state = 0;
            std::memset(console_pressed, 0, sizeof(console_pressed));
            log_to_stdout("consoled: input receiver closed\n");
            continue;
        }
        if (!drain_input_receiver(input_receiver))
            goto shutdown;
    }

shutdown:

    close_master_async_request(master_read_request);
    close_master_async_request(master_write_request);
    free(backbuffer);
    framebuffer.reset();
    if (master_fd >= 0)
        close(master_fd);
    else
        (void)naos_handle_close(master);
    if (virtio_input_receiver != NA_HANDLE_INVALID)
        (void)naos_handle_close(virtio_input_receiver);
    if (virtio_input_source != NA_HANDLE_INVALID)
        (void)naos_handle_close(virtio_input_source);
    if (input_receiver != NA_HANDLE_INVALID)
        (void)naos_handle_close(input_receiver);
    if (input_event_source != NA_HANDLE_INVALID)
        (void)naos_handle_close(input_event_source);
    log_to_stdout("consoled: rendered\n");
    return shutdown_status;
}
