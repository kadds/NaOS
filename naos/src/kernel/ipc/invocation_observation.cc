#include "invocation_observation.hpp"
#include "invocation_handlers.hpp"
#include "invocation_support.hpp"
#include "kernel/errno.hpp"
#include "kernel/log.hpp"
#include "kernel/mm/data_plane.hpp"
#include "kernel/mm/vm.hpp"
#include "kernel/service_directory.hpp"
#include "kernel/smp.hpp"
#include "kernel/task/binary_handle/image_identity.hpp"
#include "kernel/task/debug_session.hpp"
#include "kernel/task/profile_session.hpp"
#include "kernel/timer.hpp"
#include "kernel/ucontext.hpp"
#include "naos/generated/system/AddressRegion_kernel_dispatch.hpp"
#include "naos/generated/system/AddressSpace_kernel_dispatch.hpp"
#include "naos/generated/system/DebugSession_kernel_dispatch.hpp"
#include "naos/generated/system/EventReader_kernel_dispatch.hpp"
#include "naos/generated/system/ImageSnapshot_kernel_dispatch.hpp"
#include "naos/generated/system/ManagedThread_kernel_dispatch.hpp"
#include "naos/generated/system/ProcessObservation_kernel_dispatch.hpp"
#include "naos/generated/system/ProfileSession_kernel_dispatch.hpp"

KLOG_MODULE(ipc);

namespace task
{
bool image_lease::active() const
{
    return timer::high_resolution_time_is_cross_cpu_monotonic() && timer::get_high_resolution_time_ns() < deadline &&
           !revoked.load(std::memory_order_acquire);
}

bool image_lease::permits(const process_t &target, const process_t &holder) const
{
    constexpr auto dead = process_attributes::exiting | process_attributes::no_thread | process_attributes::destroy;
    return published.load() && holder.pid == holder_instance && holder.exec_generation.load() == holder_exec &&
           target.pid == target_instance && target.exec_generation.load() == target_exec &&
           !(target.attributes.load() & dead) && !(holder.attributes.load() & dead) && active();
}

bool current_thread_jit_authorized()
{
    auto *thread = task::current();
    if (thread == nullptr || thread->process == nullptr || !thread->managed_lease)
        return false;
    const auto &lease = *thread->managed_lease;
    constexpr auto dead = process_attributes::exiting | process_attributes::no_thread | process_attributes::destroy;
    return lease.jit_authorized && lease.published.load() && lease.target_instance == thread->process->pid &&
           lease.target_exec == thread->process->exec_generation.load() &&
           !(thread->process->attributes.load() & dead) && lease.active();
}
} // namespace task

namespace naos::ipc
{
namespace
{
namespace policy = system::ProcessObservation;
namespace images = system::ImageSnapshot;
namespace debug = system::DebugSession;
namespace reader_proto = system::EventReader;
namespace addr_space = system::AddressSpace;
namespace addr_region = system::AddressRegion;
namespace mthread_proto = system::ManagedThread;
namespace profile_proto = system::ProfileSession;
using capability::transfer_record_list;
using dispatch_detail::kernel_view_metadata;
using kernel_dispatch::method_result;
constexpr u64 max_lease_ns = 60'000'000'000;
constexpr u32 max_mappings = 128;
constexpr u32 grant_flag_debug_observe = 1u << 0;
constexpr u32 grant_flag_load_module = 1u << 1;
constexpr u32 grant_flag_jit_authorize = 1u << 2;
constexpr u32 grant_flags_mask = grant_flag_debug_observe | grant_flag_load_module | grant_flag_jit_authorize;
constexpr u32 profile_flag_user = 1u << 0;
constexpr u32 profile_flag_kernel = 1u << 1;
constexpr u32 profile_flags_mask = profile_flag_user | profile_flag_kernel;
std::atomic_uint32_t live_snapshots{0};

class authority final : public kobject
{
  public:
    static constexpr type_e type_of() { return type_e::process_observation; }
    handle_t<task::image_lease> lease;
    explicit authority(handle_t<task::image_lease> grant = {})
        : kobject(type_of())
        , lease(std::move(grant))
    {
    }
    bool capability_is_unique() const override { return bool(lease); }
    void on_capability_acquire(capability::location where) override
    {
        if (lease && where == capability::location::table_root)
            lease->published.store(true);
    }
    void on_capability_release(capability::location where) override
    {
        if (lease && where == capability::location::table_root)
            lease->revoked.store(true);
    }
    ~authority() override
    {
        if (lease)
        {
            lease->revoked.store(true);
            if (auto pin = task::pin_observation_process(lease->target_instance))
            {
                task::stop_process_debug_session(*pin->process(), task::debug_state::revoked, 0);
                task::stop_process_profile_session(*pin->process(), NA_PERF_STATE_REVOKED, NA_PERF_STOP_REVOKED, true);
            }
        }
    }
};

class event_reader_object final : public kobject
{
  public:
    static constexpr type_e type_of() { return type_e::event_reader; }
    handle_t<task::debug_session_state> session;

    explicit event_reader_object(handle_t<task::debug_session_state> state)
        : kobject(type_of())
        , session(std::move(state))
    {
        uctx::RawSpinLockUninterruptibleContext guard(session->lock);
        session->reader_object = this;
    }

    ~event_reader_object() override
    {
        if (session)
        {
            {
                uctx::RawSpinLockUninterruptibleContext guard(session->lock);
                if (session->reader_object == this)
                    session->reader_object = nullptr;
            }
            session->stop_production(task::debug_state::reader_closed, 0);
            SMP::sync_all_debug_registers();
        }
    }

    bool capability_is_unique() const override { return true; }

    na_signal_t capability_signals() const override
    {
        if (!session)
            return NA_SIGNAL_PEER_CLOSED;
        uctx::RawSpinLockUninterruptibleContext guard(session->lock);
        na_signal_t sig = 0;
        if (session->count > 0)
            sig |= NA_SIGNAL_READABLE;
        if (session->state.load(std::memory_order_acquire) != task::debug_state::active ||
            !session->lease->active())
            sig |= NA_SIGNAL_PEER_CLOSED;
        return sig;
    }
};

class debug_session_object final : public kobject
{
  public:
    static constexpr type_e type_of() { return type_e::debug_session; }
    handle_t<task::debug_session_state> session;

    explicit debug_session_object(handle_t<task::debug_session_state> state)
        : kobject(type_of())
        , session(std::move(state))
    {
    }

    ~debug_session_object() override
    {
        if (session)
        {
            session->stop_production(task::debug_state::detached, 0);
            SMP::sync_all_debug_registers();
            if (auto pin = task::pin_observation_process(session->target_pid))
            {
                auto &target = *pin->process();
                uctx::RawSpinLockUninterruptibleContext guard(target.thread_list_lock);
                if (&target.debug_session == &session)
                    target.debug_session.reset();
            }
        }
    }

    bool capability_is_unique() const override { return true; }

    na_signal_t capability_signals() const override
    {
        if (!session)
            return NA_SIGNAL_PEER_CLOSED;
        if (session->state.load(std::memory_order_acquire) != task::debug_state::active ||
            !session->lease->active())
            return NA_SIGNAL_PEER_CLOSED;
        return 0;
    }
};

class address_space_object final : public kobject
{
  public:
    static constexpr type_e type_of() { return type_e::address_space; }
    handle_t<task::image_lease> lease;
    u64 target_pid = 0;
    u64 target_exec = 0;

    address_space_object(handle_t<task::image_lease> grant, u64 pid, u64 exec_gen)
        : kobject(type_of())
        , lease(std::move(grant))
        , target_pid(pid)
        , target_exec(exec_gen)
    {
    }
    bool capability_is_unique() const override { return true; }
};

class address_region_object final : public kobject
{
  public:
    static constexpr type_e type_of() { return type_e::address_region; }
    handle_t<task::image_lease> lease;
    u64 target_pid = 0;
    u64 target_exec = 0;
    u64 token = 0;
    u64 base = 0;
    u64 size = 0;
    khandle rw_backing;
    bool has_mapped_segments = false;

    address_region_object(handle_t<task::image_lease> grant, u64 pid, u64 exec_gen, u64 tok, u64 b, u64 sz)
        : kobject(type_of())
        , lease(std::move(grant))
        , target_pid(pid)
        , target_exec(exec_gen)
        , token(tok)
        , base(b)
        , size(sz)
    {
    }

    ~address_region_object() override
    {
        if (token != 0)
        {
            if (auto pin = task::pin_observation_process(target_pid))
            {
                auto &target = *pin->process();
                if (target.exec_generation.load(std::memory_order_acquire) == target_exec && target.mm_info != nullptr)
                {
                    auto *vm_info = static_cast<memory::vm::info_t *>(target.mm_info);
                    (void)vm_info->release_span_persistent(token);
                }
            }
        }
    }
    bool capability_is_unique() const override { return true; }
};

class managed_thread_object final : public kobject
{
  public:
    static constexpr type_e type_of() { return type_e::managed_thread; }
    handle_t<task::image_lease> lease;
    handle_t<task::managed_thread_state> state;
    u64 target_pid = 0;
    u64 target_exec = 0;
    u64 entry = 0;
    u64 stack_top = 0;
    u64 thread_pointer = 0;
    u64 start_arg = 0;
    capability::transferred_resource agent_module;
    capability::transferred_resource bpf_object;
    capability::transferred_resource event_reader;
    capability::transferred_resource result_channel;

    managed_thread_object(handle_t<task::image_lease> grant, handle_t<task::managed_thread_state> st, u64 pid,
                          u64 exec_gen, u64 e, u64 sp, u64 tp, u64 arg, capability::transferred_resource mod,
                          capability::transferred_resource bpf, capability::transferred_resource rdr,
                          capability::transferred_resource ch)
        : kobject(type_of())
        , lease(std::move(grant))
        , state(std::move(st))
        , target_pid(pid)
        , target_exec(exec_gen)
        , entry(e)
        , stack_top(sp)
        , thread_pointer(tp)
        , start_arg(arg)
        , agent_module(std::move(mod))
        , bpf_object(std::move(bpf))
        , event_reader(std::move(rdr))
        , result_channel(std::move(ch))
    {
        uctx::RawSpinLockUninterruptibleContext guard(state->lock);
        state->owner_object = this;
    }

