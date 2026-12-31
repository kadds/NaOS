#include "kernel/arch/klib.hpp"
#include "kernel/cpu.hpp"
#include "kernel/ipc/invocation.hpp"
#include "kernel/mm/memory.hpp"
#include "kernel/mm/new.hpp"
#include "kernel/scheduler.hpp"
#include "kernel/task.hpp"
#include "kernel/timer.hpp"
#include "kernel/ucontext.hpp"
#include <atomic>
#include <limits>

namespace naos::ipc
{
namespace
{
constexpr u64 no_deadline = 0;

struct deadline_watch
{
    handle_t<invocation_state> state;

    explicit deadline_watch(const handle_t<invocation_state> &state)
        : state(state)
    {
    }

    void invoke(timeclock::microsecond_t) noexcept
    {
        if (state)
        {
            state->expire_deadline();
            state->deadline_fired();
        }
        state.reset();
        memory::Delete<>(memory::KernelAllocatorV, this);
    }
};

u64 calculate_deadline(u64 budget)
{
    if (budget == 0)
        return no_deadline;
    const u64 now = timer::get_high_resolution_time();
    if (budget > std::numeric_limits<u64>::max() - now)
        return std::numeric_limits<u64>::max();
    return now + budget;
}

} // namespace

namespace
{
std::atomic<naos_ipc_domain_t *> invocation_core_domain{nullptr};
core_lock invocation_core_domain_lock;

void *invocation_control_allocate(void *, std::size_t size, std::size_t alignment)
{
    return memory::KernelAllocatorV->allocate(size, alignment);
}

void invocation_control_deallocate(void *, void *pointer, std::size_t, std::size_t)
{
    if (pointer != nullptr)
        memory::KernelAllocatorV->deallocate(pointer);
}

void *invocation_payload_allocate(void *, std::size_t size, std::size_t alignment)
{
    return memory::KernelAllocatorV->allocate(size, alignment);
}

void invocation_payload_deallocate(void *, void *pointer, std::size_t, std::size_t)
{
    if (pointer != nullptr)
        memory::KernelAllocatorV->deallocate(pointer);
}

std::uint64_t invocation_clock_now(void *) { return timer::get_high_resolution_time(); }

naos_ipc_allocator_t invocation_control_allocator{nullptr, invocation_control_allocate, invocation_control_deallocate};
naos_ipc_allocator_t invocation_payload_allocator{nullptr, invocation_payload_allocate, invocation_payload_deallocate};
naos_ipc_lock_t invocation_domain_lock_api{&invocation_core_domain_lock, core_lock_acquire, core_lock_release};

lock::spinlock_t invocation_domain_budget_lock;
u64 invocation_domain_messages = 0;
u64 invocation_domain_bytes = 0;
u64 invocation_domain_resources = 0;

constexpr u64 domain_budget_msg_batch = 32;
constexpr u64 domain_budget_byte_batch = 512 * 1024;
constexpr u64 domain_budget_res_batch = 256;
constexpr u64 domain_budget_msg_high = 64;
constexpr u64 domain_budget_byte_high = 1024 * 1024;
constexpr u64 domain_budget_res_high = 512;

int invocation_domain_budget_reserve(void *, uint64_t messages, uint64_t bytes, uint64_t resources) noexcept
{
    if (cpu::current_is_initialized())
    {
        uctx::UninterruptibleContext icu;
        auto &cache = cpu::current().ipc_budget;
        if (cache.domain_messages >= messages && cache.domain_bytes >= bytes && cache.domain_resources >= resources)
        {
            cache.domain_messages -= messages;
            cache.domain_bytes -= bytes;
            cache.domain_resources -= resources;
            return 1;
        }
        const u64 need_msg = messages > cache.domain_messages ? messages - cache.domain_messages : 0;
        const u64 need_bytes = bytes > cache.domain_bytes ? bytes - cache.domain_bytes : 0;
        const u64 need_res = resources > cache.domain_resources ? resources - cache.domain_resources : 0;

        const u64 want_msg =
            need_msg == 0 ? 0 : (need_msg > domain_budget_msg_batch ? need_msg : domain_budget_msg_batch);
        const u64 want_bytes =
            need_bytes == 0 ? 0 : (need_bytes > domain_budget_byte_batch ? need_bytes : domain_budget_byte_batch);
        const u64 want_res =
            need_res == 0 ? 0 : (need_res > domain_budget_res_batch ? need_res : domain_budget_res_batch);

        u64 got_msg = 0;
        u64 got_bytes = 0;
        u64 got_res = 0;
        {
            uctx::RawSpinLockUninterruptibleContext guard(invocation_domain_budget_lock);
            const u64 avail_msg = NA_CHANNEL_GLOBAL_MAX_MESSAGES - invocation_domain_messages;
            const u64 avail_bytes = NA_CHANNEL_GLOBAL_MAX_BYTES - invocation_domain_bytes;
            const u64 avail_res = NA_CHANNEL_GLOBAL_MAX_RESOURCES - invocation_domain_resources;
            if (avail_msg >= need_msg && avail_bytes >= need_bytes && avail_res >= need_res)
            {
                got_msg = avail_msg < want_msg ? avail_msg : want_msg;
                got_bytes = avail_bytes < want_bytes ? avail_bytes : want_bytes;
                got_res = avail_res < want_res ? avail_res : want_res;
                invocation_domain_messages += got_msg;
                invocation_domain_bytes += got_bytes;
                invocation_domain_resources += got_res;
            }
        }
        if (got_msg < need_msg || got_bytes < need_bytes || got_res < need_res)
            return 0;
        cache.domain_messages = cache.domain_messages + got_msg - messages;
        cache.domain_bytes = cache.domain_bytes + got_bytes - bytes;
        cache.domain_resources = cache.domain_resources + got_res - resources;
        return 1;
    }

    uctx::RawSpinLockUninterruptibleContext guard(invocation_domain_budget_lock);
    if (messages > NA_CHANNEL_GLOBAL_MAX_MESSAGES - invocation_domain_messages ||
        bytes > NA_CHANNEL_GLOBAL_MAX_BYTES - invocation_domain_bytes ||
        resources > NA_CHANNEL_GLOBAL_MAX_RESOURCES - invocation_domain_resources)
        return 0;
    invocation_domain_messages += messages;
    invocation_domain_bytes += bytes;
    invocation_domain_resources += resources;
    return 1;
}

void invocation_domain_budget_release(void *, uint64_t messages, uint64_t bytes, uint64_t resources) noexcept
{
    if (cpu::current_is_initialized())
    {
        uctx::UninterruptibleContext icu;
        auto &cache = cpu::current().ipc_budget;
        cache.domain_messages += messages;
        cache.domain_bytes += bytes;
        cache.domain_resources += resources;
        if (cache.domain_messages <= domain_budget_msg_high && cache.domain_bytes <= domain_budget_byte_high &&
            cache.domain_resources <= domain_budget_res_high)
            return;
        const u64 ret_msg =
            cache.domain_messages > domain_budget_msg_batch ? cache.domain_messages - domain_budget_msg_batch : 0;
        const u64 ret_bytes =
            cache.domain_bytes > domain_budget_byte_batch ? cache.domain_bytes - domain_budget_byte_batch : 0;
        const u64 ret_res =
            cache.domain_resources > domain_budget_res_batch ? cache.domain_resources - domain_budget_res_batch : 0;
        cache.domain_messages -= ret_msg;
        cache.domain_bytes -= ret_bytes;
        cache.domain_resources -= ret_res;
        if (ret_msg != 0 || ret_bytes != 0 || ret_res != 0)
        {
            uctx::RawSpinLockUninterruptibleContext guard(invocation_domain_budget_lock);
            invocation_domain_messages -= ret_msg;
            invocation_domain_bytes -= ret_bytes;
            invocation_domain_resources -= ret_res;
        }
        return;
    }

    uctx::RawSpinLockUninterruptibleContext guard(invocation_domain_budget_lock);
    invocation_domain_messages -= messages;
    invocation_domain_bytes -= bytes;
    invocation_domain_resources -= resources;
}

naos_ipc_budget_hooks_t invocation_domain_budget_hooks{nullptr, invocation_domain_budget_reserve,
                                                       invocation_domain_budget_release};

naos_ipc_domain_t *get_invocation_core_domain()
{
    auto *domain = invocation_core_domain.load(std::memory_order_acquire);
    if (domain != nullptr)
        return domain;

    naos_ipc_domain_config_t config{};
    config.memory = &invocation_control_allocator;
    config.synchronization = &invocation_domain_lock_api;
    config.max_messages = NA_CHANNEL_GLOBAL_MAX_MESSAGES;
    config.max_bytes = NA_CHANNEL_GLOBAL_MAX_BYTES;
    config.max_resources = NA_CHANNEL_GLOBAL_MAX_RESOURCES;
    auto *candidate = naos_ipc_domain_create(&config);
    if (candidate == nullptr)
        return nullptr;
    naos_ipc_domain_set_budget_hooks(candidate, &invocation_domain_budget_hooks);
    domain = nullptr;
    if (invocation_core_domain.compare_exchange_strong(domain, candidate, std::memory_order_release,
                                                       std::memory_order_acquire))
        return candidate;
    naos_ipc_domain_destroy(candidate);
    return domain;
}

void kernel_invocation_notify(void *context) noexcept
{
    static_cast<invocation_state *>(context)->notify_core_waiters();
}

void kernel_invocation_wake_execution(void *context) noexcept
{
    static_cast<invocation_state *>(context)->wake_core_execution();
}

int kernel_invocation_remove_queued(void *context) noexcept
{
    return static_cast<invocation_state *>(context)->remove_queued_from_core() ? 1 : 0;
}

struct invocation_resource_holder
{
    capability::transferred_resource resource;
};

void release_invocation_resource(void *, void *value) noexcept
{
    auto *holder = static_cast<invocation_resource_holder *>(value);
    if (holder != nullptr)
        memory::Delete<>(memory::KernelAllocatorV, holder);
}

void clear_invocation_resource(naos_ipc_resource_t &resource)
{
    resource.context = nullptr;
    resource.value = nullptr;
    resource.release = nullptr;
}

bool make_invocation_resource_batch(capability::transfer_record_list &records,
                                    freelibcxx::vector<naos_ipc_resource_t> &resources)
{
    resources.ensure(records.size());
    if (records.size() != 0 && resources.data() == nullptr)
        return false;
    for (u64 index = 0; index < records.size(); index++)
    {
        if (!records[index].resource.valid())
        {
            resources.push_back(naos_ipc_resource_t{});
            continue;
        }
        auto *holder = memory::New<invocation_resource_holder>(memory::KernelAllocatorV);
        if (holder == nullptr)
        {
            for (u64 previous_index = 0; previous_index < resources.size(); previous_index++)
            {
                auto *previous = static_cast<invocation_resource_holder *>(resources[previous_index].value);
                if (previous == nullptr)
                    continue;
                clear_invocation_resource(resources[previous_index]);
                records[previous_index].resource = std::move(previous->resource);
                memory::Delete<>(memory::KernelAllocatorV, previous);
            }
            return false;
        }
        holder->resource = std::move(records[index].resource);
        resources.push_back(naos_ipc_resource_t{nullptr, holder, release_invocation_resource});
    }
    return true;
}

void restore_invocation_resource_batch(capability::transfer_record_list &records,
                                       freelibcxx::vector<naos_ipc_resource_t> &resources)
{
    for (u64 index = 0; index < resources.size(); index++)
    {
        auto *holder = static_cast<invocation_resource_holder *>(resources[index].value);
        if (holder == nullptr)
            continue;
        clear_invocation_resource(resources[index]);
        records[index].resource = std::move(holder->resource);
        memory::Delete<>(memory::KernelAllocatorV, holder);
    }
}

} // namespace

invocation_state::invocation_state(u64 method_id, u64 operation_budget, u64 max_response_bytes,
                                   u64 max_response_resources)
    : lock_()
    , wait_queue_()
    , execution_wait_queue_(nullptr)
    , queue_owner_(nullptr)
    , core_lock_()
    , core_lock_api_{&core_lock_, core_lock_acquire, core_lock_release}
    , core_notifier_api_{this, kernel_invocation_notify}
    , core_clock_api_{nullptr, invocation_clock_now}
    , core_callbacks_{this, kernel_invocation_remove_queued, kernel_invocation_wake_execution}
    , core_(nullptr)
{
    auto *domain = get_invocation_core_domain();
    if (domain == nullptr)
        return;
    naos_ipc_invocation_config_t config{};
    config.owner_domain = domain;
    config.control_memory = &invocation_control_allocator;
    config.payload_memory = &invocation_payload_allocator;
    config.synchronization = &core_lock_api_;
    config.notifier = &core_notifier_api_;
    config.clock = &core_clock_api_;
    config.callbacks = &core_callbacks_;
    config.method_id = method_id;
    config.operation_deadline = calculate_deadline(operation_budget);
    config.max_response_bytes = max_response_bytes;
    config.max_response_resources = max_response_resources;
    if (naos_ipc_invocation_storage_size() <= sizeof(core_storage_) &&
        naos_ipc_invocation_storage_alignment() <= alignof(decltype(core_storage_)))
    {
        core_ = naos_ipc_invocation_init_in_place(core_storage_, sizeof(core_storage_), &config);
        core_in_place_ = (core_ != nullptr);
    }
    else
    {
        core_ = naos_ipc_invocation_create(&config);
        core_in_place_ = false;
    }
}

invocation_state::~invocation_state()
{
    if (core_ != nullptr)
    {
        if (core_in_place_)
            naos_ipc_invocation_deinit_in_place(core_);
        else
            naos_ipc_invocation_destroy(core_);
    }
    core_ = nullptr;
}

invocation_request *invocation_request::create(freelibcxx::Allocator *allocator, handle_t<invocation_state> state,
                                               u64 method_id, u64 operation_deadline, process_id caller_pid,
                                               u32 caller_cpu, u32 caller_euid, u32 caller_egid, u32 caller_ruid,
                                               u32 caller_rgid, u64 caller_cred_generation)
{
    void *mem = nullptr;
#ifndef NAOS_KASAN_SHADOW
    if (cpu::current_is_initialized())
    {
        uctx::UninterruptibleContext icu;
        auto &cache = cpu::current().ipc_budget;
        if (cache.invocation_request_freelist != nullptr)
        {
            mem = cache.invocation_request_freelist;
            cache.invocation_request_freelist = *reinterpret_cast<void **>(mem);
            cache.invocation_request_freelist_count--;
        }
    }
#endif
    if (mem == nullptr)
        mem = memory::KernelAllocatorV->allocate(sizeof(invocation_request), alignof(invocation_request));
    if (mem == nullptr)
        return nullptr;
    return ::new (mem)
        invocation_request(allocator, std::move(state), method_id, operation_deadline, caller_pid, caller_cpu,
                           caller_euid, caller_egid, caller_ruid, caller_rgid, caller_cred_generation);
}

void invocation_request::destroy(invocation_request *request)
{
    if (request == nullptr)
        return;
    request->~invocation_request();
#ifndef NAOS_KASAN_SHADOW
    if (cpu::current_is_initialized())
    {
        uctx::UninterruptibleContext icu;
        auto &cache = cpu::current().ipc_budget;
        if (cache.invocation_request_freelist_count < 32)
        {
            *reinterpret_cast<void **>(request) = cache.invocation_request_freelist;
            cache.invocation_request_freelist = request;
            cache.invocation_request_freelist_count++;
            return;
        }
    }
#endif
    memory::KernelAllocatorV->deallocate(request);
}

void invocation_state::deadline_fired()
{
    uctx::RawSpinLockUninterruptibleContext guard(lock_);
    deadline_watcher_ = timer::invalid_watcher_id;
    deadline_watch_ = nullptr;
}

void invocation_state::disarm_deadline()
{
    timer::watcher_id watcher = timer::invalid_watcher_id;
    void *watch = nullptr;
    {
        uctx::RawSpinLockUninterruptibleContext guard(lock_);
        watcher = deadline_watcher_;
        watch = deadline_watch_;
        deadline_watcher_ = timer::invalid_watcher_id;
        deadline_watch_ = nullptr;
    }

    if (watcher != timer::invalid_watcher_id && timer::cancel(watcher))
        memory::Delete<>(memory::KernelAllocatorV, reinterpret_cast<deadline_watch *>(watch));
}

na_signal_t invocation_state::signals() const { return core_ == nullptr ? 0 : naos_ipc_invocation_signals(core_); }

u64 invocation_state::method_id() const { return core_ == nullptr ? 0 : naos_ipc_invocation_method_id(core_); }

u64 invocation_state::operation_deadline() const
{
    return core_ == nullptr ? 0 : naos_ipc_invocation_operation_deadline(core_);
}

bool invocation_state::begin_receive() { return core_ != nullptr && naos_ipc_invocation_begin_receive(core_) != 0; }

void invocation_state::rollback_receive()
{
    if (core_ != nullptr)
        naos_ipc_invocation_rollback_receive(core_);
}

bool invocation_state::finish_dispatch() { return core_ != nullptr && naos_ipc_invocation_finish_dispatch(core_) != 0; }

void invocation_state::set_queue_owner(const handle_t<protocol_state> &owner)
{
    uctx::RawSpinLockUninterruptibleContext guard(lock_);
    if (core_ != nullptr && naos_ipc_invocation_signals(core_) == 0)
    {
        queue_owner_ = owner;
        protocol_admission_pending_ = true;
    }
}

void invocation_state::mark_protocol_admitted()
{
    bool record_pending = false;
    bool reply = false;
    bool timed_out = false;
    u64 bytes = 0;
    u64 capabilities = 0;
    {
        uctx::RawSpinLockUninterruptibleContext guard(lock_);
        if (!protocol_admission_pending_)
            return;
        protocol_admitted_ = true;
        metrics_owner_ = queue_owner_;
        record_pending = pending_final_metrics_;
        reply = pending_final_reply_;
        timed_out = pending_final_timed_out_;
        bytes = pending_final_bytes_;
        capabilities = pending_final_capabilities_;
        pending_final_metrics_ = false;
    }
    if (record_pending)
        record_final_metrics(reply, timed_out, bytes, capabilities);
}

void invocation_state::record_final_metrics(bool reply, bool timed_out, u64 bytes, u64 capabilities)
{
    handle_t<protocol_state> owner;
    {
        uctx::RawSpinLockUninterruptibleContext guard(lock_);
        if (protocol_admission_pending_ && !protocol_admitted_)
        {
            pending_final_metrics_ = true;
            pending_final_reply_ = reply;
            pending_final_timed_out_ = timed_out;
            pending_final_bytes_ = bytes;
            pending_final_capabilities_ = capabilities;
            return;
        }
        owner = metrics_owner_;
    }
    bool expected = false;
    if (!final_metrics_recorded_.compare_exchange_strong(expected, true, std::memory_order_acq_rel,
                                                         std::memory_order_relaxed))
        return;
    if (owner)
    {
        if (reply)
        {
            owner->record_reply(bytes);
            if (owner->histograms_enabled())
            {
                const u64 started_at_ns = metrics_started_at_ns_.exchange(0, std::memory_order_relaxed);
                if (started_at_ns != 0)
                {
                    const u64 finished_at_ns = latency_histogram_clock_if_enabled(
                        owner->histograms_enabled(), [] { return timer::get_high_resolution_time_ns(); });
                    if (finished_at_ns >= started_at_ns && finished_at_ns != 0)
                        owner->record_histogram(NA_IPC_HISTOGRAM_ROUND_TRIP, finished_at_ns - started_at_ns);
                }
            }
        }
        else
            owner->record_failure(timed_out);
    }
    if (cpu::current_is_initialized())
    {
        auto &metrics = cpu::current().edit_metrics();
        if (reply)
        {
            metrics.ipc_replies.fetch_add(1, std::memory_order_relaxed);
            metrics.ipc_bytes_copied.fetch_add(bytes, std::memory_order_relaxed);
            metrics.ipc_capabilities_transferred.fetch_add(capabilities, std::memory_order_relaxed);
        }
        else if (timed_out)
            metrics.ipc_timeouts.fetch_add(1, std::memory_order_relaxed);
        else
            metrics.ipc_failures.fetch_add(1, std::memory_order_relaxed);
    }
}

void invocation_state::record_result_delivery(u64 bytes, u64 capabilities)
{
    handle_t<protocol_state> owner;
    {
        uctx::RawSpinLockUninterruptibleContext guard(lock_);
        owner = metrics_owner_;
    }
    if (owner)
    {
        owner->note_bytes_copied(bytes);
        owner->record_capability_transfer(capabilities);
    }
    else if (cpu::current_is_initialized())
    {
        auto &metrics = cpu::current().edit_metrics();
        metrics.ipc_bytes_copied.fetch_add(bytes, std::memory_order_relaxed);
        metrics.ipc_capabilities_transferred.fetch_add(capabilities, std::memory_order_relaxed);
    }
}

void invocation_state::bind_self_control(handle_control *control)
{
    uctx::RawSpinLockUninterruptibleContext guard(lock_);
    self_control_ = control;
}

handle_t<invocation_state> invocation_state::retain_self()
{
    uctx::RawSpinLockUninterruptibleContext guard(lock_);
    return handle_t<invocation_state>(self_control_);
}

bool invocation_state::set_deferred_cancel(void *context, u64 token, deferred_cancel_callback callback,
                                           const khandle &owner, deferred_context_lifetime_callback retain_context,
                                           deferred_context_lifetime_callback release_context)
{
    uctx::RawSpinLockUninterruptibleContext guard(lock_);
    if (core_ == nullptr || (naos_ipc_invocation_signals(core_) & NA_SIGNAL_COMPLETED) != 0 ||
        naos_ipc_invocation_execution_interrupted(core_) != 0 ||
        ((retain_context == nullptr) != (release_context == nullptr)))
        return false;
    if (retain_context != nullptr)
        retain_context(context);
    deferred_cancel_context_ = context;
    deferred_cancel_token_ = token;
    deferred_cancel_callback_ = callback;
    deferred_context_release_ = release_context;
    deferred_cancel_owner_ = owner;
    return true;
}

void invocation_state::clear_deferred_cancel(void *context, u64 token)
{
    khandle retired;
    deferred_context_lifetime_callback release_context = nullptr;
    {
        uctx::RawSpinLockUninterruptibleContext guard(lock_);
        if (deferred_cancel_context_ == context && deferred_cancel_token_ == token)
        {
            deferred_cancel_context_ = nullptr;
            deferred_cancel_token_ = 0;
            deferred_cancel_callback_ = nullptr;
            release_context = deferred_context_release_;
            deferred_context_release_ = nullptr;
            retired = std::move(deferred_cancel_owner_);
        }
    }
    if (release_context != nullptr)
        release_context(context);
}

void invocation_state::cancel_deferred_watch()
{
    void *context = nullptr;
    u64 token = 0;
    deferred_cancel_callback callback = nullptr;
    deferred_context_lifetime_callback release_context = nullptr;
    khandle owner;
    {
        uctx::RawSpinLockUninterruptibleContext guard(lock_);
        context = deferred_cancel_context_;
        token = deferred_cancel_token_;
        callback = deferred_cancel_callback_;
        deferred_cancel_context_ = nullptr;
        deferred_cancel_token_ = 0;
        deferred_cancel_callback_ = nullptr;
        release_context = deferred_context_release_;
        deferred_context_release_ = nullptr;
        owner = std::move(deferred_cancel_owner_);
    }
    if (callback != nullptr)
        callback(context, token);
    if (release_context != nullptr)
        release_context(context);
}

void invocation_state::clear_queue_owner()
{
    uctx::RawSpinLockUninterruptibleContext guard(lock_);
    queue_owner_.reset();
}

bool invocation_state::cancellation_requested() const
{
    return core_ != nullptr && naos_ipc_invocation_cancellation_requested(core_) != 0;
}

bool invocation_state::execution_interrupted() const
{
    return core_ != nullptr && naos_ipc_invocation_execution_interrupted(core_) != 0;
}

void invocation_state::mark_dispatch_deferred()
{
    uctx::RawSpinLockUninterruptibleContext guard(lock_);
    dispatch_deferred_ = true;
}

void invocation_state::clear_dispatch_deferred()
{
    uctx::RawSpinLockUninterruptibleContext guard(lock_);
    dispatch_deferred_ = false;
}

bool invocation_state::dispatch_deferred() const
{
    uctx::RawSpinLockUninterruptibleContext guard(lock_);
    return dispatch_deferred_;
}

void invocation_state::set_execution_wait_queue(task::wait_queue_t *queue)
{
    uctx::RawSpinLockUninterruptibleContext guard(lock_);
    execution_wait_queue_ = queue;
}

void invocation_state::clear_execution_wait_queue(task::wait_queue_t *queue)
{
    uctx::RawSpinLockUninterruptibleContext guard(lock_);
    if (execution_wait_queue_ == queue)
        execution_wait_queue_ = nullptr;
}

void invocation_state::mark_dispatched()
{
    if (core_ != nullptr)
        naos_ipc_invocation_mark_dispatched(core_);
}

bool invocation_state::remove_queued_from_core()
{
    handle_t<protocol_state> owner;
    {
        uctx::RawSpinLockUninterruptibleContext guard(lock_);
        owner = queue_owner_;
    }
    if (!owner)
        return false;
    auto *request = owner->remove_queued(this);
    if (request == nullptr)
        return false;
    clear_queue_owner();
    invocation_request::destroy(request);
    return true;
}

void invocation_state::set_completion_route(handle_t<protocol_state> target, u64 token)
{
    uctx::RawSpinLockUninterruptibleContext guard(lock_);
    completion_target_ = std::move(target);
    completion_token_ = token;
}

void invocation_state::notify_core_waiters()
{
    handle_t<protocol_state> target;
    u64 token = 0;
    if ((signals() & NA_SIGNAL_COMPLETED) != 0)
    {
        uctx::RawSpinLockUninterruptibleContext guard(lock_);
        if (completion_target_ && !completion_enqueued_.exchange(true, std::memory_order_acq_rel))
        {
            target = std::move(completion_target_);
            token = completion_token_;
        }
    }
    if (target)
    {
        auto self = retain_self();
        if (self)
            target->enqueue_completed(std::move(self), token);
    }
    wait_queue_.do_wake_up();
    notify_readiness();
}

void invocation_state::notify_readiness()
{
    // Keep the state lock while dereferencing both registrations.  Their
    // destructors clear the same slots under this lock, so a copied pointer
    // used after unlock would be a use-after-free window.
    uctx::RawSpinLockUninterruptibleContext guard(lock_);
    if (invocation_object_ != nullptr)
        invocation_object_->notify_readiness();
    if (responder_object_ != nullptr)
        responder_object_->notify_readiness();
}

void invocation_state::invocation_object_created(invocation_object *object)
{
    uctx::RawSpinLockUninterruptibleContext guard(lock_);
    invocation_object_ = object;
}

void invocation_state::invocation_object_destroyed(invocation_object *object)
{
    uctx::RawSpinLockUninterruptibleContext guard(lock_);
    if (invocation_object_ == object)
        invocation_object_ = nullptr;
}

void invocation_state::responder_object_created(responder_object *object)
{
    uctx::RawSpinLockUninterruptibleContext guard(lock_);
    responder_object_ = object;
}

void invocation_state::responder_object_destroyed(responder_object *object)
{
    uctx::RawSpinLockUninterruptibleContext guard(lock_);
    if (responder_object_ == object)
        responder_object_ = nullptr;
}

void invocation_state::wake_core_execution()
{
    task::wait_queue_t *queue = nullptr;
    {
        uctx::RawSpinLockUninterruptibleContext guard(lock_);
        queue = execution_wait_queue_;
    }
    if (queue != nullptr)
        queue->do_wake_up();
}

bool invocation_state::cancel(protocol_state *queue_owner)
{
    (void)queue_owner;
    const bool canceled = core_ != nullptr && naos_ipc_invocation_cancel(core_) != 0;
    if (canceled && (signals() & NA_SIGNAL_COMPLETED) != 0)
        record_final_metrics(false, false, 0, 0);
    if (canceled)
        cancel_deferred_watch();
    if (canceled && (signals() & NA_SIGNAL_COMPLETED) != 0)
        disarm_deadline();
    return canceled;
}

na_status_t invocation_state::arm_deadline(const handle_t<invocation_state> &self)
{
    if (operation_deadline() == no_deadline)
        return NA_STATUS_OK;
    auto *watch = memory::New<deadline_watch>(memory::KernelAllocatorV, self);
    if (watch == nullptr)
        return NA_STATUS_RESOURCE_EXHAUSTED;
    uctx::UninterruptibleContext guard;
    const auto watcher =
        timer::schedule_at(operation_deadline(), timer::timer_handler::bind<&deadline_watch::invoke>(*watch));
    if (watcher == timer::invalid_watcher_id)
    {
        memory::Delete<>(memory::KernelAllocatorV, watch);
        expire_deadline();
    }
    else
    {
        uctx::RawSpinLockUninterruptibleContext state_guard(lock_);
        deadline_watcher_ = watcher;
        deadline_watch_ = watch;
    }
    return NA_STATUS_OK;
}

void invocation_state::expire_deadline()
{
    if (core_ != nullptr)
        naos_ipc_invocation_expire_if_due(core_);
    if ((signals() & NA_SIGNAL_COMPLETED) != 0)
        record_final_metrics(false, true, 0, 0);
    if ((signals() & NA_SIGNAL_COMPLETED) != 0)
        cancel_deferred_watch();
}

void invocation_state::close_client()
{
    if (core_ != nullptr)
        naos_ipc_invocation_close_client(core_);
    cancel_deferred_watch();
    if ((signals() & NA_SIGNAL_COMPLETED) != 0)
        disarm_deadline();
}

void invocation_state::abandon_responder()
{
    const bool completed = core_ != nullptr && naos_ipc_invocation_abandon_responder(core_) != 0;
    if (completed)
        record_final_metrics(false, false, 0, 0);
    if ((signals() & NA_SIGNAL_COMPLETED) != 0)
    {
        disarm_deadline();
    }
}

bool invocation_state::consume_responder()
{
    return core_ != nullptr && naos_ipc_invocation_consume_responder(core_) != 0;
}

bool invocation_state::reserve_result_budget()
{
    return core_ != nullptr && naos_ipc_invocation_reserve_result_budget(core_) != 0;
}

std::uint8_t *invocation_state::allocate_reply_payload(u64 size)
{
    if (size == 0)
        return nullptr;
    return static_cast<std::uint8_t *>(invocation_payload_allocate(nullptr, size, alignof(std::uint8_t)));
}

void invocation_state::free_reply_payload(std::uint8_t *ptr, u64 size)
{
    if (ptr != nullptr)
        invocation_payload_deallocate(nullptr, ptr, size, alignof(std::uint8_t));
}

bool invocation_state::complete_reply_span(const byte *data, u64 size, capability::transfer_record_list &resources,
                                           i64 protocol_error, task::resource_table_t *source_resources)
{
    if (core_ == nullptr || !response_within_limits(size, resources.size()))
        return false;
    freelibcxx::vector<naos_ipc_resource_t> native_resources(memory::KernelAllocatorV);
    if (!make_invocation_resource_batch(resources, native_resources))
        return false;
    const int completed =
        naos_ipc_invocation_complete_reply(core_, reinterpret_cast<const std::uint8_t *>(data), size,
                                           native_resources.data(), native_resources.size(), protocol_error);
    if (completed == 0)
    {
        restore_invocation_resource_batch(resources, native_resources);
        return false;
    }
    if (source_resources != nullptr)
        source_resources->commit_native_batch(resources);
    resources.clear();
    record_final_metrics(true, false, size, 0);
    disarm_deadline();
    return true;
}

bool invocation_state::complete_reply_adopt(std::uint8_t *owned_bytes, u64 size,
                                            capability::transfer_record_list &resources, i64 protocol_error,
                                            task::resource_table_t *source_resources)
{
    if (core_ == nullptr || !response_within_limits(size, resources.size()))
        return false;
    freelibcxx::vector<naos_ipc_resource_t> native_resources(memory::KernelAllocatorV);
    if (!make_invocation_resource_batch(resources, native_resources))
        return false;
    const int completed = naos_ipc_invocation_complete_reply_adopt(core_, owned_bytes, size, native_resources.data(),
                                                                   native_resources.size(), protocol_error);
    if (completed == 0)
    {
        restore_invocation_resource_batch(resources, native_resources);
        return false;
    }
    if (source_resources != nullptr)
        source_resources->commit_native_batch(resources);
    resources.clear();
    record_final_metrics(true, false, size, 0);
    disarm_deadline();
    return true;
}

bool invocation_state::complete_reply(freelibcxx::vector<byte> &bytes, capability::transfer_record_list &resources,
                                      i64 protocol_error, task::resource_table_t *source_resources)
{
    if (!complete_reply_span(bytes.data(), bytes.size(), resources, protocol_error, source_resources))
        return false;
    bytes.clear();
    return true;
}

bool invocation_state::complete_reply(freelibcxx::vector<byte> &&bytes, capability::transfer_record_list &&resources,
                                      i64 protocol_error, task::resource_table_t *source_resources)
{
    return complete_reply(bytes, resources, protocol_error, source_resources);
}

bool invocation_state::complete_failure(na_execution_outcome_t outcome, na_outcome_reason_t reason, i64 protocol_error)
{
    const bool completed =
        core_ != nullptr && naos_ipc_invocation_complete_failure(core_, static_cast<u32>(outcome),
                                                                 static_cast<u32>(reason), protocol_error) != 0;
    if (completed)
    {
        record_final_metrics(false, reason == NA_OUTCOME_REASON_OPERATION_DEADLINE, 0, 0);
        disarm_deadline();
    }
    return completed;
}

bool invocation_state::complete_not_delivered(na_outcome_reason_t reason)
{
    const bool completed =
        core_ != nullptr && naos_ipc_invocation_complete_not_delivered(core_, static_cast<u32>(reason)) != 0;
    if (completed)
    {
        record_final_metrics(false, false, 0, 0);
        disarm_deadline();
    }
    return completed;
}

bool invocation_state::deadline_expired(bool)
{
    if (core_ == nullptr)
        return false;
    naos_ipc_invocation_expire_if_due(core_);
    const auto state_signals = naos_ipc_invocation_signals(core_);
    const bool completed = (state_signals & NA_SIGNAL_COMPLETED) != 0;
    if (completed)
    {
        record_final_metrics(false, true, 0, 0);
        disarm_deadline();
    }
    return completed;
}

bool invocation_state::response_within_limits(u64 bytes, u64 resources) const
{
    return core_ != nullptr && naos_ipc_invocation_response_within_limits(core_, bytes, resources) != 0;
}

na_status_t invocation_state::claim_result(na_result_frame_t &frame, freelibcxx::vector<byte> &bytes,
                                           capability::transfer_record_list &records)
{
    if (core_ == nullptr)
        return NA_STATUS_RESOURCE_EXHAUSTED;
    naos_ipc_invocation_result_info_t info{};
    const auto claim_status = static_cast<na_status_t>(
        naos_ipc_invocation_claim_result(core_, frame.byte_capacity, frame.resource_capacity, &info));
    frame.method_id = info.method_id;
    frame.actual_bytes = info.actual_bytes;
    frame.actual_resources = info.actual_resources;
    frame.required_bytes = info.required_bytes;
    frame.required_resources = info.required_resources;
    frame.execution_outcome = info.execution_outcome;
    frame.outcome_reason = info.outcome_reason;
    frame.protocol_error = info.protocol_error;
    if (claim_status != NA_STATUS_OK)
        return claim_status;

    std::uint8_t *detached_bytes = nullptr;
    std::uint64_t detached_byte_count = 0;
    auto status =
        static_cast<na_status_t>(naos_ipc_invocation_take_result_bytes(core_, &detached_bytes, &detached_byte_count));
    if (status != NA_STATUS_OK)
        return status;
    if (detached_byte_count != 0)
    {
        bytes.resize(detached_byte_count, byte{});
        if (bytes.data() == nullptr)
        {
            naos_ipc_invocation_restore_result(core_, nullptr, 0, nullptr, 0);
            return NA_STATUS_RESOURCE_EXHAUSTED;
        }
        memcpy(bytes.data(), detached_bytes, detached_byte_count);
    }

    freelibcxx::vector<naos_ipc_resource_t> native_resources(memory::KernelAllocatorV);
    native_resources.ensure(info.actual_resources);
    if (info.actual_resources != 0 && native_resources.data() == nullptr)
    {
        naos_ipc_invocation_restore_result(core_, nullptr, 0, nullptr, 0);
        bytes.clear();
        return NA_STATUS_RESOURCE_EXHAUSTED;
    }
    for (u64 index = 0; index < info.actual_resources; index++)
    {
        naos_ipc_resource_t resource{};
        status = static_cast<na_status_t>(naos_ipc_invocation_take_result_resource(core_, index, &resource));
        if (status != NA_STATUS_OK)
        {
            naos_ipc_invocation_restore_result(core_, nullptr, 0, native_resources.data(), native_resources.size());
            bytes.clear();
            return status;
        }
        native_resources.push_back(resource);
    }

    records.ensure(info.actual_resources);
    if (info.actual_resources != 0 && records.data() == nullptr)
    {
        naos_ipc_invocation_restore_result(core_, nullptr, 0, native_resources.data(), native_resources.size());
        bytes.clear();
        return NA_STATUS_RESOURCE_EXHAUSTED;
    }
    for (u64 index = 0; index < info.actual_resources; index++)
    {
        auto *holder = static_cast<invocation_resource_holder *>(native_resources[index].value);
        if (holder == nullptr)
        {
            naos_ipc_invocation_restore_result(core_, nullptr, 0, native_resources.data(), native_resources.size());
            bytes.clear();
            return NA_STATUS_IO_ERROR;
        }
        clear_invocation_resource(native_resources[index]);
        records.push_back(capability::transfer_record(NA_HANDLE_INVALID, false, std::move(holder->resource)));
        memory::Delete<>(memory::KernelAllocatorV, holder);
    }
    return NA_STATUS_OK;
}

na_status_t invocation_state::claim_result_peek(na_result_frame_t &frame, const byte *&bytes_ptr, u64 &byte_count,
                                                capability::transfer_record_list &resources)
{
    bytes_ptr = nullptr;
    byte_count = 0;
    if (core_ == nullptr)
        return NA_STATUS_RESOURCE_EXHAUSTED;
    naos_ipc_invocation_result_info_t info{};
    const auto claim_status = static_cast<na_status_t>(
        naos_ipc_invocation_claim_result(core_, frame.byte_capacity, frame.resource_capacity, &info));
    frame.method_id = info.method_id;
    frame.actual_bytes = info.actual_bytes;
    frame.actual_resources = info.actual_resources;
    frame.required_bytes = info.required_bytes;
    frame.required_resources = info.required_resources;
    frame.execution_outcome = info.execution_outcome;
    frame.outcome_reason = info.outcome_reason;
    frame.protocol_error = info.protocol_error;
    if (claim_status != NA_STATUS_OK)
        return claim_status;

    const std::uint8_t *peeked_bytes = nullptr;
    std::uint64_t peeked_byte_count = 0;
    auto status =
        static_cast<na_status_t>(naos_ipc_invocation_peek_result_bytes(core_, &peeked_bytes, &peeked_byte_count));
    if (status != NA_STATUS_OK)
    {
        naos_ipc_invocation_restore_result(core_, nullptr, 0, nullptr, 0);
        return status;
    }
    bytes_ptr = reinterpret_cast<const byte *>(peeked_bytes);
    byte_count = peeked_byte_count;

    if (info.actual_resources == 0)
        return NA_STATUS_OK;

    freelibcxx::vector<naos_ipc_resource_t> native_resources(memory::KernelAllocatorV);
    native_resources.ensure(info.actual_resources);
    if (native_resources.data() == nullptr)
    {
        naos_ipc_invocation_restore_result(core_, nullptr, 0, nullptr, 0);
        bytes_ptr = nullptr;
        byte_count = 0;
        return NA_STATUS_RESOURCE_EXHAUSTED;
    }
    for (u64 index = 0; index < info.actual_resources; index++)
    {
        naos_ipc_resource_t resource{};
        status = static_cast<na_status_t>(naos_ipc_invocation_take_result_resource(core_, index, &resource));
        if (status != NA_STATUS_OK)
        {
            naos_ipc_invocation_restore_result(core_, nullptr, 0, native_resources.data(), native_resources.size());
            bytes_ptr = nullptr;
            byte_count = 0;
            return status;
        }
        native_resources.push_back(resource);
    }

    resources.ensure(info.actual_resources);
    if (resources.data() == nullptr)
    {
        naos_ipc_invocation_restore_result(core_, nullptr, 0, native_resources.data(), native_resources.size());
        bytes_ptr = nullptr;
        byte_count = 0;
        return NA_STATUS_RESOURCE_EXHAUSTED;
    }
    for (u64 index = 0; index < info.actual_resources; index++)
    {
        auto *holder = static_cast<invocation_resource_holder *>(native_resources[index].value);
        if (holder == nullptr)
        {
            naos_ipc_invocation_restore_result(core_, nullptr, 0, native_resources.data(), native_resources.size());
            bytes_ptr = nullptr;
            byte_count = 0;
            return NA_STATUS_IO_ERROR;
        }
        clear_invocation_resource(native_resources[index]);
        resources.push_back(capability::transfer_record(NA_HANDLE_INVALID, false, std::move(holder->resource)));
        memory::Delete<>(memory::KernelAllocatorV, holder);
    }
    return NA_STATUS_OK;
}

void invocation_state::restore_result_peek(capability::transfer_record_list &&resources)
{
    if (core_ == nullptr)
        return;
    if (resources.empty())
    {
        naos_ipc_invocation_restore_result(core_, nullptr, 0, nullptr, 0);
        return;
    }
    freelibcxx::vector<naos_ipc_resource_t> native_resources(memory::KernelAllocatorV);
    if (!make_invocation_resource_batch(resources, native_resources))
        return;
    const auto status =
        naos_ipc_invocation_restore_result(core_, nullptr, 0, native_resources.data(), native_resources.size());
    if (status != NA_STATUS_OK)
        restore_invocation_resource_batch(resources, native_resources);
    else
        resources.clear();
}

void invocation_state::restore_result(freelibcxx::vector<byte> &&bytes, capability::transfer_record_list &&resources)
{
    if (core_ == nullptr)
        return;
    freelibcxx::vector<naos_ipc_resource_t> native_resources(memory::KernelAllocatorV);
    if (!make_invocation_resource_batch(resources, native_resources))
        return;
    const auto status =
        naos_ipc_invocation_restore_result(core_, nullptr, 0, native_resources.data(), native_resources.size());
    if (status != NA_STATUS_OK)
        restore_invocation_resource_batch(resources, native_resources);
    else
        resources.clear();
    bytes.clear();
}

na_status_t invocation_state::commit_result()
{
    return core_ == nullptr ? NA_STATUS_RESOURCE_EXHAUSTED
                            : static_cast<na_status_t>(naos_ipc_invocation_commit_result(core_));
}

invocation_object::invocation_object(handle_t<invocation_state> state)
    : kobject(type_e::invocation)
    , state_(std::move(state))
{
    if (state_)
        state_->invocation_object_created(this);
}

invocation_object::~invocation_object()
{
    if (state_)
        state_->invocation_object_destroyed(this);
    if (state_)
        state_->close_client();
}

void invocation_object::on_capability_release(capability::location where)
{
    if (where == capability::location::table_root && state_)
        state_->close_client();
}

na_signal_t invocation_object::capability_signals() const { return state_ ? state_->signals() : 0; }

u64 invocation_object::capability_state() const { return state_ ? static_cast<u64>(state_->signals()) : 0; }

responder_object::responder_object(handle_t<invocation_state> state)
    : kobject(type_e::responder)
    , state_(std::move(state))
    , consumed_(false)
{
    if (state_)
        state_->responder_object_created(this);
}

responder_object::~responder_object()
{
    if (state_)
        state_->responder_object_destroyed(this);
    if (!consumed_ && state_)
        state_->abandon_responder();
}

void responder_object::on_capability_release(capability::location where)
{
    if (where == capability::location::table_root && !consumed_ && state_)
        state_->abandon_responder();
}

na_signal_t responder_object::capability_signals() const { return state_ ? state_->signals() : 0; }

u64 responder_object::capability_state() const { return state_ ? static_cast<u64>(state_->signals()) : 0; }

} // namespace naos::ipc
