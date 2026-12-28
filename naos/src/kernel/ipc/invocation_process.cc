#include "invocation_handlers.hpp"
#include "invocation_observation.hpp"
#include "invocation_region_support.hpp"
#include "kernel/arch/klib.hpp"
#include "kernel/cpu.hpp"
#include "kernel/errno.hpp"
#include "kernel/ipc/channel.hpp"
#include "kernel/ipc/invocation.hpp"
#include "kernel/log.hpp"
#include "kernel/mm/data_plane.hpp"
#include "kernel/mm/memory.hpp"
#include "kernel/mm/new.hpp"
#include "kernel/task.hpp"
#include "kernel/terminal.hpp"
#include "kernel/terminal_views.hpp"
#include "kernel/timer.hpp"
#include "kernel/ucontext.hpp"
#include "kernel/usercopy.hpp"
#include "naos/generated/system/MemoryObject.hpp"
#include "naos/generated/system/Process.hpp"
#include "naos/generated/system/Process_kernel_dispatch.hpp"
#include "naos/generated/system/TerminalJobControl.hpp"
#include "naos/generated/system_uapi.h"
#include <limits>
#include <memory>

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
using dispatch_detail::request_region_object;
using dispatch_detail::status_sample_sequence;

void fill_process_status(naos::system::Process::ProcessStatus &encoded, task::process_t *process)
{
    task::memory_accounting_t accounting;
    task::get_process_memory_accounting(process, accounting);
    encoded.sample_sequence = status_sample_sequence.fetch_add(1, std::memory_order_relaxed) + 1;
    encoded.sample_time_ns = timer::get_high_resolution_time_ns();
    encoded.sample_time_us = encoded.sample_time_ns / 1000;
    encoded.clock_domain = timer::high_resolution_time_is_cross_cpu_monotonic() ? 1 : 2 + cpu::current().id();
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
    encoded.validity = NA_PROCESS_STATUS_VALIDITY_HAS_SAMPLE_TIME | NA_PROCESS_STATUS_VALIDITY_HAS_INSTANCE_ID |
                       NA_PROCESS_STATUS_VALIDITY_HAS_START_TIME | NA_PROCESS_STATUS_VALIDITY_HAS_CAPABILITY_COUNT |
                       NA_PROCESS_STATUS_VALIDITY_HAS_CONTEXT_SWITCHES | NA_PROCESS_STATUS_VALIDITY_HAS_IPC_CALLS |
                       NA_PROCESS_STATUS_VALIDITY_HAS_THREAD_STATE_COUNTS;
}

void fill_thread_status(naos::system::Process::ThreadStatus &encoded, const task::thread_snapshot_entry &thread)
{
    encoded.tid = thread.tid;
    encoded.state = static_cast<u64>(thread.state);
    encoded.attributes = thread.attributes;
    encoded.cpu_id = thread.cpu_id;
    encoded.static_priority = thread.static_priority;
    encoded.dynamic_priority = thread.dynamic_priority;
    encoded.user_time_us = thread.user_time_us;
    encoded.system_time_us = thread.system_time_us;
    encoded.cpu_affinity_mask = thread.cpu_affinity_mask;
    encoded.runnable_time_ns = thread.runnable_time_ns;
    encoded.blocked_time_ns = thread.blocked_time_ns;
    encoded.context_switches = thread.context_switches;
    encoded.voluntary_context_switches = thread.voluntary_context_switches;
    encoded.involuntary_context_switches = thread.involuntary_context_switches;
    encoded.wait_reason = thread.wait_reason;
    encoded.validity = thread.validity;
    encoded.page_faults = thread.page_faults;
    encoded.syscalls = thread.syscalls;
    encoded.ipc_calls = thread.ipc_calls;
    encoded.wakeups = thread.wakeups;
    encoded.preemptions = thread.preemptions;
    encoded.migrations_in = thread.migrations_in;
    encoded.migrations_out = thread.migrations_out;
    encoded.name_offset = 0;
    encoded.name_bytes = 0;
}