    ~managed_thread_object() override
    {
        if (state)
        {
            uctx::RawSpinLockUninterruptibleContext guard(state->lock);
            if (state->owner_object == this)
                state->owner_object = nullptr;
            if (state->state.load(std::memory_order_acquire) == task::managed_thread_status::prepared)
                state->state.store(task::managed_thread_status::cancelled, std::memory_order_release);
        }
    }

    bool capability_is_unique() const override { return true; }

    na_signal_t capability_signals() const override
    {
        if (!state)
            return NA_SIGNAL_PEER_CLOSED;
        const u32 st = state->state.load(std::memory_order_acquire);
        if (st >= task::managed_thread_status::exited)
            return NA_SIGNAL_PEER_CLOSED;
        return 0;
    }
};

class snapshot final : public kobject
{
  public:
    static constexpr type_e type_of() { return type_e::image_snapshot; }
    handle_t<task::image_lease> lease;
    freelibcxx::vector<images::ExecutableMapping> entries{memory::MemoryAllocatorV};
    explicit snapshot(handle_t<task::image_lease> access)
        : kobject(type_of())
        , lease(std::move(access))
    {
        ++live_snapshots;
        ++lease->snapshots;
    }
    ~snapshot() override
    {
        --lease->snapshots;
        --live_snapshots;
    }
    bool capability_is_unique() const override { return true; }
    bool permits(const task::process_t &caller) const
    {
        auto pin = task::pin_observation_process(lease->target_instance);
        return pin && lease->permits(*pin->process(), caller);
    }
};

bool deliver_snapshot(const kobject &owner, const task::process_t &caller)
{
    return owner.get<snapshot>()->permits(caller);
}

void deliver(transfer_record_list &out, khandle object, capability::metadata meta)
{
    out.push_back(capability::transfer_record(NA_HANDLE_INVALID, true,
                                              capability::transferred_resource(std::move(object), meta)));
}

struct policy_handler
{
    authority &endpoint;
    task::process_t &caller;
    invocation_state &state;
    u64 submitting_exec;
    na_status_t invalid_request() { return NA_STATUS_INVALID_MESSAGE; }

    method_result grant_images(const policy::grant_images_request &request, policy::grant_images_response &response,
                               const transfer_record_list &, transfer_record_list &out)
    {
        if (endpoint.lease)
            return method_result::error(EACCES);
        if (!request.lease_ns || request.lease_ns > max_lease_ns)
            return method_result::error(EINVAL);
        if (!timer::high_resolution_time_is_cross_cpu_monotonic())
            return method_result::error(ENOTSUP);
        auto holder = task::pin_observation_process(request.observer_instance, &caller);
        if (!holder)
            return method_result::error(EACCES);
        auto lease = handle_t<task::image_lease>::make();
        if (!lease)
            return method_result::error(ENOMEM);
        auto control = handle_t<authority>::make(lease);
        if (!control)
            return method_result::error(ENOMEM);
        lease->holder_instance = holder->process()->pid;
        lease->holder_exec = holder->process()->exec_generation.load();
        lease->target_instance = caller.pid;
        handle_t<task::image_lease> previous;
        {
            uctx::RawSpinLockUninterruptibleContext guard(caller.thread_list_lock);
            if (caller.exec_generation.load() != submitting_exec)
                return method_result::error(ESTALE);
            if (caller.loader_generation.load())
                return method_result::error(EAGAIN);
            lease->target_exec = caller.exec_generation.load();
            if (caller.observation && caller.observation->target_exec == lease->target_exec &&
                caller.observation->active())
                return method_result::error(EBUSY);
            const u64 now = timer::get_high_resolution_time_ns();
            if (request.lease_ns > UINT64_MAX - now)
                return method_result::error(EOVERFLOW);
            lease->deadline = now + request.lease_ns;
            previous = std::move(caller.observation);
            caller.observation = lease;
        }
        response.control.value = 0;
        state.require_delivery_check(control, [](const kobject &owner, const task::process_t &recipient) {
            const auto &grant = owner.get<authority>()->lease;
            return recipient.pid == grant->target_instance && recipient.exec_generation.load() == grant->target_exec &&
                   grant->active();
        });
        deliver(out, std::move(control),
                kernel_view_metadata(NA_SCOPE_PROCESS_OBSERVATION, policy::protocol_uuid, NA_RIGHT_INSPECT, 0));
        return method_result::success();
    }

    method_result claim_images(const policy::claim_images_request &request, policy::claim_images_response &response,
                               const transfer_record_list &, transfer_record_list &out)
    {
        if (endpoint.lease)
            return method_result::error(EACCES);
        auto view = task::pin_observation_process(request.target_instance);
        if (!view)
            return method_result::error(EACCES);
        auto &target = *view->process();
        {
            uctx::RawSpinLockUninterruptibleContext guard(target.thread_list_lock);
            if (!target.observation || !target.observation->permits(target, caller))
                return method_result::error(EACCES);
            view->image_access = target.observation;
        }
        response.view.value = 0;
        state.require_delivery_check(view, [](const kobject &owner, const task::process_t &recipient) {
            auto *process = owner.get<task::process_object>();
            return process->image_access->permits(*process->process(), recipient);
        });
        deliver(out, std::move(view),
                kernel_view_metadata(NA_SCOPE_PROCESS, system::Process::protocol_uuid, NA_RIGHT_INSPECT,
                                     NA_PROCESS_RIGHT_IMAGE_INSPECT));
        return method_result::success();
    }

    method_result revoke(const policy::revoke_request &, policy::revoke_response &, const transfer_record_list &,
                         transfer_record_list &)
    {
        if (!endpoint.lease || caller.pid != endpoint.lease->target_instance ||
            caller.exec_generation.load() != endpoint.lease->target_exec)
            return method_result::error(EACCES);
        endpoint.lease->revoked.store(true);
        task::stop_process_debug_session(caller, task::debug_state::revoked, 0);
        task::stop_process_profile_session(caller, NA_PERF_STATE_REVOKED, NA_PERF_STOP_REVOKED, true);
        return method_result::success();
    }

    method_result grant_attach(const policy::grant_attach_request &request, policy::grant_attach_response &response,
                               const transfer_record_list &, transfer_record_list &out)
    {
        if (endpoint.lease)
            return method_result::error(EACCES);
        if (!request.lease_ns || request.lease_ns > max_lease_ns || (request.flags & ~grant_flags_mask) != 0)
            return method_result::error(EINVAL);
        if (!timer::high_resolution_time_is_cross_cpu_monotonic())
            return method_result::error(ENOTSUP);
        auto holder = task::pin_observation_process(request.observer_instance, &caller);
        if (!holder)
            return method_result::error(EACCES);
        auto lease = handle_t<task::image_lease>::make();
        if (!lease)
            return method_result::error(ENOMEM);
        auto control = handle_t<authority>::make(lease);
        if (!control)
            return method_result::error(ENOMEM);
        lease->holder_instance = holder->process()->pid;
        lease->holder_exec = holder->process()->exec_generation.load();
        lease->target_instance = caller.pid;
        lease->debug_observe = (request.flags & grant_flag_debug_observe) != 0;
        lease->load_module = (request.flags & grant_flag_load_module) != 0;
        lease->jit_authorized = (request.flags & grant_flag_jit_authorize) != 0;
        handle_t<task::image_lease> previous;
        {
            uctx::RawSpinLockUninterruptibleContext guard(caller.thread_list_lock);
            if (caller.exec_generation.load() != submitting_exec)
                return method_result::error(ESTALE);
            if (caller.loader_generation.load())
                return method_result::error(EAGAIN);
            lease->target_exec = caller.exec_generation.load();
            if (caller.observation && caller.observation->target_exec == lease->target_exec &&
                caller.observation->active())
                return method_result::error(EBUSY);
            const u64 now = timer::get_high_resolution_time_ns();
            if (request.lease_ns > UINT64_MAX - now)
                return method_result::error(EOVERFLOW);
            lease->deadline = now + request.lease_ns;
            previous = std::move(caller.observation);
            caller.observation = lease;
        }
        response.control.value = 0;
        state.require_delivery_check(control, [](const kobject &owner, const task::process_t &recipient) {
            const auto &grant = owner.get<authority>()->lease;
            return recipient.pid == grant->target_instance && recipient.exec_generation.load() == grant->target_exec &&
                   grant->active();
        });
        deliver(out, std::move(control),
                kernel_view_metadata(NA_SCOPE_PROCESS_OBSERVATION, policy::protocol_uuid, NA_RIGHT_INSPECT, 0));
        return method_result::success();
    }

    method_result claim_attach(const policy::claim_attach_request &request, policy::claim_attach_response &response,
                               const transfer_record_list &, transfer_record_list &out)
    {
        if (endpoint.lease)
            return method_result::error(EACCES);
        auto view = task::pin_observation_process(request.target_instance);
        if (!view)
            return method_result::error(EACCES);
        auto &target = *view->process();
        u64 protocol_rights = NA_PROCESS_RIGHT_IMAGE_INSPECT;
        {
            uctx::RawSpinLockUninterruptibleContext guard(target.thread_list_lock);
            if (!target.observation || !target.observation->permits(target, caller))
                return method_result::error(EACCES);
            view->image_access = target.observation;
            if (target.observation->debug_observe)
                protocol_rights |= NA_PROCESS_RIGHT_DEBUG_OBSERVE;
            if (target.observation->load_module)
                protocol_rights |= NA_PROCESS_RIGHT_LOAD_MODULE;
        }
        response.view.value = 0;
        state.require_delivery_check(view, [](const kobject &owner, const task::process_t &recipient) {
            auto *process = owner.get<task::process_object>();
            return process->image_access->permits(*process->process(), recipient);
        });
        deliver(out, std::move(view),
                kernel_view_metadata(NA_SCOPE_PROCESS, system::Process::protocol_uuid, NA_RIGHT_INSPECT,
                                     protocol_rights));
        return method_result::success();
    }

