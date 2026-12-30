#include "invocation_io.hpp"
#include "invocation_region_support.hpp"
#include "kernel/arch/klib.hpp"
#include "kernel/dev/framebuffer.hpp"
#include "kernel/errno.hpp"
#include "kernel/input_event_source.hpp"
#include "kernel/ipc/channel.hpp"
#include "kernel/ipc/invocation.hpp"
#include "kernel/log.hpp"
#include "kernel/mm/data_plane.hpp"
#include "kernel/mm/memory.hpp"
#include "kernel/mm/new.hpp"
#include "kernel/mm/reclaim.hpp"
#include "kernel/pipe.hpp"
#include "kernel/task.hpp"
#include "kernel/terminal.hpp"
#include "kernel/terminal_views.hpp"
#include "kernel/timer.hpp"
#include "kernel/ucontext.hpp"
#include "kernel/usercopy.hpp"
#include "naos/generated/system/Framebuffer.hpp"
#include "naos/generated/system/Framebuffer_kernel_dispatch.hpp"
#include "naos/generated/system/InputDevice.hpp"
#include "naos/generated/system/InputDevice_kernel_dispatch.hpp"
#include "naos/generated/system/KernelLog.hpp"
#include "naos/generated/system/KernelLog_kernel_dispatch.hpp"
#include "naos/generated/system/MemoryObject.hpp"
#include "naos/generated/system/MemoryObject_kernel_dispatch.hpp"
#include "naos/generated/system/Stream.hpp"
#include "naos/generated/system/Stream_kernel_dispatch.hpp"
#include "naos/generated/system/TerminalDriverControl.hpp"
#include "naos/generated/system/TerminalDriverControl_kernel_dispatch.hpp"
#include "naos/generated/system/TerminalDriverFactory.hpp"
#include "naos/generated/system/TerminalDriverFactory_kernel_dispatch.hpp"
#include "naos/generated/system/TerminalJobControl.hpp"
#include "naos/generated/system/TerminalJobControl_kernel_dispatch.hpp"
#include "naos/generated/system_uapi.h"
#include <atomic>
#include <limits>
#include <type_traits>

KLOG_MODULE(ipc);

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

template <typename Layout> bool valid_iov_layout(const Layout &layout, u64 size)
{
    if (layout.segment_count > layout.lengths.size())
        return false;
    u64 total = 0;
    for (u64 i = 0; i < layout.segment_count; i++)
    {
        if (layout.lengths[i] > size || total > size - layout.lengths[i])
            return false;
        total += layout.lengths[i];
    }
    return total == size;
}

constexpr u64 region_copy_chunk = 4096;
constexpr u64 max_pipe_io_continuations = 128;
std::atomic_uint64_t active_pipe_io_continuations{0};

i64 stream_read_data(dev::pipe::stream_endpoint &stream, byte *data, u64 size, u64 flags, invocation_state &state);
i64 stream_write_data(dev::pipe::stream_endpoint &stream, const byte *data, u64 size, const char *process_name,
                      u64 flags, invocation_state &state);

template <typename Stream> i64 stream_read_data(Stream &stream, byte *data, u64 size, u64, invocation_state &)
{
    return stream.read(data, size);
}

/// Resolve the bulk region a migrated method names with `buffer`.  A region
/// travels as an argument resource of the invocation, so the decoded index
/// selects from this request's resource list.  The generated contract admits
/// exactly one duplicated MemoryObject; enforce binding, scope, disposition
/// and the memory rights the transfer direction needs before the object is
/// touched.  A violation is EINVAL for the caller.
na_status_t copy_object_span(data_plane::memory_object &source, u64 source_offset,
                             data_plane::memory_object &destination, u64 destination_offset, u64 size, u64 &actual)
{
    actual = 0;
    if (&source == &destination)
        return NA_STATUS_INVALID_ARGUMENT;
    byte bounce[region_copy_chunk];
    while (actual != size)
    {
        const u64 remaining = size - actual;
        const u64 chunk = remaining < region_copy_chunk ? remaining : region_copy_chunk;
        u64 read_bytes = 0;
        auto status = source.read(source_offset + actual, bounce, chunk, read_bytes);
        if (status != NA_STATUS_OK)
            return status;
        u64 written_bytes = 0;
        status = destination.write(destination_offset + actual, bounce, read_bytes, written_bytes);
        if (status != NA_STATUS_OK)
            return status;
        if (written_bytes != read_bytes)
            return NA_STATUS_IO_ERROR;
        actual += written_bytes;
    }
    return NA_STATUS_OK;
}

/// Pull bytes the stream produced into the caller's region.  A v-layout's
/// segment lengths are consecutive inside the region, so the transfer stays
/// contiguous there; `error` receives the stream's negative errno when it
/// fails mid-transfer, and the returned count is what was written.
template <typename Stream>
u64 fill_region_from_stream(Stream &stream, data_plane::memory_object &region, u64 region_offset, u64 size, i64 &error,
                            u64 flags, invocation_state &state)
{
    u64 count = 0;
    byte bounce[region_copy_chunk];
    while (count < size)
    {
        const u64 remaining = size - count;
        const u64 chunk = remaining < region_copy_chunk ? remaining : region_copy_chunk;
        const auto produced = stream_read_data(stream, bounce, chunk, flags, state);
        if (produced < 0)
        {
            error = produced;
            break;
        }
        if (produced == 0)
            break;
        u64 written_bytes = 0;
        const auto status = region.write(region_offset + count, bounce, static_cast<u64>(produced), written_bytes);
        if (status != NA_STATUS_OK)
        {
            error = EINVAL;
            break;
        }
        count += written_bytes;
        if (written_bytes != static_cast<u64>(produced))
            break;
        if constexpr (requires { Stream::read_once; })
            break;
    }
    return count;
}

/// Send the bytes the caller placed in its region to the stream, returning
/// how many were consumed and the negative errno on failure.
i64 write_to_stream(dev::tty::console_stream &stream, const byte *data, u64 size, const char *process_name)
{
    (void)process_name;
    return stream.write(data, size);
}

i64 write_to_stream(dev::tty::klog_stream &stream, const byte *data, u64 size, const char *process_name)
{
    return stream.write(data, size, process_name);
}

i64 write_to_stream(memory::memory_pressure_stream &stream, const byte *data, u64 size, const char *process_name)
{
    (void)process_name;
    return stream.write(data, size);
}

template <typename Stream>
i64 stream_write_data(Stream &stream, const byte *data, u64 size, const char *process_name, u64, invocation_state &)
{
    return write_to_stream(stream, data, size, process_name);
}

template <typename Stream>
u64 drain_region_to_stream(Stream &stream, data_plane::memory_object &region, u64 region_offset, u64 size,
                           const char *process_name, i64 &error, u64 flags, invocation_state &state)
{
    u64 consumed = 0;
    byte bounce[region_copy_chunk];
    while (consumed < size)
    {
        const u64 remaining = size - consumed;
        const u64 chunk = remaining < region_copy_chunk ? remaining : region_copy_chunk;
        u64 read_bytes = 0;
        const auto status = region.read(region_offset + consumed, bounce, chunk, read_bytes);
        if (status != NA_STATUS_OK)
        {
            error = EINVAL;
            break;
        }
        const auto written = stream_write_data(stream, bounce, read_bytes, process_name, flags, state);
        if (written < 0)
        {
            error = written;
            break;
        }
        consumed += static_cast<u64>(written);
        if (static_cast<u64>(written) != read_bytes)
            break;
    }
    return consumed;
}

class file_call_wait_registration
{
  public:
    explicit file_call_wait_registration(invocation_state &state)
        : state_(state)
    {
    }

    ~file_call_wait_registration()
    {
        if (queue_ != nullptr)
            state_.clear_execution_wait_queue(queue_);
    }

    bool interrupted() const { return state_.execution_interrupted(); }