i64 ensure_process_started(task::process_t *process)
{
    if (process == nullptr)
        return EINVAL;

    const auto state = process->start_state.load(std::memory_order_acquire);
    if (state == task::process_start_state::started)
        return 0;
    if (state == task::process_start_state::aborted)
        return EBUSY;

    i64 error = 0;
    if (task::start_process(process, &error))
        return 0;

    // Concurrent duplicate Process.start calls race on the one-shot state
    // transition. A loser observes the winner's committed state as success.
    if (process->start_state.load(std::memory_order_acquire) == task::process_start_state::started)
        return 0;
    return error == 0 ? EBUSY : error;
}

struct process_kernel_handler
{
    invocation_state &state;
    task::process_object &view;
    task::process_t *target;
    task::process_t *caller;
    u64 protocol_rights;
    void *dispatch_context;
    bool (*defer_process_wait)(void *, task::wait_queue_t &);
    void (*cancel_process_wait)(void *);

    na_status_t invalid_request() { return NA_STATUS_INVALID_MESSAGE; }

    kernel_dispatch::method_result snapshot_images(const system::Process::snapshot_images_request &,
                                                   system::Process::snapshot_images_response &response,
                                                   const capability::transfer_record_list &,
                                                   capability::transfer_record_list &resources)
    {
        if (!view.image_access || !caller)
            return kernel_dispatch::method_result::error(EACCES);
        return capture_images(state, view, *caller, response, resources);
    }

    template <typename Response>
    static void fill_wait_response(Response &response, i64 status, process_id pid, const task::statistics_t &statistics)
    {
        response.status = status;
        response.pid = pid;
        response.user_time_us = statistics.user_time;
        response.system_time_us = statistics.sys_time;
        response.page_faults = statistics.page_faults;
        response.peak_rss_pages = statistics.peak_rss_pages;
        response.page_size = memory::page_size;
        response.user_stack_pages = statistics.user_stack_pages;
        response.signals_delivered = statistics.signals_delivered;
        response.voluntary_context_switches = statistics.voluntary_context_switches;
        response.involuntary_context_switches = statistics.involuntary_context_switches;
        response.text_pages = statistics.text_pages;
        response.resident_pages = statistics.resident_pages;
    }

    template <typename Response, typename Wait>
    kernel_dispatch::method_result wait_common(Response &response, flag_t flags, task::wait_queue_t &queue, Wait &&wait)
    {
        const bool blocking = (flags & NA_PROCESS_WAIT_FLAG_NOHANG) == 0;
        const auto effective_flags = blocking ? flags | NA_PROCESS_WAIT_FLAG_NOHANG : flags;
        i64 status = 0;
        process_id waited_pid = 0;
        task::statistics_t statistics{};

        auto run_wait = [&] {
            status = 0;
            waited_pid = 0;
            statistics = {};
            return wait(effective_flags, status, waited_pid, statistics);
        };

        if (state.execution_interrupted())
            return kernel_dispatch::method_result::interrupted();
        auto result = run_wait();
        if (result == 0 && blocking && waited_pid == 0)
        {
            if (state.execution_interrupted())
                return kernel_dispatch::method_result::interrupted();
            if (defer_process_wait == nullptr || !defer_process_wait(dispatch_context, queue))
                return state.execution_interrupted() ? kernel_dispatch::method_result::interrupted()
                                                     : kernel_dispatch::method_result::error(ENOMEM);

            // Subscribe before rechecking so a state transition between the
            // first check and registration cannot strand this invocation.
            result = run_wait();
            if (state.execution_interrupted())
            {
                if (cancel_process_wait != nullptr)
                    cancel_process_wait(dispatch_context);
                return kernel_dispatch::method_result::interrupted();
            }
            if (result == 0 && waited_pid == 0)
                return kernel_dispatch::method_result::deferred_reply();
            if (cancel_process_wait != nullptr)
                cancel_process_wait(dispatch_context);
        }

        if (result != 0)
            return kernel_dispatch::method_result::error(result < 0 ? result : -result);
        fill_wait_response(response, status, waited_pid, statistics);
        return kernel_dispatch::method_result::success();
    }