    method_result grant_profile(const policy::grant_profile_request &request, policy::grant_profile_response &response,
                                const transfer_record_list &, transfer_record_list &out)
    {
        if (endpoint.lease)
            return method_result::error(EACCES);
        if (!request.lease_ns || request.lease_ns > max_lease_ns || request.flags == 0 ||
            (request.flags & ~profile_flags_mask) != 0)
            return method_result::error(EINVAL);
        if (!timer::high_resolution_time_is_cross_cpu_monotonic())
            return method_result::error(ENOTSUP);
        auto holder = task::pin_observation_process(request.observer_instance, &caller);
        if (!holder)
            return method_result::error(EACCES);
        auto lease = handle_t<task::image_lease>::make();
        if (!lease)
            return method_result::error(ENOMEM);
        auto control = handle_t<authority>::make(lease);
        if (!control)
            return method_result::error(ENOMEM);
        lease->holder_instance = holder->process()->pid;
        lease->holder_exec = holder->process()->exec_generation.load();
        lease->target_instance = caller.pid;
        lease->profile = true;
        lease->profile_kernel = (request.flags & profile_flag_kernel) != 0;
        handle_t<task::image_lease> previous;
        {
            uctx::RawSpinLockUninterruptibleContext guard(caller.thread_list_lock);
            if (caller.exec_generation.load() != submitting_exec)
                return method_result::error(ESTALE);
            if (caller.loader_generation.load())
                return method_result::error(EAGAIN);
            lease->target_exec = caller.exec_generation.load();
            if (caller.observation && caller.observation->target_exec == lease->target_exec &&
                caller.observation->active())
                return method_result::error(EBUSY);
            const u64 now = timer::get_high_resolution_time_ns();
            if (request.lease_ns > UINT64_MAX - now)
                return method_result::error(EOVERFLOW);
            lease->deadline = now + request.lease_ns;
            previous = std::move(caller.observation);
            caller.observation = lease;
        }
        response.control.value = 0;
        state.require_delivery_check(control, [](const kobject &owner, const task::process_t &recipient) {
            const auto &grant = owner.get<authority>()->lease;
            return recipient.pid == grant->target_instance && recipient.exec_generation.load() == grant->target_exec &&
                   grant->active();
        });
        deliver(out, std::move(control),
                kernel_view_metadata(NA_SCOPE_PROCESS_OBSERVATION, policy::protocol_uuid, NA_RIGHT_INSPECT, 0));
        return method_result::success();
    }

    method_result claim_profile(const policy::claim_profile_request &request, policy::claim_profile_response &response,
                                const transfer_record_list &, transfer_record_list &out)
    {
        if (endpoint.lease)
            return method_result::error(EACCES);
        auto view = task::pin_observation_process(request.target_instance);
        if (!view)
            return method_result::error(EACCES);
        auto &target = *view->process();
        u64 protocol_rights = NA_PROCESS_RIGHT_IMAGE_INSPECT;
        {
            uctx::RawSpinLockUninterruptibleContext guard(target.thread_list_lock);
            if (!target.observation || !target.observation->profile || !target.observation->permits(target, caller))
                return method_result::error(EACCES);
            view->image_access = target.observation;
            protocol_rights |= NA_PROCESS_RIGHT_PROFILE;
            if (target.observation->profile_kernel)
                protocol_rights |= NA_PROCESS_RIGHT_PROFILE_KERNEL;
        }
        response.view.value = 0;
        state.require_delivery_check(view, [](const kobject &owner, const task::process_t &recipient) {
            auto *process = owner.get<task::process_object>();
            return process->image_access->profile && process->image_access->permits(*process->process(), recipient);
        });
        deliver(out, std::move(view),
                kernel_view_metadata(NA_SCOPE_PROCESS, system::Process::protocol_uuid, NA_RIGHT_INSPECT,
                                     protocol_rights));
        return method_result::success();
    }
};

struct snapshot_handler
{
    kernel_dispatch::kernel_view_context &context;
    snapshot &image;
    na_status_t invalid_request() { return NA_STATUS_INVALID_MESSAGE; }
    method_result read_page(const images::read_page_request &request, images::read_page_response &response,
                            const transfer_record_list &, transfer_record_list &)
    {
        if (!image.permits(*context.caller))
            return method_result::error(EACCES);
        if (!request.limit || request.limit > response.entries_storage.size() || request.cursor > image.entries.size())
            return method_result::error(EINVAL);
        response.entries.data = response.entries_storage.data();
        u32 cursor = request.cursor;
        while (response.entries.count < request.limit && cursor < image.entries.size())
            response.entries.data[response.entries.count++] = image.entries[cursor++];
        response.next_cursor = cursor;
        response.done = cursor == image.entries.size();
        context.state.require_delivery_check(context.target.object, deliver_snapshot);
        return method_result::success();
    }
};

na_status_t dispatch_policy(kernel_dispatch::kernel_view_context &ctx, authority &endpoint)
{
    if (!ctx.caller)
        return NA_STATUS_ACCESS_DENIED;
    policy_handler handler{endpoint, *ctx.caller, ctx.state, ctx.caller_exec_generation};
    return policy::ProcessObservationKernelDispatcher::dispatch(handler, ctx.state, ctx.method_id, ctx.request,
                                                                ctx.resources);
}

na_status_t dispatch_snapshot(kernel_dispatch::kernel_view_context &ctx, snapshot &image)
{
    if (!ctx.caller)
        return NA_STATUS_ACCESS_DENIED;
    snapshot_handler handler{ctx, image};
    return images::ImageSnapshotKernelDispatcher::dispatch(handler, ctx.state, ctx.method_id, ctx.request,
                                                           ctx.resources);
}

struct debug_session_handler
{
    kernel_dispatch::kernel_view_context &context;
    debug_session_object &obj;
    na_status_t invalid_request() { return NA_STATUS_INVALID_MESSAGE; }

    method_result take_event_reader(const debug::take_event_reader_request &, debug::take_event_reader_response &reply,
                                    const transfer_record_list &, transfer_record_list &out)
    {
        auto &s = *obj.session;
        auto pin = task::pin_observation_process(s.target_pid);
        if (!pin || !s.lease->permits(*pin->process(), *context.caller))
            return method_result::error(EACCES);
        if (s.state.load(std::memory_order_acquire) != task::debug_state::active)
            return method_result::error(ESTALE);
        bool expected = false;
        if (!s.reader_taken.compare_exchange_strong(expected, true, std::memory_order_acq_rel))
            return method_result::error(EBUSY);
        auto reader = handle_t<event_reader_object>::make(obj.session);
        if (!reader)
        {
            s.reader_taken.store(false, std::memory_order_release);
            return method_result::error(ENOMEM);
        }
        reply.reader.value = 0;
        deliver(out, std::move(reader),
                kernel_view_metadata(NA_SCOPE_EVENT_READER, reader_proto::protocol_uuid,
                                     NA_RIGHT_INSPECT | NA_RIGHT_WAIT | NA_RIGHT_TRANSFER, 0));
        return method_result::success();
    }

    method_result add_exec_breakpoint(const debug::add_exec_breakpoint_request &request,
                                      debug::add_exec_breakpoint_response &reply, const transfer_record_list &,
                                      transfer_record_list &)
    {
        auto &s = *obj.session;
        auto pin = task::pin_observation_process(s.target_pid);
        if (!pin || !s.lease->permits(*pin->process(), *context.caller))
            return method_result::error(EACCES);
        if (!s.active_for_production())
            return method_result::error(ESTALE);
        if (request.exec_generation != s.target_exec || request.build_id_size == 0 ||
            request.build_id_size > sizeof(request.build_id))
            return method_result::error(EINVAL);

        auto &target = *pin->process();
        khandle backing;
        bin_handle::elf_format::image_extent extent{};
        bool found_mapping = false;
        {
            uctx::RawSpinLockUninterruptibleContext guard(target.thread_list_lock);
            if (!s.lease->permits(target, *context.caller) || !target.mm_info)
                return method_result::error(EACCES);
            if (target.exec_generation.load() != request.exec_generation)
                return method_result::error(ESTALE);
            if (request.tid != 0)
            {
                if (request.tid == s.excluded_tid.load(std::memory_order_acquire))
                    return method_result::error(EINVAL);
                if (!task::process_has_business_thread_locked(target, request.tid))
                    return method_result::error(ENOENT);
            }
            auto &vma = static_cast<memory::vm::info_t *>(target.mm_info)->vma();
            uctx::RawReadLockUninterruptibleContext mappings(vma.get_lock());
            if (vma.mapping_generation_locked() != request.mapping_generation)
                return method_result::error(ESTALE);
            for (const auto &region : vma.get_list())
            {
                namespace vm = memory::vm;
                if (region.mapping_id != request.mapping_id)
                    continue;
                if (region.method != vm::page_fault_method::memory_object || !region.user_data ||
                    (region.flags & vm::flags::image_source) == 0 || !vma.executable_at_locked(region.start))
                    return method_result::error(EINVAL);
                auto &mapping = *reinterpret_cast<const vm::map_t *>(region.user_data);
                if (!mapping.data_length || mapping.data_offset >= region.end - region.start ||
                    mapping.data_length > region.end - region.start - mapping.data_offset)
                    return method_result::error(EINVAL);
                backing = mapping.backing;
                extent = {region.start + mapping.data_offset, mapping.file_offset + mapping.data_offset,
                          mapping.data_length};
                found_mapping = true;
                break;
            }
        }
        if (!found_mapping || !backing)
            return method_result::error(ENOENT);
        auto *object = backing->get<data_plane::memory_object>();
        if (!object)
            return method_result::error(EINVAL);
        if (!bin_handle::elf_format::identify_extent(object->size(), extent, [&](u64 offset, void *data, u64 size) {
                u64 actual = 0;
                return object->read(offset, static_cast<byte *>(data), size, actual, backing) == NA_STATUS_OK &&
                       actual == size;
            }))
            return method_result::error(EINVAL);
        if (extent.id_size != request.build_id_size ||
            memcmp(extent.id, request.build_id.data(), request.build_id_size) != 0)
            return method_result::error(ESTALE);
        if (request.file_offset < extent.offset || request.file_offset - extent.offset >= extent.length)
            return method_result::error(EINVAL);
        const u64 pc = extent.start + (request.file_offset - extent.offset);

        u64 bp_id = 0;
        {
            uctx::RawSpinLockUninterruptibleContext guard(s.lock);
            if (!s.active_for_production())
                return method_result::error(ESTALE);
            u32 free_slot = task::debug_session_state::max_breakpoints;
            for (u32 i = 0; i < task::debug_session_state::max_breakpoints; ++i)
            {
                if (!s.slots[i].active)
                {
                    free_slot = i;
                    break;
                }
            }
            if (free_slot == task::debug_session_state::max_breakpoints)
                return method_result::error(ENOSPC);
            bp_id = s.next_bp_id.fetch_add(1, std::memory_order_acq_rel);
            s.slots[free_slot] = {true, bp_id, pc, request.tid, request.exec_generation, request.mapping_generation};
        }
        SMP::sync_all_debug_registers();
        reply.breakpoint_id = bp_id;
        return method_result::success();
    }