    void register_queue(task::wait_queue_t *queue)
    {
        if (queue_ != nullptr && queue_ != queue)
            state_.clear_execution_wait_queue(queue_);
        queue_ = queue;
        if (queue_ != nullptr)
            state_.set_execution_wait_queue(queue_);
    }

  private:
    invocation_state &state_;
    task::wait_queue_t *queue_ = nullptr;
};

i64 stream_read_data(dev::pipe::stream_endpoint &stream, byte *data, u64 size, u64 flags, invocation_state &state)
{
    if (!stream.reader())
        return EBADF;
    if (data == nullptr)
        return EFAULT;

    file_call_wait_registration wait(state);
    for (;;)
    {
        const auto count = stream.shared().try_read(data, size);
        if (count != EAGAIN || (flags & 1) != 0)
            return count;

        auto &queue = stream.shared().readable_waiters();
        wait.register_queue(&queue);
        const auto result = queue.do_wait_result([&] { return stream.shared().readable(); }, nullptr, nullptr, nullptr,
                                                 true, [&] { return wait.interrupted(); }, task::block_reason::io);
        if (result != task::wait_result::condition_met)
            return EINTR;
    }
}

i64 stream_write_data(dev::pipe::stream_endpoint &stream, const byte *data, u64 size, const char *, u64 flags,
                      invocation_state &state)
{
    if (stream.reader())
        return EBADF;
    if (data == nullptr)
        return EFAULT;

    file_call_wait_registration wait(state);
    for (;;)
    {
        const auto count = stream.shared().try_write(data, size);
        if (count != EAGAIN || (flags & 1) != 0)
            return count;

        auto &queue = stream.shared().writable_waiters();
        wait.register_queue(&queue);
        const auto result =
            queue.do_wait_result([&] { return stream.shared().write_ready(size); }, nullptr, nullptr, nullptr, true,
                                 [&] { return wait.interrupted(); }, task::block_reason::io);
        if (result != task::wait_result::condition_met)
            return EINTR;
    }
}

struct pipe_io_continuation
{
    handle_t<invocation_state> state;
    handle_t<dev::pipe::stream_endpoint> stream;
    handle_t<data_plane::memory_object> region;
    u64 region_offset;
    u64 remaining;
    u64 initial_count;
    u64 flags;
    bool reading;
    char process_name[32]{};

    pipe_io_continuation(handle_t<invocation_state> state, handle_t<dev::pipe::stream_endpoint> stream,
                         handle_t<data_plane::memory_object> region, u64 region_offset, u64 remaining,
                         u64 initial_count, u64 flags, bool reading, const char *process_name)
        : state(std::move(state))
        , stream(std::move(stream))
        , region(std::move(region))
        , region_offset(region_offset)
        , remaining(remaining)
        , initial_count(initial_count)
        , flags(flags)
        , reading(reading)
    {
        if (process_name != nullptr)
        {
            u64 index = 0;
            for (; index + 1 < sizeof(this->process_name) && process_name[index] != '\0'; ++index)
                this->process_name[index] = process_name[index];
            this->process_name[index] = '\0';
        }
    }

    void run()
    {
        i64 error = 0;
        const u64 transferred =
            reading ? fill_region_from_stream(*stream, *region, region_offset, remaining, error, flags, *state)
                    : drain_region_to_stream(*stream, *region, region_offset, remaining, process_name, error, flags,
                                             *state);
        const u64 total = initial_count + transferred;

        if (state->cancellation_requested())
        {
            state->complete_failure(NA_EXECUTION_OUTCOME_UNKNOWN, NA_OUTCOME_REASON_CANCEL_REQUESTED);
        }
        else if (state->execution_interrupted())
        {
            // The deadline/cancellation path owns completion after waking this
            // continuation from the pipe wait queue.
        }
        else
        {
            // POSIX read/write returns a committed prefix even if a later
            // chunk observes an error (notably EAGAIN for nonblocking writes).
            if (total != 0)
                error = 0;
            freelibcxx::vector<byte> response(memory::KernelAllocatorV);
            bool encoded = false;
            if (error == 0)
            {
                if (reading)
                {
                    naos::system::Stream::read_response value{};
                    value.count = total;
                    encoded = encode_message(response, value, naos::system::Stream::encode_read_response);
                }
                else
                {
                    naos::system::Stream::write_response value{};
                    value.count = total;
                    encoded = encode_message(response, value, naos::system::Stream::encode_write_response);
                }
                if (!encoded)
                    error = ENOMEM;
            }
            auto resources = empty_resources();
            state->complete_reply(std::move(response), std::move(resources), error);
        }
        state->clear_dispatch_deferred();
        active_pipe_io_continuations.fetch_sub(1, std::memory_order_release);
    }
};

struct pipe_io_thread_start
{
    handle_t<pipe_io_continuation> continuation;
};

void pipe_io_continuation_worker(task::thread_start_info_t *info)
{
    auto *start = static_cast<pipe_io_thread_start *>(info->args);
    memory::Delete<>(memory::KernelAllocatorV, info);
    auto continuation = std::move(start->continuation);
    memory::Delete<>(memory::KernelAllocatorV, start);
    continuation->run();
    task::do_exit_thread(0);
}

bool start_pipe_io_continuation(invocation_state &state, const khandle &stream_owner,
                                capability::transfer_record_list &resources, u64 buffer_index,
                                data_plane::memory_object &region, u64 region_offset, u64 remaining, u64 initial_count,
                                u64 flags, bool reading, const char *process_name)
{
    auto active = active_pipe_io_continuations.load(std::memory_order_acquire);
    for (;;)
    {
        if (active >= max_pipe_io_continuations)
            return false;
        if (active_pipe_io_continuations.compare_exchange_weak(active, active + 1, std::memory_order_acq_rel))
            break;
    }

    auto state_handle = state.retain_self();
    if (!state_handle)
    {
        active_pipe_io_continuations.fetch_sub(1, std::memory_order_release);
        return false;
    }
    auto &record = resources.at(buffer_index);
    handle_t<dev::pipe::stream_endpoint> stream_handle(stream_owner.get_control());
    handle_t<data_plane::memory_object> region_handle(record.resource.object().get_control());
    if (!stream_handle || !region_handle)
    {
        active_pipe_io_continuations.fetch_sub(1, std::memory_order_release);
        return false;
    }
    auto continuation = handle_t<pipe_io_continuation>::make(std::move(state_handle), std::move(stream_handle),
                                                             std::move(region_handle), region_offset, remaining,
                                                             initial_count, flags, reading, process_name);
    if (!continuation)
    {
        active_pipe_io_continuations.fetch_sub(1, std::memory_order_release);
        return false;
    }
    auto *start = memory::New<pipe_io_thread_start>(memory::KernelAllocatorV, std::move(continuation));
    if (start == nullptr)
    {
        active_pipe_io_continuations.fetch_sub(1, std::memory_order_release);
        return false;
    }

    state.mark_dispatch_deferred();
    if (task::create_thread(task::current_process(), pipe_io_continuation_worker, nullptr, start, 0, nullptr) ==
        nullptr)
    {
        state.clear_dispatch_deferred();
        memory::Delete<>(memory::KernelAllocatorV, start);
        active_pipe_io_continuations.fetch_sub(1, std::memory_order_release);
        return false;
    }
    return true;
}