    kernel_dispatch::method_result wait(const naos::system::Process::wait_request &request,
                                        naos::system::Process::wait_response &response,
                                        const capability::transfer_record_list &, capability::transfer_record_list &)
    {
        return wait_common(response, static_cast<flag_t>(request.flags), target->wait_queue,
                           [this](flag_t flags, i64 &status, process_id &waited_pid, task::statistics_t &statistics) {
                               return task::wait_process_handle(caller, target, flags, status, waited_pid, statistics);
                           });
    }

    kernel_dispatch::method_result wait_children(const naos::system::Process::wait_children_request &request,
                                                 naos::system::Process::wait_children_response &response,
                                                 const capability::transfer_record_list &,
                                                 capability::transfer_record_list &)
    {
        if (target != caller)
            return kernel_dispatch::method_result::error(EACCES);
        return wait_common(
            response, static_cast<flag_t>(request.flags), caller->child_wait_queue,
            [this, &request](flag_t flags, i64 &status, process_id &waited_pid, task::statistics_t &statistics) {
                return task::wait_process_children(caller, request.pid, flags, status, waited_pid, statistics);
            });
    }

    kernel_dispatch::method_result
    wait_children_with_process_io(const naos::system::Process::wait_children_with_process_io_request &request,
                                  naos::system::Process::wait_children_with_process_io_response &response,
                                  const capability::transfer_record_list &,
                                  capability::transfer_record_list &response_resources)
    {
        if (target != caller)
            return kernel_dispatch::method_result::error(EACCES);
        khandle waited_process;
        auto result = wait_common(response, static_cast<flag_t>(request.flags), caller->child_wait_queue,
                                  [this, &request, &waited_process](flag_t flags, i64 &status, process_id &waited_pid,
                                                                    task::statistics_t &statistics) {
                                      auto *output = std::addressof(waited_process);
                                      return task::wait_process_children(caller, request.pid, flags, status, waited_pid,
                                                                         statistics, output);
                                  });
        if (result.kind != kernel_dispatch::method_result_kind::reply)
            return result;
        if (!waited_process)
        {
            auto caller_capability = handle_t<task::process_object>::make(caller);
            if (!caller_capability)
                return kernel_dispatch::method_result::error(ENOMEM);
            waited_process = caller_capability.as<kobject>();
        }

        response.waited_process.value = 0;
        auto metadata = kernel_view_metadata(NA_SCOPE_PROCESS, naos::system::Process::protocol_uuid,
                                             NA_RIGHT_DUPLICATE | NA_RIGHT_TRANSFER | NA_RIGHT_INSPECT,
                                             NA_PROTOCOL_RIGHT_INVOKE | NA_PROCESS_RIGHT_INSPECT);
        response_resources.push_back(capability::transfer_record(
            NA_HANDLE_INVALID, true, capability::transferred_resource(std::move(waited_process), metadata)));
        return result;
    }

    kernel_dispatch::method_result get_info(const naos::system::Process::get_info_request &,
                                            naos::system::Process::get_info_response &response,
                                            const capability::transfer_record_list &,
                                            capability::transfer_record_list &)
    {
        response.pid = target->pid;
        response.parent_pid = target->parent_pid;
        response.attributes = target->attributes.load();
        response.return_value = target->ret_val;
        response.instance_id = target->pid;
        response.start_state = static_cast<u8>(target->start_state.load(std::memory_order_acquire));
        response.reaped = target->reaped();
        return kernel_dispatch::method_result::success();
    }

