#ifndef NAOS_IPC_METRICS_H
#define NAOS_IPC_METRICS_H

#include <stdint.h>

#include <naos/abi.h>

#ifdef __cplusplus
extern "C" {
#endif

#define NA_IPC_ENDPOINT_METRICS_API_VERSION 1u
#define NA_IPC_ENDPOINT_METRICS_VALID_COUNTERS (1ull << 0)
#define NA_IPC_ENDPOINT_METRICS_VALID_HISTOGRAMS (1ull << 1)
#define NA_IPC_ENDPOINT_METRICS_VALID_CALLS (1ull << 2)
#define NA_IPC_ENDPOINT_METRICS_VALID_REPLIES (1ull << 3)
#define NA_IPC_ENDPOINT_METRICS_VALID_LOCAL_REMOTE (1ull << 4)
#define NA_IPC_ENDPOINT_METRICS_VALID_FAILURES (1ull << 5)
#define NA_IPC_ENDPOINT_METRICS_VALID_BLOCKED (1ull << 6)
#define NA_IPC_ENDPOINT_METRICS_VALID_TIMEOUTS (1ull << 7)
#define NA_IPC_ENDPOINT_METRICS_VALID_BYTES_COPIED (1ull << 8)
#define NA_IPC_ENDPOINT_METRICS_VALID_CAPABILITIES_TRANSFERRED (1ull << 9)
#define NA_IPC_ENDPOINT_METRICS_HISTOGRAM_COUNT 7u
#define NA_IPC_ENDPOINT_METRICS_HISTOGRAM_KIND_COUNT 6u

#define NA_IPC_ENDPOINT_HISTOGRAM_BIT(kind) (1ull << (kind))

typedef enum na_ipc_endpoint_histogram_kind
{
    NA_IPC_HISTOGRAM_ROUND_TRIP = 0,
    NA_IPC_HISTOGRAM_QUEUE_WAIT = 1,
    NA_IPC_HISTOGRAM_RECEIVER_WAKEUP = 2,
    NA_IPC_HISTOGRAM_SCHEDULER_HANDOFF = 3,
    NA_IPC_HISTOGRAM_MESSAGE_COPY = 4,
    NA_IPC_HISTOGRAM_CAPABILITY_TRANSFER = 5,
} na_ipc_endpoint_histogram_kind_t;

typedef enum na_ipc_endpoint_metrics_control_action
{
    NA_IPC_METRICS_HISTOGRAMS_DISABLE = 0,
    NA_IPC_METRICS_HISTOGRAMS_ENABLE = 1,
} na_ipc_endpoint_metrics_control_action_t;

typedef struct na_ipc_endpoint_metrics
{
    uint32_t struct_size;
    uint32_t version;
    uint64_t endpoint_id;
    uint64_t sample_time_ns;
    uint64_t protocol_scope;
    uint64_t endpoint_role;
    uint64_t validity;
    uint64_t histogram_validity;
    uint8_t protocol_uuid[16];
    uint64_t calls;
    uint64_t replies;
    uint64_t sends;
    uint64_t receives;
    uint64_t local_calls;
    uint64_t remote_calls;
    uint64_t bytes_copied;
    uint64_t capabilities_transferred;
    uint64_t blocked_calls;
    uint64_t failed_calls;
    uint64_t timed_out_calls;
    uint64_t histogram_buckets[NA_IPC_ENDPOINT_METRICS_HISTOGRAM_KIND_COUNT]
                              [NA_IPC_ENDPOINT_METRICS_HISTOGRAM_COUNT];
    uint64_t histogram_samples[NA_IPC_ENDPOINT_METRICS_HISTOGRAM_KIND_COUNT];
    uint64_t histogram_total_ns[NA_IPC_ENDPOINT_METRICS_HISTOGRAM_KIND_COUNT];
    uint64_t histogram_max_ns[NA_IPC_ENDPOINT_METRICS_HISTOGRAM_KIND_COUNT];
} na_ipc_endpoint_metrics_t;

#ifdef __cplusplus
}
#endif

#endif