template <typename Stream> struct stream_kernel_handler
{
    invocation_state &state;
    Stream &stream;
    const char *process_name;
    khandle stream_owner;
    kernel_dispatch::kernel_view_context *view_context = nullptr;

    na_status_t invalid_request()
    {
        return state.complete_failure(NA_EXECUTION_NOT_DELIVERED, NA_OUTCOME_REASON_PROTOCOL_VIOLATION)
                   ? NA_STATUS_OK
                   : NA_STATUS_INVALID_MESSAGE;
    }

    kernel_dispatch::method_result read(const naos::system::Stream::read_request &request,
                                        naos::system::Stream::read_response &response,
                                        capability::transfer_record_list &resources, capability::transfer_record_list &)
    {
        u64 region_offset = 0;
        auto *region =
            request_region_object(resources, request.buffer.value, NA_MEMORY_RIGHT_MAP | NA_MEMORY_RIGHT_WRITE, 0,
                                  request.size, region_offset);
        if (region == nullptr || !region->writable(region_offset, request.size))
            return kernel_dispatch::method_result::error(EINVAL);
        i64 error = 0;
        constexpr bool is_pipe = std::is_same_v<Stream, dev::pipe::stream_endpoint>;
        constexpr bool is_klog = std::is_same_v<Stream, dev::tty::klog_stream>;
        const u64 transfer_flags = is_pipe ? request.flags | 1 : request.flags;
        u64 count = fill_region_from_stream(stream, *region, region_offset, request.size, error, transfer_flags, state);
        if constexpr (is_pipe)
        {
            if (error == EAGAIN && count == 0 && (request.flags & 1) == 0)
            {
                if (start_pipe_io_continuation(state, stream_owner, resources, request.buffer.value, *region,
                                               region_offset, request.size, 0, request.flags, true, process_name))
                    return kernel_dispatch::method_result::deferred_reply();
                return kernel_dispatch::method_result::error(ENOMEM);
            }
        }
        if constexpr (is_klog)
        {
            if (error == 0 && count == 0 && (request.flags & 1) == 0 && view_context != nullptr &&
                view_context->defer_process_wait != nullptr)
            {
                if (!view_context->defer_process_wait(view_context->dispatch_context, log::klog_readers_wait_queue()))
                    return state.execution_interrupted() ? kernel_dispatch::method_result::interrupted()
                                                         : kernel_dispatch::method_result::error(ENOMEM);
                i64 retry_error = 0;
                count = fill_region_from_stream(stream, *region, region_offset, request.size, retry_error,
                                                transfer_flags, state);
                error = retry_error;
                if (count == 0 && error == 0)
                    return kernel_dispatch::method_result::deferred_reply();
                if (view_context->cancel_process_wait != nullptr)
                    view_context->cancel_process_wait(view_context->dispatch_context);
            }
        }
        if (count != 0)
            error = 0;
        response.count = error < 0 ? static_cast<u64>(-error) : count;
        return error == 0 ? kernel_dispatch::method_result::success()
                          : kernel_dispatch::method_result::error_reply(error);
    }

    kernel_dispatch::method_result write(const naos::system::Stream::write_request &request,
                                         naos::system::Stream::write_response &response,
                                         capability::transfer_record_list &resources,
                                         capability::transfer_record_list &)
    {
        u64 region_offset = 0;
        auto *region =
            request_region_object(resources, request.buffer.value, NA_MEMORY_RIGHT_MAP | NA_MEMORY_RIGHT_READ, 0,
                                  request.size, region_offset);
        if (region == nullptr || !region->readable(region_offset, request.size))
            return kernel_dispatch::method_result::error(EINVAL);
        i64 error = 0;
        constexpr bool is_pipe = std::is_same_v<Stream, dev::pipe::stream_endpoint>;
        const u64 transfer_flags = is_pipe ? request.flags | 1 : request.flags;
        const u64 consumed = drain_region_to_stream(stream, *region, region_offset, request.size, process_name, error,
                                                    transfer_flags, state);
        if constexpr (is_pipe)
        {
            if (error == EAGAIN && consumed < request.size && (request.flags & 1) == 0)
            {
                if (start_pipe_io_continuation(state, stream_owner, resources, request.buffer.value, *region,
                                               region_offset + consumed, request.size - consumed, consumed,
                                               request.flags, false, process_name))
                    return kernel_dispatch::method_result::deferred_reply();
                return kernel_dispatch::method_result::error(ENOMEM);
            }
        }
        if (consumed != 0)
            error = 0;
        response.count = error < 0 ? static_cast<u64>(-error) : consumed;
        return error == 0 ? kernel_dispatch::method_result::success()
                          : kernel_dispatch::method_result::error_reply(error);
    }

    kernel_dispatch::method_result readv(const naos::system::Stream::readv_request &request,
                                         naos::system::Stream::readv_response &response,
                                         capability::transfer_record_list &resources,
                                         capability::transfer_record_list &)
    {
        if (!valid_iov_layout(request.layout, request.size))
            return kernel_dispatch::method_result::failure(NA_EXECUTION_NOT_DELIVERED,
                                                           NA_OUTCOME_REASON_PROTOCOL_VIOLATION);
        u64 region_offset = 0;
        auto *region =
            request_region_object(resources, request.buffer.value, NA_MEMORY_RIGHT_MAP | NA_MEMORY_RIGHT_WRITE, 0,
                                  request.size, region_offset);
        if (region == nullptr || !region->writable(region_offset, request.size))
            return kernel_dispatch::method_result::error(EINVAL);
        i64 error = 0;
        constexpr bool is_pipe = std::is_same_v<Stream, dev::pipe::stream_endpoint>;
        constexpr bool is_klog = std::is_same_v<Stream, dev::tty::klog_stream>;
        const u64 transfer_flags = is_pipe ? request.flags | 1 : request.flags;
        u64 count = fill_region_from_stream(stream, *region, region_offset, request.size, error, transfer_flags, state);
        if constexpr (is_pipe)
        {
            if (error == EAGAIN && count == 0 && (request.flags & 1) == 0)
            {
                if (start_pipe_io_continuation(state, stream_owner, resources, request.buffer.value, *region,
                                               region_offset, request.size, 0, request.flags, true, process_name))
                    return kernel_dispatch::method_result::deferred_reply();
                return kernel_dispatch::method_result::error(ENOMEM);
            }
        }
        if constexpr (is_klog)
        {
            if (error == 0 && count == 0 && (request.flags & 1) == 0 && view_context != nullptr &&
                view_context->defer_process_wait != nullptr)
            {
                if (!view_context->defer_process_wait(view_context->dispatch_context, log::klog_readers_wait_queue()))
                    return state.execution_interrupted() ? kernel_dispatch::method_result::interrupted()
                                                         : kernel_dispatch::method_result::error(ENOMEM);
                i64 retry_error = 0;
                count = fill_region_from_stream(stream, *region, region_offset, request.size, retry_error,
                                                transfer_flags, state);
                error = retry_error;
                if (count == 0 && error == 0)
                    return kernel_dispatch::method_result::deferred_reply();
                if (view_context->cancel_process_wait != nullptr)
                    view_context->cancel_process_wait(view_context->dispatch_context);
            }
        }
        if (count != 0)
            error = 0;
        response.count = error < 0 ? static_cast<u64>(-error) : count;
        return error == 0 ? kernel_dispatch::method_result::success()
                          : kernel_dispatch::method_result::error_reply(error);
    }

    kernel_dispatch::method_result writev(const naos::system::Stream::writev_request &request,
                                          naos::system::Stream::writev_response &response,
                                          capability::transfer_record_list &resources,
                                          capability::transfer_record_list &)
    {
        if (!valid_iov_layout(request.layout, request.size))
            return kernel_dispatch::method_result::failure(NA_EXECUTION_NOT_DELIVERED,
                                                           NA_OUTCOME_REASON_PROTOCOL_VIOLATION);
        u64 region_offset = 0;
        auto *region =
            request_region_object(resources, request.buffer.value, NA_MEMORY_RIGHT_MAP | NA_MEMORY_RIGHT_READ, 0,
                                  request.size, region_offset);
        if (region == nullptr || !region->readable(region_offset, request.size))
            return kernel_dispatch::method_result::error(EINVAL);
        i64 error = 0;
        constexpr bool is_pipe = std::is_same_v<Stream, dev::pipe::stream_endpoint>;
        const u64 transfer_flags = is_pipe ? request.flags | 1 : request.flags;
        const u64 consumed = drain_region_to_stream(stream, *region, region_offset, request.size, process_name, error,
                                                    transfer_flags, state);
        if constexpr (is_pipe)
        {
            if (error == EAGAIN && consumed < request.size && (request.flags & 1) == 0)
            {
                if (start_pipe_io_continuation(state, stream_owner, resources, request.buffer.value, *region,
                                               region_offset + consumed, request.size - consumed, consumed,
                                               request.flags, false, process_name))
                    return kernel_dispatch::method_result::deferred_reply();
                return kernel_dispatch::method_result::error(ENOMEM);
            }
        }
        if (consumed != 0)
            error = 0;
        response.count = error < 0 ? static_cast<u64>(-error) : consumed;
        return error == 0 ? kernel_dispatch::method_result::success()
                          : kernel_dispatch::method_result::error_reply(error);
    }
};