    kernel_dispatch::method_result terminate(const naos::system::Process::terminate_request &request,
                                             naos::system::Process::terminate_response &,
                                             const capability::transfer_record_list &,
                                             capability::transfer_record_list &)
    {
        const bool is_admin = (protocol_rights & NA_PROCESS_RIGHT_SCHED_ELEVATE) != 0;
        if (caller == nullptr || (!is_admin && target->parent_pid != caller->pid))
            return kernel_dispatch::method_result::error(EACCES);
        if (request.mode != 1 && request.mode != 2)
            return kernel_dispatch::method_result::error(EINVAL);
        if (target->reaped() ||
            (target->attributes.load(std::memory_order_acquire) & task::process_attributes::no_thread) != 0)
            return kernel_dispatch::method_result::error(ENOENT);
        if (target->start_state.load(std::memory_order_acquire) == task::process_start_state::unstarted)
        {
            if (request.mode == 1)
                return kernel_dispatch::method_result::success();
            task::abort_unstarted_process(target);
            if (target->start_state.load(std::memory_order_acquire) == task::process_start_state::aborted)
                return kernel_dispatch::method_result::success();
        }
        const auto signal = request.mode == 1 ? task::signal::sigterm : task::signal::sigkill;
        target->signal_pack.send(target, signal, 0, 0, 0);
        return kernel_dispatch::method_result::success();
    }

    kernel_dispatch::method_result get_status(const naos::system::Process::get_status_request &request,
                                              naos::system::Process::get_status_response &response,
                                              capability::transfer_record_list &resources,
                                              capability::transfer_record_list &)
    {
        u64 region_offset = 0;
        auto *region =
            request_region_object(resources, request.buffer.value, NA_MEMORY_RIGHT_MAP | NA_MEMORY_RIGHT_WRITE, 0,
                                  request.size, region_offset);
        if (region == nullptr || !region->writable(region_offset, request.size))
            return kernel_dispatch::method_result::error(EINVAL);
        fill_process_status(response.value, target);
        const auto status = task::read_process_name(target, *region, request.size, response.value.name_bytes,
                                                    response.value.name_required_bytes);
        if (status != NA_STATUS_OK && status != NA_STATUS_BUFFER_TOO_SMALL)
            return kernel_dispatch::method_result::error(status);
        return kernel_dispatch::method_result::success();
    }

    kernel_dispatch::method_result get_command_line(const naos::system::Process::get_command_line_request &request,
                                                    naos::system::Process::get_command_line_response &response,
                                                    capability::transfer_record_list &resources,
                                                    capability::transfer_record_list &)
    {
        u64 region_offset = 0;
        auto *region =
            request_region_object(resources, request.buffer.value, NA_MEMORY_RIGHT_MAP | NA_MEMORY_RIGHT_WRITE, 0,
                                  request.size, region_offset);
        if (region == nullptr || !region->writable(region_offset, request.size))
            return kernel_dispatch::method_result::error(EINVAL);
        const auto status = task::read_process_command_line(target, *region, request.size, response.actual_bytes,
                                                            response.required_bytes);
        if (status != NA_STATUS_OK && status != NA_STATUS_BUFFER_TOO_SMALL)
            return kernel_dispatch::method_result::error(status);
        return kernel_dispatch::method_result::success();
    }