    method_result remove_breakpoint(const debug::remove_breakpoint_request &request, debug::remove_breakpoint_response &,
                                    const transfer_record_list &, transfer_record_list &)
    {
        auto &s = *obj.session;
        bool removed = false;
        {
            uctx::RawSpinLockUninterruptibleContext guard(s.lock);
            for (auto &slot : s.slots)
            {
                if (slot.active && slot.breakpoint_id == request.breakpoint_id)
                {
                    slot = task::hw_breakpoint_slot{};
                    removed = true;
                    break;
                }
            }
        }
        if (!removed)
            return method_result::error(ENOENT);
        SMP::sync_all_debug_registers();
        return method_result::success();
    }

    method_result detach(const debug::detach_request &, debug::detach_response &, const transfer_record_list &,
                         transfer_record_list &)
    {
        auto &s = *obj.session;
        s.stop_production(task::debug_state::detached, 0);
        SMP::sync_all_debug_registers();
        if (auto pin = task::pin_observation_process(s.target_pid))
        {
            auto &target = *pin->process();
            uctx::RawSpinLockUninterruptibleContext guard(target.thread_list_lock);
            if (&target.debug_session == &s)
                target.debug_session.reset();
        }
        return method_result::success();
    }

    method_result status(const debug::status_request &, debug::status_response &reply, const transfer_record_list &,
                         transfer_record_list &)
    {
        auto &s = *obj.session;
        u32 st = s.state.load(std::memory_order_acquire);
        if (st == task::debug_state::active && !s.lease->active())
            st = task::debug_state::revoked;
        reply.state = st;
        reply.end_reason = s.end_reason.load(std::memory_order_acquire);
        reply.hits = s.hits.load(std::memory_order_relaxed);
        reply.dropped_hits = s.dropped_hits.load(std::memory_order_relaxed);
        return method_result::success();
    }
};

struct event_reader_handler
{
    kernel_dispatch::kernel_view_context &context;
    event_reader_object &obj;
    na_status_t invalid_request() { return NA_STATUS_INVALID_MESSAGE; }

    method_result read_events(const reader_proto::read_events_request &request,
                              reader_proto::read_events_response &reply, const transfer_record_list &in,
                              transfer_record_list &)
    {
        auto &s = *obj.session;
        const auto &caller = *context.caller;
        const bool is_target = caller.pid == s.target_pid && caller.exec_generation.load() == s.target_exec;
        const bool is_holder =
            caller.pid == s.lease->holder_instance && caller.exec_generation.load() == s.lease->holder_exec;
        if (!is_target && !is_holder)
            return method_result::error(EACCES);
        if (s.lease->revoked.load(std::memory_order_acquire) || !s.lease->active())
            return method_result::error(EACCES);

        if (request.buffer.value >= in.size())
            return method_result::error(EINVAL);
        const auto &buf_rec = in[request.buffer.value];
        if (!buf_rec.resource.object() || buf_rec.resource.meta().binding != NA_BINDING_MEMORY_OBJECT ||
            buf_rec.resource.meta().scope != NA_SCOPE_MEMORY_OBJECT ||
            (buf_rec.resource.meta().protocol_rights & (NA_MEMORY_RIGHT_WRITE | NA_MEMORY_RIGHT_MAP)) !=
                (NA_MEMORY_RIGHT_WRITE | NA_MEMORY_RIGHT_MAP))
            return method_result::error(EACCES);
        auto *mobj = const_cast<data_plane::memory_object *>(
            buf_rec.resource.object()->get<data_plane::memory_object>());
        if (mobj == nullptr)
            return method_result::error(EINVAL);
        if (request.offset > buf_rec.resource.meta().view_length ||
            request.capacity_bytes > buf_rec.resource.meta().view_length - request.offset)
            return method_result::error(EINVAL);

        constexpr u64 rec_size = sizeof(task::bpf_event_record_v1);
        const u64 max_records = request.capacity_bytes / rec_size;
        u64 written = 0;
        u64 next_bytes = 0;

        constexpr u32 chunk_cap = 8;
        task::bpf_event_record_v1 chunk[chunk_cap];
        u64 delivered_records = 0;
        while (delivered_records < max_records)
        {
            u32 take = 0;
            {
                uctx::RawSpinLockUninterruptibleContext guard(s.lock);
                const u64 remain = max_records - delivered_records;
                while (take < chunk_cap && take < remain && take < s.count)
                {
                    const u32 idx = (s.head + take) % s.capacity;
                    chunk[take++] = s.ring[idx];
                }
            }
            if (take == 0)
                break;
            const u64 bytes = take * rec_size;
            u64 actual = 0;
            if (mobj->write(buf_rec.resource.meta().view_offset + request.offset + written,
                            reinterpret_cast<const byte *>(chunk), bytes, actual) != NA_STATUS_OK ||
                actual != bytes)
            {
                if (written == 0)
                    return method_result::error(EFAULT);
                break;
            }
            {
                uctx::RawSpinLockUninterruptibleContext guard(s.lock);
                const u32 adv = take <= s.count ? take : s.count;
                s.head = (s.head + adv) % s.capacity;
                s.count -= adv;
            }
            written += bytes;
            delivered_records += take;
        }
        {
            uctx::RawSpinLockUninterruptibleContext guard(s.lock);
            next_bytes = s.count > 0 ? rec_size : 0;
        }
        reply.written_bytes = written;
        reply.next_record_bytes = next_bytes;
        reply.dropped_hits = s.dropped_hits.load(std::memory_order_relaxed);
        reply.state = s.state.load(std::memory_order_acquire);
        reply.end_reason = s.end_reason.load(std::memory_order_acquire);
        return method_result::success();
    }
};

na_status_t dispatch_debug_session(kernel_dispatch::kernel_view_context &ctx, debug_session_object &obj)
{
    if (!ctx.caller)
        return NA_STATUS_ACCESS_DENIED;
    debug_session_handler handler{ctx, obj};
    return debug::DebugSessionKernelDispatcher::dispatch(handler, ctx.state, ctx.method_id, ctx.request, ctx.resources);
}

na_status_t dispatch_event_reader(kernel_dispatch::kernel_view_context &ctx, event_reader_object &obj)
{
    if (!ctx.caller)
        return NA_STATUS_ACCESS_DENIED;
    event_reader_handler handler{ctx, obj};
    return reader_proto::EventReaderKernelDispatcher::dispatch(handler, ctx.state, ctx.method_id, ctx.request,
                                                               ctx.resources);
}

struct address_space_handler
{
    kernel_dispatch::kernel_view_context &context;
    address_space_object &obj;
    na_status_t invalid_request() { return NA_STATUS_INVALID_MESSAGE; }

    method_result reserve(const addr_space::reserve_request &request, addr_space::reserve_response &reply,
                          const transfer_record_list &, transfer_record_list &out)
    {
        auto pin = task::pin_observation_process(obj.target_pid);
        if (!pin || !obj.lease->permits(*pin->process(), *context.caller))
            return method_result::error(EACCES);
        auto &target = *pin->process();
        constexpr u64 max_region_size = 16ULL * 1024 * 1024;
        if (request.size == 0 || request.size > max_region_size || (request.size & (memory::page_size - 1)) != 0)
            return method_result::error(EINVAL);
        if (request.align != 0 &&
            ((request.align & (request.align - 1)) != 0 || request.align > 2ULL * 1024 * 1024))
            return method_result::error(EINVAL);
        if (target.exec_generation.load(std::memory_order_acquire) != obj.target_exec || target.mm_info == nullptr)
            return method_result::error(ESTALE);

        auto *vm_info = static_cast<memory::vm::info_t *>(target.mm_info);
        u64 base = 0;
        u64 token = 0;
        if (!vm_info->vma().reserve_span_persistent(0, request.size, false, base, token))
            return method_result::error(ENOMEM);
        auto region =
            handle_t<address_region_object>::make(obj.lease, obj.target_pid, obj.target_exec, token, base, request.size);
        if (!region)
        {
            (void)vm_info->release_span_persistent(token);
            return method_result::error(ENOMEM);
        }
        reply.region.value = 0;
        reply.base_address = base;
        deliver(out, std::move(region),
                kernel_view_metadata(NA_SCOPE_ADDRESS_REGION, addr_region::protocol_uuid, NA_RIGHT_INSPECT, 0));
        return method_result::success();
    }
};

struct address_region_handler
{
    kernel_dispatch::kernel_view_context &context;
    address_region_object &obj;
    na_status_t invalid_request() { return NA_STATUS_INVALID_MESSAGE; }

    method_result write(const addr_region::write_request &request, addr_region::write_response &,
                        const transfer_record_list &, transfer_record_list &)
    {
        auto pin = task::pin_observation_process(obj.target_pid);
        if (!pin || !obj.lease->permits(*pin->process(), *context.caller))
            return method_result::error(EACCES);
        auto &target = *pin->process();
        if (target.exec_generation.load(std::memory_order_acquire) != obj.target_exec || target.mm_info == nullptr)
            return method_result::error(ESTALE);
        if (obj.has_mapped_segments || request.offset > obj.size || request.data.count > obj.size - request.offset)
            return method_result::error(EINVAL);

        if (!obj.rw_backing)
        {
            auto backing = handle_t<data_plane::memory_object>::make(obj.size, 0);
            if (!backing || backing->size() != obj.size)
                return method_result::error(ENOMEM);
            auto *mobj = &backing;
            khandle backing_kh = std::move(backing);
            auto *vm_info = static_cast<memory::vm::info_t *>(target.mm_info);
            const flag_t vm_flags = memory::vm::flags::readable | memory::vm::flags::writeable |
                                    memory::vm::flags::shared | memory::vm::flags::dont_fork;
            if (!vm_info->map_memory_object_reserved(obj.token, obj.base, backing_kh, mobj, 0, 0, obj.size, obj.size,
                                                     vm_flags, nullptr, true))
                return method_result::error(ENOMEM);
            obj.rw_backing = std::move(backing_kh);
        }
        auto *mobj = obj.rw_backing->get<data_plane::memory_object>();
        if (mobj == nullptr)
            return method_result::error(EINVAL);
        u64 actual = 0;
        if (request.data.count > 0 &&
            (mobj->write(request.offset, reinterpret_cast<const byte *>(request.data.data), request.data.count,
                         actual) != NA_STATUS_OK ||
             actual != request.data.count))
            return method_result::error(EFAULT);
        return method_result::success();
    }

