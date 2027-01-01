#include "kernel/ipc/invocation.hpp"
#include "invocation_handlers.hpp"
#include "invocation_io.hpp"
#include "invocation_pci.hpp"
#include "invocation_services.hpp"
#include "invocation_support.hpp"
#include "kernel/ipc/channel.hpp"

#include "kernel/arch/klib.hpp"
#include "kernel/cpu.hpp"
#include "kernel/errno.hpp"
#include "kernel/log.hpp"
#include "kernel/mm/memory.hpp"
#include "kernel/mm/memory_intrinsic.hpp"
#include "kernel/mm/new.hpp"
#include "kernel/task.hpp"
#include "kernel/timer.hpp"
#include "kernel/ucontext.hpp"
#include "kernel/usercopy.hpp"
#include "naos/generated/system/Process.hpp"
#include <limits>

KLOG_MODULE(ipc);
namespace naos::ipc
{
namespace
{
using dispatch_detail::empty_bytes;
using dispatch_detail::empty_resources;
using dispatch_detail::kernel_view_metadata;
using dispatch_detail::max_kernel_payload;

std::atomic_uint64_t global_protocol_messages{0};
std::atomic_uint64_t global_protocol_bytes{0};
std::atomic_uint64_t global_protocol_resources{0};

enum class dispatch_request_state : u8
{
    idle,
    queued,
    running,
    waiting,
    complete,
};

struct kernel_dispatch_request;
void process_wait_subscription_notify(void *context);
void process_wait_subscription_release(void *context);

struct kernel_dispatch_request
{
    handle_t<invocation_state> state;
    capability::entry target;
    handle_t<task::process_object> caller;
    thread_id caller_tid = 0;
    u64 caller_io_lease_generation = 0;
    u64 caller_exec_generation = 0;
    u64 method_id;
    freelibcxx::vector<byte> bytes;
    capability::transfer_record_list resources;
    kernel_dispatch_request *prev = nullptr;
    kernel_dispatch_request *next = nullptr;
    std::atomic_uint64_t references{1};
    std::atomic<dispatch_request_state> schedule_state{dispatch_request_state::idle};
    std::atomic_bool wait_wake_pending{false};
    task::wait_queue_subscription_t wait_subscription;
    bool process_wait_deferred = false;
    bool resuming_process_wait = false;

    kernel_dispatch_request(handle_t<invocation_state> state, capability::entry target,
                            handle_t<task::process_object> caller, thread_id caller_tid, u64 caller_io_lease_generation,
                            u64 method_id)
        : state(std::move(state))
        , target(std::move(target))
        , caller(std::move(caller))
        , caller_tid(caller_tid)
        , caller_io_lease_generation(caller_io_lease_generation)
        , caller_exec_generation(this->caller->process()->exec_generation.load())
        , method_id(method_id)
        , bytes(memory::KernelAllocatorV)
        , resources(memory::KernelAllocatorV)
    {
        wait_subscription.context = this;
        wait_subscription.notify = process_wait_subscription_notify;
        wait_subscription.release = process_wait_subscription_release;
    }

    void retain() { references.fetch_add(1, std::memory_order_relaxed); }
    void release()
    {
        if (references.fetch_sub(1, std::memory_order_acq_rel) == 1)
            memory::Delete<>(memory::KernelAllocatorV, this);
    }

    kernel_dispatch_request(const kernel_dispatch_request &) = delete;
    kernel_dispatch_request &operator=(const kernel_dispatch_request &) = delete;
};

struct kernel_dispatch_queue
{
    lock::spinlock_t lock;
    task::wait_queue_t wait;
    kernel_dispatch_request *head = nullptr;
    kernel_dispatch_request *tail = nullptr;
    std::atomic_uint64_t pending{0};

    void enqueue(kernel_dispatch_request *request)
    {
        {
            uctx::RawSpinLockUninterruptibleContext guard(lock);
            request->retain();
            request->prev = tail;
            request->next = nullptr;
            if (tail != nullptr)
                tail->next = request;
            else
                head = request;
            tail = request;
            pending.fetch_add(1, std::memory_order_release);
        }
        wait.do_wake_up(1);
    }