    kernel_dispatch::method_result list_threads(const naos::system::Process::list_threads_request &request,
                                                naos::system::Process::list_threads_response &response,
                                                capability::transfer_record_list &resources,
                                                capability::transfer_record_list &)
    {
        u64 region_offset = 0;
        auto *region =
            request_region_object(resources, request.buffer.value, NA_MEMORY_RIGHT_MAP | NA_MEMORY_RIGHT_WRITE, 0,
                                  request.size, region_offset);
        if (region == nullptr || !region->writable(region_offset, request.size))
            return kernel_dispatch::method_result::error(EINVAL);

        freelibcxx::vector<task::thread_snapshot_entry> entries(memory::KernelAllocatorV);
        thread_id next_tid = 0;
        const auto snapshot_status = task::open_thread_snapshot(target, request.after_tid, 32, entries, next_tid);
        if (snapshot_status != 0)
            return kernel_dispatch::method_result::error(snapshot_status);

        response.next_after_tid = next_tid;
        response.sample_sequence = status_sample_sequence.fetch_add(1, std::memory_order_relaxed) + 1;
        response.sample_time_ns = entries.empty() ? timer::get_high_resolution_time_ns() : entries[0].sample_time_ns;
        response.clock_domain =
            entries.empty() ? (timer::high_resolution_time_is_cross_cpu_monotonic() ? 1 : 2 + cpu::current().id())
                            : entries[0].clock_domain;
        u64 required_name_bytes = 0;
        for (const auto &entry : entries)
        {
            const u64 entry_name_bytes = strlen(entry.name) + 1;
            if (required_name_bytes > ~u64(0) - entry_name_bytes)
                return kernel_dispatch::method_result::error(EOVERFLOW);
            required_name_bytes += entry_name_bytes;
        }
        response.name_required_bytes = required_name_bytes;
        const bool names_fit = request.size >= required_name_bytes;
        response.name_bytes = names_fit ? required_name_bytes : 0;
        response.threads.data = response.threads_storage.data();
        response.threads.count = static_cast<u32>(entries.size());
        u64 name_offset = 0;
        for (u32 index = 0; index < response.threads.count; index++)
        {
            fill_thread_status(response.threads.data[index], entries[index]);
            if (names_fit)
            {
                const u64 entry_name_bytes = strlen(entries[index].name) + 1;
                u64 written = 0;
                if (region->write(region_offset + name_offset, reinterpret_cast<const byte *>(entries[index].name),
                                  entry_name_bytes, written) != NA_STATUS_OK ||
                    written != entry_name_bytes)
                    return kernel_dispatch::method_result::error(EINVAL);
                response.threads.data[index].name_offset = name_offset;
                response.threads.data[index].name_bytes = entry_name_bytes;
                name_offset += entry_name_bytes;
            }
        }
        return kernel_dispatch::method_result::success();
    }

    kernel_dispatch::method_result get_job_control_info(const naos::system::Process::get_job_control_info_request &,
                                                        naos::system::Process::get_job_control_info_response &response,
                                                        const capability::transfer_record_list &,
                                                        capability::transfer_record_list &)
    {
        task::job_control_info info{};
        if (!task::get_job_control_info(target, info))
            return kernel_dispatch::method_result::error(EINVAL);
        response.session = static_cast<i64>(info.session);
        response.process_group = static_cast<i64>(info.process_group);
        response.foreground_process_group = static_cast<i64>(info.foreground_process_group);
        response.has_controlling_tty = info.has_controlling_tty ? 1 : 0;
        return kernel_dispatch::method_result::success();
    }

    kernel_dispatch::method_result
    get_controlling_terminal(const naos::system::Process::get_controlling_terminal_request &,
                             naos::system::Process::get_controlling_terminal_response &response,
                             const capability::transfer_record_list &, capability::transfer_record_list &)
    {
        if (target != caller)
            return kernel_dispatch::method_result::error(EACCES);
        na_terminal_locator_t locator{};
        if (!task::get_controlling_terminal_locator(target, locator))
            return kernel_dispatch::method_result::error(ENXIO);
        response.terminal_id = locator.terminal_id;
        response.generation = locator.generation;
        for (u64 index = 0; index < response.token.size(); index++)
            response.token[index] = locator.token[index];
        return kernel_dispatch::method_result::success();
    }

