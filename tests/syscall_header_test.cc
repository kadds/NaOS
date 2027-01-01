#include <type_traits>

#include "catch2_compat.hpp"
#include <naos/syscall.h>

static_assert(std::is_same_v<decltype(&_s_log), void (*)(const char *)>);
static_assert(std::is_same_v<decltype(&_s_clock), int (*)(int, na_time_clock_t *)>);
static_assert(std::is_same_v<decltype(&_s_futex), int (*)(int *, int, int, const na_time_clock_t *)>);
static_assert(std::is_same_v<decltype(&_s_sigsend), int (*)(na_signal_target_t *, int, na_signal_info_t *)>);
static_assert(
    std::is_same_v<decltype(&_s_sigmask), int (*)(int, na_signal_mask_t *, na_signal_mask_t *, na_signal_mask_t *)>);
static_assert(std::is_same_v<decltype(&_na_handle_close), na_status_t (*)(na_handle_t)>);
static_assert(std::is_same_v<decltype(&_na_channel_create),
                             na_status_t (*)(const na_channel_options_t *, na_handle_t *, na_handle_t *)>);
static_assert(
    std::is_same_v<decltype(&_na_channel_send), na_status_t (*)(na_handle_t, const na_channel_send_frame_t *)>);
static_assert(
    std::is_same_v<decltype(&_na_channel_receive), na_status_t (*)(na_handle_t, na_channel_receive_frame_t *)>);
static_assert(std::is_same_v<decltype(&_na_channel_discard), na_status_t (*)(na_handle_t)>);
static_assert(std::is_same_v<decltype(&_na_epoll_create), na_status_t (*)(na_handle_t *)>);
static_assert(std::is_same_v<decltype(&_na_epoll_ctl),
                             na_status_t (*)(na_handle_t, uint32_t, na_handle_t, const na_epoll_event_t *)>);
static_assert(std::is_same_v<decltype(&_na_epoll_wait), na_status_t (*)(na_handle_t, na_epoll_event_t *, uint64_t,
                                                                        uint64_t *, const struct timespec *)>);
static_assert(
    std::is_same_v<decltype(&_na_handle_duplicate), na_status_t (*)(na_handle_t, na_meta_rights_t, na_handle_t *)>);
static_assert(std::is_same_v<decltype(&_na_handle_restrict),
                             na_status_t (*)(na_handle_t, const na_handle_restriction_t *, na_handle_t *)>);
static_assert(std::is_same_v<decltype(&_na_handle_get_info), na_status_t (*)(na_handle_t, na_handle_info_t *)>);
static_assert(std::is_same_v<decltype(&_na_protocol_descriptor_create),
                             na_status_t (*)(const na_protocol_descriptor_t *, na_handle_t *)>);
static_assert(
    std::is_same_v<decltype(&_na_protocol_endpoint_create),
                   na_status_t (*)(na_handle_t, const na_protocol_endpoint_options_t *, na_handle_t *, na_handle_t *)>);
static_assert(std::is_same_v<decltype(&_na_invoke_submit),
                             na_status_t (*)(na_handle_t, const na_submit_frame_t *, na_handle_t *)>);