    method_result map(const addr_region::map_request &request, addr_region::map_response &,
                      const transfer_record_list &in, transfer_record_list &)
    {
        auto pin = task::pin_observation_process(obj.target_pid);
        if (!pin || !obj.lease->permits(*pin->process(), *context.caller))
            return method_result::error(EACCES);
        auto &target = *pin->process();
        if (target.exec_generation.load(std::memory_order_acquire) != obj.target_exec || target.mm_info == nullptr)
            return method_result::error(ESTALE);
        if (obj.rw_backing)
            return method_result::error(EINVAL);
        constexpr u32 perm_mask = NA_MEMORY_MAP_READ | NA_MEMORY_MAP_WRITE | NA_MEMORY_MAP_EXEC;
        if (request.permissions == 0 || (request.permissions & ~perm_mask) != 0 ||
            (request.permissions & (NA_MEMORY_MAP_WRITE | NA_MEMORY_MAP_EXEC)) ==
                (NA_MEMORY_MAP_WRITE | NA_MEMORY_MAP_EXEC))
            return method_result::error(EINVAL);
        if (request.length == 0 || (request.region_offset & (memory::page_size - 1)) != 0 ||
            (request.length & (memory::page_size - 1)) != 0 || request.region_offset > obj.size ||
            request.length > obj.size - request.region_offset)
            return method_result::error(EINVAL);
        if (request.object.value >= in.size())
            return method_result::error(EINVAL);
        const auto &rec = in[request.object.value];
        if (!rec.resource.object() || rec.resource.meta().binding != NA_BINDING_MEMORY_OBJECT ||
            rec.resource.meta().scope != NA_SCOPE_MEMORY_OBJECT ||
            (rec.resource.meta().protocol_rights & NA_MEMORY_RIGHT_MAP) == 0)
            return method_result::error(EACCES);
        auto *mobj = const_cast<data_plane::memory_object *>(rec.resource.object()->get<data_plane::memory_object>());
        if (mobj == nullptr)
            return method_result::error(EINVAL);
        if (((request.permissions & (NA_MEMORY_MAP_READ | NA_MEMORY_MAP_EXEC)) != 0) &&
            (rec.resource.meta().protocol_rights & NA_MEMORY_RIGHT_READ) == 0)
            return method_result::error(EACCES);
        if ((request.permissions & NA_MEMORY_MAP_EXEC) != 0 && !mobj->immutable())
            return method_result::error(EACCES);
        if (request.object_offset > rec.resource.meta().view_length ||
            request.length > rec.resource.meta().view_length - request.object_offset)
            return method_result::error(EINVAL);

        flag_t vm_flags = memory::vm::flags::dont_fork;
        if ((request.permissions & NA_MEMORY_MAP_READ) != 0)
            vm_flags |= memory::vm::flags::readable;
        if ((request.permissions & NA_MEMORY_MAP_WRITE) != 0)
            vm_flags |= memory::vm::flags::writeable;
        if ((request.permissions & NA_MEMORY_MAP_EXEC) != 0)
            vm_flags |= memory::vm::flags::executeable | memory::vm::flags::image_source;
        auto *vm_info = static_cast<memory::vm::info_t *>(target.mm_info);
        if (!vm_info->map_memory_object_reserved(obj.token, obj.base + request.region_offset,
                                                 khandle(rec.resource.object()), mobj,
                                                 rec.resource.meta().view_offset + request.object_offset, 0,
                                                 request.length, request.length, vm_flags, nullptr, false))
            return method_result::error(EINVAL);
        obj.has_mapped_segments = true;
        return method_result::success();
    }
};

struct managed_thread_handler
{
    kernel_dispatch::kernel_view_context &context;
    managed_thread_object &obj;
    na_status_t invalid_request() { return NA_STATUS_INVALID_MESSAGE; }

    method_result start(const mthread_proto::start_request &, mthread_proto::start_response &reply,
                        const transfer_record_list &, transfer_record_list &)
    {
        const u32 cur = obj.state->state.load(std::memory_order_acquire);
        if (cur == task::managed_thread_status::running || cur == task::managed_thread_status::exited)
        {
            reply.tid = obj.state->tid.load(std::memory_order_acquire);
            return method_result::success();
        }
        if (cur != task::managed_thread_status::prepared)
            return method_result::error(ESTALE);

        auto pin = task::pin_observation_process(obj.target_pid);
        if (!pin || !obj.lease->permits(*pin->process(), *context.caller))
            return method_result::error(EACCES);
        auto &target = *pin->process();
        if (target.exec_generation.load(std::memory_order_acquire) != obj.target_exec || target.mm_info == nullptr)
            return method_result::error(ESTALE);
        constexpr auto blocked = task::process_attributes::exiting | task::process_attributes::destroy |
                                 task::process_attributes::exec_in_progress;
        if ((target.attributes.load(std::memory_order_acquire) & blocked) != 0)
            return method_result::error(ESTALE);

        auto mod_meta = obj.agent_module.meta();
        mod_meta.meta_rights &= ~NA_RIGHT_TRANSFER;
        mod_meta.protocol_rights &= (NA_PROTOCOL_RIGHT_INVOKE | NA_MEMORY_RIGHT_READ | NA_MEMORY_RIGHT_MAP |
                                     NA_MEMORY_RIGHT_INFO | NA_MEMORY_RIGHT_LOAD_IMAGE);
        auto bpf_meta = obj.bpf_object.meta();
        bpf_meta.meta_rights &= ~(NA_RIGHT_TRANSFER | NA_RIGHT_DUPLICATE);
        bpf_meta.protocol_rights &=
            (NA_PROTOCOL_RIGHT_INVOKE | NA_MEMORY_RIGHT_READ | NA_MEMORY_RIGHT_MAP | NA_MEMORY_RIGHT_INFO);
        auto rdr_meta = obj.event_reader.meta();
        rdr_meta.meta_rights &= ~NA_RIGHT_TRANSFER;
        auto ch_meta = obj.result_channel.meta();

        const na_handle_t h_mod = target.resource.install_native(khandle(obj.agent_module.object()), mod_meta);
        const na_handle_t h_bpf =
            h_mod != NA_HANDLE_INVALID ? target.resource.install_native(khandle(obj.bpf_object.object()), bpf_meta)
                                       : NA_HANDLE_INVALID;
        const na_handle_t h_rdr =
            h_bpf != NA_HANDLE_INVALID ? target.resource.install_native(khandle(obj.event_reader.object()), rdr_meta)
                                       : NA_HANDLE_INVALID;
        const na_handle_t h_ch =
            h_rdr != NA_HANDLE_INVALID ? target.resource.install_native(khandle(obj.result_channel.object()), ch_meta)
                                       : NA_HANDLE_INVALID;

        const auto rollback_handles = [&]() {
            if (h_ch != NA_HANDLE_INVALID)
                (void)target.resource.close_native(h_ch);
            if (h_rdr != NA_HANDLE_INVALID)
                (void)target.resource.close_native(h_rdr);
            if (h_bpf != NA_HANDLE_INVALID)
                (void)target.resource.close_native(h_bpf);
            if (h_mod != NA_HANDLE_INVALID)
                (void)target.resource.close_native(h_mod);
        };
        if (h_ch == NA_HANDLE_INVALID)
        {
            rollback_handles();
            return method_result::error(ENOMEM);
        }

        // Write the 4 target-local handles into the first 32 bytes at start_arg
        // inside the target's writable MemoryObject-backed AddressRegion.
        const u64 handles[4] = {h_mod, h_bpf, h_rdr, h_ch};
        bool wrote_handles = false;
        {
            auto *vm_info = static_cast<memory::vm::info_t *>(target.mm_info);
            khandle arg_backing;
            u64 arg_offset = 0;
            {
                uctx::RawReadLockUninterruptibleContext mappings(vm_info->vma().get_lock());
                memory::vm::vm_t lookup(obj.start_arg, obj.start_arg, 0);
                auto vm = vm_info->vma().get_list().upper_find(lookup);
                if (vm != vm_info->vma().get_list().end() && vm->start <= obj.start_arg &&
                    obj.start_arg + sizeof(handles) <= vm->end &&
                    vm->method == memory::vm::page_fault_method::memory_object &&
                    (vm->flags & memory::vm::flags::writeable) != 0 && vm->user_data != 0)
                {
                    const auto &m = *reinterpret_cast<const memory::vm::map_t *>(vm->user_data);
                    arg_backing = m.backing;
                    arg_offset = m.file_offset + (obj.start_arg - vm->start);
                }
            }
            if (arg_backing)
            {
                auto *mobj = arg_backing->get<data_plane::memory_object>();
                u64 actual = 0;
                if (mobj != nullptr &&
                    mobj->write(arg_offset, reinterpret_cast<const byte *>(handles), sizeof(handles), actual) ==
                        NA_STATUS_OK &&
                    actual == sizeof(handles))
                    wrote_handles = true;
            }
        }
        if (!wrote_handles)
        {
            rollback_handles();
            return method_result::error(EFAULT);
        }

        auto *thd = task::create_managed_thread(&target, obj.lease, obj.state, reinterpret_cast<void *>(obj.entry),
                                                reinterpret_cast<void *>(obj.stack_top),
                                                reinterpret_cast<void *>(obj.thread_pointer), obj.start_arg);
        if (thd == nullptr)
        {
            rollback_handles();
            return method_result::error(ENOMEM);
        }

        // Commit: consume reserved copies now that the target owns the handles.
        obj.agent_module = {};
        obj.bpf_object = {};
        obj.event_reader = {};
        obj.result_channel = {};
        obj.state->tid.store(thd->tid, std::memory_order_release);
        obj.state->state.store(task::managed_thread_status::running, std::memory_order_release);
        reply.tid = thd->tid;
        return method_result::success();
    }

