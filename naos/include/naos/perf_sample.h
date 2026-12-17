#pragma once

#include <stdint.h>

#ifdef __cplusplus
extern "C"
{
#endif

#define NA_PERF_SAMPLE_VERSION 1u

#define NA_PERF_MODE_USER (1u << 0)
#define NA_PERF_MODE_KERNEL (1u << 1)

#define NA_PERF_SAMPLE_FLAG_KERNEL_MODE (1u << 0)
#define NA_PERF_SAMPLE_FLAG_SYSCALL_ANCHOR (1u << 1)
#define NA_PERF_SAMPLE_FLAG_USER_TRUNCATED (1u << 2)
#define NA_PERF_SAMPLE_FLAG_KERNEL_TRUNCATED (1u << 3)
#define NA_PERF_SAMPLE_FLAG_HAS_USER_REGS (1u << 4)

#define NA_PERF_STATE_ACTIVE 0u
#define NA_PERF_STATE_STOPPED 1u
#define NA_PERF_STATE_REVOKED 2u

#define NA_PERF_STOP_NONE 0u
#define NA_PERF_STOP_USER 1u
#define NA_PERF_STOP_DURATION 2u
#define NA_PERF_STOP_EXIT 3u
#define NA_PERF_STOP_EXEC 4u
#define NA_PERF_STOP_MAPPING_CHANGED 5u
#define NA_PERF_STOP_REVOKED 6u
#define NA_PERF_STOP_LEASE_EXPIRED 7u
#define NA_PERF_STOP_CLOSED 8u

#define NA_PERF_MAX_USER_STACK_BYTES 8192u
#define NA_PERF_MAX_KERNEL_FRAMES 32u

typedef struct na_perf_sample_header_v1
{
    uint32_t record_size;
    uint16_t version;
    uint16_t flags;
    uint64_t time_ns;
    uint64_t tid;
    uint32_t cpu;
    uint16_t kernel_frames;
    uint16_t user_stack_bytes;
    uint64_t exec_generation;
    uint64_t mapping_generation;
    uint64_t user_rip;
    uint64_t user_rsp;
    uint64_t user_rbp;
    uint64_t user_rbx;
    uint64_t user_r12;
    uint64_t user_r13;
    uint64_t user_r14;
    uint64_t user_r15;
    uint64_t user_stack_addr;
} na_perf_sample_header_v1_t;

#ifdef __cplusplus
static_assert(sizeof(na_perf_sample_header_v1_t) == 120, "na_perf_sample_header_v1_t size");
#endif

#ifdef __cplusplus
}
#endif