template <typename Stream>
na_status_t publish_stream_call(invocation_state &state, Stream &stream, u64 method_id,
                                const freelibcxx::vector<byte> &request, capability::transfer_record_list &resources,
                                task::process_t *caller, khandle stream_owner = khandle{},
                                kernel_dispatch::kernel_view_context *view_context = nullptr)
{
    state.mark_dispatched();
    const char *process_name = caller == nullptr || caller->name[0] == '\0' ? "process" : caller->name;
    stream_kernel_handler<Stream> handler{state, stream, process_name, std::move(stream_owner), view_context};
    return naos::system::Stream::StreamKernelDispatcher::dispatch(handler, state, method_id, request, resources);
}

struct kernel_log_kernel_handler
{
    invocation_state &state;
    kernel_dispatch::kernel_view_context *view_context = nullptr;

    na_status_t invalid_request() { return NA_STATUS_INVALID_MESSAGE; }

    static bool fill_region(u64 cursor, data_plane::memory_object &region, u64 region_offset, u64 size, bool color,
                            log::level min_level, u64 &next_cursor, u64 &total_written, u64 &total_dropped)
    {
        next_cursor = cursor;
        total_written = 0;
        total_dropped = 0;
        byte bounce[region_copy_chunk];
        while (total_written < size)
        {
            const u64 remaining = size - total_written;
            const u64 chunk = remaining < region_copy_chunk ? remaining : region_copy_chunk;
            const auto res = log::read_records_stateless(next_cursor, reinterpret_cast<char *>(bounce), chunk, color,
                                                         min_level, total_written == 0);
            next_cursor = res.next_cursor;
            total_dropped += res.dropped;
            if (res.written == 0)
                break;
            u64 written_bytes = 0;
            const auto status = region.write(region_offset + total_written, bounce, res.written, written_bytes);
            if (status != NA_STATUS_OK || written_bytes != res.written)
                return false;
            total_written += written_bytes;
        }
        return true;
    }

    kernel_dispatch::method_result read(const naos::system::KernelLog::read_request &request,
                                        naos::system::KernelLog::read_response &response,
                                        capability::transfer_record_list &resources, capability::transfer_record_list &)
    {
        if (request.size == 0 || request.min_level > static_cast<u8>(log::level::panic))
            return kernel_dispatch::method_result::error(EINVAL);
        u64 region_offset = 0;
        auto *region =
            request_region_object(resources, request.buffer.value, NA_MEMORY_RIGHT_MAP | NA_MEMORY_RIGHT_WRITE, 0,
                                  request.size, region_offset);
        if (region == nullptr || !region->writable(region_offset, request.size))
            return kernel_dispatch::method_result::error(EINVAL);

        const bool nonblock = (request.flags & 1) != 0;
        const bool color = (request.flags & 2) != 0;
        const auto min_level = static_cast<log::level>(request.min_level);

        u64 next_cursor = request.cursor;
        u64 total_written = 0;
        u64 total_dropped = 0;
        if (!fill_region(request.cursor, *region, region_offset, request.size, color, min_level, next_cursor,
                         total_written, total_dropped))
            return kernel_dispatch::method_result::error(EINVAL);

        if (total_written == 0 && !nonblock && view_context != nullptr && view_context->defer_process_wait != nullptr)
        {
            if (!view_context->defer_process_wait(view_context->dispatch_context, log::klog_readers_wait_queue()))
                return state.execution_interrupted() ? kernel_dispatch::method_result::interrupted()
                                                     : kernel_dispatch::method_result::error(ENOMEM);
            u64 retry_next = request.cursor;
            u64 retry_written = 0;
            u64 retry_dropped = 0;
            if (!fill_region(request.cursor, *region, region_offset, request.size, color, min_level, retry_next,
                             retry_written, retry_dropped))
            {
                if (view_context->cancel_process_wait != nullptr)
                    view_context->cancel_process_wait(view_context->dispatch_context);
                return kernel_dispatch::method_result::error(EINVAL);
            }
            if (retry_written == 0)
                return kernel_dispatch::method_result::deferred_reply();
            if (view_context->cancel_process_wait != nullptr)
                view_context->cancel_process_wait(view_context->dispatch_context);
            next_cursor = retry_next;
            total_written = retry_written;
            total_dropped = retry_dropped;
        }

        response.next_cursor = next_cursor;
        response.count = total_written;
        response.dropped = total_dropped;
        return kernel_dispatch::method_result::success();
    }

    kernel_dispatch::method_result get_info(const naos::system::KernelLog::get_info_request &,
                                            naos::system::KernelLog::get_info_response &response,
                                            const capability::transfer_record_list &,
                                            capability::transfer_record_list &)
    {
        const auto info = log::get_ring_info();
        response.oldest_sequence = info.oldest_sequence;
        response.committed_sequence = info.committed_sequence;
        response.capacity_slots = info.capacity_slots;
        response.retained_slots = info.retained_slots;
        response.total_dropped = info.total_dropped;
        return kernel_dispatch::method_result::success();
    }
};

na_status_t publish_kernel_log_call(invocation_state &state, u64 method_id, const freelibcxx::vector<byte> &request,
                                    capability::transfer_record_list &resources,
                                    kernel_dispatch::kernel_view_context *view_context)
{
    state.mark_dispatched();
    kernel_log_kernel_handler handler{state, view_context};
    return naos::system::KernelLog::KernelLogKernelDispatcher::dispatch(handler, state, method_id, request, resources);
}

struct memory_object_kernel_handler
{
    data_plane::memory_object &object;
    const capability::metadata &object_meta;

    na_status_t invalid_request() { return NA_STATUS_INVALID_MESSAGE; }
    u64 view_offset() const { return object_meta.dynamic_view ? 0 : object_meta.view_offset; }
    u64 view_length() const { return object_meta.dynamic_view ? object.size() : object_meta.view_length; }

    kernel_dispatch::method_result seal(const naos::system::MemoryObject::seal_request &,
                                        const naos::system::MemoryObject::seal_response &,
                                        const capability::transfer_record_list &, capability::transfer_record_list &)
    {
        if (view_offset() != 0 || view_length() != object.size())
            return kernel_dispatch::method_result::error(EACCES);
        switch (object.seal())
        {
            case NA_STATUS_OK:
                return kernel_dispatch::method_result::success();
            case NA_STATUS_WOULD_BLOCK:
                return kernel_dispatch::method_result::error(EBUSY);
            case NA_STATUS_RESOURCE_EXHAUSTED:
                return kernel_dispatch::method_result::error(ENOMEM);
            default:
                return kernel_dispatch::method_result::error(ENOTSUP);
        }
    }

    bool resolve_object_offset(u64 offset, u64 length, u64 &absolute) const
    {
        const auto extent = view_length();
        const auto base = view_offset();
        if (length == 0 || offset > extent || length > extent - offset || base > ~u64(0) - offset)
            return false;
        absolute = base + offset;
        return true;
    }