    method_result status(const mthread_proto::status_request &, mthread_proto::status_response &reply,
                         const transfer_record_list &, transfer_record_list &)
    {
        reply.state = obj.state->state.load(std::memory_order_acquire);
        reply.tid = obj.state->tid.load(std::memory_order_acquire);
        reply.exit_code = obj.state->exit_code.load(std::memory_order_acquire);
        return method_result::success();
    }

    method_result stop(const mthread_proto::stop_request &, mthread_proto::stop_response &,
                       const transfer_record_list &, transfer_record_list &)
    {
        u32 expected = task::managed_thread_status::prepared;
        if (obj.state->state.compare_exchange_strong(expected, task::managed_thread_status::cancelled,
                                                     std::memory_order_acq_rel))
        {
            obj.agent_module = {};
            obj.bpf_object = {};
            obj.event_reader = {};
            obj.result_channel = {};
            return method_result::success();
        }
        if (auto pin = task::pin_observation_process(obj.target_pid))
            task::stop_process_debug_session(*pin->process(), task::debug_state::detached, 0);
        return method_result::success();
    }
};

na_status_t dispatch_address_space(kernel_dispatch::kernel_view_context &ctx, address_space_object &obj)
{
    if (!ctx.caller)
        return NA_STATUS_ACCESS_DENIED;
    address_space_handler handler{ctx, obj};
    return addr_space::AddressSpaceKernelDispatcher::dispatch(handler, ctx.state, ctx.method_id, ctx.request,
                                                              ctx.resources);
}

na_status_t dispatch_address_region(kernel_dispatch::kernel_view_context &ctx, address_region_object &obj)
{
    if (!ctx.caller)
        return NA_STATUS_ACCESS_DENIED;
    address_region_handler handler{ctx, obj};
    return addr_region::AddressRegionKernelDispatcher::dispatch(handler, ctx.state, ctx.method_id, ctx.request,
                                                                ctx.resources);
}

na_status_t dispatch_managed_thread(kernel_dispatch::kernel_view_context &ctx, managed_thread_object &obj)
{
    if (!ctx.caller)
        return NA_STATUS_ACCESS_DENIED;
    managed_thread_handler handler{ctx, obj};
    return mthread_proto::ManagedThreadKernelDispatcher::dispatch(handler, ctx.state, ctx.method_id, ctx.request,
                                                                  ctx.resources);
}

struct source_ref
{
    khandle backing;
    bin_handle::elf_format::image_extent extent{};
};

void identify(images::ExecutableMapping &entry, source_ref &source)
{
    if (!source.backing)
        return;
    auto *object = source.backing->get<data_plane::memory_object>();
    if (!object)
        return;
    auto &extent = source.extent;
    if (!bin_handle::elf_format::identify_extent(object->size(), extent, [&](u64 offset, void *data, u64 size) {
            u64 actual = 0;
            return object->read(offset, static_cast<byte *>(data), size, actual, source.backing) == NA_STATUS_OK &&
                   actual == size;
        }))
        return;
    entry.source = 2;
    entry.file_start = extent.start;
    entry.file_offset = extent.offset;
    entry.file_bytes = extent.length;
    entry.load_bias = extent.bias;
    entry.build_id_size = extent.id_size;
    for (u32 i = 0; i < extent.id_size; ++i)
        entry.build_id[i] = extent.id[i];
}
} // namespace

kernel_dispatch::method_result capture_images(invocation_state &state, task::process_object &view,
                                              task::process_t &caller, system::Process::snapshot_images_response &reply,
                                              capability::transfer_record_list &resources)
{
    auto &target = *view.process();
    if (!view.image_access->permits(target, caller))
        return method_result::error(EACCES);
    auto image = handle_t<snapshot>::make(view.image_access);
    if (!image)
        return method_result::error(ENOMEM);
    if (live_snapshots.load() > 128 || image->lease->snapshots.load() > 2)
        return method_result::error(EBUSY);
    freelibcxx::vector<source_ref> sources(memory::MemoryAllocatorV);
    sources.ensure(max_mappings);
    image->entries.ensure(max_mappings);
    if (sources.capacity() < max_mappings || image->entries.capacity() < max_mappings)
        return method_result::error(ENOMEM);
    {
        uctx::RawSpinLockUninterruptibleContext guard(target.thread_list_lock);
        if (!image->lease->permits(target, caller) || !target.mm_info)
            return method_result::error(EACCES);
        if (target.loader_generation.load())
            return method_result::error(EAGAIN);
        auto &vma = static_cast<memory::vm::info_t *>(target.mm_info)->vma();
        uctx::RawReadLockUninterruptibleContext mappings(vma.get_lock());
        reply.instance_id = target.pid;
        reply.exec_generation = image->lease->target_exec;
        reply.mapping_generation = vma.mapping_generation_locked();
        for (const auto &region : vma.get_list())
        {
            namespace vm = memory::vm;
            if (region.method == vm::page_fault_method::unmapping)
                return method_result::error(EAGAIN);
            if (!region.mapping_id)
                continue;
            if (!vma.executable_at_locked(region.start))
                return method_result::error(EAGAIN);
            if (sources.size() == max_mappings)
                return method_result::error(EOVERFLOW);
            images::ExecutableMapping entry{};
            entry.mapping_id = region.mapping_id;
            entry.start = region.start;
            entry.end = region.end;
            entry.readable = (region.flags & vm::flags::readable) != 0;
            source_ref source;
            if (region.method == vm::page_fault_method::memory_object && region.user_data)
            {
                entry.source = 1;
                auto &mapping = *reinterpret_cast<const vm::map_t *>(region.user_data);
                if ((region.flags & vm::flags::image_source) && mapping.data_length &&
                    mapping.data_offset < region.end - region.start &&
                    mapping.data_length <= region.end - region.start - mapping.data_offset)
                {
                    source.backing = mapping.backing;
                    source.extent = {region.start + mapping.data_offset, mapping.file_offset + mapping.data_offset,
                                     mapping.data_length};
                }
            }
            sources.push_back(std::move(source));
            image->entries.push_back(entry);
        }
    }
    // No page reads or allocation under the process/VMA locks. Only sealed
    // sources pinned at capture time participate in ELF identification.
    for (u32 i = 0; i < sources.size(); ++i)
        identify(image->entries[i], sources[i]);
    if (!image->lease->permits(target, caller))
        return method_result::error(EACCES);
    reply.count = image->entries.size();
    reply.snapshot.value = 0;
    state.require_delivery_check(image, deliver_snapshot);
    deliver(resources, std::move(image),
            kernel_view_metadata(NA_SCOPE_IMAGE_SNAPSHOT, images::protocol_uuid, NA_RIGHT_INSPECT,
                                 NA_PROCESS_RIGHT_IMAGE_INSPECT));
    return method_result::success();
}

kernel_dispatch::method_result open_debug_session(invocation_state &state, task::process_object &view,
                                                  task::process_t &caller,
                                                  const system::Process::open_debug_request &request,
                                                  system::Process::open_debug_response &reply,
                                                  capability::transfer_record_list &resources)
{
    auto &target = *view.process();
    if (!view.image_access || !view.image_access->debug_observe || !view.image_access->permits(target, caller))
        return method_result::error(EACCES);
    if (request.exec_generation != view.image_access->target_exec || request.lease_ns == 0 ||
        request.lease_ns > max_lease_ns)
        return method_result::error(EINVAL);

    auto session_state = handle_t<task::debug_session_state>::make(view.image_access, target.pid,
                                                                   request.exec_generation, request.queue_capacity);
    if (!session_state || !session_state->ring_ready())
        return method_result::error(ENOMEM);
    auto session_obj = handle_t<debug_session_object>::make(session_state);
    if (!session_obj)
        return method_result::error(ENOMEM);
    {
        uctx::RawSpinLockUninterruptibleContext guard(target.thread_list_lock);
        if (!view.image_access->permits(target, caller))
            return method_result::error(EACCES);
        if (target.exec_generation.load() != request.exec_generation)
            return method_result::error(ESTALE);
        if (target.debug_session && target.debug_session->active_for_production())
            return method_result::error(EBUSY);
        target.debug_session = session_state;
    }
    reply.session.value = 0;
    state.require_delivery_check(session_obj, [](const kobject &owner, const task::process_t &recipient) {
        const auto &s = *owner.get<debug_session_object>()->session;
        auto pin = task::pin_observation_process(s.target_pid);
        return pin && s.lease->permits(*pin->process(), recipient);
    });
    deliver(resources, std::move(session_obj),
            kernel_view_metadata(NA_SCOPE_DEBUG_SESSION, debug::protocol_uuid, NA_RIGHT_INSPECT | NA_RIGHT_WAIT, 0));
    return method_result::success();
}

kernel_dispatch::method_result open_target_address_space(invocation_state &state, task::process_object &view,
                                                         task::process_t &caller,
                                                         const system::Process::open_address_space_request &request,
                                                         system::Process::open_address_space_response &reply,
                                                         capability::transfer_record_list &resources)
{
    auto &target = *view.process();
    if (!view.image_access || !view.image_access->load_module || !view.image_access->permits(target, caller))
        return method_result::error(EACCES);
    if (request.exec_generation != view.image_access->target_exec)
        return method_result::error(ESTALE);
    auto space = handle_t<address_space_object>::make(view.image_access, target.pid, request.exec_generation);
    if (!space)
        return method_result::error(ENOMEM);
    reply.space.value = 0;
    state.require_delivery_check(space, [](const kobject &owner, const task::process_t &recipient) {
        const auto &sp = *owner.get<address_space_object>();
        auto pin = task::pin_observation_process(sp.target_pid);
        return pin && sp.lease->permits(*pin->process(), recipient);
    });
    deliver(resources, std::move(space),
            kernel_view_metadata(NA_SCOPE_ADDRESS_SPACE, addr_space::protocol_uuid, NA_RIGHT_INSPECT, 0));
    return method_result::success();
}

kernel_dispatch::method_result prepare_managed_thread(invocation_state &state, task::process_object &view,
                                                      task::process_t &caller,
                                                      const system::Process::prepare_thread_request &request,
                                                      system::Process::prepare_thread_response &reply,
                                                      const capability::transfer_record_list &in_resources,
                                                      capability::transfer_record_list &out_resources)
{
    auto &target = *view.process();
    if (!view.image_access || !view.image_access->load_module || !view.image_access->permits(target, caller))
        return method_result::error(EACCES);
    if (request.exec_generation != view.image_access->target_exec)
        return method_result::error(ESTALE);
    if (!is_user_space_pointer(request.entry) || !is_user_space_pointer(request.stack_top) ||
        !is_user_space_pointer(request.thread_pointer) || !is_user_space_pointer(request.start_arg) ||
        (request.stack_top & 0xFULL) != 0)
        return method_result::error(EINVAL);

    // Verify entry lies inside an executable VMA of target.
    bool entry_exec = false;
    {
        if (target.mm_info != nullptr)
        {
            auto *vm_info = static_cast<memory::vm::info_t *>(target.mm_info);
            uctx::RawReadLockUninterruptibleContext mappings(vm_info->vma().get_lock());
            entry_exec = vm_info->vma().executable_at_locked(request.entry);
        }
    }
    if (!entry_exec)
        return method_result::error(EINVAL);

    if (request.agent_module.value >= in_resources.size() || request.bpf_object.value >= in_resources.size() ||
        request.event_reader.value >= in_resources.size() || request.result_channel.value >= in_resources.size())
        return method_result::error(EINVAL);

    const auto &r_mod = in_resources[request.agent_module.value].resource;
    const auto &r_bpf = in_resources[request.bpf_object.value].resource;
    const auto &r_rdr = in_resources[request.event_reader.value].resource;
    const auto &r_ch = in_resources[request.result_channel.value].resource;
    if (!r_mod.object() || !r_bpf.object() || !r_rdr.object() || !r_ch.object())
        return method_result::error(EINVAL);

    auto *mod_obj = r_mod.object()->get<data_plane::memory_object>();
    auto *bpf_obj = r_bpf.object()->get<data_plane::memory_object>();
    auto *rdr_obj = r_rdr.object()->get<event_reader_object>();
    if (mod_obj == nullptr || !mod_obj->immutable() || bpf_obj == nullptr || !bpf_obj->immutable() ||
        rdr_obj == nullptr || rdr_obj->session->target_pid != target.pid ||
        rdr_obj->session->target_exec != request.exec_generation || r_ch.meta().binding != NA_BINDING_RAW_CHANNEL_END)
        return method_result::error(EACCES);

    auto tstate = handle_t<task::managed_thread_state>::make();
    if (!tstate)
        return method_result::error(ENOMEM);
    auto mthread = handle_t<managed_thread_object>::make(
        view.image_access, tstate, target.pid, request.exec_generation, request.entry, request.stack_top,
        request.thread_pointer, request.start_arg, capability::transferred_resource(khandle(r_mod.object()), r_mod.meta()),
        capability::transferred_resource(khandle(r_bpf.object()), r_bpf.meta()),
        capability::transferred_resource(khandle(r_rdr.object()), r_rdr.meta()),
        capability::transferred_resource(khandle(r_ch.object()), r_ch.meta()));
    if (!mthread)
        return method_result::error(ENOMEM);

    reply.thread.value = 0;
    state.require_delivery_check(mthread, [](const kobject &owner, const task::process_t &recipient) {
        const auto &mt = *owner.get<managed_thread_object>();
        auto pin = task::pin_observation_process(mt.target_pid);
        return pin && mt.lease->permits(*pin->process(), recipient);
    });
    deliver(out_resources, std::move(mthread),
            kernel_view_metadata(NA_SCOPE_MANAGED_THREAD, mthread_proto::protocol_uuid,
                                 NA_RIGHT_INSPECT | NA_RIGHT_WAIT, 0));
    return method_result::success();
}

namespace
{
class profile_session_object final : public kobject
{
  public:
    static constexpr type_e type_of() { return type_e::profile_session; }
    handle_t<task::profile_session_state> session;