    kernel_dispatch::method_result set_session(const naos::system::Process::set_session_request &,
                                               naos::system::Process::set_session_response &response,
                                               const capability::transfer_record_list &,
                                               capability::transfer_record_list &)
    {
        if (target != caller)
        {
            if (caller == nullptr || target->parent_pid != caller->pid ||
                target->start_state.load(std::memory_order_acquire) != task::process_start_state::unstarted)
                return kernel_dispatch::method_result::error(EACCES);
        }
        const auto session = task::setsid(target);
        if (session < 0)
            return kernel_dispatch::method_result::error(session);
        response.session = session;
        return kernel_dispatch::method_result::success();
    }

    kernel_dispatch::method_result get_process_group(const naos::system::Process::get_process_group_request &,
                                                     naos::system::Process::get_process_group_response &response,
                                                     const capability::transfer_record_list &,
                                                     capability::transfer_record_list &)
    {
        task::job_control_info info{};
        if (!task::get_job_control_info(target, info))
            return kernel_dispatch::method_result::error(EINVAL);
        response.process_group = static_cast<i64>(info.process_group);
        return kernel_dispatch::method_result::success();
    }

    kernel_dispatch::method_result get_session(const naos::system::Process::get_session_request &,
                                               naos::system::Process::get_session_response &response,
                                               const capability::transfer_record_list &,
                                               capability::transfer_record_list &)
    {
        task::job_control_info info{};
        if (!task::get_job_control_info(target, info))
            return kernel_dispatch::method_result::error(EINVAL);
        response.session = static_cast<i64>(info.session);
        return kernel_dispatch::method_result::success();
    }

    kernel_dispatch::method_result set_process_group(const naos::system::Process::set_process_group_request &request,
                                                     naos::system::Process::set_process_group_response &,
                                                     const capability::transfer_record_list &,
                                                     capability::transfer_record_list &)
    {
        if (request.process_group < 0)
            return kernel_dispatch::method_result::error(EINVAL);
        const auto result = task::setpgid(caller, target->pid, static_cast<group_id>(request.process_group));
        return result == 0 ? kernel_dispatch::method_result::success() : kernel_dispatch::method_result::error(result);
    }

    kernel_dispatch::method_result start(const naos::system::Process::start_request &,
                                         naos::system::Process::start_response &,
                                         const capability::transfer_record_list &, capability::transfer_record_list &)
    {
        if (caller == nullptr || target->parent_pid != caller->pid)
            return kernel_dispatch::method_result::error(EACCES);
        // Process.start is idempotent so a caller can safely retry when the
        // invocation reply is lost after the kernel committed the start.
        const auto error = ensure_process_started(target);
        return error == 0 ? kernel_dispatch::method_result::success() : kernel_dispatch::method_result::error(error);
    }

    kernel_dispatch::method_result open_debug(const naos::system::Process::open_debug_request &request,
                                              naos::system::Process::open_debug_response &response,
                                              const capability::transfer_record_list &,
                                              capability::transfer_record_list &out_resources)
    {
        if (caller == nullptr)
            return kernel_dispatch::method_result::error(EACCES);
        return open_debug_session(state, view, *caller, request, response, out_resources);
    }

    kernel_dispatch::method_result open_address_space(const naos::system::Process::open_address_space_request &request,
                                                      naos::system::Process::open_address_space_response &response,
                                                      const capability::transfer_record_list &,
                                                      capability::transfer_record_list &out_resources)
    {
        if (caller == nullptr)
            return kernel_dispatch::method_result::error(EACCES);
        return open_target_address_space(state, view, *caller, request, response, out_resources);
    }

    kernel_dispatch::method_result prepare_thread(const naos::system::Process::prepare_thread_request &request,
                                                  naos::system::Process::prepare_thread_response &response,
                                                  const capability::transfer_record_list &in_resources,
                                                  capability::transfer_record_list &out_resources)
    {
        if (caller == nullptr)
            return kernel_dispatch::method_result::error(EACCES);
        return prepare_managed_thread(state, view, *caller, request, response, in_resources, out_resources);
    }