    kernel_dispatch::method_result get_info(const naos::system::MemoryObject::get_info_request &,
                                            naos::system::MemoryObject::get_info_response &response,
                                            const capability::transfer_record_list &,
                                            capability::transfer_record_list &)
    {
        response.flags = object.flags();
        response.size = view_length();
        response.max_size = NA_MEMORY_OBJECT_MAX_BYTES;
        return kernel_dispatch::method_result::success();
    }

    kernel_dispatch::method_result read(const naos::system::MemoryObject::read_request &request,
                                        naos::system::MemoryObject::read_response &response,
                                        capability::transfer_record_list &resources, capability::transfer_record_list &)
    {
        u64 region_offset = 0;
        auto *region =
            request_region_object(resources, request.buffer.value, NA_MEMORY_RIGHT_MAP | NA_MEMORY_RIGHT_WRITE, 0,
                                  request.size, region_offset);
        u64 object_offset = 0;
        if (region == nullptr || !region->writable(region_offset, request.size) ||
            !resolve_object_offset(request.offset, request.size, object_offset) ||
            !object.readable(object_offset, request.size))
            return kernel_dispatch::method_result::error(EINVAL);

        u64 actual = 0;
        if (copy_object_span(object, object_offset, *region, region_offset, request.size, actual) != NA_STATUS_OK)
            return kernel_dispatch::method_result::error(EINVAL);
        response.count = actual;
        return kernel_dispatch::method_result::success();
    }

    kernel_dispatch::method_result write(const naos::system::MemoryObject::write_request &request,
                                         naos::system::MemoryObject::write_response &response,
                                         capability::transfer_record_list &resources,
                                         capability::transfer_record_list &)
    {
        u64 region_offset = 0;
        auto *region =
            request_region_object(resources, request.buffer.value, NA_MEMORY_RIGHT_MAP | NA_MEMORY_RIGHT_READ, 0,
                                  request.size, region_offset);
        u64 object_offset = 0;
        if (region == nullptr || !region->readable(region_offset, request.size) ||
            !resolve_object_offset(request.offset, request.size, object_offset))
            return kernel_dispatch::method_result::error(EINVAL);
        if (!object.writable(object_offset, request.size))
            return kernel_dispatch::method_result::error((object.flags() & NA_MEMORY_FLAG_READ_ONLY) != 0 ? EACCES
                                                                                                          : EINVAL);

        u64 actual = 0;
        const auto status = copy_object_span(*region, region_offset, object, object_offset, request.size, actual);
        if (status != NA_STATUS_OK)
            return kernel_dispatch::method_result::error(status == NA_STATUS_ACCESS_DENIED ? EACCES : EINVAL);
        response.count = actual;
        return kernel_dispatch::method_result::success();
    }
};

na_status_t publish_memory_object_call(invocation_state &state, data_plane::memory_object &memory_object,
                                       const capability::metadata &object_meta, u64 method_id,
                                       const freelibcxx::vector<byte> &request,
                                       capability::transfer_record_list &resources)
{
    memory_object_kernel_handler handler{memory_object, object_meta};
    return naos::system::MemoryObject::MemoryObjectKernelDispatcher::dispatch(handler, state, method_id, request,
                                                                              resources);
}

struct framebuffer_kernel_handler
{
    dev::framebuffer::framebuffer_service &framebuffer;
    invocation_state &state;
    kobject *ownership_receiver = nullptr;

    na_status_t invalid_request()
    {
        return state.complete_reply(empty_bytes(), empty_resources(), EINVAL) ? NA_STATUS_OK : NA_STATUS_PEER_CLOSED;
    }

    static void finish_ownership(void *context, bool committed)
    {
        auto &handler = *static_cast<framebuffer_kernel_handler *>(context);
        if (!committed && handler.ownership_receiver != nullptr)
            (void)handler.framebuffer.rollback_ownership_subscription(handler.ownership_receiver);
    }

    kernel_dispatch::method_result get(const naos::system::Framebuffer::get_request &,
                                       naos::system::Framebuffer::get_response &response,
                                       const capability::transfer_record_list &,
                                       capability::transfer_record_list &response_resources)
    {
        if (!term::try_acquire_framebuffer_user_writer())
            return kernel_dispatch::method_result::error(EBUSY);

        auto object = handle_t<data_plane::memory_object>::make(
            framebuffer.physical_base(), static_cast<byte *>(framebuffer.kernel_view()), framebuffer.frame_bytes(),
            &term::release_framebuffer_user_writer);
        if (!object)
        {
            term::release_framebuffer_user_writer();
            return kernel_dispatch::method_result::error(ENOMEM);
        }

        auto object_meta =
            kernel_view_metadata(NA_SCOPE_MEMORY_OBJECT, naos::system::MemoryObject::protocol_uuid,
                                 NA_RIGHT_TRANSFER | NA_RIGHT_WAIT | NA_RIGHT_INSPECT,
                                 NA_MEMORY_RIGHT_READ | NA_MEMORY_RIGHT_WRITE | NA_MEMORY_RIGHT_MAP,
                                 naos::system::MemoryObject::revision, naos::system::MemoryObject::features);
        object_meta.binding = NA_BINDING_MEMORY_OBJECT;
        object_meta.view_offset = 0;
        object_meta.view_length = framebuffer.frame_bytes();

        response.info.width = framebuffer.width();
        response.info.height = framebuffer.height();
        response.info.pitch = framebuffer.pitch();
        response.info.bpp = framebuffer.bpp();
        response.info.type = framebuffer.type();
        response.info.smem_bytes = framebuffer.frame_bytes();
        response.framebuffer.value = 0;

        response_resources.push_back(capability::transfer_record(
            NA_HANDLE_INVALID, true, capability::transferred_resource(std::move(object), object_meta)));
        return kernel_dispatch::method_result::success();
    }

    kernel_dispatch::method_result
    subscribe_ownership(const naos::system::Framebuffer::subscribe_ownership_request &,
                        naos::system::Framebuffer::subscribe_ownership_response &response,
                        const capability::transfer_record_list &, capability::transfer_record_list &response_resources)
    {
        khandle receiver;
        u64 generation = 0;
        bool user_enabled = true;
        if (!framebuffer.subscribe_ownership(receiver, generation, user_enabled))
            return kernel_dispatch::method_result::error(EBUSY);

        ownership_receiver = receiver.operator&();
        auto meta = kernel_view_metadata(NA_SCOPE_FRAMEBUFFER, naos::system::Framebuffer::protocol_uuid,
                                         NA_RIGHT_TRANSFER | NA_RIGHT_WAIT | NA_RIGHT_INSPECT,
                                         NA_RIGHT_TRANSFER | NA_RIGHT_WAIT | NA_RIGHT_INSPECT);
        meta.binding = NA_BINDING_RAW_CHANNEL_END;
        meta.scope = 0;

        response.current_generation = generation;
        response.user_enabled = user_enabled ? 1 : 0;
        response.events.value = 0;
        response_resources.push_back(
            capability::transfer_record(NA_HANDLE_INVALID, true, capability::transferred_resource(receiver, meta)));
        return kernel_dispatch::method_result::success_with_completion(this, finish_ownership);
    }
};

na_status_t publish_framebuffer_call(invocation_state &state, dev::framebuffer::framebuffer_service &framebuffer,
                                     u64 method_id, const freelibcxx::vector<byte> &wire)
{
    capability::transfer_record_list resources(memory::KernelAllocatorV);
    framebuffer_kernel_handler handler{framebuffer, state};
    return naos::system::Framebuffer::FramebufferKernelDispatcher::dispatch(handler, state, method_id, wire, resources);
}

struct ps2_input_device_kernel_handler
{
    dev::input::ps2_input_device &device;
    invocation_state &state;
    kobject *stream_receiver = nullptr;

