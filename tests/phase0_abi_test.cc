#include "kernel/arch/cpu_info.hpp"
#include "naos/abi.h"
#include "naos/bootstrap.hpp"
#include "naos/canonical.hpp"
#include "naos/outcome.hpp"

#include "catch2_compat.hpp"
#include <array>
#include <cstddef>
#include <cstdint>
#include <cstring>

namespace
{
constexpr bool syscall_numbers_are_dense()
{
    constexpr std::array<std::uint32_t, 69> numbers = {
        NA_SYSCALL_LOG,
        NA_SYSCALL_CLOCK_GET,
        NA_SYSCALL_FUTEX,
        NA_SYSCALL_EXIT,
        NA_SYSCALL_EXIT_THREAD,
        NA_SYSCALL_SLEEP,
        NA_SYSCALL_CURRENT_PID,
        NA_SYSCALL_CURRENT_TID,
        NA_SYSCALL_SIGSEND,
        NA_SYSCALL_SIGMASK,
        NA_SYSCALL_SET_TCB,
        NA_SYSCALL_FORK,
        NA_SYSCALL_CLONE,
        NA_SYSCALL_YIELD,
        NA_SYSCALL_BRK,
        NA_SYSCALL_SBRK,
        NA_SYSCALL_HANDLE_CLOSE,
        NA_SYSCALL_CHANNEL_CREATE,
        NA_SYSCALL_CHANNEL_SEND,
        NA_SYSCALL_CHANNEL_RECEIVE,
        NA_SYSCALL_CHANNEL_DISCARD,
        NA_SYSCALL_EPOLL_CREATE,
        NA_SYSCALL_EPOLL_CTL,
        NA_SYSCALL_EPOLL_WAIT,
        NA_SYSCALL_HANDLE_DUPLICATE,
        NA_SYSCALL_HANDLE_RESTRICT,
        NA_SYSCALL_HANDLE_GET_INFO,
        NA_SYSCALL_PROTOCOL_DESCRIPTOR_CREATE,
        NA_SYSCALL_PROTOCOL_ENDPOINT_CREATE,
        NA_SYSCALL_INVOKE_SUBMIT,
        NA_SYSCALL_INVOKE_SEND_ONEWAY,
        NA_SYSCALL_INVOCATION_CANCEL,
        NA_SYSCALL_INVOCATION_TAKE_RESULT,
        NA_SYSCALL_RESPONDER_REPLY,
        NA_SYSCALL_RESPONDER_FAIL,
        NA_SYSCALL_BOOTSTRAP,
        37, /* reserved slot (former TTY_CONTROL_ACQUIRE removed) */
        NA_SYSCALL_MEMORY_MAP,
        NA_SYSCALL_MEMORY_UNMAP,
        NA_SYSCALL_PROCESS_EXEC,
        NA_SYSCALL_PROCESS_HANDLE_OPEN,
        NA_SYSCALL_PROCESS_SPAWN,
        NA_SYSCALL_PIPE_CREATE,
        NA_SYSCALL_MEMORY_CREATE,
        NA_SYSCALL_GETRANDOM,
        NA_SYSCALL_MEMORY_PROTECT,
        NA_SYSCALL_MEMORY_RESERVE,
        NA_SYSCALL_MEMORY_RELEASE_RESERVATION,
        NA_SYSCALL_IMAGE_ENTER,
        NA_SYSCALL_PROTOCOL_ENDPOINT_METRICS_GET,
        NA_SYSCALL_PROTOCOL_ENDPOINT_METRICS_CONTROL,
        NA_SYSCALL_SIGACTION,
        NA_SYSCALL_SIGRETURN,
        NA_SYSCALL_EVENTFD_CREATE,
        NA_SYSCALL_EVENTFD_READ,
        NA_SYSCALL_EVENTFD_WRITE,
        NA_SYSCALL_TIMERFD_CREATE,
        NA_SYSCALL_TIMERFD_SETTIME,
        NA_SYSCALL_TIMERFD_GETTIME,
        NA_SYSCALL_TIMERFD_READ,
        NA_SYSCALL_SIGNALFD_CREATE,
        NA_SYSCALL_SIGNALFD_READ,
        NA_SYSCALL_MEMORY_RESIZE,
        NA_SYSCALL_SET_THREAD_NAME,
        NA_SYSCALL_CLOCK_SET,
        NA_SYSCALL_INVOKE_CALL,
        NA_SYSCALL_CLIENT_TAKE_COMPLETED,
        NA_SYSCALL_CLIENT_CANCEL_TOKEN,
        NA_SYSCALL_CHANNEL_REPLY_RECV,
    };
    if (NA_SYSCALL_COUNT != numbers.size() + 1)
        return false;
    for (std::uint32_t index = 0; index < numbers.size(); index++)
    {
        const auto expected = index + 1;
        if (numbers[index] != expected)
            return false;
    }
    return true;
}

void test_layouts()
{
    static_assert(sizeof(na_handle_t) == 8);
    static_assert(sizeof(na_uuid_t) == 16);
    static_assert(sizeof(na_resource_disposition_t) == 32);
    static_assert(sizeof(na_submit_frame_t) == 72);
    static_assert(sizeof(na_channel_receive_frame_t) == 120);
    static_assert(sizeof(na_result_frame_t) == 96);
    static_assert(sizeof(na_bootstrap_message_t) == 72);
    static_assert(sizeof(na_process_start_v1_t) == 136);
    static_assert(offsetof(na_process_start_v1_t, total_size) == 16);
    static_assert(offsetof(na_process_start_v1_t, loader_generation) == 24);
    static_assert(offsetof(na_process_start_v1_t, target_image) == 32);
    static_assert(offsetof(na_process_start_v1_t, argv_offset) == 40);
    static_assert(offsetof(na_process_start_v1_t, argc) == 56);
    static_assert(offsetof(na_process_start_v1_t, env_offset) == 64);
    static_assert(offsetof(na_process_start_v1_t, envc) == 80);
    static_assert(offsetof(na_process_start_v1_t, root_directory) == 88);
    static_assert(offsetof(na_process_start_v1_t, stderr_stream) == 128);
    static_assert(sizeof(na_process_load_result_v1_t) == 24);
    static_assert(offsetof(na_process_load_result_v1_t, loader_generation) == 8);
    static_assert(offsetof(na_process_load_result_v1_t, result_state) == 16);
    static_assert(NA_PROCESS_START_V1_VERSION == 1);
    static_assert(NA_PROCESS_START_MAX_ARGC == 256);
    static_assert(NA_PROCESS_START_MAX_ENVC == 256);
    static_assert(NA_PROCESS_START_MAX_PAYLOAD_BYTES == (1ULL << 20));
    static_assert(sizeof(na_process_spawn_frame_t) == 80);
    static_assert(sizeof(na_fail_frame_t) == 24);
    static_assert(sizeof(na_memory_map_frame_t) == 80);
    static_assert(sizeof(na_memory_reserve_frame_t) == 56);
    static_assert(sizeof(na_memory_release_reservation_frame_t) == 32);
    static_assert(sizeof(na_memory_protect_frame_t) == 40);
    static_assert(offsetof(na_memory_protect_frame_t, address) == 8);
    static_assert(offsetof(na_memory_protect_frame_t, length) == 16);
    static_assert(offsetof(na_memory_map_frame_t, data_offset) == 56);
    static_assert(offsetof(na_channel_receive_frame_t, caller_pid) == 88);
    static_assert(offsetof(na_submit_frame_t, method_id) == 8);
    static_assert(offsetof(na_submit_frame_t, resources) == 32);
    static_assert(offsetof(na_result_frame_t, execution_outcome) == 80);
    static_assert(NA_CHANNEL_MAX_MESSAGE_BYTES == 65536);
    static_assert(NA_CHANNEL_MAX_RESOURCES == 64);
    static_assert(NA_HANDLE_INVALID == 0);
    static_assert(NA_SYSCALL_NONE == 0);
    static_assert(NA_SYSCALL_SET_THREAD_NAME == 64);
    static_assert(NA_SYSCALL_COUNT == 70);
    static_assert(NA_SYSCALL_CHANNEL_REPLY_RECV == 69);
    static_assert(NA_SYSCALL_IMAGE_ENTER == 49);
    static_assert(NA_SYSCALL_PROTOCOL_ENDPOINT_METRICS_GET == 50);
    static_assert(NA_SYSCALL_PROTOCOL_ENDPOINT_METRICS_CONTROL == 51);
    static_assert(sizeof(na_image_enter_frame_t) == 56);
    static_assert(NA_SYSCALL_MEMORY_RESERVE == 47);
    static_assert(NA_SYSCALL_MEMORY_RELEASE_RESERVATION == 48);
    static_assert(NA_SYSCALL_MEMORY_MAP == 38);
    static_assert(NA_SYSCALL_PROCESS_SPAWN == 42);
    static_assert(syscall_numbers_are_dense());
}

void test_canonical_little_endian()
{
    std::array<std::uint8_t, 32> bytes{};
    naos::canonical::writer writer(bytes.data(), bytes.size());
    writer.put_u16(0x1234);
    writer.put_u32(0x78563412);
    writer.put_u64(0xEFCDAB8967452301ULL);
    REQUIRE(writer.good());
    REQUIRE(writer.size() == 14);
    const std::array<std::uint8_t, 14> expected = {0x34, 0x12, 0x12, 0x34, 0x56, 0x78, 0x01,
                                                   0x23, 0x45, 0x67, 0x89, 0xAB, 0xCD, 0xEF};
    REQUIRE(std::memcmp(bytes.data(), expected.data(), expected.size()) == 0);

    naos::canonical::reader reader(bytes.data(), writer.size());
    REQUIRE(reader.get_u16() == 0x1234);
    REQUIRE(reader.get_u32() == 0x78563412);
    REQUIRE(reader.get_u64() == 0xEFCDAB8967452301ULL);
    REQUIRE(reader.good());
    REQUIRE(reader.remaining() == 0);
}

void test_empty_value()
{
    naos::canonical::writer writer(nullptr, 0);
    writer.put_bytes(nullptr, 0);
    REQUIRE(writer.good());
    REQUIRE(writer.size() == 0);
    naos::canonical::reader reader(nullptr, 0);
    REQUIRE(reader.get_bytes(nullptr, 0));
    REQUIRE(reader.good());
}

void test_outcome_errno_mapping()
{
    na_result_frame_t result{};
    REQUIRE(naos::result_errno(result) == 0);
    result.execution_outcome = NA_EXECUTION_NOT_DELIVERED;
    result.outcome_reason = NA_OUTCOME_REASON_CANCEL_REQUESTED;
    REQUIRE(naos::result_errno(result) == ECANCELED);
    result.outcome_reason = NA_OUTCOME_REASON_OPERATION_DEADLINE;
    REQUIRE(naos::result_errno(result) == ETIMEDOUT);
    result.outcome_reason = NA_OUTCOME_REASON_PEER_CLOSED;
    REQUIRE(naos::result_errno(result) == EPIPE);
    result.outcome_reason = NA_OUTCOME_REASON_REQUEST_DISCARDED;
    REQUIRE(naos::result_errno(result) == EAGAIN);
    result.outcome_reason = NA_OUTCOME_REASON_PROTOCOL_VIOLATION;
    REQUIRE(naos::result_errno(result) == EPROTO);
    result.outcome_reason = NA_OUTCOME_REASON_UNSUPPORTED;
    REQUIRE(naos::result_errno(result) == ENOTSUP);
    result.outcome_reason = NA_OUTCOME_REASON_HARDWARE_OUTCOME_UNKNOWN;
    REQUIRE(naos::result_errno(result) == EIO);
    result.protocol_error = -EINVAL;
    REQUIRE(naos::result_errno(result) == EINVAL);
    result.protocol_error = EINVAL;
    REQUIRE(naos::result_errno(result) == EIO);
}

void test_tsc_cpuid15_frequency_calculation()
{
    static_assert(arch::cpu_info::tsc_frequency_from_cpuid15(1, 100, 24'000'000) == 2'400'000'000ULL);
    REQUIRE(arch::cpu_info::tsc_frequency_from_cpuid15(1, 100, 24'000'000) == 2'400'000'000ULL);
    REQUIRE(arch::cpu_info::tsc_frequency_from_cpuid15(3, 125, 24'000'000) == 1'000'000'000ULL);
    REQUIRE(arch::cpu_info::tsc_frequency_from_cpuid15(1, 192, 25'000'000) == 4'800'000'000ULL);
    REQUIRE(arch::cpu_info::tsc_frequency_from_cpuid15(0, 100, 24'000'000) == 0);
    REQUIRE(arch::cpu_info::tsc_frequency_from_cpuid15(1, 0, 24'000'000) == 0);
    REQUIRE(arch::cpu_info::tsc_frequency_from_cpuid15(1, 100, 0) == 0);
}
} // namespace

TEST_CASE("phase 0 ABI contract", "[abi][phase0]")
{
    test_layouts();
    test_canonical_little_endian();
    test_empty_value();
    test_outcome_errno_mapping();
    test_tsc_cpuid15_frequency_calculation();
}
