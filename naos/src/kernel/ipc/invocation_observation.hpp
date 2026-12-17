#pragma once
#include "kernel/ipc/kernel_method_dispatch.hpp"
#include "kernel/task.hpp"
#include "naos/generated/system/Process.hpp"

namespace naos::ipc
{
kernel_dispatch::method_result capture_images(invocation_state &state, task::process_object &view,
                                              task::process_t &caller, system::Process::snapshot_images_response &reply,
                                              capability::transfer_record_list &resources);

kernel_dispatch::method_result open_debug_session(invocation_state &state, task::process_object &view,
                                                  task::process_t &caller,
                                                  const system::Process::open_debug_request &request,
                                                  system::Process::open_debug_response &reply,
                                                  capability::transfer_record_list &resources);

kernel_dispatch::method_result open_target_address_space(invocation_state &state, task::process_object &view,
                                                         task::process_t &caller,
                                                         const system::Process::open_address_space_request &request,
                                                         system::Process::open_address_space_response &reply,
                                                         capability::transfer_record_list &resources);

kernel_dispatch::method_result prepare_managed_thread(invocation_state &state, task::process_object &view,
                                                      task::process_t &caller,
                                                      const system::Process::prepare_thread_request &request,
                                                      system::Process::prepare_thread_response &reply,
                                                      const capability::transfer_record_list &in_resources,
                                                      capability::transfer_record_list &out_resources);

kernel_dispatch::method_result open_profile_session(invocation_state &state, task::process_object &view,
                                                    task::process_t &caller,
                                                    const system::Process::open_profile_request &request,
                                                    system::Process::open_profile_response &reply,
                                                    capability::transfer_record_list &resources);
} // namespace naos::ipc