    na_status_t invalid_request()
    {
        return state.complete_reply(empty_bytes(), empty_resources(), EINVAL) ? NA_STATUS_OK : NA_STATUS_PEER_CLOSED;
    }

    static void finish_stream(void *context, bool committed)
    {
        auto &handler = *static_cast<ps2_input_device_kernel_handler *>(context);
        if (!committed && handler.stream_receiver != nullptr)
            (void)handler.device.rollback_stream(handler.stream_receiver);
    }

    kernel_dispatch::method_result get_info(const naos::system::InputDevice::get_info_request &,
                                            naos::system::InputDevice::get_info_response &response,
                                            const capability::transfer_record_list &,
                                            capability::transfer_record_list &)
    {
        device.fill_device_info(response.info);
        return kernel_dispatch::method_result::success();
    }

    kernel_dispatch::method_result
    open_channel_stream(const naos::system::InputDevice::open_channel_stream_request &request,
                        naos::system::InputDevice::open_channel_stream_response &response,
                        const capability::transfer_record_list &, capability::transfer_record_list &response_resources)
    {
        khandle receiver;
        u32 negotiated = 0;
        if (!device.open_channel_stream(receiver, request.max_frames, negotiated))
            return kernel_dispatch::method_result::error(request.max_frames == 0 || request.max_frames > 128 ? EINVAL
                                                                                                             : EBUSY);

        stream_receiver = receiver.operator&();
        auto meta = kernel_view_metadata(NA_SCOPE_INPUT_DEVICE, naos::system::InputDevice::protocol_uuid,
                                         NA_RIGHT_TRANSFER | NA_RIGHT_WAIT | NA_RIGHT_INSPECT,
                                         NA_RIGHT_TRANSFER | NA_RIGHT_WAIT | NA_RIGHT_INSPECT);
        meta.binding = NA_BINDING_RAW_CHANNEL_END;
        meta.scope = 0;

        response.negotiated_frames = negotiated;
        response.stream_channel.value = 0;
        response_resources.push_back(
            capability::transfer_record(NA_HANDLE_INVALID, true, capability::transferred_resource(receiver, meta)));
        return kernel_dispatch::method_result::success_with_completion(this, finish_stream);
    }

    kernel_dispatch::method_result open_ring_stream(const naos::system::InputDevice::open_ring_stream_request &request,
                                                    naos::system::InputDevice::open_ring_stream_response &response,
                                                    const capability::transfer_record_list &,
                                                    capability::transfer_record_list &response_resources)
    {
        khandle control;
        khandle ring_mem;
        u32 negotiated = 0;
        if (!device.open_ring_stream(control, ring_mem, request.capacity, negotiated))
            return kernel_dispatch::method_result::error(EBUSY);

        stream_receiver = control.operator&();
        auto ctrl_meta = kernel_view_metadata(NA_SCOPE_INPUT_DEVICE, naos::system::InputDevice::protocol_uuid,
                                              NA_RIGHT_TRANSFER | NA_RIGHT_WAIT | NA_RIGHT_INSPECT,
                                              NA_RIGHT_TRANSFER | NA_RIGHT_WAIT | NA_RIGHT_INSPECT);
        ctrl_meta.binding = NA_BINDING_RAW_CHANNEL_END;
        ctrl_meta.scope = 0;

        auto mem_meta =
            kernel_view_metadata(NA_SCOPE_MEMORY_OBJECT, naos::system::MemoryObject::protocol_uuid,
                                 NA_RIGHT_TRANSFER | NA_RIGHT_WAIT | NA_RIGHT_INSPECT,
                                 NA_MEMORY_RIGHT_READ | NA_MEMORY_RIGHT_WRITE | NA_MEMORY_RIGHT_MAP,
                                 naos::system::MemoryObject::revision, naos::system::MemoryObject::features);
        mem_meta.binding = NA_BINDING_MEMORY_OBJECT;
        mem_meta.view_offset = 0;
        mem_meta.view_length = memory::page_size;

        response.negotiated_capacity = negotiated;
        response.control_channel.value = 0;
        response.ring_memory.value = 1;
        response_resources.push_back(
            capability::transfer_record(NA_HANDLE_INVALID, true, capability::transferred_resource(control, ctrl_meta)));
        response_resources.push_back(
            capability::transfer_record(NA_HANDLE_INVALID, true, capability::transferred_resource(ring_mem, mem_meta)));
        return kernel_dispatch::method_result::success_with_completion(this, finish_stream);
    }

    kernel_dispatch::method_result set_leds(const naos::system::InputDevice::set_leds_request &request,
                                            naos::system::InputDevice::set_leds_response &,
                                            const capability::transfer_record_list &,
                                            capability::transfer_record_list &)
    {
        (void)device.set_leds(request.led_mask);
        return kernel_dispatch::method_result::success();
    }
};

na_status_t publish_ps2_input_device_call(invocation_state &state, dev::input::ps2_input_device &device, u64 method_id,
                                          const freelibcxx::vector<byte> &request)
{
    capability::transfer_record_list resources(memory::KernelAllocatorV);
    ps2_input_device_kernel_handler handler{device, state};
    return naos::system::InputDevice::InputDeviceKernelDispatcher::dispatch(handler, state, method_id, request,
                                                                            resources);
}

struct terminal_job_control_kernel_handler
{
    dev::tty::terminal_job_control &view;
    task::process_t *process;

    na_status_t invalid_request() { return NA_STATUS_INVALID_MESSAGE; }

    kernel_dispatch::method_result check_io(const naos::system::TerminalJobControl::check_io_request &request,
                                            naos::system::TerminalJobControl::check_io_response &,
                                            const capability::transfer_record_list &,
                                            capability::transfer_record_list &)
    {
        const auto result =
            task::check_terminal_job_control(process, view.identity(), request.direction == 1, request.tostop != 0);
        return result == 0 ? kernel_dispatch::method_result::success() : kernel_dispatch::method_result::error(result);
    }

    kernel_dispatch::method_result attach(const naos::system::TerminalJobControl::attach_request &request,
                                          naos::system::TerminalJobControl::attach_response &,
                                          const capability::transfer_record_list &, capability::transfer_record_list &)
    {
        if (request.force != 0 && !process->resource.has_native_object_type(kobject::type_e::terminal_driver_factory))
            return kernel_dispatch::method_result::error(EACCES);
        const auto result = task::attach_controlling_terminal(process, view.identity_handle(), request.force != 0);
        return result == 0 ? kernel_dispatch::method_result::success() : kernel_dispatch::method_result::error(result);
    }

    kernel_dispatch::method_result detach(const naos::system::TerminalJobControl::detach_request &,
                                          naos::system::TerminalJobControl::detach_response &,
                                          const capability::transfer_record_list &, capability::transfer_record_list &)
    {
        task::detach_controlling_terminal(process);
        return kernel_dispatch::method_result::success();
    }

    kernel_dispatch::method_result get_pgrp(const naos::system::TerminalJobControl::get_pgrp_request &,
                                            naos::system::TerminalJobControl::get_pgrp_response &response,
                                            const capability::transfer_record_list &,
                                            capability::transfer_record_list &)
    {
        const auto group = task::get_foreground_process_group(view.identity());
        if (group < 0)
            return kernel_dispatch::method_result::error(static_cast<i64>(-group));
        response.group = static_cast<u64>(group);
        return kernel_dispatch::method_result::success();
    }

    kernel_dispatch::method_result set_pgrp(const naos::system::TerminalJobControl::set_pgrp_request &request,
                                            naos::system::TerminalJobControl::set_pgrp_response &,
                                            const capability::transfer_record_list &,
                                            capability::transfer_record_list &)
    {
        const auto result =
            task::set_foreground_process_group(process, view.identity(), static_cast<group_id>(request.group));
        return result == 0 ? kernel_dispatch::method_result::success() : kernel_dispatch::method_result::error(result);
    }