    explicit profile_session_object(handle_t<task::profile_session_state> st)
        : kobject(type_of())
        , session(std::move(st))
    {
        if (session)
        {
            uctx::RawSpinLockUninterruptibleContext guard(session->lock);
            session->owner_object = this;
        }
    }

    ~profile_session_object() override
    {
        if (!session)
            return;
        {
            uctx::RawSpinLockUninterruptibleContext guard(session->lock);
            if (session->owner_object == this)
                session->owner_object = nullptr;
        }
        if (auto pin = task::pin_observation_process(session->target_pid))
        {
            auto &target = *pin->process();
            bool was_attached = false;
            {
                uctx::RawSpinLockUninterruptibleContext guard(target.thread_list_lock);
                if (&target.profile_session == &session)
                {
                    target.profile_session_irq.store(nullptr, std::memory_order_release);
                    target.profile_session.reset();
                    was_attached = true;
                }
            }
            if (was_attached)
            {
                session->stop_production(NA_PERF_STATE_STOPPED, NA_PERF_STOP_CLOSED, true);
                task::profile_unregister_active();
            }
        }
    }

    bool capability_is_unique() const override { return true; }

    u64 capability_signals() const noexcept override
    {
        if (!session)
            return NA_SIGNAL_READABLE;
        uctx::RawSpinLockUninterruptibleContext guard(session->lock);
        const bool has_data = session->queued_records > 0;
        const bool ended = session->state.load(std::memory_order_acquire) != NA_PERF_STATE_ACTIVE ||
                           !session->lease || !session->lease->active() ||
                           (session->deadline_ns != 0 && timer::get_high_resolution_time_ns() >= session->deadline_ns);
        return (has_data || ended) ? NA_SIGNAL_READABLE : 0;
    }
};

struct profile_session_handler
{
    kernel_dispatch::kernel_view_context &context;
    profile_session_object &obj;
    na_status_t invalid_request() { return NA_STATUS_INVALID_MESSAGE; }

    method_result read_batch(const profile_proto::read_batch_request &request,
                             profile_proto::read_batch_response &reply, const transfer_record_list &in,
                             transfer_record_list &)
    {
        auto &s = *obj.session;
        const auto &caller = *context.caller;
        if (!s.lease || caller.pid != s.lease->holder_instance ||
            caller.exec_generation.load() != s.lease->holder_exec)
            return method_result::error(EACCES);

        if (s.lease->revoked.load(std::memory_order_acquire) || !s.lease->active() ||
            s.state.load(std::memory_order_acquire) == NA_PERF_STATE_REVOKED)
        {
            const u8 reason = s.lease->revoked.load(std::memory_order_acquire) ? NA_PERF_STOP_REVOKED
                                                                               : NA_PERF_STOP_LEASE_EXPIRED;
            s.stop_production(NA_PERF_STATE_REVOKED, reason, true);
            return method_result::error(EACCES);
        }

        if (s.state.load(std::memory_order_acquire) == NA_PERF_STATE_ACTIVE && s.deadline_ns != 0 &&
            timer::get_high_resolution_time_ns() >= s.deadline_ns)
        {
            if (auto pin = task::pin_observation_process(s.target_pid))
            {
                auto &target = *pin->process();
                bool detached = false;
                {
                    uctx::RawSpinLockUninterruptibleContext guard(target.thread_list_lock);
                    if (&target.profile_session == &s)
                    {
                        target.profile_session_irq.store(nullptr, std::memory_order_release);
                        target.profile_session.reset();
                        detached = true;
                    }
                }
                s.stop_production(NA_PERF_STATE_STOPPED, NA_PERF_STOP_DURATION, false);
                if (detached)
                    task::profile_unregister_active();
            }
            else
            {
                s.stop_production(NA_PERF_STATE_STOPPED, NA_PERF_STOP_DURATION, false);
            }
        }

        if (request.buffer.value >= in.size())
            return method_result::error(EINVAL);
        const auto &buf_rec = in[request.buffer.value];
        if (!buf_rec.resource.object() || buf_rec.resource.meta().binding != NA_BINDING_MEMORY_OBJECT ||
            buf_rec.resource.meta().scope != NA_SCOPE_MEMORY_OBJECT ||
            (buf_rec.resource.meta().protocol_rights & (NA_MEMORY_RIGHT_WRITE | NA_MEMORY_RIGHT_MAP)) !=
                (NA_MEMORY_RIGHT_WRITE | NA_MEMORY_RIGHT_MAP))
            return method_result::error(EACCES);
        auto *mobj = const_cast<data_plane::memory_object *>(
            buf_rec.resource.object()->get<data_plane::memory_object>());
        if (mobj == nullptr)
            return method_result::error(EINVAL);
        if (request.offset > buf_rec.resource.meta().view_length ||
            request.capacity_bytes > buf_rec.resource.meta().view_length - request.offset)
            return method_result::error(EINVAL);

        constexpr u32 max_rec_cap =
            sizeof(na_perf_sample_header_v1_t) + NA_PERF_MAX_KERNEL_FRAMES * sizeof(u64) + NA_PERF_MAX_USER_STACK_BYTES + 16;
        auto *scratch = static_cast<byte *>(memory::MemoryAllocatorV->allocate(max_rec_cap, 64));
        if (scratch == nullptr)
            return method_result::error(ENOMEM);

        u64 written = 0;
        u64 records = 0;
        u64 next_bytes = 0;
        bool write_fault = false;

        for (;;)
        {
            u32 rec_size = 0;
            {
                uctx::RawSpinLockUninterruptibleContext guard(s.lock);
                if (s.state.load(std::memory_order_acquire) == NA_PERF_STATE_REVOKED)
                {
                    s.discard_ring_locked();
                    memory::MemoryAllocatorV->deallocate(scratch);
                    return method_result::error(EACCES);
                }
                const u32 peek = s.peek_next_record_size_locked();
                if (peek == 0)
                    break;
                if (peek > request.capacity_bytes - written || peek > max_rec_cap)
                {
                    next_bytes = peek;
                    break;
                }
                if (!s.pop_record_locked(scratch, max_rec_cap, rec_size))
                    break;
            }
            u64 actual = 0;
            if (mobj->write(buf_rec.resource.meta().view_offset + request.offset + written, scratch, rec_size,
                            actual) != NA_STATUS_OK ||
                actual != rec_size)
            {
                write_fault = true;
                break;
            }
            written += rec_size;
            ++records;
        }
        memory::MemoryAllocatorV->deallocate(scratch);

        if (write_fault && written == 0)
            return method_result::error(EFAULT);

        {
            uctx::RawSpinLockUninterruptibleContext guard(s.lock);
            if (next_bytes == 0)
                next_bytes = s.peek_next_record_size_locked();
        }
        reply.written_bytes = written;
        reply.records = records;
        reply.dropped_samples = s.dropped_samples.load(std::memory_order_relaxed);
        reply.truncated_samples = s.truncated_samples.load(std::memory_order_relaxed);
        reply.next_record_bytes = next_bytes;
        reply.state = s.state.load(std::memory_order_acquire);
        reply.stop_reason = s.stop_reason.load(std::memory_order_acquire);
        return method_result::success();
    }