    kernel_dispatch_request *pop()
    {
        uctx::RawSpinLockUninterruptibleContext guard(lock);
        auto *request = head;
        if (request == nullptr)
            return nullptr;
        head = request->next;
        if (head != nullptr)
            head->prev = nullptr;
        else
            tail = nullptr;
        request->prev = nullptr;
        request->next = nullptr;
        request->schedule_state.store(dispatch_request_state::running, std::memory_order_release);
        pending.fetch_sub(1, std::memory_order_release);
        return request;
    }
};

kernel_dispatch_queue *kernel_dispatcher = nullptr;
void schedule_process_wait_resume(kernel_dispatch_request &request);
bool defer_process_wait(kernel_dispatch_request &request, task::wait_queue_t &queue);
void cancel_process_wait(kernel_dispatch_request &request);

u64 process_wait_cancel_token(const kernel_dispatch_request &request) { return reinterpret_cast<u64>(&request); }

void cancel_process_wait_from_invocation(void *context, u64 token)
{
    auto *request = static_cast<kernel_dispatch_request *>(context);
    if (request == nullptr || token != process_wait_cancel_token(*request))
        return;
    request->retain();
    if (auto *queue = request->wait_subscription.queue.load(std::memory_order_acquire); queue != nullptr)
        queue->unsubscribe(request->wait_subscription);
    schedule_process_wait_resume(*request);
    request->release();
}

void process_wait_subscription_notify(void *context)
{
    auto *request = static_cast<kernel_dispatch_request *>(context);
    if (request != nullptr)
        schedule_process_wait_resume(*request);
}

void process_wait_subscription_release(void *context)
{
    auto *request = static_cast<kernel_dispatch_request *>(context);
    if (request != nullptr)
        request->release();
}

void process_wait_context_retain(void *context)
{
    auto *request = static_cast<kernel_dispatch_request *>(context);
    if (request != nullptr)
        request->retain();
}

void process_wait_context_release(void *context) { process_wait_subscription_release(context); }

void schedule_process_wait_resume(kernel_dispatch_request &request)
{
    request.wait_wake_pending.store(true, std::memory_order_release);
    auto expected = dispatch_request_state::waiting;
    if (!request.schedule_state.compare_exchange_strong(expected, dispatch_request_state::queued,
                                                        std::memory_order_acq_rel, std::memory_order_acquire))
        return;

    request.resuming_process_wait = true;
    request.wait_wake_pending.store(false, std::memory_order_release);
    if (kernel_dispatcher != nullptr)
        kernel_dispatcher->enqueue(&request);
}

bool defer_process_wait(kernel_dispatch_request &request, task::wait_queue_t &queue)
{
    if (kernel_dispatcher == nullptr || request.state->execution_interrupted())
        return false;

    request.state->mark_dispatch_deferred();
    khandle owner(request.state.get_control());
    if (!request.state->set_deferred_cancel(&request, process_wait_cancel_token(request),
                                            cancel_process_wait_from_invocation, owner, process_wait_context_retain,
                                            process_wait_context_release))
    {
        request.state->clear_dispatch_deferred();
        return false;
    }

    request.retain();
    if (!queue.subscribe(request.wait_subscription))
    {
        request.release();
        request.state->clear_deferred_cancel(&request, process_wait_cancel_token(request));
        request.state->clear_dispatch_deferred();
        return false;
    }
    request.process_wait_deferred = true;
    if (request.state->execution_interrupted())
    {
        cancel_process_wait(request);
        return false;
    }
    return true;
}

void cancel_process_wait(kernel_dispatch_request &request)
{
    request.state->clear_deferred_cancel(&request, process_wait_cancel_token(request));
    if (auto *queue = request.wait_subscription.queue.load(std::memory_order_acquire); queue != nullptr)
        queue->unsubscribe(request.wait_subscription);
    request.process_wait_deferred = false;
    request.state->clear_dispatch_deferred();
}

void kernel_dispatch_worker(task::thread_start_info_t *info);

bool reserve_protocol_global(u64 bytes, u64 resources)
{
    auto reserve_global = [](std::atomic_uint64_t &counter, u64 amount, u64 limit) {
        if (amount > limit)
            return false;
        auto current = counter.load(std::memory_order_acquire);
        for (;;)
        {
            if (current > limit - amount)
                return false;
            if (counter.compare_exchange_weak(current, current + amount, std::memory_order_acq_rel))
                return true;
        }
    };
    auto refill_credit = [&](u64 &local_credit, std::atomic_uint64_t &global_counter, u64 need, u64 batch, u64 limit) {
        if (likely(local_credit >= need))
            return true;
        const u64 deficit = need - local_credit;
        const u64 try_batch = deficit < batch ? batch : deficit;
        if (reserve_global(global_counter, try_batch, limit))
        {
            local_credit += try_batch;
            return true;
        }
        if (try_batch != deficit && reserve_global(global_counter, deficit, limit))
        {
            local_credit += deficit;
            return true;
        }
        return false;
    };

    if (likely(cpu::current_is_initialized()))
    {
        constexpr u64 msg_batch = 32;
        constexpr u64 byte_batch = 256ULL * 1024;
        constexpr u64 res_batch = 64;
        uctx::UninterruptibleContext guard;
        auto &cache = cpu::current().ipc_budget;
        if (likely(cache.messages >= 1 && cache.bytes >= bytes && cache.resources >= resources))
        {
            cache.messages -= 1;
            cache.bytes -= bytes;
            cache.resources -= resources;
            return true;
        }
        if (!refill_credit(cache.messages, global_protocol_messages, 1, msg_batch, NA_CHANNEL_GLOBAL_MAX_MESSAGES))
            return false;
        if (!refill_credit(cache.bytes, global_protocol_bytes, bytes, byte_batch, NA_CHANNEL_GLOBAL_MAX_BYTES))
            return false;
        if (!refill_credit(cache.resources, global_protocol_resources, resources, res_batch,
                           NA_CHANNEL_GLOBAL_MAX_RESOURCES))
            return false;
        cache.messages -= 1;
        cache.bytes -= bytes;
        cache.resources -= resources;
        return true;
    }

    if (!reserve_global(global_protocol_messages, 1, NA_CHANNEL_GLOBAL_MAX_MESSAGES))
        return false;
    if (!reserve_global(global_protocol_bytes, bytes, NA_CHANNEL_GLOBAL_MAX_BYTES))
    {
        global_protocol_messages.fetch_sub(1, std::memory_order_acq_rel);
        return false;
    }
    if (!reserve_global(global_protocol_resources, resources, NA_CHANNEL_GLOBAL_MAX_RESOURCES))
    {
        global_protocol_bytes.fetch_sub(bytes, std::memory_order_acq_rel);
        global_protocol_messages.fetch_sub(1, std::memory_order_acq_rel);
        return false;
    }
    return true;
}

void release_protocol_global(u64 bytes, u64 resources)
{
    if (likely(cpu::current_is_initialized()))
    {
        constexpr u64 msg_high = 64;
        constexpr u64 msg_batch = 32;
        constexpr u64 byte_high = 512ULL * 1024;
        constexpr u64 byte_batch = 256ULL * 1024;
        constexpr u64 res_high = 128;
        constexpr u64 res_batch = 64;
        uctx::UninterruptibleContext guard;
        auto &cache = cpu::current().ipc_budget;
        cache.messages += 1;
        cache.bytes += bytes;
        cache.resources += resources;
        if (unlikely(cache.messages > msg_high))
        {
            const u64 flush = cache.messages - msg_batch;
            cache.messages -= flush;
            global_protocol_messages.fetch_sub(flush, std::memory_order_acq_rel);
        }
        if (unlikely(cache.bytes > byte_high))
        {
            const u64 flush = cache.bytes - byte_batch;
            cache.bytes -= flush;
            global_protocol_bytes.fetch_sub(flush, std::memory_order_acq_rel);
        }
        if (unlikely(cache.resources > res_high))
        {
            const u64 flush = cache.resources - res_batch;
            cache.resources -= flush;
            global_protocol_resources.fetch_sub(flush, std::memory_order_acq_rel);
        }
        return;
    }
    global_protocol_messages.fetch_sub(1, std::memory_order_acq_rel);
    global_protocol_bytes.fetch_sub(bytes, std::memory_order_acq_rel);
    global_protocol_resources.fetch_sub(resources, std::memory_order_acq_rel);
}

bool checked_multiply(u64 left, u64 right, u64 &result)
{
    if (left != 0 && right > std::numeric_limits<u64>::max() / left)
        return false;
    result = left * right;
    return true;
}

bool valid_frame_size(u32 actual, u64 expected) { return naos::usercopy::valid_struct_size(actual, expected); }

template <typename T> na_status_t copy_frame(T &destination, const T *source)
{
    return naos::usercopy::copy_versioned(destination, source);
}

template <typename T> na_status_t write_frame(T *destination, const T &source)
{
    return naos::usercopy::copy_to(reinterpret_cast<u64>(destination), &source, sizeof(T));
}

template <typename T> bool valid_user_output(T *output)
{
    return output != nullptr && is_user_space_range(output, sizeof(T));
}

void record_ipc_submission(task::thread_t *thread, u64 bytes, bool request_reply)
{
    // Per-CPU sends/receives count raw channel commits/claims. Protocol
    // invocations contribute call and copied-byte counters instead.
    if (request_reply && thread != nullptr)
    {
        thread->ipc_calls.fetch_add(1, std::memory_order_relaxed);
    }
    if (cpu::current_is_initialized())
    {
        auto &metrics = cpu::current().edit_metrics();
        metrics.ipc_bytes_copied.fetch_add(bytes, std::memory_order_relaxed);
        if (request_reply)
            metrics.ipc_calls.fetch_add(1, std::memory_order_relaxed);
    }
}

na_status_t validate_submit_frame(const na_submit_frame_t &frame, bool oneway)
{
    const bool complete_on_client = (frame.flags & NA_CALL_FLAG_COMPLETE_ON_CLIENT) != 0;
    if (!valid_frame_size(frame.struct_size, sizeof(frame)) ||
        (frame.flags & ~(NA_CALL_FLAG_ONEWAY | NA_CALL_FLAG_FLEXIBLE | NA_CALL_FLAG_COMPLETE_ON_CLIENT)) != 0 ||
        (!oneway && (frame.flags & NA_CALL_FLAG_ONEWAY) != 0) || (oneway && complete_on_client) ||
        (!complete_on_client && frame.reserved0 != 0) || frame.reserved1 != 0)
        return NA_STATUS_INVALID_ARGUMENT;
    if (frame.request_bytes > max_kernel_payload || frame.resource_count > NA_CHANNEL_MAX_RESOURCES)
        return NA_STATUS_INVALID_MESSAGE;
    u64 disposition_bytes = 0;
    if (!checked_multiply(frame.resource_count, sizeof(na_resource_disposition_t), disposition_bytes))
        return NA_STATUS_INVALID_ARGUMENT;
    if (!naos::usercopy::valid_range(frame.request, frame.request_bytes) ||
        !naos::usercopy::valid_range(frame.resources, disposition_bytes))
        return NA_STATUS_FAULT;
    if (frame.request_bytes != 0 && frame.request == 0)
        return NA_STATUS_FAULT;
    if (frame.resource_count != 0 && frame.resources == 0)
        return NA_STATUS_FAULT;
    return NA_STATUS_OK;
}

na_status_t snapshot_request(const na_submit_frame_t &frame, freelibcxx::vector<byte> &bytes,
                             freelibcxx::vector<na_resource_disposition_t> &dispositions)
{
    bytes.resize(frame.request_bytes, byte{});
    if (frame.request_bytes != 0)
    {
        const auto status = naos::usercopy::copy_from(bytes.data(), frame.request, frame.request_bytes);
        if (status != NA_STATUS_OK)
            return status;
    }

    if (frame.resource_count == 0)
        return NA_STATUS_OK;
    dispositions.resize(frame.resource_count, na_resource_disposition_t{});
    const u64 byte_count = frame.resource_count * sizeof(na_resource_disposition_t);
    const auto status = naos::usercopy::copy_from(dispositions.data(), frame.resources, byte_count);
    if (status != NA_STATUS_OK)
        return status;
    return NA_STATUS_OK;
}

/// Every segment of an iovec layout is a slice of the caller's bulk region,
/// so the payload size is bounded by the region window, not by the control
/// message envelope.
na_status_t dispatch_kernel_view(capability::entry &target, invocation_state &state, u64 method_id,
                                 const freelibcxx::vector<byte> &request, capability::transfer_record_list &resources,
                                 task::process_t *caller, thread_id caller_tid, u64 caller_io_lease_generation,
                                 kernel_dispatch_request &dispatch_request)
{
    state.mark_dispatched();
    kernel_dispatch::kernel_view_context context{
        target,
        state,
        method_id,
        request,
        resources,
        caller,
        caller_tid,
        caller_io_lease_generation,
        dispatch_request.caller_exec_generation,
        &dispatch_request,
        [](void *opaque, task::wait_queue_t &queue) {
            return defer_process_wait(*static_cast<kernel_dispatch_request *>(opaque), queue);
        },
        [](void *opaque) { cancel_process_wait(*static_cast<kernel_dispatch_request *>(opaque)); }};
    const kernel_dispatch::kernel_view_route_table routes[] = {
        io_kernel_view_routes(),      process_kernel_view_routes(),       boot_launch_control_kernel_view_routes(),
        service_kernel_view_routes(), firmware_root_kernel_view_routes(), acpi_kernel_view_routes(),
        pci_kernel_view_routes(),     observation_kernel_view_routes(),
    };
    return kernel_dispatch::dispatch_kernel_view(context, routes);
}

bool try_dispatch_kernel_view_inline(capability::entry &target, invocation_state &state, u64 method_id,
                                     const freelibcxx::vector<byte> &request_bytes,
                                     capability::transfer_record_list &records, task::process_t *caller,
                                     thread_id caller_tid, u64 caller_io_lease_generation)
{
    if (!target.object || caller == nullptr)
        return false;
    const kernel_dispatch::kernel_view_route_table routes[] = {
        io_kernel_view_routes(),      process_kernel_view_routes(),       boot_launch_control_kernel_view_routes(),
        service_kernel_view_routes(), firmware_root_kernel_view_routes(), acpi_kernel_view_routes(),
        pci_kernel_view_routes(),     observation_kernel_view_routes(),
    };
    if (!kernel_dispatch::route_is_inline_nonblocking(target.object->get_ktype(), target.meta.scope, routes))
        return false;
    if (!state.begin_receive())
        return true;
    state.mark_dispatched();
    struct inline_dispatch_guard
    {
        task::thread_t *thread;
        inline_dispatch_guard()
            : thread(task::current())
        {
            if (thread != nullptr)
                thread->inline_dispatch_depth++;
        }
        ~inline_dispatch_guard()
        {
            if (thread != nullptr)
                thread->inline_dispatch_depth--;
        }
    } forbid_sleep_guard;
    kernel_dispatch::kernel_view_context context{target,
                                                 state,
                                                 method_id,
                                                 request_bytes,
                                                 records,
                                                 caller,
                                                 caller_tid,
                                                 caller_io_lease_generation,
                                                 caller->exec_generation.load(),
                                                 nullptr,
                                                 nullptr,
                                                 nullptr};
    const auto status = kernel_dispatch::dispatch_kernel_view(context, routes);
    const auto restore_status = caller->resource.restore_native_batch(records);
    if (restore_status != NA_STATUS_OK)
    {
        state.complete_reply(empty_bytes(), empty_resources(), EIO);
        return true;
    }
    if (!state.dispatch_deferred() && (state.signals() & NA_SIGNAL_COMPLETED) == 0)
    {
        if (status == NA_STATUS_NOT_SUPPORTED)
            state.complete_not_delivered(NA_OUTCOME_REASON_UNSUPPORTED);
        else if (status == NA_STATUS_ACCESS_DENIED || status == NA_STATUS_WRONG_BINDING ||
                 status == NA_STATUS_WRONG_SCOPE)
            state.complete_not_delivered(NA_OUTCOME_REASON_PROTOCOL_VIOLATION);
        else if (status != NA_STATUS_OK)
            state.complete_reply(empty_bytes(), empty_resources(), EINVAL);
        else
            state.complete_failure(NA_EXECUTION_OUTCOME_UNKNOWN, NA_OUTCOME_REASON_RESPONDER_ABANDONED);
    }
    return true;
}

bool execute_kernel_dispatch(kernel_dispatch_request &request)
{
    auto &state = *request.state;
    auto *caller = request.caller ? request.caller->process() : nullptr;

    if (request.resuming_process_wait)
    {
        request.resuming_process_wait = false;
        state.clear_deferred_cancel(&request, process_wait_cancel_token(request));
        if (auto *queue = request.wait_subscription.queue.load(std::memory_order_acquire); queue != nullptr)
            queue->unsubscribe(request.wait_subscription);
        request.process_wait_deferred = false;
        state.clear_dispatch_deferred();
    }
    else if (!state.begin_receive())
    {
        if (caller != nullptr)
            (void)caller->resource.restore_native_batch(request.resources);
        return false;
    }

    if (caller == nullptr)
    {
        state.complete_reply(empty_bytes(), empty_resources(), ECHILD);
        return false;
    }
    const auto status = dispatch_kernel_view(request.target, state, request.method_id, request.bytes, request.resources,
                                             caller, request.caller_tid, request.caller_io_lease_generation, request);
    const auto restore_status = caller->resource.restore_native_batch(request.resources);
    if (restore_status != NA_STATUS_OK)
    {
        if (request.process_wait_deferred)
            cancel_process_wait(request);
        state.complete_reply(empty_bytes(), empty_resources(), EIO);
        return false;
    }

    if (state.cancellation_requested())
    {
        if (request.process_wait_deferred)
            cancel_process_wait(request);
        state.complete_failure(NA_EXECUTION_OUTCOME_UNKNOWN, NA_OUTCOME_REASON_CANCEL_REQUESTED);
        return false;
    }
    if (state.execution_interrupted())
    {
        if (request.process_wait_deferred)
            cancel_process_wait(request);
        return false;
    }
    if (state.dispatch_deferred())
        return request.process_wait_deferred;

    if (request.process_wait_deferred)
        cancel_process_wait(request);

    if (status == NA_STATUS_NOT_SUPPORTED)
    {
        state.complete_reply(empty_bytes(), empty_resources(), ENOTSUP);
    }
    else if (status == NA_STATUS_ACCESS_DENIED)
    {
        // Admission rights rejections must reach clients as EACCES
        // (VFS_BLOCK_DEVICE_ADR §6.1), not the generic EINVAL collapse.
        state.complete_reply(empty_bytes(), empty_resources(), EACCES);
    }
    else if (status != NA_STATUS_OK)
    {
        state.complete_reply(empty_bytes(), empty_resources(), EINVAL);
    }
    return false;
}

void kernel_dispatch_worker(task::thread_start_info_t *arg)
{
    auto &dispatcher = *reinterpret_cast<kernel_dispatch_queue *>(arg);
    for (;;)
    {
        dispatcher.wait.do_wait([&] { return dispatcher.pending.load(std::memory_order_acquire) != 0; }, nullptr,
                                nullptr, nullptr, false, task::block_reason::ipc_receive);
        auto *request = dispatcher.pop();
        if (request == nullptr)
            continue;
        const bool waiting = execute_kernel_dispatch(*request);
        if (waiting)
        {
            request->schedule_state.store(dispatch_request_state::waiting, std::memory_order_release);
            if (request->wait_wake_pending.exchange(false, std::memory_order_acq_rel))
            {
                auto expected = dispatch_request_state::waiting;
                if (request->schedule_state.compare_exchange_strong(
                        expected, dispatch_request_state::queued, std::memory_order_acq_rel, std::memory_order_acquire))
                {
                    request->resuming_process_wait = true;
                    dispatcher.enqueue(request);
                }
            }
        }
        else
        {
            request->schedule_state.store(dispatch_request_state::complete, std::memory_order_release);
        }
        request->release();
    }
}

bool endpoint_is_client(capability::entry &entry, protocol_endpoint *&endpoint)
{
    if (entry.meta.binding != NA_BINDING_CLIENT_END || !entry.object)
        return false;
    endpoint = entry.object->get_unsafe<protocol_endpoint>();
    return endpoint != nullptr && endpoint->role() == endpoint_role::client;
}

bool endpoint_is_server(capability::entry &entry, protocol_endpoint *&endpoint)
{
    if (entry.meta.binding != NA_BINDING_SERVER_END || !entry.object)
        return false;
    endpoint = entry.object->get_unsafe<protocol_endpoint>();
    return endpoint != nullptr && endpoint->role() == endpoint_role::server;
}

na_status_t validate_descriptor(const na_protocol_descriptor_t &descriptor)
{
    bool uuid_is_zero = true;
    for (auto value : descriptor.uuid.bytes)
        uuid_is_zero = uuid_is_zero && value == 0;
    if (!valid_frame_size(descriptor.struct_size, sizeof(descriptor)) ||
        (descriptor.flags & ~NA_PROTOCOL_FLAG_ALLOW_ONEWAY) != 0 || descriptor.reserved0 != 0 ||
        descriptor.reserved1 != 0 || uuid_is_zero || descriptor.scope == NA_SCOPE_NONE ||
        descriptor.method_count == 0 || descriptor.method_count > NA_PROTOCOL_MAX_METHOD_ID ||
        descriptor.max_request_bytes > max_kernel_payload || descriptor.max_response_bytes > max_kernel_payload ||
        descriptor.max_resources > NA_CHANNEL_MAX_RESOURCES ||
        (descriptor.protocol_rights & NA_PROTOCOL_RIGHT_INVOKE) == 0 ||
        (descriptor.method_bitmap[(descriptor.method_count - 1) / 64] &
         (1ULL << ((descriptor.method_count - 1) % 64))) == 0)
        return NA_STATUS_INVALID_ARGUMENT;
    for (u64 method_id = descriptor.method_count + 1; method_id <= NA_PROTOCOL_MAX_METHOD_ID; method_id++)
    {
        const u64 word = (method_id - 1) / 64;
        const u64 bit = (method_id - 1) % 64;
        if ((descriptor.method_bitmap[word] & (1ULL << bit)) != 0)
            return NA_STATUS_INVALID_ARGUMENT;
        if ((descriptor.oneway_bitmap[word] & (1ULL << bit)) != 0)
            return NA_STATUS_INVALID_ARGUMENT;
        if (descriptor.method_rights[method_id - 1] != 0)
            return NA_STATUS_INVALID_ARGUMENT;
    }
    for (u64 method_id = 1; method_id <= descriptor.method_count; method_id++)
    {
        const u64 word = (method_id - 1) / 64;
        const u64 bit = (method_id - 1) % 64;
        if ((descriptor.oneway_bitmap[word] & (1ULL << bit)) != 0 &&
            (descriptor.method_bitmap[word] & (1ULL << bit)) == 0)
            return NA_STATUS_INVALID_ARGUMENT;
        if ((descriptor.oneway_bitmap[word] & (1ULL << bit)) != 0 &&
            (descriptor.flags & NA_PROTOCOL_FLAG_ALLOW_ONEWAY) == 0)
            return NA_STATUS_INVALID_ARGUMENT;
        if ((descriptor.method_bitmap[word] & (1ULL << bit)) != 0 &&
            (descriptor.method_rights[method_id - 1] == 0 ||
             (descriptor.method_rights[method_id - 1] & ~descriptor.protocol_rights) != 0))
            return NA_STATUS_INVALID_ARGUMENT;
    }
    return NA_STATUS_OK;
}

} // namespace

void init_kernel_dispatch_worker()
{
    if (kernel_dispatcher != nullptr)
        return;
    kernel_dispatcher = memory::New<kernel_dispatch_queue>(memory::KernelAllocatorV);
    if (kernel_dispatcher == nullptr)
        KLOG_PANIC("Unable to allocate kernel invocation dispatcher");
    constexpr u64 worker_count = 4;
    for (u64 worker = 0; worker < worker_count; worker++)
    {
        if (task::create_kernel_process("ipc-dispatch", kernel_dispatch_worker, kernel_dispatcher, 0) == nullptr)
            KLOG_PANIC("Unable to create kernel invocation dispatcher");
    }
}

protocol_descriptor::protocol_descriptor(const na_protocol_descriptor_t &descriptor)
    : kobject(type_e::protocol_descriptor)
    , descriptor_(descriptor)
{
}

bool protocol_descriptor::matches(const na_uuid_t &uuid) const
{
    return memory::intrinsic::equal(descriptor_.uuid.bytes, uuid.bytes, sizeof(uuid.bytes));
}

protocol_endpoint::protocol_endpoint(handle_t<protocol_state> state, endpoint_role role)
    : kobject(type_of(role))
    , state_(std::move(state))
    , role_(role)
{
    if (state_)
        state_->endpoint_object_created(this);
}

protocol_endpoint::~protocol_endpoint()
{
    if (state_)
        state_->endpoint_object_destroyed(this);
    if (role_ == endpoint_role::server && state_)
        state_->close_server_queue();
}

void protocol_endpoint::on_capability_acquire(capability::location where)
{
    if (state_)
        state_->endpoint_acquired(role_, where);
}

void protocol_endpoint::on_capability_release(capability::location where)
{
    if (state_)
        state_->endpoint_released(role_, where);
}

void protocol_endpoint::on_capability_handoff(capability::location from, capability::location to)
{
    (void)to;
    if (state_)
        state_->endpoint_released(role_, from);
}

na_signal_t protocol_endpoint::capability_signals() const { return state_ ? state_->signals(role_) : 0; }

u64 protocol_endpoint::capability_state() const { return static_cast<u64>(role_); }

void protocol_endpoint::begin_operation()
{
    if (state_)
        state_->begin_operation();
}

void protocol_endpoint::end_operation()
{
    if (state_)
        state_->end_operation();
}

void protocol_endpoint::acquire_kernel_reference()
{
    if (state_)
        state_->endpoint_acquired(role_, capability::location::in_transit);
}

void protocol_endpoint::release_kernel_reference()
{
    if (state_)
        state_->endpoint_released(role_, capability::location::in_transit);
}

protocol_state::protocol_state(const na_protocol_descriptor_t &descriptor, u64 max_messages, u64 max_bytes,
                               u64 max_resources)
    : descriptor_(descriptor)
    , queue_(nullptr)
    , max_messages_(max_messages)
    , max_bytes_(max_bytes)
    , max_resources_(max_resources)
    , owners_{0, 0}
    , roots_{0, 0}
    , active_operations_(0)
    , active_claims_(0)
    , valid_(false)
    , server_closed_(false)
    , completed_queue_(memory::KernelAllocatorV)
    , routed_in_flight_(memory::KernelAllocatorV)
{
    auto **storage = reinterpret_cast<invocation_request **>(memory::KernelAllocatorV->allocate(
        sizeof(invocation_request *) * max_messages_, alignof(invocation_request *)));
    if (storage != nullptr)
        memset(storage, 0, sizeof(invocation_request *) * max_messages_);
    queue_ = memory::New<queue>(memory::KernelAllocatorV, storage, max_messages_);
    valid_ = queue_ != nullptr && storage != nullptr;
}

protocol_state::~protocol_state()
{
    if (queue_ == nullptr)
        return;
    while (!queue_->fifo.empty())
    {
        if (!queue_->fifo.claim_front())
            break;
        auto *request = queue_->fifo.front();
        queue_->fifo.commit_claim();
        if (request != nullptr)
        {
            release_protocol_global(request->payload_size(), request->queued_resource_count);
            request->state->clear_queue_owner();
            invocation_request::destroy(request);
        }
    }
    if (queue_->storage != nullptr)
        memory::KernelAllocatorV->deallocate(queue_->storage);
    memory::Delete<>(memory::KernelAllocatorV, queue_);
}

na_signal_t protocol_state::signals(endpoint_role role) const
{
    if (!valid_ || queue_ == nullptr)
        return 0;
    uctx::RawSpinLockUninterruptibleContext guard(const_cast<lock::spinlock_t &>(lock_));
    const u8 index = role == endpoint_role::client ? 0 : 1;
    const u8 peer = 1 - index;
    na_signal_t result = 0;
    if (role == endpoint_role::server && !queue_->fifo.empty())
        result |= NA_SIGNAL_READABLE;
    if (role == endpoint_role::client && !completed_queue_.empty())
        result |= NA_SIGNAL_READABLE;
    if (role == endpoint_role::client && owners_[peer].load() != 0 && !queue_->fifo.full() &&
        queue_->bytes < max_bytes_ && queue_->resources < max_resources_)
        result |= NA_SIGNAL_WRITABLE;
    if (owners_[peer].load() == 0 || (role == endpoint_role::client && server_closed_))
        result |= NA_SIGNAL_PEER_CLOSED;
    return result;
}

bool protocol_state::register_routed_in_flight(handle_t<invocation_state> state, u64 token)
{
    uctx::RawSpinLockUninterruptibleContext guard(lock_);
    if (routed_in_flight_.size() >= max_messages_ * 2)
        return false;
    routed_in_flight_.push_back(completed_entry{std::move(state), token});
    return true;
}

void protocol_state::enqueue_completed(handle_t<invocation_state> state, u64 token)
{
    {
        uctx::RawSpinLockUninterruptibleContext guard(lock_);
        for (u64 i = 0; i < routed_in_flight_.size(); ++i)
        {
            if (routed_in_flight_[i].state.operator&() == state.operator&() && routed_in_flight_[i].token == token)
            {
                routed_in_flight_.remove(routed_in_flight_.begin() + i);
                break;
            }
        }
        completed_queue_.push_back(completed_entry{std::move(state), token});
    }
    notify_readiness();
}

bool protocol_state::pop_completed(completed_entry &out)
{
    uctx::RawSpinLockUninterruptibleContext guard(lock_);
    if (completed_queue_.empty())
        return false;
    out = std::move(completed_queue_[0]);
    completed_queue_.remove(completed_queue_.begin());
    return true;
}

void protocol_state::push_completed_front(completed_entry &&entry)
{
    {
        uctx::RawSpinLockUninterruptibleContext guard(lock_);
        completed_queue_.push_back(std::move(entry));
        if (completed_queue_.size() > 1)
        {
            auto last = std::move(completed_queue_[completed_queue_.size() - 1]);
            for (u64 i = completed_queue_.size() - 1; i > 0; --i)
                completed_queue_[i] = std::move(completed_queue_[i - 1]);
            completed_queue_[0] = std::move(last);
        }
    }
    notify_readiness();
}

bool protocol_state::cancel_routed_token(u64 token)
{
    handle_t<invocation_state> target_state;
    {
        uctx::RawSpinLockUninterruptibleContext guard(lock_);
        for (u64 i = 0; i < routed_in_flight_.size(); ++i)
        {
            if (routed_in_flight_[i].token == token)
            {
                target_state = routed_in_flight_[i].state;
                break;
            }
        }
    }
    if (target_state)
        return target_state->cancel(this);
    return false;
}

handle_t<invocation_state> submit_kernel_invocation(const khandle &target, u64 method_id,
                                                    freelibcxx::vector<byte> &&bytes,
                                                    capability::transfer_record_list &&resources)
{
    if (!target)
        return {};
    if (target->get_ktype() != protocol_endpoint::type_of(endpoint_role::client))
        return {};
    auto *endpoint = const_cast<protocol_endpoint *>(target->get_unsafe<protocol_endpoint>());
    if (endpoint == nullptr || endpoint->role() != endpoint_role::client || endpoint->state() == nullptr ||
        !endpoint->state()->valid())
    {
        return {};
    }

    endpoint->begin_operation();
    struct operation_guard
    {
        protocol_endpoint *endpoint;
        ~operation_guard() { endpoint->end_operation(); }
    } guard{endpoint};

    const auto &descriptor = endpoint->state()->descriptor();
    if (!kernel_dispatch::descriptor_allows_method(descriptor, method_id) ||
        kernel_dispatch::descriptor_allows_oneway(descriptor, method_id) ||
        (descriptor.max_request_bytes != 0 && bytes.size() > descriptor.max_request_bytes) ||
        (descriptor.max_resources != 0 && resources.size() > descriptor.max_resources))
    {
        return {};
    }

    auto state =
        handle_t<invocation_state>::make(method_id, 0, descriptor.max_response_bytes, descriptor.max_resources);
    if (!state || !state->reserve_result_budget() || state->arm_deadline(state) != NA_STATUS_OK)
    {
        return {};
    }
    state->set_queue_owner(endpoint->state_ref());

    auto *request = invocation_request::create(memory::KernelAllocatorV, state, method_id, 0, 0,
                                               cpu::current_is_initialized() ? cpu::current().id() : ~u32{0});
    if (request == nullptr)
    {
        return {};
    }
    request->bytes = std::move(bytes);
    request->resources = std::move(resources);
    const u64 request_bytes = request->payload_size();

    auto responder = handle_t<responder_object>::make(state);
    if (!responder)
    {
        invocation_request::destroy(request);
        return {};
    }
    capability::metadata responder_metadata;
    responder_metadata.binding = NA_BINDING_RESPONDER;
    responder_metadata.protocol_uuid = descriptor.uuid;
    responder_metadata.scope = descriptor.scope;
    responder_metadata.revision = descriptor.revision;
    responder_metadata.features = descriptor.features;
    responder_metadata.meta_rights = NA_RIGHT_TRANSFER | NA_RIGHT_WAIT | NA_RIGHT_INSPECT;
    request->responder = capability::transferred_resource(std::move(responder), responder_metadata);

    bool queued = false;
    const auto status = endpoint->state()->enqueue(request, &queued);
    if (status != NA_STATUS_OK || !queued)
    {
        invocation_request::destroy(request);
        return {};
    }
    record_ipc_submission(task::current(), request_bytes, true);
    return state;
}

void protocol_state::endpoint_object_created(protocol_endpoint *endpoint)
{
    if (endpoint == nullptr)
        return;
    uctx::RawSpinLockUninterruptibleContext guard(lock_);
    endpoints_[endpoint->role() == endpoint_role::client ? 0 : 1] = endpoint;
}

void protocol_state::endpoint_object_destroyed(protocol_endpoint *endpoint)
{
    if (endpoint == nullptr)
        return;
    uctx::RawSpinLockUninterruptibleContext guard(lock_);
    auto &slot = endpoints_[endpoint->role() == endpoint_role::client ? 0 : 1];
    if (slot == endpoint)
        slot = nullptr;
}

void protocol_state::record_reply(u64 bytes)
{
    metric_replies_.fetch_add(1, std::memory_order_relaxed);
    metric_bytes_copied_.fetch_add(bytes, std::memory_order_relaxed);
}

void protocol_state::note_bytes_copied(u64 byte_count)
{
    metric_bytes_copied_.fetch_add(byte_count, std::memory_order_relaxed);
    if (cpu::current_is_initialized())
        cpu::current().edit_metrics().ipc_bytes_copied.fetch_add(byte_count, std::memory_order_relaxed);
}

void protocol_state::record_capability_transfer(u64 transferred_capabilities)
{
    metric_capabilities_transferred_.fetch_add(transferred_capabilities, std::memory_order_relaxed);
    if (cpu::current_is_initialized())
        cpu::current().edit_metrics().ipc_capabilities_transferred.fetch_add(transferred_capabilities,
                                                                             std::memory_order_relaxed);
}

void protocol_state::record_receive(u32 caller_cpu, u64 transferred_capabilities)
{
    metric_receives_.fetch_add(1, std::memory_order_relaxed);
    metric_capabilities_transferred_.fetch_add(transferred_capabilities, std::memory_order_relaxed);
    if (cpu::current_is_initialized())
    {
        auto &metrics = cpu::current().edit_metrics();
        metrics.ipc_capabilities_transferred.fetch_add(transferred_capabilities, std::memory_order_relaxed);
        if (caller_cpu == cpu::current().id())
            metric_local_calls_.fetch_add(1, std::memory_order_relaxed);
        else
            metric_remote_calls_.fetch_add(1, std::memory_order_relaxed);
    }
}

void protocol_state::record_failure(bool timed_out)
{
    if (timed_out)
        metric_timed_out_calls_.fetch_add(1, std::memory_order_relaxed);
    else
        metric_failed_calls_.fetch_add(1, std::memory_order_relaxed);
}

void protocol_state::record_histogram(na_ipc_endpoint_histogram_kind_t kind, u64 duration_ns)
{
    const auto index = static_cast<u32>(kind);
    if (index >= NA_IPC_ENDPOINT_METRICS_HISTOGRAM_KIND_COUNT || !histograms_enabled())
        return;
    histograms_[index].record(duration_ns);
}

void protocol_state::snapshot_metrics(na_ipc_endpoint_metrics_t &result) const
{
    result = {};
    result.struct_size = sizeof(result);
    result.version = NA_IPC_ENDPOINT_METRICS_API_VERSION;
    result.sample_time_ns = timer::get_high_resolution_time_ns();
    result.protocol_scope = descriptor_.scope;
    memory::intrinsic::copy(result.protocol_uuid, descriptor_.uuid.bytes, sizeof(result.protocol_uuid));
    result.calls = metric_calls_.load(std::memory_order_relaxed);
    result.replies = metric_replies_.load(std::memory_order_relaxed);
    result.sends = metric_sends_.load(std::memory_order_relaxed);
    result.receives = metric_receives_.load(std::memory_order_relaxed);
    result.local_calls = metric_local_calls_.load(std::memory_order_relaxed);
    result.remote_calls = metric_remote_calls_.load(std::memory_order_relaxed);
    result.bytes_copied = metric_bytes_copied_.load(std::memory_order_relaxed);
    result.capabilities_transferred = metric_capabilities_transferred_.load(std::memory_order_relaxed);
    result.blocked_calls = metric_blocked_calls_.load(std::memory_order_relaxed);
    result.failed_calls = metric_failed_calls_.load(std::memory_order_relaxed);
    result.timed_out_calls = metric_timed_out_calls_.load(std::memory_order_relaxed);
    result.validity = NA_IPC_ENDPOINT_METRICS_VALID_COUNTERS | NA_IPC_ENDPOINT_METRICS_VALID_CALLS |
                      NA_IPC_ENDPOINT_METRICS_VALID_REPLIES | NA_IPC_ENDPOINT_METRICS_VALID_LOCAL_REMOTE |
                      NA_IPC_ENDPOINT_METRICS_VALID_FAILURES | NA_IPC_ENDPOINT_METRICS_VALID_BLOCKED |
                      NA_IPC_ENDPOINT_METRICS_VALID_TIMEOUTS | NA_IPC_ENDPOINT_METRICS_VALID_BYTES_COPIED |
                      NA_IPC_ENDPOINT_METRICS_VALID_CAPABILITIES_TRANSFERRED;
    constexpr u64 supported_histograms = NA_IPC_ENDPOINT_HISTOGRAM_BIT(NA_IPC_HISTOGRAM_ROUND_TRIP) |
                                         NA_IPC_ENDPOINT_HISTOGRAM_BIT(NA_IPC_HISTOGRAM_QUEUE_WAIT) |
                                         NA_IPC_ENDPOINT_HISTOGRAM_BIT(NA_IPC_HISTOGRAM_RECEIVER_WAKEUP) |
                                         NA_IPC_ENDPOINT_HISTOGRAM_BIT(NA_IPC_HISTOGRAM_MESSAGE_COPY) |
                                         NA_IPC_ENDPOINT_HISTOGRAM_BIT(NA_IPC_HISTOGRAM_CAPABILITY_TRANSFER);
    for (u32 kind = 0; kind < NA_IPC_ENDPOINT_METRICS_HISTOGRAM_KIND_COUNT; ++kind)
    {
        const auto histogram = histograms_[kind].snapshot();
        result.histogram_samples[kind] = histogram.samples;
        result.histogram_total_ns[kind] = histogram.total_ns;
        result.histogram_max_ns[kind] = histogram.max_ns;
        for (u32 bucket = 0; bucket < NA_IPC_ENDPOINT_METRICS_HISTOGRAM_COUNT; ++bucket)
            result.histogram_buckets[kind][bucket] = histogram.buckets[bucket];
        const auto bit = NA_IPC_ENDPOINT_HISTOGRAM_BIT(kind);
        if ((supported_histograms & bit) != 0 &&
            (result.histogram_samples[kind] != 0 || metrics_histograms_enabled_.load(std::memory_order_relaxed)))
            result.histogram_validity |= bit;
    }
    if (result.histogram_validity != 0)
        result.validity |= NA_IPC_ENDPOINT_METRICS_VALID_HISTOGRAMS;
}

void protocol_state::notify_readiness()
{
    // Endpoint destruction clears endpoints_ while holding lock_.  Hold that
    // lock across the notification so the raw endpoint pointers cannot outlive
    // the registration that pins them.
    {
        uctx::RawSpinLockUninterruptibleContext guard(lock_);
        for (auto *endpoint : endpoints_)
            if (endpoint != nullptr)
                endpoint->notify_readiness();
    }
    server_wait_queue_.do_wake_up();
}

na_status_t protocol_state::enqueue(invocation_request *request, bool *queued)
{
    if (queued != nullptr)
        *queued = false;
    if (!valid_ || queue_ == nullptr || request == nullptr || request->payload_size() > max_bytes_ ||
        request->resources.size() > max_resources_)
        return NA_STATUS_INVALID_MESSAGE;
    // Once the request is published, the peer may consume and destroy it
    // before this function finishes. Keep the invocation state alive locally
    // instead of reading it through the queued request after unlocking.
    auto state = request->state;
    const u64 request_bytes = request->payload_size();
    const bool request_reply = request->responder.valid();
    const bool histogram_sample = histograms_enabled();
    const u64 enqueue_time_ns =
        latency_histogram_clock_if_enabled(histogram_sample, [] { return timer::get_high_resolution_time_ns(); });
    u64 capability_transfer_duration_ns = 0;
    bool capability_transfer_sampled = false;
    na_status_t result = NA_STATUS_OK;
    {
        uctx::RawSpinLockUninterruptibleContext guard(lock_);
        if (owners_[1].load() == 0 || server_closed_)
            result = NA_STATUS_PEER_CLOSED;
        else
        {
            const u64 resource_count = request->resources.size() + (request->responder.valid() ? 1 : 0);
            if (resource_count > max_resources_)
                result = NA_STATUS_INVALID_MESSAGE;
            else if (queue_->fifo.full() || queue_->bytes > max_bytes_ - request_bytes ||
                     queue_->resources > max_resources_ - resource_count)
                result = NA_STATUS_WOULD_BLOCK;
            else if (!reserve_protocol_global(request_bytes, resource_count))
                result = NA_STATUS_RESOURCE_EXHAUSTED;
            else if (!queue_->fifo.try_push(request))
            {
                release_protocol_global(request_bytes, resource_count);
                result = NA_STATUS_WOULD_BLOCK;
            }
            else
            {
                request->queued_resource_count = resource_count;
                if (histogram_sample)
                {
                    request->metrics_enqueued_at_ns = enqueue_time_ns;
                    state->set_metrics_sample_start(enqueue_time_ns);
                }
                queue_->bytes += request_bytes;
                queue_->resources += resource_count;
                state->mark_protocol_admitted();
                if (request->source_resources != nullptr)
                {
                    auto *source_resources = request->source_resources;
                    request->source_resources = nullptr;
                    const bool measure_transfer = histogram_sample && !request->resources.empty();
                    const u64 transfer_start_ns = latency_histogram_clock_if_enabled(
                        measure_transfer, [] { return timer::get_high_resolution_time_ns(); });
                    source_resources->commit_native_batch(request->resources);
                    if (measure_transfer)
                    {
                        const auto transfer_end_ns = timer::get_high_resolution_time_ns();
                        if (transfer_end_ns >= transfer_start_ns)
                        {
                            capability_transfer_duration_ns = transfer_end_ns - transfer_start_ns;
                            capability_transfer_sampled = true;
                        }
                    }
                }
                if (queued != nullptr)
                    *queued = true;
            }
        }
    }
    if (capability_transfer_sampled)
        record_histogram(NA_IPC_HISTOGRAM_CAPABILITY_TRANSFER, capability_transfer_duration_ns);
    if (result == NA_STATUS_WOULD_BLOCK)
        metric_blocked_calls_.fetch_add(1, std::memory_order_relaxed);
    if (result == NA_STATUS_OK)
    {
        if (queued != nullptr && *queued)
        {
            metric_sends_.fetch_add(1, std::memory_order_relaxed);
            metric_bytes_copied_.fetch_add(request_bytes, std::memory_order_relaxed);
            if (request_reply)
                metric_calls_.fetch_add(1, std::memory_order_relaxed);
        }
        if (state->cancellation_requested())
            state->cancel(this);
        if (queued != nullptr && *queued && (state->signals() & NA_SIGNAL_COMPLETED) != 0)
        {
            auto *removed = remove_queued(state.operator&());
            if (removed != nullptr)
            {
                removed->state->clear_queue_owner();
                invocation_request::destroy(removed);
                *queued = false;
            }
        }
        notify_readiness();
    }
    return result;
}

invocation_request *protocol_state::remove_queued(invocation_state *state)
{
    if (!valid_ || queue_ == nullptr || state == nullptr)
        return nullptr;

    invocation_request *removed = nullptr;
    {
        uctx::RawSpinLockUninterruptibleContext guard(lock_);
        for (u64 i = 0; i < queue_->fifo.size(); i++)
        {
            auto *request = queue_->fifo.at(i);
            if (request == nullptr || request->state.operator&() != state)
                continue;
            if (!queue_->fifo.remove(request))
                return nullptr;
            queue_->bytes -= request->payload_size();
            queue_->resources -= request->queued_resource_count;
            release_protocol_global(request->payload_size(), request->queued_resource_count);
            removed = request;
            break;
        }
    }
    if (removed != nullptr)
    {
        notify_readiness();
    }
    return removed;
}

na_status_t protocol_state::claim(invocation_request *&request)
{
    request = nullptr;
    if (!valid_ || queue_ == nullptr)
        return NA_STATUS_RESOURCE_EXHAUSTED;
    uctx::RawSpinLockUninterruptibleContext guard(lock_);
    if (queue_->fifo.empty())
        return owners_[0].load() == 0 ? NA_STATUS_PEER_CLOSED : NA_STATUS_WOULD_BLOCK;
    if (!queue_->fifo.claim_front())
        return NA_STATUS_WOULD_BLOCK;
    request = queue_->fifo.front();
    if (request != nullptr && request->metrics_claimed_at_ns == 0)
        request->metrics_claimed_at_ns = latency_histogram_clock_if_enabled(
            histograms_enabled(), [] { return timer::get_high_resolution_time_ns(); });
    active_claims_.fetch_add(1);
    return NA_STATUS_OK;
}

bool protocol_state::cancel_claim(invocation_request *request)
{
    if (!valid_ || queue_ == nullptr)
        return false;
    bool cancelled = false;
    {
        uctx::RawSpinLockUninterruptibleContext guard(lock_);
        if (!queue_->fifo.is_claimed() || queue_->fifo.front() != request)
            return false;
        queue_->fifo.cancel_claim();
        active_claims_.fetch_sub(1);
        cancelled = true;
    }
    if (cancelled)
    {
        notify_readiness();
    }
    return cancelled;
}

bool protocol_state::commit_claim(invocation_request *request)
{
    if (!valid_ || queue_ == nullptr)
        return false;
    bool committed = false;
    {
        uctx::RawSpinLockUninterruptibleContext guard(lock_);
        if (!queue_->fifo.is_claimed() || queue_->fifo.front() != request)
            return false;
        queue_->fifo.commit_claim();
        const u64 resource_count = request->queued_resource_count;
        const u64 req_bytes = request->payload_size();
        queue_->bytes -= req_bytes;
        queue_->resources -= resource_count;
        active_claims_.fetch_sub(1);
        release_protocol_global(req_bytes, resource_count);
        committed = true;
    }
    if (committed)
    {
        notify_readiness();
    }
    return committed;
}

bool protocol_state::abort_claim(invocation_request *request)
{
    if (!valid_ || queue_ == nullptr)
        return false;
    bool aborted = false;
    {
        uctx::RawSpinLockUninterruptibleContext guard(lock_);
        if (!queue_->fifo.is_claimed() || queue_->fifo.front() != request)
            return false;
        queue_->fifo.commit_claim();
        const u64 req_bytes = request->payload_size();
        queue_->bytes -= req_bytes;
        queue_->resources -= request->queued_resource_count;
        active_claims_.fetch_sub(1);
        release_protocol_global(req_bytes, request->queued_resource_count);
        aborted = true;
    }
    if (aborted)
    {
        notify_readiness();
    }
    return aborted;
}

void protocol_state::endpoint_acquired(endpoint_role role, capability::location where)
{
    const u8 index = role == endpoint_role::client ? 0 : 1;
    owners_[index].fetch_add(1);
    if (where == capability::location::table_root)
        roots_[index].fetch_add(1);
    notify_readiness();
}

void protocol_state::endpoint_released(endpoint_role role, capability::location where)
{
    const u8 index = role == endpoint_role::client ? 0 : 1;
    owners_[index].fetch_sub(1);
    if (where == capability::location::table_root)
        roots_[index].fetch_sub(1);
    if (role == endpoint_role::server && owners_[index].load() == 0)
        close_server_queue();
    notify_readiness();
}

void protocol_state::begin_operation() { active_operations_.fetch_add(1); }

void protocol_state::end_operation() { active_operations_.fetch_sub(1); }

void protocol_state::close_server_queue()
{
    invocation_request *discarded_head = nullptr;
    invocation_request *discarded_tail = nullptr;
    {
        uctx::RawSpinLockUninterruptibleContext guard(lock_);
        if (queue_ == nullptr)
            return;
        server_closed_ = true;
        while (!queue_->fifo.empty())
        {
            if (!queue_->fifo.claim_front())
                break;
            auto *request = queue_->fifo.front();
            queue_->fifo.commit_claim();
            if (request != nullptr)
            {
                const u64 req_bytes = request->payload_size();
                queue_->bytes -= req_bytes;
                queue_->resources -= request->queued_resource_count;
                release_protocol_global(req_bytes, request->queued_resource_count);
                request->discard_next = nullptr;
                if (discarded_tail != nullptr)
                    discarded_tail->discard_next = request;
                else
                    discarded_head = request;
                discarded_tail = request;
            }
        }
    }
    while (discarded_head != nullptr)
    {
        auto *request = discarded_head;
        discarded_head = request->discard_next;
        request->discard_next = nullptr;
        request->state->clear_queue_owner();
        request->state->complete_not_delivered(NA_OUTCOME_REASON_PEER_CLOSED);
        invocation_request::destroy(request);
    }
    notify_readiness();
}

void protocol_state::protocol_violation() { close_server_queue(); }

na_status_t create_protocol_descriptor(task::resource_table_t &resources, const na_protocol_descriptor_t *input,
                                       na_handle_t *output)
{
    if (!valid_user_output(output))
        return NA_STATUS_FAULT;
    auto *descriptor = memory::New<na_protocol_descriptor_t>(memory::KernelAllocatorV);
    if (descriptor == nullptr)
        return NA_STATUS_RESOURCE_EXHAUSTED;
    *descriptor = {};
    auto status = copy_frame(*descriptor, input);
    if (status != NA_STATUS_OK)
    {
        memory::Delete<>(memory::KernelAllocatorV, descriptor);
        return status;
    }
    if (naos::usercopy::ranges_overlap(reinterpret_cast<u64>(input), sizeof(*input), reinterpret_cast<u64>(output),
                                       sizeof(*output)))
    {
        memory::Delete<>(memory::KernelAllocatorV, descriptor);
        return NA_STATUS_INVALID_ARGUMENT;
    }
    status = validate_descriptor(*descriptor);
    if (status != NA_STATUS_OK)
    {
        memory::Delete<>(memory::KernelAllocatorV, descriptor);
        return status;
    }
    auto object = handle_t<protocol_descriptor>::make(*descriptor);
    capability::metadata metadata;
    metadata.binding = NA_BINDING_NONE;
    metadata.protocol_uuid = descriptor->uuid;
    metadata.scope = descriptor->scope;
    metadata.revision = descriptor->revision;
    metadata.features = descriptor->features;
    metadata.meta_rights = NA_RIGHT_DUPLICATE | NA_RIGHT_TRANSFER | NA_RIGHT_INSPECT;
    metadata.protocol_rights = descriptor->protocol_rights;
    memory::Delete<>(memory::KernelAllocatorV, descriptor);
    const na_handle_t handle = resources.install_native(std::move(object), metadata);
    if (handle == NA_HANDLE_INVALID)
        return NA_STATUS_RESOURCE_EXHAUSTED;
    const auto copy_status = naos::usercopy::copy_to(reinterpret_cast<u64>(output), &handle, sizeof(handle));
    if (copy_status != NA_STATUS_OK)
        resources.close_native(handle);
    return copy_status;
}

na_status_t create_protocol_endpoint_objects(const na_protocol_descriptor_t &descriptor,
                                             const na_protocol_endpoint_options_t *options, khandle &client,
                                             khandle &server, capability::metadata &client_metadata,
                                             capability::metadata &server_metadata)
{
    na_protocol_endpoint_options_t values{};
    values.struct_size = sizeof(values);
    values.client_meta_rights = NA_RIGHT_DUPLICATE | NA_RIGHT_TRANSFER | NA_RIGHT_WAIT | NA_RIGHT_INSPECT;
    values.server_meta_rights = NA_RIGHT_TRANSFER | NA_RIGHT_WAIT | NA_RIGHT_INSPECT;
    values.client_protocol_rights = descriptor.protocol_rights;
    values.server_protocol_rights = descriptor.protocol_rights;
    values.max_messages = 64;
    values.max_bytes =
        descriptor.max_request_bytes == 0 ? NA_CHANNEL_DEFAULT_MAX_BYTES : descriptor.max_request_bytes * 4;
    // max_resources is the queue's aggregate resource budget, while the
    // descriptor's max_resources limits a single request. Every queued
    // two-way invocation owns a responder resource, so using the latter as
    // the former makes an endpoint with one request resource accept only one
    // in-flight call. Keep enough budget for the endpoint's bounded queue.
    values.max_resources = NA_CHANNEL_MAX_RESOURCES;
    if (options != nullptr)
    {
        auto status = copy_frame(values, options);
        if (status != NA_STATUS_OK)
            return status;
        if (!valid_frame_size(values.struct_size, sizeof(values)) || values.flags != 0 || values.reserved0 != 0)
            return NA_STATUS_INVALID_ARGUMENT;
        if (values.max_messages == 0)
            values.max_messages = 64;
        if (values.max_bytes == 0)
            values.max_bytes = NA_CHANNEL_DEFAULT_MAX_BYTES;
        if (values.max_resources == 0)
            values.max_resources = NA_CHANNEL_MAX_RESOURCES;
    }
    // Terminal data endpoints are open descriptions, not freely duplicable
    // capabilities.  Cloning them must go through the protocol's
    // clone_binding method so the service can preserve pair and lifecycle
    // invariants.  Apply this after user options as well, so an endpoint
    // creator cannot opt back into the unsafe source-handle operation.
    if (descriptor.scope == NA_SCOPE_TERMINAL_MASTER || descriptor.scope == NA_SCOPE_TERMINAL_SLAVE)
        values.client_meta_rights &= ~NA_RIGHT_DUPLICATE;
    if (values.client_protocol_rights == 0)
        values.client_protocol_rights = descriptor.protocol_rights;
    if (values.server_protocol_rights == 0)
        values.server_protocol_rights = descriptor.protocol_rights;
    if ((values.client_protocol_rights & ~descriptor.protocol_rights) != 0 ||
        (values.server_protocol_rights & ~descriptor.protocol_rights) != 0)
        return NA_STATUS_ACCESS_DENIED;
    if (values.max_messages > NA_CHANNEL_MAX_MESSAGES || values.max_bytes > max_kernel_payload * 16 ||
        values.max_resources > NA_CHANNEL_MAX_RESOURCES ||
        (values.client_meta_rights & ~((na_meta_rights_t)(NA_RIGHT_DUPLICATE | NA_RIGHT_TRANSFER | NA_RIGHT_WAIT |
                                                          NA_RIGHT_INSPECT | NA_RIGHT_METRICS_CONTROL))) != 0 ||
        (values.server_meta_rights &
         ~((na_meta_rights_t)(NA_RIGHT_TRANSFER | NA_RIGHT_WAIT | NA_RIGHT_INSPECT | NA_RIGHT_METRICS_CONTROL))) != 0)
        return NA_STATUS_INVALID_ARGUMENT;

    auto state =
        handle_t<protocol_state>::make(descriptor, values.max_messages, values.max_bytes, values.max_resources);
    if (!state || !state->valid() || state->descriptor().scope == NA_SCOPE_NONE)
        return NA_STATUS_RESOURCE_EXHAUSTED;
    auto client_object = handle_t<protocol_endpoint>::make(state, endpoint_role::client);
    auto server_object = handle_t<protocol_endpoint>::make(state, endpoint_role::server);
    if (!client_object || !server_object)
        return NA_STATUS_RESOURCE_EXHAUSTED;
    capability::metadata client_meta =
        kernel_view_metadata(descriptor.scope, descriptor.uuid, values.client_meta_rights,
                             values.client_protocol_rights, descriptor.revision, descriptor.features);
    client_meta.binding = NA_BINDING_CLIENT_END;
    capability::metadata server_meta =
        kernel_view_metadata(descriptor.scope, descriptor.uuid, values.server_meta_rights,
                             values.server_protocol_rights, descriptor.revision, descriptor.features);
    server_meta.binding = NA_BINDING_SERVER_END;
    client_meta.protocol_rights |= NA_PROTOCOL_RIGHT_INVOKE;
    server_meta.protocol_rights = values.server_protocol_rights | NA_PROTOCOL_RIGHT_INVOKE;
    client = std::move(client_object);
    server = std::move(server_object);
    client_metadata = client_meta;
    server_metadata = server_meta;
    return NA_STATUS_OK;
}

na_status_t create_protocol_endpoint(task::resource_table_t &resources, na_handle_t descriptor_handle,
                                     const na_protocol_endpoint_options_t *options, na_handle_t *client,
                                     na_handle_t *server)
{
    if (!valid_user_output(client) || !valid_user_output(server))
        return NA_STATUS_FAULT;
    if (naos::usercopy::ranges_overlap(reinterpret_cast<u64>(client), sizeof(*client), reinterpret_cast<u64>(server),
                                       sizeof(*server)))
        return NA_STATUS_INVALID_ARGUMENT;
    capability::entry descriptor_entry;
    if (!resources.lookup_native(descriptor_handle, descriptor_entry) || !descriptor_entry.object)
        return NA_STATUS_INVALID_HANDLE;
    if ((descriptor_entry.meta.meta_rights & NA_RIGHT_INSPECT) == 0)
        return NA_STATUS_ACCESS_DENIED;
    auto *descriptor = descriptor_entry.object->get<protocol_descriptor>();
    if (descriptor == nullptr)
        return NA_STATUS_WRONG_BINDING;

    khandle client_object;
    khandle server_object;
    capability::metadata client_metadata;
    capability::metadata server_metadata;
    auto status = create_protocol_endpoint_objects(descriptor->descriptor(), options, client_object, server_object,
                                                   client_metadata, server_metadata);
    if (status != NA_STATUS_OK)
        return status;
    const na_handle_t client_handle = resources.install_native(std::move(client_object), client_metadata);
    if (client_handle == NA_HANDLE_INVALID)
        return NA_STATUS_RESOURCE_EXHAUSTED;
    const na_handle_t server_handle = resources.install_native(std::move(server_object), server_metadata);
    if (server_handle == NA_HANDLE_INVALID)
    {
        resources.close_native(client_handle);
        return NA_STATUS_RESOURCE_EXHAUSTED;
    }
    if (naos::usercopy::copy_to(reinterpret_cast<u64>(client), &client_handle, sizeof(client_handle)) != NA_STATUS_OK ||
        naos::usercopy::copy_to(reinterpret_cast<u64>(server), &server_handle, sizeof(server_handle)) != NA_STATUS_OK)
    {
        resources.close_native(client_handle);
        resources.close_native(server_handle);
        return NA_STATUS_FAULT;
    }
    return NA_STATUS_OK;
}

namespace
{
na_status_t invoke_submit_impl(task::resource_table_t &resources, na_handle_t target_handle,
                               const na_submit_frame_t *frame, na_handle_t *invocation, bool oneway,
                               bool invocation_output_is_user)
{
    na_submit_frame_t values{};
    auto status = copy_frame(values, frame);
    if (status != NA_STATUS_OK)
        return status;
    status = validate_submit_frame(values, oneway);
    if (status != NA_STATUS_OK)
        return status;
    const bool complete_on_client = (values.flags & NA_CALL_FLAG_COMPLETE_ON_CLIENT) != 0;
    const bool allocate_invocation_handle = !oneway && !complete_on_client;
    if (allocate_invocation_handle && invocation_output_is_user && !valid_user_output(invocation))
        return NA_STATUS_FAULT;
    if (allocate_invocation_handle && !invocation_output_is_user && invocation == nullptr)
        return NA_STATUS_INVALID_ARGUMENT;
    if (!allocate_invocation_handle && invocation != nullptr)
        return NA_STATUS_INVALID_ARGUMENT;
    if (naos::usercopy::ranges_overlap(reinterpret_cast<u64>(frame), sizeof(*frame), values.request,
                                       values.request_bytes) ||
        naos::usercopy::ranges_overlap(reinterpret_cast<u64>(frame), sizeof(*frame), values.resources,
                                       values.resource_count * sizeof(na_resource_disposition_t)) ||
        naos::usercopy::ranges_overlap(values.request, values.request_bytes, values.resources,
                                       values.resource_count * sizeof(na_resource_disposition_t)))
        return NA_STATUS_INVALID_ARGUMENT;

    capability::entry target;
    if (!resources.lookup_native(target_handle, target) || !target.object)
        return NA_STATUS_INVALID_HANDLE;

    // TRANSFER on the target governs delegation of the target capability; it
    // must not gate request arguments. Each argument's own TRANSFER right is
    // checked atomically by snapshot_request/prepare_batch, then the target's
    // protocol contract validates the method-specific resource set.

    alignas(8) byte inline_req_bytes[invocation_request::inline_byte_capacity];
    bool use_inline_bytes = (values.request_bytes != 0 && values.request_bytes <= sizeof(inline_req_bytes));
    freelibcxx::vector<byte> bytes(memory::KernelAllocatorV);
    na_resource_disposition_t inline_disps[4]{};
    const bool use_inline_disps = (values.resource_count <= 4);
    freelibcxx::vector<na_resource_disposition_t> dispositions(memory::KernelAllocatorV);
    if (use_inline_bytes)
    {
        status = naos::usercopy::copy_from(inline_req_bytes, values.request, values.request_bytes);
        if (status != NA_STATUS_OK)
            return status;
    }
    else if (values.request_bytes != 0)
    {
        bytes.resize(values.request_bytes, byte{});
        if (bytes.data() == nullptr)
            return NA_STATUS_RESOURCE_EXHAUSTED;
        status = naos::usercopy::copy_from(bytes.data(), values.request, values.request_bytes);
        if (status != NA_STATUS_OK)
            return status;
    }
    if (values.resource_count != 0)
    {
        const u64 disp_bytes = values.resource_count * sizeof(na_resource_disposition_t);
        if (use_inline_disps)
        {
            status = naos::usercopy::copy_from(inline_disps, values.resources, disp_bytes);
            if (status != NA_STATUS_OK)
                return status;
        }
        else
        {
            dispositions.resize(values.resource_count, na_resource_disposition_t{});
            if (dispositions.data() == nullptr)
                return NA_STATUS_RESOURCE_EXHAUSTED;
            status = naos::usercopy::copy_from(dispositions.data(), values.resources, disp_bytes);
            if (status != NA_STATUS_OK)
                return status;
        }
    }
    const na_resource_disposition_t *disp_ptr = use_inline_disps ? inline_disps : dispositions.data();
    const u64 disp_count = values.resource_count;

    protocol_endpoint *client_endpoint = nullptr;
    const bool is_client = endpoint_is_client(target, client_endpoint);
    // Kernel-dispatchable targets are KernelViews and bare MemoryObjects:
    // the latter lets owners fill/read data-plane buffers via the generated
    // MemoryObject client (write right enforced by publish_memory_object_call).
    const bool is_kernel =
        target.meta.binding == NA_BINDING_KERNEL_VIEW ||
        (target.meta.binding == NA_BINDING_MEMORY_OBJECT && target.meta.scope == NA_SCOPE_MEMORY_OBJECT);
    if (!is_client && !is_kernel)
        return NA_STATUS_WRONG_BINDING;
    if ((target.meta.protocol_rights & NA_PROTOCOL_RIGHT_INVOKE) == 0)
        return NA_STATUS_ACCESS_DENIED;
    if (is_kernel && values.method_id == 0)
        return NA_STATUS_INVALID_ARGUMENT;
    if (complete_on_client && !is_client)
        return NA_STATUS_WRONG_BINDING;
    if (is_client && (client_endpoint->state() == nullptr || !client_endpoint->state()->valid()))
        return NA_STATUS_OBJECT_REVOKED;
    if (is_client &&
        !kernel_dispatch::descriptor_allows_method(client_endpoint->state()->descriptor(), values.method_id))
        return NA_STATUS_INVALID_MESSAGE;
    if (is_client)
    {
        const auto &descriptor = client_endpoint->state()->descriptor();
        if (!kernel_dispatch::descriptor_allows_method_rights(descriptor, values.method_id,
                                                              target.meta.protocol_rights))
            return NA_STATUS_ACCESS_DENIED;
        if ((descriptor.max_request_bytes != 0 && values.request_bytes > descriptor.max_request_bytes) ||
            (descriptor.max_resources != 0 && values.resource_count > descriptor.max_resources))
            return NA_STATUS_INVALID_MESSAGE;
    }
    if (oneway)
    {
        if (!is_client || (client_endpoint->state()->descriptor().flags & NA_PROTOCOL_FLAG_ALLOW_ONEWAY) == 0 ||
            !kernel_dispatch::descriptor_allows_oneway(client_endpoint->state()->descriptor(), values.method_id))
            return NA_STATUS_ACCESS_DENIED;
    }
    else if (is_client &&
             kernel_dispatch::descriptor_allows_oneway(client_endpoint->state()->descriptor(), values.method_id))
        return NA_STATUS_INVALID_ARGUMENT;

    // Allocate the Invocation entry before admission, but publish its opaque
    // value to user memory only after the request has been accepted.
    u64 max_response_bytes = max_kernel_payload;
    u64 max_response_resources = NA_CHANNEL_MAX_RESOURCES;
    if (is_client)
    {
        max_response_bytes = client_endpoint->state()->descriptor().max_response_bytes;
        max_response_resources = client_endpoint->state()->descriptor().max_resources;
    }
    handle_t<invocation_state> state = handle_t<invocation_state>::make(values.method_id, values.operation_budget,
                                                                        max_response_bytes, max_response_resources);
    if (!state)
        return NA_STATUS_RESOURCE_EXHAUSTED;
    state->bind_self_control(state.get_control());
    if (!oneway && !state->reserve_result_budget())
        return NA_STATUS_RESOURCE_EXHAUSTED;
    if (is_client)
        state->set_queue_owner(client_endpoint->state_ref());
    status = state->arm_deadline(state);
    if (status != NA_STATUS_OK)
        return status;

    na_handle_t invocation_handle = NA_HANDLE_INVALID;
    capability::metadata invocation_metadata;
    invocation_metadata.binding = NA_BINDING_INVOCATION;
    invocation_metadata.protocol_uuid = target.meta.protocol_uuid;
    invocation_metadata.scope = target.meta.scope;
    invocation_metadata.revision = target.meta.revision;
    invocation_metadata.features = target.meta.features;
    invocation_metadata.meta_rights = NA_RIGHT_TRANSFER | NA_RIGHT_WAIT | NA_RIGHT_INSPECT;
    handle_t<invocation_object> invocation_object_handle;
    if (allocate_invocation_handle)
    {
        invocation_object_handle = handle_t<invocation_object>::make(state);
        if (!invocation_object_handle)
            return NA_STATUS_RESOURCE_EXHAUSTED;
        invocation_handle = resources.install_native(std::move(invocation_object_handle), invocation_metadata);
        if (invocation_handle == NA_HANDLE_INVALID)
            return NA_STATUS_RESOURCE_EXHAUSTED;
    }
    if (complete_on_client)
    {
        state->set_completion_route(client_endpoint->state_ref(), values.reserved0);
        if (!client_endpoint->state()->register_routed_in_flight(state, values.reserved0))
            return NA_STATUS_WOULD_BLOCK;
    }

    if (is_client)
    {
        auto *caller_proc = task::current_process();
        task::process_credentials_t caller_cred{};
        if (caller_proc != nullptr)
            task::get_process_credentials(caller_proc, caller_cred);
        auto *request = invocation_request::create(memory::KernelAllocatorV, state, values.method_id,
                                                   state->operation_deadline(), caller_proc ? caller_proc->pid : 0,
                                                   cpu::current().id(), caller_cred.euid, caller_cred.egid,
                                                   caller_cred.ruid, caller_cred.rgid, caller_cred.cred_generation);
        if (request == nullptr)
        {
            if (allocate_invocation_handle)
                resources.close_native(invocation_handle);
            return NA_STATUS_RESOURCE_EXHAUSTED;
        }
        if (!oneway)
        {
            auto responder = handle_t<responder_object>::make(state);
            if (!responder)
            {
                invocation_request::destroy(request);
                if (allocate_invocation_handle)
                    resources.close_native(invocation_handle);
                return NA_STATUS_RESOURCE_EXHAUSTED;
            }
            capability::metadata responder_metadata = invocation_metadata;
            responder_metadata.binding = NA_BINDING_RESPONDER;
            responder_metadata.meta_rights = NA_RIGHT_TRANSFER | NA_RIGHT_WAIT | NA_RIGHT_INSPECT;
            request->responder = capability::transferred_resource(std::move(responder), responder_metadata);
        }
        capability::transfer_record_list records(memory::KernelAllocatorV);
        if (disp_count != 0)
        {
            status = resources.take_native_batch(disp_ptr, disp_count, target_handle, records);
            if (status != NA_STATUS_OK)
            {
                invocation_request::destroy(request);
                if (allocate_invocation_handle)
                    resources.close_native(invocation_handle);
                return status;
            }
        }
        if (use_inline_bytes)
        {
            memcpy(request->inline_bytes, inline_req_bytes, values.request_bytes);
            request->inline_byte_len = values.request_bytes;
        }
        else
        {
            request->bytes = std::move(bytes);
        }
        request->resources = std::move(records);
        request->source_resources = &resources;
        const u64 request_bytes = request->payload_size();
        bool queued = false;
        status = client_endpoint->state()->enqueue(request, &queued);
        (void)queued;
        if (status != NA_STATUS_OK)
        {
            const auto restore_status = resources.restore_native_batch(request->resources);
            invocation_request::destroy(request);
            if (allocate_invocation_handle)
                resources.close_native(invocation_handle);
            return restore_status == NA_STATUS_OK ? status : restore_status;
        }
        record_ipc_submission(task::current(), request_bytes, !oneway);
        if (allocate_invocation_handle)
        {
            if (invocation_output_is_user)
                status = naos::usercopy::copy_to(reinterpret_cast<u64>(invocation), &invocation_handle,
                                                 sizeof(invocation_handle));
            else
            {
                *invocation = invocation_handle;
                status = NA_STATUS_OK;
            }
            if (status != NA_STATUS_OK)
            {
                state->cancel(client_endpoint->state());
                resources.close_native(invocation_handle);
                return status;
            }
        }
        return NA_STATUS_OK;
    }

    if (kernel_dispatcher == nullptr)
    {
        if (!oneway)
            resources.close_native(invocation_handle);
        return NA_STATUS_RESOURCE_EXHAUSTED;
    }

    auto caller = handle_t<task::process_object>::make(task::current_process());
    if (!caller)
    {
        if (!oneway)
            resources.close_native(invocation_handle);
        return NA_STATUS_RESOURCE_EXHAUSTED;
    }

    if (use_inline_bytes)
    {
        bytes.resize(values.request_bytes, byte{});
        if (bytes.data() == nullptr)
        {
            if (allocate_invocation_handle)
                resources.close_native(invocation_handle);
            return NA_STATUS_RESOURCE_EXHAUSTED;
        }
        memcpy(bytes.data(), inline_req_bytes, values.request_bytes);
    }

    capability::transfer_record_list records(memory::KernelAllocatorV);
    if (disp_count != 0)
    {
        status = resources.take_native_batch(disp_ptr, disp_count, target_handle, records);
        if (status != NA_STATUS_OK)
        {
            if (!oneway)
                resources.close_native(invocation_handle);
            return status;
        }
    }

    auto *current_thread = task::current();
    const u64 request_bytes = bytes.size();
    if (try_dispatch_kernel_view_inline(target, *state, values.method_id, bytes, records, task::current_process(),
                                        current_thread->tid, task::direct_io_lease_generation(current_thread)))
    {
        record_ipc_submission(current_thread, request_bytes, !oneway);
        if (allocate_invocation_handle)
        {
            if (invocation_output_is_user)
                status = naos::usercopy::copy_to(reinterpret_cast<u64>(invocation), &invocation_handle,
                                                 sizeof(invocation_handle));
            else
            {
                *invocation = invocation_handle;
                status = NA_STATUS_OK;
            }
            if (status != NA_STATUS_OK)
            {
                resources.close_native(invocation_handle);
                return status;
            }
        }
        return NA_STATUS_OK;
    }

    auto *request = memory::New<kernel_dispatch_request>(
        memory::KernelAllocatorV, state, std::move(target), std::move(caller), current_thread->tid,
        task::direct_io_lease_generation(current_thread), values.method_id);
    if (request == nullptr)
    {
        const auto restore_status = resources.restore_native_batch(records);
        if (allocate_invocation_handle)
            resources.close_native(invocation_handle);
        return restore_status == NA_STATUS_OK ? NA_STATUS_RESOURCE_EXHAUSTED : restore_status;
    }
    request->bytes = std::move(bytes);
    request->resources = std::move(records);
    request->schedule_state.store(dispatch_request_state::queued, std::memory_order_release);
    kernel_dispatcher->enqueue(request);
    request->release();
    record_ipc_submission(current_thread, request_bytes, !oneway);

    if (!oneway)
    {
        if (invocation_output_is_user)
            status = naos::usercopy::copy_to(reinterpret_cast<u64>(invocation), &invocation_handle,
                                             sizeof(invocation_handle));
        else
        {
            *invocation = invocation_handle;
            status = NA_STATUS_OK;
        }
        if (status != NA_STATUS_OK)
        {
            state->cancel(nullptr);
            resources.close_native(invocation_handle);
            return status;
        }
    }
    return NA_STATUS_OK;
}
} // namespace

na_status_t invoke_submit(task::resource_table_t &resources, na_handle_t target_handle, const na_submit_frame_t *frame,
                          na_handle_t *invocation, bool oneway)
{
    return invoke_submit_impl(resources, target_handle, frame, invocation, oneway, true);
}

na_status_t
receive_protocol_once(task::resource_table_t &resources, protocol_endpoint *endpoint,
                      na_channel_receive_frame_t &values, u64 user_frame_addr, u64 user_frame_size,
                      const freelibcxx::function_ref<na_status_t(const na_channel_receive_frame_t &)> &write_out)
{
    for (;;)
    {
        invocation_request *request = nullptr;
        auto status = endpoint->state()->claim(request);
        if (status != NA_STATUS_OK)
            return status;
        if (request->state->deadline_expired(false) || request->state->signals() & NA_SIGNAL_COMPLETED)
        {
            endpoint->state()->commit_claim(request);
            invocation_request::destroy(request);
            continue;
        }
        const auto &descriptor = endpoint->state()->descriptor();
        const u64 req_size = request->payload_size();
        const bool method_valid = kernel_dispatch::descriptor_allows_method(descriptor, request->method_id);
        const bool request_size_valid = descriptor.max_request_bytes == 0 || req_size <= descriptor.max_request_bytes;
        const bool resource_count_valid =
            descriptor.max_resources == 0 || request->resources.size() <= descriptor.max_resources;
        const bool oneway = kernel_dispatch::descriptor_allows_oneway(descriptor, request->method_id);
        const bool responder_valid = request->responder.valid();
        if (!method_valid || !request_size_valid || !resource_count_valid || oneway == responder_valid)
        {
            request->state->complete_failure(NA_EXECUTION_NOT_DELIVERED, NA_OUTCOME_REASON_PROTOCOL_VIOLATION);
            endpoint->state()->commit_claim(request);
            invocation_request::destroy(request);
            endpoint->state()->protocol_violation();
            return NA_STATUS_INVALID_MESSAGE;
        }
        values.method_id = request->method_id;
        values.required_bytes = req_size;
        values.required_resources = request->resources.size();
        values.actual_bytes = 0;
        values.actual_resources = 0;
        values.caller_pid = request->caller_pid;
        values.caller_euid = request->caller_euid;
        values.caller_egid = request->caller_egid;
        values.caller_ruid = request->caller_ruid;
        values.caller_rgid = request->caller_rgid;
        values.caller_cred_generation = request->caller_cred_generation;
        values.responder = NA_HANDLE_INVALID;
        if (values.byte_capacity < req_size || values.resource_capacity < request->resources.size())
        {
            const auto write_status = write_out(values);
            endpoint->state()->cancel_claim(request);
            return write_status == NA_STATUS_OK ? NA_STATUS_BUFFER_TOO_SMALL : write_status;
        }
        if (!naos::usercopy::valid_output_range(values.bytes, values.byte_capacity) ||
            !naos::usercopy::valid_output_range(values.resources, values.resource_capacity * sizeof(na_handle_t)))
        {
            endpoint->state()->cancel_claim(request);
            return NA_STATUS_FAULT;
        }
        if (naos::usercopy::ranges_overlap(user_frame_addr, user_frame_size, values.bytes, req_size) ||
            naos::usercopy::ranges_overlap(user_frame_addr, user_frame_size, values.resources,
                                           request->resources.size() * sizeof(na_handle_t)) ||
            naos::usercopy::ranges_overlap(values.bytes, req_size, values.resources,
                                           request->resources.size() * sizeof(na_handle_t)))
        {
            endpoint->state()->cancel_claim(request);
            return NA_STATUS_INVALID_ARGUMENT;
        }

        if (!request->state->begin_receive())
        {
            endpoint->state()->commit_claim(request);
            invocation_request::destroy(request);
            continue;
        }
        auto rollback_receive = [&] {
            request->state->rollback_receive();
            endpoint->state()->cancel_claim(request);
        };

        freelibcxx::vector<na_handle_t> reserved(memory::KernelAllocatorV);
        status = resources.reserve_native(reserved, request->resources.size() + (request->responder.valid() ? 1 : 0));
        if (status != NA_STATUS_OK)
        {
            rollback_receive();
            return status;
        }
        const bool measure_message_copy = endpoint->state()->histograms_enabled() && req_size != 0;
        const u64 message_copy_start_ns = latency_histogram_clock_if_enabled(
            measure_message_copy, [] { return timer::get_high_resolution_time_ns(); });
        status =
            req_size == 0 ? NA_STATUS_OK : naos::usercopy::copy_to(values.bytes, request->payload_data(), req_size);
        if (status == NA_STATUS_OK)
        {
            endpoint->state()->note_bytes_copied(req_size);
            if (measure_message_copy)
                endpoint->state()->record_histogram(NA_IPC_HISTOGRAM_MESSAGE_COPY,
                                                    timer::get_high_resolution_time_ns() - message_copy_start_ns);
        }
        if (status == NA_STATUS_OK && !request->resources.empty())
            status = naos::usercopy::copy_to(values.resources, reserved.data(),
                                             request->resources.size() * sizeof(na_handle_t));
        if (status != NA_STATUS_OK)
        {
            resources.rollback_native(reserved);
            rollback_receive();
            return status;
        }
        values.actual_bytes = req_size;
        values.actual_resources = request->resources.size();
        values.required_bytes = 0;
        values.required_resources = 0;
        if (request->responder.valid())
            values.responder = reserved[reserved.size() - 1];
        status = write_out(values);
        if (status != NA_STATUS_OK)
        {
            resources.rollback_native(reserved);
            rollback_receive();
            return status;
        }
        const u64 transfer_count = request->resources.size() + (request->responder.valid() ? 1 : 0);
        const bool measure_capability_transfer = endpoint->state()->histograms_enabled() && transfer_count != 0;
        const u64 capability_transfer_start_ns = latency_histogram_clock_if_enabled(
            measure_capability_transfer, [] { return timer::get_high_resolution_time_ns(); });
        for (u64 i = 0; i < request->resources.size(); i++)
        {
            status = resources.activate_native(reserved[i], std::move(request->resources[i].resource));
            if (status != NA_STATUS_OK)
                break;
        }
        if (status == NA_STATUS_OK && request->responder.valid())
            status = resources.activate_native(reserved[reserved.size() - 1], std::move(request->responder));
        if (status != NA_STATUS_OK)
        {
            for (auto handle : reserved)
                resources.close_native(handle);
            resources.rollback_native(reserved);
            rollback_receive();
            return status;
        }
        if (!request->state->finish_dispatch())
        {
            for (auto handle : reserved)
                resources.close_native(handle);
            endpoint->state()->abort_claim(request);
            invocation_request::destroy(request);
            return NA_STATUS_PEER_CLOSED;
        }
        if (!endpoint->state()->commit_claim(request))
        {
            for (auto handle : reserved)
                resources.close_native(handle);
            request->state->complete_failure(NA_EXECUTION_OUTCOME_UNKNOWN, NA_OUTCOME_REASON_BROKER_FAILURE);
            endpoint->state()->abort_claim(request);
            invocation_request::destroy(request);
            return NA_STATUS_WOULD_BLOCK;
        }
        if (measure_capability_transfer)
            endpoint->state()->record_histogram(NA_IPC_HISTOGRAM_CAPABILITY_TRANSFER,
                                                timer::get_high_resolution_time_ns() - capability_transfer_start_ns);
        if (request->metrics_enqueued_at_ns != 0)
        {
            const u64 delivered_at_ns = timer::get_high_resolution_time_ns();
            if (request->metrics_claimed_at_ns >= request->metrics_enqueued_at_ns)
                endpoint->state()->record_histogram(NA_IPC_HISTOGRAM_RECEIVER_WAKEUP,
                                                    request->metrics_claimed_at_ns - request->metrics_enqueued_at_ns);
            endpoint->state()->record_histogram(NA_IPC_HISTOGRAM_QUEUE_WAIT,
                                                delivered_at_ns - request->metrics_enqueued_at_ns);
        }
        endpoint->state()->record_receive(request->caller_cpu,
                                          request->resources.size() + (request->responder.valid() ? 1 : 0));
        invocation_request::destroy(request);
        return NA_STATUS_OK;
    }
}

na_status_t receive_protocol(task::resource_table_t &resources, na_handle_t endpoint_handle,
                             na_channel_receive_frame_t *frame)
{
    na_channel_receive_frame_t values{};
    auto status = copy_frame(values, frame);
    if (status != NA_STATUS_OK)
        return status;
    if (!valid_frame_size(values.struct_size, sizeof(values)) || values.flags != 0 || values.caller_pid != 0 ||
        values.caller_euid != 0 || values.caller_egid != 0 || values.caller_ruid != 0 || values.caller_rgid != 0 ||
        values.caller_cred_generation != 0)
        return NA_STATUS_INVALID_ARGUMENT;
    if (values.byte_capacity > max_kernel_payload || values.resource_capacity > NA_CHANNEL_MAX_RESOURCES)
        return NA_STATUS_INVALID_ARGUMENT;

    capability::entry endpoint_entry;
    if (!resources.lookup_native(endpoint_handle, endpoint_entry) || !endpoint_entry.object)
        return NA_STATUS_INVALID_HANDLE;
    protocol_endpoint *endpoint = nullptr;
    if (!endpoint_is_server(endpoint_entry, endpoint))
        return NA_STATUS_WRONG_BINDING;
    endpoint->begin_operation();
    const auto result =
        receive_protocol_once(resources, endpoint, values, reinterpret_cast<u64>(frame), sizeof(*frame),
                              [&](const na_channel_receive_frame_t &out) { return write_frame(frame, out); });
    endpoint->end_operation();
    return result;
}

na_status_t invocation_cancel(task::resource_table_t &resources, na_handle_t invocation_handle)
{
    capability::entry entry;
    if (!resources.lookup_native(invocation_handle, entry) || !entry.object)
        return NA_STATUS_INVALID_HANDLE;
    if (entry.meta.binding != NA_BINDING_INVOCATION)
        return NA_STATUS_WRONG_BINDING;
    auto *invocation = entry.object->get<invocation_object>();
    if (invocation == nullptr)
        return NA_STATUS_WRONG_BINDING;
    return invocation->state()->cancel(nullptr) ? NA_STATUS_OK : NA_STATUS_ALREADY_CONSUMED;
}

na_status_t invocation_take_result(task::resource_table_t &resources, na_handle_t invocation_handle,
                                   na_result_frame_t *frame)
{
    na_result_frame_t values{};
    auto status = copy_frame(values, frame);
    if (status != NA_STATUS_OK)
        return status;
    if (!valid_frame_size(values.struct_size, sizeof(values)) || values.flags != 0)
        return NA_STATUS_INVALID_ARGUMENT;
    if (values.byte_capacity > max_kernel_payload || values.resource_capacity > NA_CHANNEL_MAX_RESOURCES)
        return NA_STATUS_INVALID_ARGUMENT;

    capability::entry entry;
    if (!resources.lookup_native(invocation_handle, entry) || !entry.object)
        return NA_STATUS_INVALID_HANDLE;
    if (entry.meta.binding != NA_BINDING_INVOCATION)
        return NA_STATUS_WRONG_BINDING;
    auto *invocation = entry.object->get<invocation_object>();
    if (invocation == nullptr)
        return NA_STATUS_WRONG_BINDING;

    const byte *bytes_ptr = nullptr;
    u64 byte_count = 0;
    capability::transfer_record_list records(memory::KernelAllocatorV);
    status = invocation->state()->claim_result_peek(values, bytes_ptr, byte_count, records);
    if (status != NA_STATUS_OK)
    {
        write_frame(frame, values);
        return status;
    }
    if (!naos::usercopy::valid_output_range(values.bytes, values.byte_capacity) ||
        !naos::usercopy::valid_output_range(values.resources, values.resource_capacity * sizeof(na_handle_t)))
    {
        invocation->state()->restore_result_peek(std::move(records));
        return NA_STATUS_FAULT;
    }
    if (naos::usercopy::ranges_overlap(reinterpret_cast<u64>(frame), sizeof(*frame), values.bytes, byte_count) ||
        naos::usercopy::ranges_overlap(reinterpret_cast<u64>(frame), sizeof(*frame), values.resources,
                                       records.size() * sizeof(na_handle_t)) ||
        naos::usercopy::ranges_overlap(values.bytes, byte_count, values.resources,
                                       records.size() * sizeof(na_handle_t)))
    {
        invocation->state()->restore_result_peek(std::move(records));
        return NA_STATUS_INVALID_ARGUMENT;
    }

    freelibcxx::vector<na_handle_t> reserved(memory::KernelAllocatorV);
    status = records.empty() ? NA_STATUS_OK : resources.reserve_native(reserved, records.size());
    // The authorization check orders delivery against revocation immediately
    // before the first user-visible byte. Failed copies must pass it again.
    if (status == NA_STATUS_OK && values.execution_outcome == NA_EXECUTION_NONE && !values.protocol_error &&
        !invocation->state()->may_deliver(*task::current_process()))
    {
        resources.rollback_native(reserved);
        invocation->state()->commit_result();
        return NA_STATUS_OBJECT_REVOKED;
    }
    if (status == NA_STATUS_OK && byte_count != 0)
    {
        status = naos::usercopy::copy_to(values.bytes, bytes_ptr, byte_count);
        if (status == NA_STATUS_OK)
            invocation->state()->record_result_delivery(byte_count, 0);
    }
    if (status == NA_STATUS_OK && !records.empty())
        status = naos::usercopy::copy_to(values.resources, reserved.data(), records.size() * sizeof(na_handle_t));
    values.actual_bytes = byte_count;
    values.actual_resources = records.size();
    values.required_bytes = 0;
    values.required_resources = 0;
    if (status == NA_STATUS_OK)
        status = write_frame(frame, values);
    if (status != NA_STATUS_OK)
    {
        resources.rollback_native(reserved);
        invocation->state()->restore_result_peek(std::move(records));
        return status;
    }
    for (u64 i = 0; i < records.size(); i++)
    {
        status = resources.activate_native(reserved[i], std::move(records[i].resource));
        if (status != NA_STATUS_OK)
            break;
    }
    if (status != NA_STATUS_OK)
    {
        for (auto handle : reserved)
            resources.close_native(handle);
        resources.rollback_native(reserved);
        invocation->state()->restore_result_peek(std::move(records));
        return status;
    }
    status = invocation->state()->commit_result();
    if (status != NA_STATUS_OK)
    {
        for (auto handle : reserved)
            resources.close_native(handle);
        return status;
    }
    invocation->state()->record_result_delivery(0, records.size());
    return NA_STATUS_OK;
}

na_status_t responder_reply_values(task::resource_table_t &resources, na_handle_t responder_handle,
                                   const na_reply_frame_t &values, u64 user_frame_addr, u64 user_frame_size)
{
    if (!valid_frame_size(values.struct_size, sizeof(values)) || values.flags != 0 || values.reserved0 != 0 ||
        values.reserved1 != 0 || values.byte_count > max_kernel_payload ||
        values.resource_count > NA_CHANNEL_MAX_RESOURCES)
        return NA_STATUS_INVALID_ARGUMENT;
    u64 resources_bytes = 0;
    if (!checked_multiply(values.resource_count, sizeof(na_resource_disposition_t), resources_bytes) ||
        !naos::usercopy::valid_range(values.bytes, values.byte_count) ||
        !naos::usercopy::valid_range(values.resources, resources_bytes))
        return NA_STATUS_FAULT;
    if (naos::usercopy::ranges_overlap(user_frame_addr, user_frame_size, values.bytes, values.byte_count) ||
        naos::usercopy::ranges_overlap(user_frame_addr, user_frame_size, values.resources, resources_bytes) ||
        naos::usercopy::ranges_overlap(values.bytes, values.byte_count, values.resources, resources_bytes))
        return NA_STATUS_INVALID_ARGUMENT;
    constexpr u64 inline_reply_bytes_cap = 256;
    constexpr u64 inline_disp_cap = 4;
    alignas(8) byte inline_bytes[inline_reply_bytes_cap];
    std::uint8_t *adopted_bytes = nullptr;
    na_status_t status = NA_STATUS_OK;
    if (values.byte_count != 0)
    {
        if (values.byte_count <= inline_reply_bytes_cap)
        {
            status = naos::usercopy::copy_from(inline_bytes, values.bytes, values.byte_count);
            if (status != NA_STATUS_OK)
                return status;
        }
        else
        {
            adopted_bytes = invocation_state::allocate_reply_payload(values.byte_count);
            if (adopted_bytes == nullptr)
                return NA_STATUS_RESOURCE_EXHAUSTED;
            status = naos::usercopy::copy_from(adopted_bytes, values.bytes, values.byte_count);
            if (status != NA_STATUS_OK)
            {
                invocation_state::free_reply_payload(adopted_bytes, values.byte_count);
                return status;
            }
        }
    }

    na_resource_disposition_t inline_disps[inline_disp_cap]{};
    freelibcxx::vector<na_resource_disposition_t> heap_disps(memory::KernelAllocatorV);
    na_resource_disposition_t *disp_ptr = inline_disps;
    if (values.resource_count > inline_disp_cap)
    {
        heap_disps.resize(values.resource_count, na_resource_disposition_t{});
        if (heap_disps.data() == nullptr)
        {
            invocation_state::free_reply_payload(adopted_bytes, values.byte_count);
            return NA_STATUS_RESOURCE_EXHAUSTED;
        }
        disp_ptr = heap_disps.data();
    }
    if (values.resource_count != 0)
    {
        status = naos::usercopy::copy_from(disp_ptr, values.resources, resources_bytes);
        if (status != NA_STATUS_OK)
        {
            invocation_state::free_reply_payload(adopted_bytes, values.byte_count);
            return status;
        }
    }

    capability::entry entry;
    if (!resources.lookup_native(responder_handle, entry) || !entry.object)
    {
        invocation_state::free_reply_payload(adopted_bytes, values.byte_count);
        return NA_STATUS_INVALID_HANDLE;
    }
    if (entry.meta.binding != NA_BINDING_RESPONDER)
    {
        invocation_state::free_reply_payload(adopted_bytes, values.byte_count);
        return NA_STATUS_WRONG_BINDING;
    }
    auto *responder = entry.object->get<responder_object>();
    if (responder == nullptr)
    {
        invocation_state::free_reply_payload(adopted_bytes, values.byte_count);
        return NA_STATUS_WRONG_BINDING;
    }
    if (!responder->state()->response_within_limits(values.byte_count, values.resource_count))
    {
        invocation_state::free_reply_payload(adopted_bytes, values.byte_count);
        return NA_STATUS_INVALID_MESSAGE;
    }
    capability::transfer_record_list records(memory::KernelAllocatorV);
    if (values.resource_count != 0)
    {
        status = resources.take_native_batch(disp_ptr, values.resource_count, responder_handle, records);
        if (status != NA_STATUS_OK)
        {
            invocation_state::free_reply_payload(adopted_bytes, values.byte_count);
            return status;
        }
    }
    const bool replied =
        adopted_bytes != nullptr
            ? responder->state()->complete_reply_adopt(adopted_bytes, values.byte_count, records, 0, &resources)
            : responder->state()->complete_reply_span(inline_bytes, values.byte_count, records, 0, &resources);
    if (!replied)
    {
        invocation_state::free_reply_payload(adopted_bytes, values.byte_count);
        const auto restore_status = resources.restore_native_batch(records);
        resources.close_native(responder_handle);
        return restore_status == NA_STATUS_OK ? NA_STATUS_PEER_CLOSED : restore_status;
    }
    responder->consume();
    resources.close_native(responder_handle);
    return NA_STATUS_OK;
}

na_status_t responder_reply(task::resource_table_t &resources, na_handle_t responder_handle,
                            const na_reply_frame_t *frame)
{
    na_reply_frame_t values{};
    auto status = copy_frame(values, frame);
    if (status != NA_STATUS_OK)
        return status;
    return responder_reply_values(resources, responder_handle, values, reinterpret_cast<u64>(frame), sizeof(*frame));
}

na_status_t responder_fail_values(task::resource_table_t &resources, na_handle_t responder_handle,
                                  const na_fail_frame_t &values)
{
    if (!valid_frame_size(values.struct_size, sizeof(values)) || values.flags != 0 ||
        naos_ipc_invocation_failure_valid(values.execution_outcome, values.outcome_reason, values.protocol_error) == 0)
        return NA_STATUS_INVALID_ARGUMENT;
    capability::entry entry;
    if (!resources.lookup_native(responder_handle, entry) || !entry.object)
        return NA_STATUS_INVALID_HANDLE;
    if (entry.meta.binding != NA_BINDING_RESPONDER)
        return NA_STATUS_WRONG_BINDING;
    auto *responder = entry.object->get<responder_object>();
    if (responder == nullptr)
        return NA_STATUS_WRONG_BINDING;
    if (!responder->state()->complete_failure(static_cast<na_execution_outcome_t>(values.execution_outcome),
                                              static_cast<na_outcome_reason_t>(values.outcome_reason),
                                              values.protocol_error))
    {
        resources.close_native(responder_handle);
        return NA_STATUS_PEER_CLOSED;
    }
    responder->consume();
    resources.close_native(responder_handle);
    return NA_STATUS_OK;
}

na_status_t responder_fail(task::resource_table_t &resources, na_handle_t responder_handle,
                           const na_fail_frame_t *frame)
{
    na_fail_frame_t values{};
    auto status = copy_frame(values, frame);
    if (status != NA_STATUS_OK)
        return status;
    return responder_fail_values(resources, responder_handle, values);
}

na_status_t reply_recv_protocol(task::resource_table_t &resources, na_handle_t endpoint_handle,
                                na_reply_recv_frame_t *frame)
{
    na_reply_recv_frame_t values{};
    auto status = copy_frame(values, frame);
    if (status != NA_STATUS_OK)
        return status;
    constexpr u32 allowed_flags =
        NA_REPLY_RECV_FLAG_CLOSE_RESPONDER | NA_REPLY_RECV_FLAG_BLOCKING | NA_REPLY_RECV_FLAG_REPLY_FAIL;
    if (!valid_frame_size(values.struct_size, sizeof(values)) || (values.flags & ~allowed_flags) != 0 ||
        values.recv_caller_pid != 0 || values.recv_caller_euid != 0 || values.recv_caller_egid != 0 ||
        values.recv_caller_ruid != 0 || values.recv_caller_rgid != 0 || values.recv_caller_cred_generation != 0)
        return NA_STATUS_INVALID_ARGUMENT;
    if (values.recv_byte_capacity > max_kernel_payload || values.recv_resource_capacity > NA_CHANNEL_MAX_RESOURCES)
        return NA_STATUS_INVALID_ARGUMENT;

    capability::entry endpoint_entry;
    if (!resources.lookup_native(endpoint_handle, endpoint_entry) || !endpoint_entry.object)
        return NA_STATUS_INVALID_HANDLE;
    protocol_endpoint *endpoint = nullptr;
    if (!endpoint_is_server(endpoint_entry, endpoint))
        return NA_STATUS_WRONG_BINDING;

    // Part 1: optional Reply / Fail phase (isolated from Receive phase).
    na_status_t reply_status = NA_STATUS_OK;
    if (values.reply_responder != NA_HANDLE_INVALID)
    {
        if ((values.flags & NA_REPLY_RECV_FLAG_REPLY_FAIL) != 0)
        {
            na_fail_frame_t fail_frame{};
            fail_frame.struct_size = sizeof(fail_frame);
            fail_frame.execution_outcome = values.reply_execution_outcome;
            fail_frame.outcome_reason = values.reply_outcome_reason;
            fail_frame.protocol_error = values.reply_protocol_error;
            reply_status = responder_fail_values(resources, values.reply_responder, fail_frame);
        }
        else
        {
            na_reply_frame_t reply_frame{};
            reply_frame.struct_size = sizeof(reply_frame);
            reply_frame.bytes = values.reply_bytes;
            reply_frame.byte_count = values.reply_byte_count;
            reply_frame.resources = values.reply_resources;
            reply_frame.resource_count = values.reply_resource_count;
            reply_status = responder_reply_values(resources, values.reply_responder, reply_frame,
                                                  reinterpret_cast<u64>(frame), sizeof(*frame));
        }
        if ((values.flags & NA_REPLY_RECV_FLAG_CLOSE_RESPONDER) != 0 && reply_status != NA_STATUS_OK &&
            reply_status != NA_STATUS_PEER_CLOSED)
            resources.close_native(values.reply_responder);
    }
    values.reply_status = reply_status;

    // Part 2: Receive phase (with optional direct blocking on server_wait_queue).
    na_channel_receive_frame_t rx{};
    rx.struct_size = sizeof(rx);
    rx.bytes = values.recv_bytes;
    rx.byte_capacity = values.recv_byte_capacity;
    rx.resources = values.recv_resources;
    rx.resource_capacity = values.recv_resource_capacity;

    auto sync_and_write = [&](const na_channel_receive_frame_t &out, na_status_t recv_st) -> na_status_t {
        values.recv_method_id = out.method_id;
        values.recv_responder = out.responder;
        values.recv_actual_bytes = out.actual_bytes;
        values.recv_actual_resources = out.actual_resources;
        values.recv_required_bytes = out.required_bytes;
        values.recv_required_resources = out.required_resources;
        values.recv_caller_pid = out.caller_pid;
        values.recv_caller_euid = out.caller_euid;
        values.recv_caller_egid = out.caller_egid;
        values.recv_caller_ruid = out.caller_ruid;
        values.recv_caller_rgid = out.caller_rgid;
        values.recv_caller_cred_generation = out.caller_cred_generation;
        values.recv_status = recv_st;
        return write_frame(frame, values);
    };

    endpoint->begin_operation();
    const bool blocking = (values.flags & NA_REPLY_RECV_FLAG_BLOCKING) != 0;
    const u64 deadline_us =
        (blocking && values.recv_timeout_us != 0) ? timer::get_high_resolution_time() + values.recv_timeout_us : 0;
    na_status_t recv_status = NA_STATUS_WOULD_BLOCK;
    for (;;)
    {
        recv_status = receive_protocol_once(
            resources, endpoint, rx, reinterpret_cast<u64>(frame), sizeof(*frame),
            [&](const na_channel_receive_frame_t &out) { return sync_and_write(out, NA_STATUS_OK); });
        if (recv_status != NA_STATUS_WOULD_BLOCK || !blocking)
            break;

        if (deadline_us != 0 && timer::get_high_resolution_time() >= deadline_us)
        {
            recv_status = NA_STATUS_WAIT_TIMED_OUT;
            break;
        }
        auto *state = endpoint->state();
        struct timeout_ctx
        {
            protocol_state *state;
            std::atomic_bool timed_out{false};
            void on_fire(timeclock::microsecond_t) noexcept
            {
                timed_out.store(true, std::memory_order_release);
                state->server_wait_queue().do_wake_up();
            }
        } tctx{state};
        timer::watcher_id watcher = timer::invalid_watcher_id;
        if (deadline_us != 0)
        {
            const u64 now = timer::get_high_resolution_time();
            const u64 delta = deadline_us > now ? (deadline_us - now) : 1;
            watcher = timer::schedule_after(delta, timer::timer_handler::bind<&timeout_ctx::on_fire>(tctx));
        }
        const auto wait_res = state->server_wait_queue().do_wait_result(
            [&]() -> bool {
                if (tctx.timed_out.load(std::memory_order_acquire))
                    return true;
                return (state->signals(endpoint_role::server) & (NA_SIGNAL_READABLE | NA_SIGNAL_PEER_CLOSED)) != 0;
            },
            nullptr, nullptr, nullptr, false, nullptr, task::block_reason::ipc_receive);
        if (watcher != timer::invalid_watcher_id)
            timer::cancel(watcher);
        if (wait_res == task::wait_result::interrupted || wait_res == task::wait_result::process_exit)
        {
            recv_status = NA_STATUS_INTERRUPTED;
            break;
        }
        if (tctx.timed_out.load(std::memory_order_acquire))
        {
            recv_status = NA_STATUS_WAIT_TIMED_OUT;
            break;
        }
    }
    endpoint->end_operation();

    if (recv_status != NA_STATUS_OK)
    {
        const auto write_st = sync_and_write(rx, recv_status);
        if (write_st != NA_STATUS_OK)
            return write_st;
    }
    return recv_status;
}

na_status_t invoke_call(task::resource_table_t &resources, na_handle_t target_handle, na_invoke_call_frame_t *frame)
{
    na_invoke_call_frame_t values{};
    auto status = copy_frame(values, frame);
    if (status != NA_STATUS_OK)
        return status;
    if (!valid_frame_size(values.struct_size, sizeof(values)) ||
        (values.flags & ~NA_INVOKE_CALL_FLAG_MATERIALIZE_ON_SMALL) != 0)
        return NA_STATUS_INVALID_ARGUMENT;
    if (values.request_bytes_len > max_kernel_payload || values.request_resource_count > NA_CHANNEL_MAX_RESOURCES ||
        values.response_byte_capacity > max_kernel_payload ||
        values.response_resource_capacity > NA_CHANNEL_MAX_RESOURCES)
        return NA_STATUS_INVALID_MESSAGE;

    u64 disp_bytes = 0;
    if (!checked_multiply(values.request_resource_count, sizeof(na_resource_disposition_t), disp_bytes))
        return NA_STATUS_INVALID_ARGUMENT;
    if (!naos::usercopy::valid_range(values.request_bytes_ptr, values.request_bytes_len) ||
        !naos::usercopy::valid_range(values.request_resources_ptr, disp_bytes) ||
        !naos::usercopy::valid_output_range(values.response_bytes_ptr, values.response_byte_capacity) ||
        !naos::usercopy::valid_output_range(values.response_resources_ptr,
                                            values.response_resource_capacity * sizeof(na_handle_t)))
        return NA_STATUS_FAULT;
    if ((values.request_bytes_len != 0 && values.request_bytes_ptr == 0) ||
        (values.request_resource_count != 0 && values.request_resources_ptr == 0))
        return NA_STATUS_FAULT;

    capability::entry target;
    if (!resources.lookup_native(target_handle, target) || !target.object)
        return NA_STATUS_INVALID_HANDLE;

    protocol_endpoint *client_endpoint = nullptr;
    const bool is_client = endpoint_is_client(target, client_endpoint);
    const bool is_kernel =
        target.meta.binding == NA_BINDING_KERNEL_VIEW ||
        (target.meta.binding == NA_BINDING_MEMORY_OBJECT && target.meta.scope == NA_SCOPE_MEMORY_OBJECT);
    if (!is_client && !is_kernel)
        return NA_STATUS_WRONG_BINDING;
    if ((target.meta.protocol_rights & NA_PROTOCOL_RIGHT_INVOKE) == 0)
        return NA_STATUS_ACCESS_DENIED;
    if (is_kernel && values.method_id == 0)
        return NA_STATUS_INVALID_ARGUMENT;
    if (is_client && (client_endpoint->state() == nullptr || !client_endpoint->state()->valid()))
        return NA_STATUS_OBJECT_REVOKED;
    if (is_client)
    {
        const auto &descriptor = client_endpoint->state()->descriptor();
        if (!kernel_dispatch::descriptor_allows_method(descriptor, values.method_id))
            return NA_STATUS_INVALID_MESSAGE;
        if (!kernel_dispatch::descriptor_allows_method_rights(descriptor, values.method_id,
                                                              target.meta.protocol_rights))
            return NA_STATUS_ACCESS_DENIED;
        if (kernel_dispatch::descriptor_allows_oneway(descriptor, values.method_id))
            return NA_STATUS_INVALID_ARGUMENT;
        if ((descriptor.max_request_bytes != 0 && values.request_bytes_len > descriptor.max_request_bytes) ||
            (descriptor.max_resources != 0 && values.request_resource_count > descriptor.max_resources))
            return NA_STATUS_INVALID_MESSAGE;
    }

    alignas(8) byte inline_req_bytes[invocation_request::inline_byte_capacity];
    const bool use_inline_bytes =
        (values.request_bytes_len != 0 && values.request_bytes_len <= sizeof(inline_req_bytes));
    freelibcxx::vector<byte> req_bytes(memory::KernelAllocatorV);
    na_resource_disposition_t inline_disps[4]{};
    const bool use_inline_disps = (values.request_resource_count <= 4);
    freelibcxx::vector<na_resource_disposition_t> req_disps(memory::KernelAllocatorV);
    if (use_inline_bytes)
    {
        status = naos::usercopy::copy_from(inline_req_bytes, values.request_bytes_ptr, values.request_bytes_len);
        if (status != NA_STATUS_OK)
            return status;
    }
    else if (values.request_bytes_len != 0)
    {
        req_bytes.resize(values.request_bytes_len, byte{});
        if (req_bytes.data() == nullptr)
            return NA_STATUS_RESOURCE_EXHAUSTED;
        status = naos::usercopy::copy_from(req_bytes.data(), values.request_bytes_ptr, values.request_bytes_len);
        if (status != NA_STATUS_OK)
            return status;
    }
    if (values.request_resource_count != 0)
    {
        if (use_inline_disps)
        {
            status = naos::usercopy::copy_from(inline_disps, values.request_resources_ptr, disp_bytes);
            if (status != NA_STATUS_OK)
                return status;
        }
        else
        {
            req_disps.resize(values.request_resource_count, na_resource_disposition_t{});
            if (req_disps.data() == nullptr)
                return NA_STATUS_RESOURCE_EXHAUSTED;
            status = naos::usercopy::copy_from(req_disps.data(), values.request_resources_ptr, disp_bytes);
            if (status != NA_STATUS_OK)
                return status;
        }
    }
    const na_resource_disposition_t *disp_ptr = use_inline_disps ? inline_disps : req_disps.data();

    u64 max_response_bytes = max_kernel_payload;
    u64 max_response_resources = NA_CHANNEL_MAX_RESOURCES;
    if (is_client)
    {
        max_response_bytes = client_endpoint->state()->descriptor().max_response_bytes;
        max_response_resources = client_endpoint->state()->descriptor().max_resources;
    }
    handle_t<invocation_state> state = handle_t<invocation_state>::make(values.method_id, values.operation_budget_us,
                                                                        max_response_bytes, max_response_resources);
    if (!state)
        return NA_STATUS_RESOURCE_EXHAUSTED;
    state->bind_self_control(state.get_control());
    if (!state->reserve_result_budget())
        return NA_STATUS_RESOURCE_EXHAUSTED;
    if (is_client)
        state->set_queue_owner(client_endpoint->state_ref());
    status = state->arm_deadline(state);
    if (status != NA_STATUS_OK)
        return status;

    capability::metadata invocation_metadata;
    invocation_metadata.binding = NA_BINDING_INVOCATION;
    invocation_metadata.protocol_uuid = target.meta.protocol_uuid;
    invocation_metadata.scope = target.meta.scope;
    invocation_metadata.revision = target.meta.revision;
    invocation_metadata.features = target.meta.features;
    invocation_metadata.meta_rights = NA_RIGHT_TRANSFER | NA_RIGHT_WAIT | NA_RIGHT_INSPECT;

    if (is_client)
    {
        auto *caller_proc = task::current_process();
        task::process_credentials_t caller_cred{};
        if (caller_proc != nullptr)
            task::get_process_credentials(caller_proc, caller_cred);
        auto *request = invocation_request::create(memory::KernelAllocatorV, state, values.method_id,
                                                   state->operation_deadline(), caller_proc ? caller_proc->pid : 0,
                                                   cpu::current().id(), caller_cred.euid, caller_cred.egid,
                                                   caller_cred.ruid, caller_cred.rgid, caller_cred.cred_generation);
        if (request == nullptr)
            return NA_STATUS_RESOURCE_EXHAUSTED;
        auto responder = handle_t<responder_object>::make(state);
        if (!responder)
        {
            invocation_request::destroy(request);
            return NA_STATUS_RESOURCE_EXHAUSTED;
        }
        capability::metadata responder_metadata = invocation_metadata;
        responder_metadata.binding = NA_BINDING_RESPONDER;
        responder_metadata.meta_rights = NA_RIGHT_TRANSFER | NA_RIGHT_WAIT | NA_RIGHT_INSPECT;
        request->responder = capability::transferred_resource(std::move(responder), responder_metadata);

        capability::transfer_record_list records(memory::KernelAllocatorV);
        if (values.request_resource_count != 0)
        {
            status = resources.take_native_batch(disp_ptr, values.request_resource_count, target_handle, records);
            if (status != NA_STATUS_OK)
            {
                invocation_request::destroy(request);
                return status;
            }
        }
        if (use_inline_bytes)
        {
            memcpy(request->inline_bytes, inline_req_bytes, values.request_bytes_len);
            request->inline_byte_len = values.request_bytes_len;
        }
        else
        {
            request->bytes = std::move(req_bytes);
        }
        request->resources = std::move(records);
        request->source_resources = &resources;
        const u64 request_bytes_len = request->payload_size();
        bool queued = false;
        status = client_endpoint->state()->enqueue(request, &queued);
        if (status != NA_STATUS_OK)
        {
            const auto restore_status = resources.restore_native_batch(request->resources);
            invocation_request::destroy(request);
            return restore_status == NA_STATUS_OK ? status : restore_status;
        }
        record_ipc_submission(task::current(), request_bytes_len, true);
    }
    else
    {
        if (kernel_dispatcher == nullptr)
            return NA_STATUS_RESOURCE_EXHAUSTED;
        auto caller = handle_t<task::process_object>::make(task::current_process());
        if (!caller)
            return NA_STATUS_RESOURCE_EXHAUSTED;
        if (use_inline_bytes)
        {
            req_bytes.resize(values.request_bytes_len, byte{});
            if (req_bytes.data() == nullptr)
                return NA_STATUS_RESOURCE_EXHAUSTED;
            memcpy(req_bytes.data(), inline_req_bytes, values.request_bytes_len);
        }
        capability::transfer_record_list records(memory::KernelAllocatorV);
        if (values.request_resource_count != 0)
        {
            status = resources.take_native_batch(disp_ptr, values.request_resource_count, target_handle, records);
            if (status != NA_STATUS_OK)
                return status;
        }
        auto *current_thread = task::current();
        const u64 request_bytes_len = req_bytes.size();
        if (try_dispatch_kernel_view_inline(target, *state, values.method_id, req_bytes, records,
                                            task::current_process(), current_thread->tid,
                                            task::direct_io_lease_generation(current_thread)))
        {
            record_ipc_submission(current_thread, request_bytes_len, true);
        }
        else
        {
            auto *request = memory::New<kernel_dispatch_request>(
                memory::KernelAllocatorV, state, std::move(target), std::move(caller), current_thread->tid,
                task::direct_io_lease_generation(current_thread), values.method_id);
            if (request == nullptr)
            {
                const auto restore_status = resources.restore_native_batch(records);
                return restore_status == NA_STATUS_OK ? NA_STATUS_RESOURCE_EXHAUSTED : restore_status;
            }
            request->bytes = std::move(req_bytes);
            request->resources = std::move(records);
            request->schedule_state.store(dispatch_request_state::queued, std::memory_order_release);
            kernel_dispatcher->enqueue(request);
            request->release();
            record_ipc_submission(current_thread, request_bytes_len, true);
        }
    }

    // Direct wait on invocation_state::wait_queue() — bypasses epoll & invocation_object!
    while ((state->signals() & NA_SIGNAL_COMPLETED) == 0)
    {
        const auto wait_res = state->wait_queue().do_wait_result(
            [&]() -> bool { return (state->signals() & NA_SIGNAL_COMPLETED) != 0; }, nullptr, nullptr, nullptr, false,
            nullptr, task::block_reason::ipc_reply);
        if (wait_res == task::wait_result::interrupted || wait_res == task::wait_result::process_exit)
        {
            state->cancel(is_client ? client_endpoint->state() : nullptr);
            if ((state->signals() & NA_SIGNAL_COMPLETED) == 0)
            {
                state->close_client();
                return NA_STATUS_INTERRUPTED;
            }
            break;
        }
    }

    // Deliver result directly via zero-copy peek.
    na_result_frame_t rframe{};
    rframe.struct_size = sizeof(rframe);
    rframe.bytes = values.response_bytes_ptr;
    rframe.byte_capacity = values.response_byte_capacity;
    rframe.resources = values.response_resources_ptr;
    rframe.resource_capacity = values.response_resource_capacity;

    const byte *resp_ptr = nullptr;
    u64 resp_len = 0;
    capability::transfer_record_list resp_records(memory::KernelAllocatorV);
    status = state->claim_result_peek(rframe, resp_ptr, resp_len, resp_records);
    values.actual_bytes = rframe.actual_bytes;
    values.actual_resources = rframe.actual_resources;
    values.required_bytes = rframe.required_bytes;
    values.required_resources = rframe.required_resources;
    values.execution_outcome = rframe.execution_outcome;
    values.outcome_reason = rframe.outcome_reason;
    values.protocol_error = rframe.protocol_error;
    values.materialized_invocation = NA_HANDLE_INVALID;

    if (status == NA_STATUS_BUFFER_TOO_SMALL)
    {
        if ((values.flags & NA_INVOKE_CALL_FLAG_MATERIALIZE_ON_SMALL) != 0)
        {
            auto inv_obj = handle_t<invocation_object>::make(state);
            if (inv_obj)
            {
                const na_handle_t h = resources.install_native(std::move(inv_obj), invocation_metadata);
                if (h != NA_HANDLE_INVALID)
                    values.materialized_invocation = h;
            }
        }
        else
        {
            state->close_client();
        }
        write_frame(frame, values);
        return NA_STATUS_BUFFER_TOO_SMALL;
    }
    if (status != NA_STATUS_OK)
    {
        state->close_client();
        write_frame(frame, values);
        return status;
    }

    freelibcxx::vector<na_handle_t> reserved(memory::KernelAllocatorV);
    status = resp_records.empty() ? NA_STATUS_OK : resources.reserve_native(reserved, resp_records.size());
    if (status == NA_STATUS_OK && values.execution_outcome == NA_EXECUTION_NONE && !values.protocol_error &&
        !state->may_deliver(*task::current_process()))
    {
        resources.rollback_native(reserved);
        state->commit_result();
        return NA_STATUS_OBJECT_REVOKED;
    }
    if (status == NA_STATUS_OK && resp_len != 0)
    {
        status = naos::usercopy::copy_to(values.response_bytes_ptr, resp_ptr, resp_len);
        if (status == NA_STATUS_OK)
            state->record_result_delivery(resp_len, 0);
    }
    if (status == NA_STATUS_OK && !resp_records.empty())
        status = naos::usercopy::copy_to(values.response_resources_ptr, reserved.data(),
                                         resp_records.size() * sizeof(na_handle_t));
    values.actual_bytes = resp_len;
    values.actual_resources = resp_records.size();
    values.required_bytes = 0;
    values.required_resources = 0;
    if (status == NA_STATUS_OK)
        status = write_frame(frame, values);
    if (status != NA_STATUS_OK)
    {
        resources.rollback_native(reserved);
        state->restore_result_peek(std::move(resp_records));
        state->close_client();
        return status;
    }
    for (u64 i = 0; i < resp_records.size(); ++i)
    {
        status = resources.activate_native(reserved[i], std::move(resp_records[i].resource));
        if (status != NA_STATUS_OK)
            break;
    }
    if (status != NA_STATUS_OK)
    {
        for (auto handle : reserved)
            resources.close_native(handle);
        resources.rollback_native(reserved);
        state->restore_result_peek(std::move(resp_records));
        state->close_client();
        return status;
    }
    status = state->commit_result();
    if (status != NA_STATUS_OK)
    {
        for (auto handle : reserved)
            resources.close_native(handle);
        return status;
    }
    state->record_result_delivery(0, resp_records.size());
    return NA_STATUS_OK;
}

na_status_t client_take_completed(task::resource_table_t &resources, na_handle_t client_handle,
                                  na_result_frame_t *frame, u64 *correlation_token)
{
    if (!valid_user_output(correlation_token))
        return NA_STATUS_FAULT;
    na_result_frame_t values{};
    auto status = copy_frame(values, frame);
    if (status != NA_STATUS_OK)
        return status;
    if (!valid_frame_size(values.struct_size, sizeof(values)) || values.flags != 0)
        return NA_STATUS_INVALID_ARGUMENT;
    if (values.byte_capacity > max_kernel_payload || values.resource_capacity > NA_CHANNEL_MAX_RESOURCES)
        return NA_STATUS_INVALID_ARGUMENT;

    capability::entry target;
    if (!resources.lookup_native(client_handle, target) || !target.object)
        return NA_STATUS_INVALID_HANDLE;
    protocol_endpoint *client_endpoint = nullptr;
    if (!endpoint_is_client(target, client_endpoint) || client_endpoint->state() == nullptr)
        return NA_STATUS_WRONG_BINDING;

    protocol_state::completed_entry entry;
    if (!client_endpoint->state()->pop_completed(entry))
        return NA_STATUS_WOULD_BLOCK;

    const byte *bytes_ptr = nullptr;
    u64 byte_count = 0;
    capability::transfer_record_list records(memory::KernelAllocatorV);
    status = entry.state->claim_result_peek(values, bytes_ptr, byte_count, records);
    if (status != NA_STATUS_OK)
    {
        if (status == NA_STATUS_BUFFER_TOO_SMALL)
            client_endpoint->state()->push_completed_front(std::move(entry));
        write_frame(frame, values);
        return status;
    }
    if (!naos::usercopy::valid_output_range(values.bytes, values.byte_capacity) ||
        !naos::usercopy::valid_output_range(values.resources, values.resource_capacity * sizeof(na_handle_t)))
    {
        entry.state->restore_result_peek(std::move(records));
        client_endpoint->state()->push_completed_front(std::move(entry));
        return NA_STATUS_FAULT;
    }

    freelibcxx::vector<na_handle_t> reserved(memory::KernelAllocatorV);
    status = records.empty() ? NA_STATUS_OK : resources.reserve_native(reserved, records.size());
    if (status == NA_STATUS_OK && byte_count != 0)
    {
        status = naos::usercopy::copy_to(values.bytes, bytes_ptr, byte_count);
        if (status == NA_STATUS_OK)
            entry.state->record_result_delivery(byte_count, 0);
    }
    if (status == NA_STATUS_OK && !records.empty())
        status = naos::usercopy::copy_to(values.resources, reserved.data(), records.size() * sizeof(na_handle_t));
    values.actual_bytes = byte_count;
    values.actual_resources = records.size();
    values.required_bytes = 0;
    values.required_resources = 0;
    if (status == NA_STATUS_OK)
        status = write_frame(frame, values);
    if (status == NA_STATUS_OK)
        status = naos::usercopy::copy_to(reinterpret_cast<u64>(correlation_token), &entry.token, sizeof(entry.token));
    if (status != NA_STATUS_OK)
    {
        resources.rollback_native(reserved);
        entry.state->restore_result_peek(std::move(records));
        client_endpoint->state()->push_completed_front(std::move(entry));
        return status;
    }
    for (u64 i = 0; i < records.size(); ++i)
    {
        status = resources.activate_native(reserved[i], std::move(records[i].resource));
        if (status != NA_STATUS_OK)
            break;
    }
    if (status != NA_STATUS_OK)
    {
        for (auto handle : reserved)
            resources.close_native(handle);
        resources.rollback_native(reserved);
        entry.state->restore_result_peek(std::move(records));
        client_endpoint->state()->push_completed_front(std::move(entry));
        return status;
    }
    status = entry.state->commit_result();
    if (status != NA_STATUS_OK)
    {
        for (auto handle : reserved)
            resources.close_native(handle);
        return status;
    }
    entry.state->record_result_delivery(0, records.size());
    return NA_STATUS_OK;
}

na_status_t client_cancel_token(task::resource_table_t &resources, na_handle_t client_handle, u64 correlation_token)
{
    capability::entry target;
    if (!resources.lookup_native(client_handle, target) || !target.object)
        return NA_STATUS_INVALID_HANDLE;
    protocol_endpoint *client_endpoint = nullptr;
    if (!endpoint_is_client(target, client_endpoint) || client_endpoint->state() == nullptr)
        return NA_STATUS_WRONG_BINDING;
    return client_endpoint->state()->cancel_routed_token(correlation_token) ? NA_STATUS_OK : NA_STATUS_ALREADY_CONSUMED;
}

} // namespace naos::ipc