    kernel_dispatch::method_result get_sid(const naos::system::TerminalJobControl::get_sid_request &,
                                           naos::system::TerminalJobControl::get_sid_response &response,
                                           const capability::transfer_record_list &, capability::transfer_record_list &)
    {
        response.session = view.identity()->session_id();
        return kernel_dispatch::method_result::success();
    }

    kernel_dispatch::method_result query(const naos::system::TerminalJobControl::query_request &,
                                         naos::system::TerminalJobControl::query_response &response,
                                         const capability::transfer_record_list &, capability::transfer_record_list &)
    {
        auto *identity = view.identity();
        response.state.session = identity->session_id();
        response.state.process_group = process->process_group_id;
        response.state.foreground_process_group = identity->foreground_process_group();
        response.state.has_controlling_terminal = task::get_controlling_terminal(process) == identity ? 1 : 0;
        response.state.generation = identity->generation();
        return kernel_dispatch::method_result::success();
    }
};

na_status_t publish_terminal_job_control_call(invocation_state &state, dev::tty::terminal_job_control &view,
                                              u64 method_id, const freelibcxx::vector<byte> &request,
                                              task::process_t *caller)
{
    auto *identity = view.identity();
    if (identity == nullptr || !identity->live() || caller == nullptr)
        return NA_STATUS_OBJECT_REVOKED;

    capability::transfer_record_list resources(memory::KernelAllocatorV);
    terminal_job_control_kernel_handler handler{view, caller};
    return naos::system::TerminalJobControl::TerminalJobControlKernelDispatcher::dispatch(handler, state, method_id,
                                                                                          request, resources);
}

struct terminal_driver_control_kernel_handler
{
    dev::tty::terminal_driver_control &view;

    na_status_t invalid_request() { return NA_STATUS_INVALID_MESSAGE; }

    kernel_dispatch::method_result
    raise_foreground(const naos::system::TerminalDriverControl::raise_foreground_request &request,
                     naos::system::TerminalDriverControl::raise_foreground_response &,
                     const capability::transfer_record_list &, capability::transfer_record_list &)
    {
        task::signal_num_t signal_number = task::signal::sigint;
        if (request.action == naos::system::TerminalDriverControl::DriverAction::quit)
            signal_number = task::signal::sigquit;
        else if (request.action == naos::system::TerminalDriverControl::DriverAction::suspend)
            signal_number = task::signal::sigtstp;
        group_id foreground = 0;
        if (!view.identity()->foreground_if_live(foreground))
            return kernel_dispatch::method_result::error(EIO);
        const auto signal_result =
            foreground > 0 ? task::send_signal_to_process_group(static_cast<group_id>(foreground), signal_number)
                           : ENOENT;
        return signal_result < 0 ? kernel_dispatch::method_result::error(signal_result)
                                 : kernel_dispatch::method_result::success();
    }

    kernel_dispatch::method_result
    notify_winsize_changed(const naos::system::TerminalDriverControl::notify_winsize_changed_request &,
                           naos::system::TerminalDriverControl::notify_winsize_changed_response &,
                           const capability::transfer_record_list &, capability::transfer_record_list &)
    {
        group_id foreground = 0;
        if (!view.identity()->foreground_if_live(foreground))
            // Resizing still succeeds when there is no foreground process;
            // there is simply nobody to notify.
            return kernel_dispatch::method_result::success();
        const auto signal_result =
            foreground > 0
                ? task::send_signal_to_process_group(static_cast<group_id>(foreground), task::signal::sigwinch)
                : ENOENT;
        const i64 notification_error = signal_result == ENOENT ? 0 : (signal_result < 0 ? signal_result : 0);
        return notification_error == 0 ? kernel_dispatch::method_result::success()
                                       : kernel_dispatch::method_result::error(notification_error);
    }

    kernel_dispatch::method_result hangup(const naos::system::TerminalDriverControl::hangup_request &,
                                          naos::system::TerminalDriverControl::hangup_response &,
                                          const capability::transfer_record_list &, capability::transfer_record_list &)
    {
        return revoke_foreground();
    }

    kernel_dispatch::method_result revoke(const naos::system::TerminalDriverControl::revoke_request &,
                                          naos::system::TerminalDriverControl::revoke_response &,
                                          const capability::transfer_record_list &, capability::transfer_record_list &)
    {
        return revoke_foreground();
    }

  private:
    kernel_dispatch::method_result revoke_foreground()
    {
        auto *identity = view.identity();
        group_id foreground = 0;
        if (identity->revoke_and_take_foreground(&foreground))
        {
            i64 signal_error = 0;
            if (foreground > 0)
            {
                const auto hangup =
                    task::send_signal_to_process_group(static_cast<group_id>(foreground), task::signal::sighup);
                const auto continue_result =
                    task::send_signal_to_process_group(static_cast<group_id>(foreground), task::signal::sigcont);
                if (hangup < 0)
                    signal_error = hangup;
                else if (continue_result < 0)
                    signal_error = continue_result;
            }
            task::detach_session_terminal(identity);
            return signal_error == 0 ? kernel_dispatch::method_result::success()
                                     : kernel_dispatch::method_result::error(signal_error);
        }
        return kernel_dispatch::method_result::success();
    }
};

na_status_t publish_terminal_driver_control_call(invocation_state &state, dev::tty::terminal_driver_control &view,
                                                 u64 method_id, const freelibcxx::vector<byte> &request)
{
    auto *identity = view.identity();
    if (identity == nullptr || !identity->live())
        return NA_STATUS_OBJECT_REVOKED;

    capability::transfer_record_list resources(memory::KernelAllocatorV);
    terminal_driver_control_kernel_handler handler{view};
    return naos::system::TerminalDriverControl::TerminalDriverControlKernelDispatcher::dispatch(
        handler, state, method_id, request, resources);
}

struct terminal_driver_factory_kernel_handler
{
    dev::tty::terminal_driver_factory &factory;
    u64 rollback_terminal_id = 0;
    u64 rollback_generation = 0;

    na_status_t invalid_request() { return NA_STATUS_INVALID_MESSAGE; }

    static void finish_create(void *context, bool committed)
    {
        auto &handler = *static_cast<terminal_driver_factory_kernel_handler *>(context);
        if (!committed && handler.rollback_terminal_id != 0)
            handler.factory.rollback(handler.rollback_terminal_id, handler.rollback_generation);
    }

    kernel_dispatch::method_result create(const naos::system::TerminalDriverFactory::create_request &request,
                                          naos::system::TerminalDriverFactory::create_response &response,
                                          const capability::transfer_record_list &,
                                          capability::transfer_record_list &response_resources)
    {
        khandle identity;
        khandle job_control;
        khandle driver_control;
        if (!factory.create(request.mode, identity, job_control, driver_control))
            return kernel_dispatch::method_result::error(EAGAIN);

        auto driver_meta =
            kernel_view_metadata(NA_SCOPE_TERMINAL_DRIVER_CONTROL, naos::system::TerminalDriverControl::protocol_uuid,
                                 NA_RIGHT_DUPLICATE | NA_RIGHT_TRANSFER | NA_RIGHT_WAIT | NA_RIGHT_INSPECT,
                                 NA_RIGHT_TRANSFER | NA_RIGHT_WAIT | NA_RIGHT_INSPECT);
        auto job_meta = kernel_view_metadata(
            NA_SCOPE_TERMINAL_JOB_CONTROL, naos::system::TerminalJobControl::protocol_uuid,
            NA_RIGHT_DUPLICATE | NA_RIGHT_TRANSFER | NA_RIGHT_WAIT | NA_RIGHT_INSPECT,
            NA_RIGHT_TRANSFER | NA_RIGHT_WAIT | NA_RIGHT_INSPECT, naos::system::TerminalJobControl::revision,
            naos::system::TerminalJobControl::features);
        auto *typed_identity = identity.as<dev::tty::terminal_identity>().operator&();
        if (typed_identity == nullptr)
        {
            factory.rollback(0, 0);
            return kernel_dispatch::method_result::error(EIO);
        }
        response.locator.terminal_id = typed_identity->id();
        response.locator.generation = typed_identity->generation();
        response.locator.token = typed_identity->token();
        response.driver.value = 0;
        response.job_control.value = 1;
        rollback_terminal_id = response.locator.terminal_id;
        rollback_generation = response.locator.generation;

        response_resources.push_back(capability::transfer_record(
            NA_HANDLE_INVALID, true, capability::transferred_resource(std::move(driver_control), driver_meta)));
        response_resources.push_back(capability::transfer_record(
            NA_HANDLE_INVALID, true, capability::transferred_resource(std::move(job_control), job_meta)));
        return kernel_dispatch::method_result::success_with_completion(this, finish_create);
    }