    kernel_dispatch::method_result open_profile(const naos::system::Process::open_profile_request &request,
                                                naos::system::Process::open_profile_response &response,
                                                const capability::transfer_record_list &,
                                                capability::transfer_record_list &out_resources)
    {
        if (caller == nullptr)
            return kernel_dispatch::method_result::error(EACCES);
        return open_profile_session(state, view, *caller, request, response, out_resources);
    }

    kernel_dispatch::method_result set_cpu_affinity(const naos::system::Process::set_cpu_affinity_request &request,
                                                    naos::system::Process::set_cpu_affinity_response &response,
                                                    const capability::transfer_record_list &,
                                                    capability::transfer_record_list &)
    {
        u64 effective_mask = 0;
        const auto err = task::set_process_cpu_affinity(target, request.tid, request.cpu_mask, effective_mask);
        if (err != 0)
            return kernel_dispatch::method_result::error(err);
        response.effective_mask = effective_mask;
        return kernel_dispatch::method_result::success();
    }

    kernel_dispatch::method_result get_cpu_affinity(const naos::system::Process::get_cpu_affinity_request &request,
                                                    naos::system::Process::get_cpu_affinity_response &response,
                                                    const capability::transfer_record_list &,
                                                    capability::transfer_record_list &)
    {
        u64 cpu_mask = 0;
        u64 online_mask = 0;
        const auto err = task::get_process_cpu_affinity(target, request.tid, cpu_mask, online_mask);
        if (err != 0)
            return kernel_dispatch::method_result::error(err);
        response.cpu_mask = cpu_mask;
        response.online_mask = online_mask;
        return kernel_dispatch::method_result::success();
    }

    kernel_dispatch::method_result set_nice(const naos::system::Process::set_nice_request &request,
                                            naos::system::Process::set_nice_response &response,
                                            const capability::transfer_record_list &,
                                            capability::transfer_record_list &)
    {
        const bool allow_elevate = (protocol_rights & NA_PROCESS_RIGHT_SCHED_ELEVATE) != 0;
        i32 effective_nice = 0;
        const auto err = task::set_process_nice(target, request.tid, request.nice, allow_elevate, effective_nice);
        if (err != 0)
            return kernel_dispatch::method_result::error(err);
        response.effective_nice = effective_nice;
        return kernel_dispatch::method_result::success();
    }

    kernel_dispatch::method_result get_credentials(const naos::system::Process::get_credentials_request &,
                                                   naos::system::Process::get_credentials_response &response,
                                                   const capability::transfer_record_list &,
                                                   capability::transfer_record_list &)
    {
        task::process_credentials_t cred{};
        const auto err = task::get_process_credentials(target, cred);
        if (err != 0)
            return kernel_dispatch::method_result::error(err);
        response.ruid = cred.ruid;
        response.euid = cred.euid;
        response.suid = cred.suid;
        response.rgid = cred.rgid;
        response.egid = cred.egid;
        response.sgid = cred.sgid;
        response.flags = cred.flags;
        response.cred_generation = cred.cred_generation;
        const u32 group_count = cred.group_count < NA_PROCESS_MAX_GROUPS ? cred.group_count : NA_PROCESS_MAX_GROUPS;
        for (u32 i = 0; i < group_count; ++i)
            response.groups_storage[i] = cred.groups[i];
        response.groups.data = response.groups_storage.data();
        response.groups.count = group_count;
        return kernel_dispatch::method_result::success();
    }