static_assert(std::is_same_v<decltype(&_na_invoke_oneway), na_status_t (*)(na_handle_t, const na_submit_frame_t *)>);
static_assert(std::is_same_v<decltype(&_na_invocation_cancel), na_status_t (*)(na_handle_t)>);
static_assert(std::is_same_v<decltype(&_na_invocation_take_result), na_status_t (*)(na_handle_t, na_result_frame_t *)>);
static_assert(std::is_same_v<decltype(&_na_responder_reply), na_status_t (*)(na_handle_t, const na_reply_frame_t *)>);
static_assert(std::is_same_v<decltype(&_na_responder_fail), na_status_t (*)(na_handle_t, const na_fail_frame_t *)>);
static_assert(std::is_same_v<decltype(&_na_channel_reply_recv), na_status_t (*)(na_handle_t, na_reply_recv_frame_t *)>);
static_assert(std::is_same_v<decltype(&_na_bootstrap), na_status_t (*)(na_bootstrap_frame_t *)>);
static_assert(std::is_same_v<decltype(&_na_process_exec), na_status_t (*)(const na_process_exec_frame_t *)>);
static_assert(std::is_same_v<decltype(&_na_process_handle_open), na_status_t (*)(int64_t, na_handle_t *)>);
static_assert(std::is_same_v<decltype(&_na_process_spawn), na_status_t (*)(const na_process_spawn_frame_t *)>);
static_assert(std::is_same_v<decltype(&_na_pipe_create), na_status_t (*)(na_pipe_create_frame_t *)>);
static_assert(std::is_same_v<decltype(&_na_memory_map), na_status_t (*)(na_memory_map_frame_t *)>);
static_assert(std::is_same_v<decltype(&_na_memory_unmap), na_status_t (*)(na_memory_unmap_frame_t *)>);
static_assert(std::is_same_v<decltype(&_na_memory_protect), na_status_t (*)(na_memory_protect_frame_t *)>);
static_assert(std::is_same_v<decltype(&_na_memory_reserve), na_status_t (*)(na_memory_reserve_frame_t *)>);
static_assert(std::is_same_v<decltype(&_na_memory_release_reservation),
                             na_status_t (*)(na_memory_release_reservation_frame_t *)>);
static_assert(sizeof(na_process_start_v1_t) == 136);
static_assert(offsetof(na_process_start_v1_t, total_size) == 16);
static_assert(offsetof(na_process_start_v1_t, argv_offset) == 40);
static_assert(offsetof(na_process_start_v1_t, env_offset) == 64);
static_assert(offsetof(na_process_start_v1_t, root_directory) == 88);
static_assert(sizeof(na_process_load_result_v1_t) == 24);
static_assert(offsetof(na_process_load_result_v1_t, loader_generation) == 8);
static_assert(offsetof(na_process_load_result_v1_t, result_state) == 16);
static_assert(NA_PROCESS_START_V1_VERSION == 1);
static_assert(sizeof(na_memory_reserve_frame_t) == 56);
static_assert(offsetof(na_memory_reserve_frame_t, hint) == 8);
static_assert(offsetof(na_memory_reserve_frame_t, length) == 16);
static_assert(offsetof(na_memory_reserve_frame_t, address) == 24);
static_assert(offsetof(na_memory_reserve_frame_t, token) == 32);
static_assert(sizeof(na_memory_release_reservation_frame_t) == 32);
static_assert(NA_MEMORY_MAP_RESERVED == (1u << 5));
static_assert(NA_MEMORY_PROTECT_RESERVED == (1u << 3));
static_assert(sizeof(na_memory_protect_frame_t) == 40);
static_assert(offsetof(na_memory_protect_frame_t, flags) == 4);
static_assert(offsetof(na_memory_protect_frame_t, address) == 8);
static_assert(offsetof(na_memory_protect_frame_t, length) == 16);
static_assert(offsetof(na_memory_protect_frame_t, reserved0) == 24);
static_assert(offsetof(na_memory_protect_frame_t, reserved1) == 32);
static_assert(NA_SYSCALL_MEMORY_PROTECT == 46);
static_assert(NA_SYSCALL_MEMORY_RESERVE == 47);
static_assert(NA_SYSCALL_MEMORY_RELEASE_RESERVATION == 48);
static_assert(NA_SYSCALL_SET_THREAD_NAME == 64);
static_assert(NA_SYSCALL_CHANNEL_REPLY_RECV == 69);
static_assert(NA_SYSCALL_COUNT == 70);
static_assert(NA_SYSCALL_IMAGE_ENTER == 49);
static_assert(NA_SYSCALL_PROTOCOL_ENDPOINT_METRICS_GET == 50);
static_assert(NA_SYSCALL_PROTOCOL_ENDPOINT_METRICS_CONTROL == 51);

TEST_CASE("syscall header ABI", "[syscall][abi]") {}