    kernel_dispatch::method_result
    validate_locator(const naos::system::TerminalDriverFactory::validate_locator_request &request,
                     naos::system::TerminalDriverFactory::validate_locator_response &response,
                     const capability::transfer_record_list &, capability::transfer_record_list &)
    {
        response.valid = factory.validate_locator(request.locator.terminal_id, request.locator.generation,
                                                  request.locator.token.data(), request.locator.token.size())
                             ? 1
                             : 0;
        return kernel_dispatch::method_result::success();
    }
};

na_status_t publish_terminal_driver_factory_call(invocation_state &state, dev::tty::terminal_driver_factory &factory,
                                                 u64 method_id, const freelibcxx::vector<byte> &request)
{
    capability::transfer_record_list resources(memory::KernelAllocatorV);
    terminal_driver_factory_kernel_handler handler{factory};
    return naos::system::TerminalDriverFactory::TerminalDriverFactoryKernelDispatcher::dispatch(
        handler, state, method_id, request, resources);
}

} // namespace

namespace
{
na_status_t dispatch_console_stream(kernel_dispatch::kernel_view_context &context, dev::tty::console_stream &object)
{
    return publish_stream_call(context.state, object, context.method_id, context.request, context.resources,
                               context.caller);
}

na_status_t dispatch_klog_stream(kernel_dispatch::kernel_view_context &context, dev::tty::klog_stream &object)
{
    return publish_stream_call(context.state, object, context.method_id, context.request, context.resources,
                               context.caller, khandle{}, &context);
}

na_status_t dispatch_kernel_log(kernel_dispatch::kernel_view_context &context, dev::tty::kernel_log_view &)
{
    return publish_kernel_log_call(context.state, context.method_id, context.request, context.resources, &context);
}

na_status_t dispatch_memory_pressure_stream(kernel_dispatch::kernel_view_context &context,
                                            memory::memory_pressure_stream &object)
{
    return publish_stream_call(context.state, object, context.method_id, context.request, context.resources,
                               context.caller);
}

na_status_t dispatch_pipe_stream(kernel_dispatch::kernel_view_context &context, dev::pipe::stream_endpoint &object)
{
    return publish_stream_call(context.state, object, context.method_id, context.request, context.resources,
                               context.caller, context.target.object);
}

na_status_t dispatch_memory_object(kernel_dispatch::kernel_view_context &context, data_plane::memory_object &object)
{
    auto &target = context.target;
    if (context.method_id == NA_METHOD_MEMORY_OBJECT_GET_INFO && (target.meta.meta_rights & NA_RIGHT_INSPECT) == 0)
        return NA_STATUS_ACCESS_DENIED;
    if ((context.method_id == NA_METHOD_MEMORY_OBJECT_READ || context.method_id == NA_METHOD_MEMORY_OBJECT_WRITE) &&
        !data_plane::memory_object_scalar_ipc_is_allowed(object.flags()))
        return NA_STATUS_ACCESS_DENIED;
    return publish_memory_object_call(context.state, object, target.meta, context.method_id, context.request,
                                      context.resources);
}

na_status_t dispatch_framebuffer(kernel_dispatch::kernel_view_context &context,
                                 dev::framebuffer::framebuffer_service &object)
{
    return publish_framebuffer_call(context.state, object, context.method_id, context.request);
}

na_status_t dispatch_ps2_input_device(kernel_dispatch::kernel_view_context &context,
                                      dev::input::ps2_input_device &object)
{
    return publish_ps2_input_device_call(context.state, object, context.method_id, context.request);
}

na_status_t dispatch_terminal_job_control(kernel_dispatch::kernel_view_context &context,
                                          dev::tty::terminal_job_control &object)
{
    return publish_terminal_job_control_call(context.state, object, context.method_id, context.request, context.caller);
}

na_status_t dispatch_terminal_driver_control(kernel_dispatch::kernel_view_context &context,
                                             dev::tty::terminal_driver_control &object)
{
    return publish_terminal_driver_control_call(context.state, object, context.method_id, context.request);
}

na_status_t dispatch_terminal_driver_factory(kernel_dispatch::kernel_view_context &context,
                                             dev::tty::terminal_driver_factory &object)
{
    return publish_terminal_driver_factory_call(context.state, object, context.method_id, context.request);
}

constexpr kernel_dispatch::kernel_view_route io_kernel_view_route_entries[] = {
    kernel_dispatch::make_kernel_view_route<dev::tty::console_stream, dispatch_console_stream>(
        NA_SCOPE_STREAM, naos::system::Stream::descriptor),
    kernel_dispatch::make_kernel_view_route<dev::tty::klog_stream, dispatch_klog_stream>(
        NA_SCOPE_STREAM, naos::system::Stream::descriptor),
    kernel_dispatch::make_kernel_view_route<dev::tty::kernel_log_view, dispatch_kernel_log>(
        NA_SCOPE_KERNEL_LOG, naos::system::KernelLog::descriptor),
    kernel_dispatch::make_kernel_view_route<memory::memory_pressure_stream, dispatch_memory_pressure_stream>(
        NA_SCOPE_STREAM, naos::system::Stream::descriptor),
    kernel_dispatch::make_kernel_view_route<dev::pipe::stream_endpoint, dispatch_pipe_stream>(
        NA_SCOPE_STREAM, naos::system::Stream::descriptor),
    kernel_dispatch::make_kernel_view_route<data_plane::memory_object, dispatch_memory_object>(
        NA_SCOPE_MEMORY_OBJECT, naos::system::MemoryObject::descriptor),
    kernel_dispatch::make_kernel_view_route<dev::framebuffer::framebuffer_service, dispatch_framebuffer>(
        NA_SCOPE_FRAMEBUFFER, naos::system::Framebuffer::descriptor),
    kernel_dispatch::make_kernel_view_route<dev::input::ps2_input_device, dispatch_ps2_input_device>(
        NA_SCOPE_INPUT_DEVICE, naos::system::InputDevice::descriptor),
    kernel_dispatch::make_kernel_view_route<dev::tty::terminal_job_control, dispatch_terminal_job_control>(
        NA_SCOPE_TERMINAL_JOB_CONTROL, naos::system::TerminalJobControl::descriptor),
    kernel_dispatch::make_kernel_view_route<dev::tty::terminal_driver_control, dispatch_terminal_driver_control>(
        NA_SCOPE_TERMINAL_DRIVER_CONTROL, naos::system::TerminalDriverControl::descriptor),
    kernel_dispatch::make_kernel_view_route<dev::tty::terminal_driver_factory, dispatch_terminal_driver_factory>(
        NA_SCOPE_TERMINAL_DRIVER_FACTORY, naos::system::TerminalDriverFactory::descriptor),
};
} // namespace

kernel_dispatch::kernel_view_route_table io_kernel_view_routes() noexcept
{
    return {io_kernel_view_route_entries,
            sizeof(io_kernel_view_route_entries) / sizeof(io_kernel_view_route_entries[0])};
}
} // namespace naos::ipc