    kernel_dispatch::method_result set_credentials(const naos::system::Process::set_credentials_request &request,
                                                   naos::system::Process::set_credentials_response &response,
                                                   const capability::transfer_record_list &,
                                                   capability::transfer_record_list &)
    {
        if (caller == nullptr)
            return kernel_dispatch::method_result::error(EACCES);
        task::process_credentials_update_t update{};
        update.mask = request.mask;
        update.ruid = request.ruid;
        update.euid = request.euid;
        update.suid = request.suid;
        update.rgid = request.rgid;
        update.egid = request.egid;
        update.sgid = request.sgid;
        update.flags = request.flags;
        update.group_count = request.groups.count;
        if (update.group_count > NA_PROCESS_MAX_GROUPS)
            return kernel_dispatch::method_result::error(EINVAL);
        if (update.group_count > 0 && request.groups.data == nullptr)
            return kernel_dispatch::method_result::error(EINVAL);
        for (u32 i = 0; i < update.group_count; ++i)
            update.groups[i] = request.groups.data[i];
        u64 new_gen = 0;
        const auto err = task::set_process_credentials(caller, target, update, new_gen);
        if (err != 0)
            return kernel_dispatch::method_result::error(err);
        response.cred_generation = new_gen;
        return kernel_dispatch::method_result::success();
    }

    kernel_dispatch::method_result set_oom_score_adj(const naos::system::Process::set_oom_score_adj_request &request,
                                                     naos::system::Process::set_oom_score_adj_response &response,
                                                     const capability::transfer_record_list &,
                                                     capability::transfer_record_list &)
    {
        if (request.score_adj < -1000 || request.score_adj > 1000)
            return kernel_dispatch::method_result::error(EINVAL);
        task::process_credentials_t cred{};
        const bool is_root = caller != nullptr && task::get_process_credentials(caller, cred) == 0 && cred.euid == 0;
        const bool allow_elevate = (protocol_rights & NA_PROCESS_RIGHT_SCHED_ELEVATE) != 0 || is_root;
        if (request.score_adj < 0 && !allow_elevate)
            return kernel_dispatch::method_result::error(EACCES);
        if (!task::set_process_oom_score_adj(target->pid, static_cast<i16>(request.score_adj)))
            return kernel_dispatch::method_result::error(EINVAL);
        response.effective_score_adj = request.score_adj;
        return kernel_dispatch::method_result::success();
    }
};

na_status_t publish_process_call(invocation_state &state, task::process_object &process, u64 method_id,
                                 const freelibcxx::vector<byte> &request, capability::transfer_record_list &resources,
                                 task::process_t *caller, u64 protocol_rights, void *dispatch_context,
                                 bool (*defer_process_wait)(void *, task::wait_queue_t &),
                                 void (*cancel_process_wait)(void *))
{
    auto *target = process.process();
    if (target == nullptr)
        return NA_STATUS_OBJECT_REVOKED;
    // INVOKE aliases the historical Process WAIT bit. A leased image view
    // must never dispatch wait, job control, or ordinary inspection methods.
    if (process.image_access && method_id != system::Process::method_snapshot_images &&
        method_id != system::Process::method_open_debug && method_id != system::Process::method_open_address_space &&
        method_id != system::Process::method_prepare_thread && method_id != system::Process::method_open_profile)
        return state.complete_reply(empty_bytes(), empty_resources(), EACCES) ? NA_STATUS_OK : NA_STATUS_PEER_CLOSED;
    process_kernel_handler handler{
        state, process, target, caller, protocol_rights, dispatch_context, defer_process_wait, cancel_process_wait};
    return naos::system::Process::ProcessKernelDispatcher::dispatch(handler, state, method_id, request, resources);
}

} // namespace

namespace
{
na_status_t dispatch_process_object(kernel_dispatch::kernel_view_context &context, task::process_object &process)
{
    return publish_process_call(context.state, process, context.method_id, context.request, context.resources,
                                context.caller, context.target.meta.protocol_rights, context.dispatch_context,
                                context.defer_process_wait, context.cancel_process_wait);
}

constexpr kernel_dispatch::kernel_view_route process_kernel_view_route_entries[] = {
    kernel_dispatch::make_kernel_view_route<task::process_object, dispatch_process_object>(
        NA_SCOPE_PROCESS, naos::system::Process::descriptor),
};
} // namespace

kernel_dispatch::kernel_view_route_table process_kernel_view_routes() noexcept
{
    return {process_kernel_view_route_entries, 1};
}
} // namespace naos::ipc