    method_result stop(const profile_proto::stop_request &, profile_proto::stop_response &reply,
                       const transfer_record_list &, transfer_record_list &)
    {
        auto &s = *obj.session;
        const auto &caller = *context.caller;
        if (!s.lease || caller.pid != s.lease->holder_instance ||
            caller.exec_generation.load() != s.lease->holder_exec)
            return method_result::error(EACCES);

        if (auto pin = task::pin_observation_process(s.target_pid))
        {
            auto &target = *pin->process();
            bool detached = false;
            {
                uctx::RawSpinLockUninterruptibleContext guard(target.thread_list_lock);
                if (&target.profile_session == &s)
                {
                    target.profile_session_irq.store(nullptr, std::memory_order_release);
                    target.profile_session.reset();
                    detached = true;
                }
            }
            s.stop_production(NA_PERF_STATE_STOPPED, NA_PERF_STOP_USER, false);
            if (detached)
                task::profile_unregister_active();
        }
        else
        {
            s.stop_production(NA_PERF_STATE_STOPPED, NA_PERF_STOP_USER, false);
        }
        reply.stop_reason = s.stop_reason.load(std::memory_order_acquire);
        return method_result::success();
    }

    method_result status(const profile_proto::status_request &, profile_proto::status_response &reply,
                         const transfer_record_list &, transfer_record_list &)
    {
        auto &s = *obj.session;
        const auto &caller = *context.caller;
        if (!s.lease || caller.pid != s.lease->holder_instance ||
            caller.exec_generation.load() != s.lease->holder_exec)
            return method_result::error(EACCES);
        if (s.state.load(std::memory_order_acquire) == NA_PERF_STATE_ACTIVE && s.deadline_ns != 0 &&
            timer::get_high_resolution_time_ns() >= s.deadline_ns)
        {
            s.stop_production(NA_PERF_STATE_STOPPED, NA_PERF_STOP_DURATION, false);
        }
        reply.state = s.state.load(std::memory_order_acquire);
        reply.stop_reason = s.stop_reason.load(std::memory_order_acquire);
        reply.samples = s.samples.load(std::memory_order_relaxed);
        reply.dropped_samples = s.dropped_samples.load(std::memory_order_relaxed);
        reply.truncated_samples = s.truncated_samples.load(std::memory_order_relaxed);
        return method_result::success();
    }
};

na_status_t dispatch_profile_session(kernel_dispatch::kernel_view_context &ctx, profile_session_object &obj)
{
    if (!ctx.caller)
        return NA_STATUS_ACCESS_DENIED;
    profile_session_handler handler{ctx, obj};
    return profile_proto::ProfileSessionKernelDispatcher::dispatch(handler, ctx.state, ctx.method_id, ctx.request,
                                                                   ctx.resources);
}
} // namespace

kernel_dispatch::method_result open_profile_session(invocation_state &state, task::process_object &view,
                                                    task::process_t &caller,
                                                    const system::Process::open_profile_request &request,
                                                    system::Process::open_profile_response &reply,
                                                    capability::transfer_record_list &resources)
{
    auto &target = *view.process();
    if (!view.image_access || !view.image_access->profile || !view.image_access->permits(target, caller))
        return method_result::error(EACCES);

    if (request.mode_mask == 0 || (request.mode_mask & ~(NA_PERF_MODE_USER | NA_PERF_MODE_KERNEL)) != 0)
        return method_result::error(EINVAL);
    if ((request.mode_mask & NA_PERF_MODE_KERNEL) != 0 && !view.image_access->profile_kernel)
        return method_result::error(EACCES);
    if (request.sample_hz > task::profile_session_state::max_sample_hz ||
        request.user_stack_bytes > NA_PERF_MAX_USER_STACK_BYTES ||
        request.kernel_max_frames > NA_PERF_MAX_KERNEL_FRAMES || request.duration_ns > max_lease_ns)
        return method_result::error(EINVAL);
    if (request.tids.count > task::profile_session_state::max_filter_tids ||
        request.cpus.count > task::profile_session_state::max_filter_cpus)
        return method_result::error(EINVAL);
    for (u32 i = 0; i < request.cpus.count; ++i)
    {
        if (request.cpus.data[i] >= arch::cpu::max_cpu_support)
            return method_result::error(EINVAL);
    }

    const u32 eff_hz = request.sample_hz == 0 ? 99 : request.sample_hz;
    const u64 now = timer::get_high_resolution_time_ns();
    const u64 dur = request.duration_ns == 0 ? max_lease_ns : request.duration_ns;
    const u64 deadline = (dur > UINT64_MAX - now) ? view.image_access->deadline
                                                  : ((now + dur < view.image_access->deadline) ? (now + dur)
                                                                                               : view.image_access->deadline);

    auto pstate = handle_t<task::profile_session_state>::make(
        view.image_access, target.pid, request.exec_generation, request.mapping_generation, eff_hz, deadline,
        request.mode_mask, request.user_stack_bytes, request.kernel_max_frames);
    if (!pstate || !pstate->ring_ready())
        return method_result::error(ENOMEM);
    pstate->tid_count = request.tids.count;
    for (u32 i = 0; i < request.tids.count; ++i)
        pstate->filter_tids[i] = request.tids.data[i];
    pstate->cpu_count = request.cpus.count;
    for (u32 i = 0; i < request.cpus.count; ++i)
        pstate->filter_cpus[i] = request.cpus.data[i];

    auto pobj = handle_t<profile_session_object>::make(pstate);
    if (!pobj)
        return method_result::error(ENOMEM);

    // Validate requested TIDs belong to target process before taking thread_list_lock.
    for (u32 i = 0; i < request.tids.count; ++i)
    {
        if (task::find_tid(&target, request.tids.data[i]) == nullptr)
            return method_result::error(ENOENT);
    }

    {
        uctx::RawSpinLockUninterruptibleContext guard(target.thread_list_lock);
        if (!view.image_access->permits(target, caller) || target.mm_info == nullptr)
            return method_result::error(EACCES);
        if (target.exec_generation.load(std::memory_order_acquire) != request.exec_generation)
            return method_result::error(ESTALE);
        auto *vm_info = static_cast<memory::vm::info_t *>(target.mm_info);
        {
            uctx::RawReadLockUninterruptibleContext mappings(vm_info->vma().get_lock());
            if (vm_info->vma().mapping_generation_locked() != request.mapping_generation)
                return method_result::error(ESTALE);
        }
        if (target.profile_session && target.profile_session->active_for_production())
            return method_result::error(EBUSY);
        target.profile_session = pstate;
        target.profile_session_irq.store(&pstate, std::memory_order_release);
    }
    task::profile_register_active();

    reply.session.value = 0;
    reply.exec_generation = request.exec_generation;
    reply.mapping_generation = request.mapping_generation;
    reply.effective_sample_hz = eff_hz;
    state.require_delivery_check(pobj, [](const kobject &owner, const task::process_t &recipient) {
        const auto &s = *owner.get<profile_session_object>()->session;
        auto pin = task::pin_observation_process(s.target_pid);
        return pin && s.lease->profile && s.lease->permits(*pin->process(), recipient);
    });
    deliver(resources, std::move(pobj),
            kernel_view_metadata(NA_SCOPE_PROFILE_SESSION, profile_proto::protocol_uuid,
                                 NA_RIGHT_INSPECT | NA_RIGHT_WAIT, 0));
    return method_result::success();
}

kernel_dispatch::kernel_view_route_table observation_kernel_view_routes() noexcept
{
    static constexpr kernel_dispatch::kernel_view_route routes[] = {
        kernel_dispatch::make_kernel_view_route<authority, dispatch_policy>(NA_SCOPE_PROCESS_OBSERVATION,
                                                                            policy::descriptor),
        kernel_dispatch::make_kernel_view_route<snapshot, dispatch_snapshot>(NA_SCOPE_IMAGE_SNAPSHOT,
                                                                             images::descriptor),
        kernel_dispatch::make_kernel_view_route<debug_session_object, dispatch_debug_session>(NA_SCOPE_DEBUG_SESSION,
                                                                                              debug::descriptor),
        kernel_dispatch::make_kernel_view_route<event_reader_object, dispatch_event_reader>(NA_SCOPE_EVENT_READER,
                                                                                            reader_proto::descriptor),
        kernel_dispatch::make_kernel_view_route<address_space_object, dispatch_address_space>(NA_SCOPE_ADDRESS_SPACE,
                                                                                              addr_space::descriptor),
        kernel_dispatch::make_kernel_view_route<address_region_object, dispatch_address_region>(
            NA_SCOPE_ADDRESS_REGION, addr_region::descriptor),
        kernel_dispatch::make_kernel_view_route<managed_thread_object, dispatch_managed_thread>(
            NA_SCOPE_MANAGED_THREAD, mthread_proto::descriptor),
        kernel_dispatch::make_kernel_view_route<profile_session_object, dispatch_profile_session>(
            NA_SCOPE_PROFILE_SESSION, profile_proto::descriptor),
    };
    return {routes, 8};
}
} // namespace naos::ipc

void task::publish_process_observation()
{
    constexpr char uri[] = NAOS_SERVICE_PROCESS_OBSERVATION;
    auto root = handle_t<naos::ipc::authority>::make();
    auto meta = naos::ipc::dispatch_detail::kernel_view_metadata(
        NA_SCOPE_PROCESS_OBSERVATION, naos::system::ProcessObservation::protocol_uuid,
        NA_RIGHT_TRANSFER | NA_RIGHT_DUPLICATE | NA_RIGHT_INSPECT | NA_RIGHT_WAIT, 0);
    if (!root || service::register_kernel_service(uri, sizeof(uri) - 1, std::move(root), meta) != 0)
        KLOG_PANIC("unable to publish process observation service");
}
