#pragma once

#include <stdint.h>

#include "naos/abi.h"

#ifdef __cplusplus
extern "C" {
#endif

#define NA_SYSTEM_STATUS_API_VERSION 1u
#define NA_SYSTEM_CPU_LIST_API_VERSION 1u
#define NA_PROCESS_STATUS_API_VERSION 1u
#define NA_PROCESS_COMMAND_LINE_API_VERSION 1u
#define NA_PROCESS_THREAD_LIST_API_VERSION 1u
#define NA_THREAD_STATUS_API_VERSION 1u
#define NA_SYSTEM_PROCESS_LIST_API_VERSION 1u
#define NA_SYSTEM_PROCESS_LIST_CAPACITY 64u
#define NA_SYSTEM_THREAD_LIST_CAPACITY 32u
#define NA_SYSTEM_BUDDY_MAX_ORDER 11u
#define NA_SYSTEM_BUDDY_ORDER_COUNT (NA_SYSTEM_BUDDY_MAX_ORDER + 1u)
#define NA_SYSTEM_BUDDY_FAILURE_ORDER_COUNT (NA_SYSTEM_BUDDY_MAX_ORDER + 2u)
#define NA_SYSTEM_STATUS_FLAG_HAS_SWAP (1ull)
#define NA_SYSTEM_STATUS_FLAG_HAS_PAGE_CACHE (2ull)
#define NA_SYSTEM_STATUS_FLAG_HAS_RECLAIMABLE (4ull)
#define NA_SYSTEM_STATUS_FLAG_HAS_ALLOCATION_FAILURES (8ull)
#define NA_SYSTEM_STATUS_FLAG_HAS_BUDDY_STATS (16ull)
#define NA_SYSTEM_STATUS_FLAG_HAS_SLAB_STATS (32ull)
#define NA_SYSTEM_STATUS_FLAG_HAS_VM_COUNTERS (64ull)
#define NA_SYSTEM_STATUS_FLAG_HAS_ALLOCATION_FAILURE_ORDERS (128ull)
#define NA_SYSTEM_STATUS_FLAG_HAS_IPC_COUNTERS (256ull)
#define NA_SYSTEM_STATUS_FLAG_HAS_KERNEL_PAGE_ESTIMATE (512ull)
#define NA_SYSTEM_STATUS_FLAG_HAS_PHYSICAL_PAGE_CATEGORIES (1024ull)
/* dma_unique_pinned_pages is valid and counts unique managed frames retained by DMA mappings. */
#define NA_SYSTEM_STATUS_FLAG_HAS_DMA_PINNED_PAGES (2048ull)
#define NA_SYSTEM_SLAB_CACHE_CAPACITY 32u
#define NA_SLAB_STATUS_VALIDITY_HAS_OBJECT_COUNTS (1ull)
#define NA_SLAB_STATUS_VALIDITY_HAS_OPERATION_COUNTERS (2ull)
#define NA_SLAB_STATUS_VALIDITY_HAS_ALLOCATION_FAILURES (4ull)
#define NA_SLAB_STATUS_VALIDITY_HAS_PER_CPU_CACHE_OCCUPANCY (8ull)
#define NA_PROCESS_STATUS_VALIDITY_HAS_SAMPLE_TIME (1ull)
#define NA_PROCESS_STATUS_VALIDITY_HAS_INSTANCE_ID (2ull)
#define NA_PROCESS_STATUS_VALIDITY_HAS_START_TIME (4ull)
#define NA_PROCESS_STATUS_VALIDITY_HAS_CAPABILITY_COUNT (8ull)
#define NA_PROCESS_STATUS_VALIDITY_HAS_CONTEXT_SWITCHES (16ull)
#define NA_PROCESS_STATUS_VALIDITY_HAS_IPC_CALLS (32ull)
#define NA_THREAD_STATUS_VALIDITY_HAS_CPU_AFFINITY (1ull)
#define NA_THREAD_STATUS_VALIDITY_HAS_RUNNABLE_TIME (2ull)
#define NA_THREAD_STATUS_VALIDITY_HAS_BLOCKED_TIME (4ull)
#define NA_THREAD_STATUS_VALIDITY_HAS_CONTEXT_SWITCHES (8ull)
#define NA_THREAD_STATUS_VALIDITY_HAS_WAIT_REASON (16ull)
#define NA_THREAD_STATUS_VALIDITY_HAS_WAKEUPS (32ull)
#define NA_THREAD_STATUS_VALIDITY_HAS_PAGE_FAULTS (64ull)
#define NA_THREAD_STATUS_VALIDITY_HAS_SYSCALLS (128ull)
#define NA_THREAD_STATUS_VALIDITY_HAS_PREEMPTIONS (256ull)
#define NA_THREAD_STATUS_VALIDITY_HAS_MIGRATIONS (512ull)
#define NA_THREAD_STATUS_VALIDITY_HAS_IPC_CALLS (1024ull)
#define NA_CPU_STATUS_VALIDITY_HAS_CPU_TIME (1ull)
#define NA_CPU_STATUS_VALIDITY_HAS_SCHEDULER_TIME (2ull)
#define NA_CPU_STATUS_VALIDITY_HAS_SCHEDULER_COUNTERS (4ull)
#define NA_CPU_STATUS_VALIDITY_HAS_INTERRUPT_COUNTERS (8ull)
#define NA_CPU_STATUS_VALIDITY_HAS_RUNQUEUE (16ull)
#define NA_CPU_STATUS_VALIDITY_HAS_WAKEUP_COUNTERS (32ull)
#define NA_CPU_STATUS_VALIDITY_HAS_AUTOMATIC_LOAD_BALANCING (64ull)
#define NA_CPU_STATUS_VALIDITY_HAS_IPC_COUNTERS (128ull)
#define NA_CPU_STATUS_VALIDITY_HAS_TIME_SLICE_EXPIRATIONS (256ull)
#define NA_CPU_STATUS_VALIDITY_HAS_PMU_COUNTERS (512ull)
#define NA_BLOCK_REASON_NONE 0ull
#define NA_BLOCK_REASON_IPC_SEND 1ull
#define NA_BLOCK_REASON_IPC_RECEIVE 2ull
#define NA_BLOCK_REASON_IPC_REPLY 3ull
#define NA_BLOCK_REASON_WAIT_SET 4ull
#define NA_BLOCK_REASON_NOTIFICATION 5ull
#define NA_BLOCK_REASON_MUTEX 6ull
#define NA_BLOCK_REASON_FUTEX 7ull
#define NA_BLOCK_REASON_SLEEP 8ull
#define NA_BLOCK_REASON_PAGE_FAULT 9ull
#define NA_BLOCK_REASON_IO 10ull
#define NA_BLOCK_REASON_OTHER 11ull

typedef struct na_cpu_status
{
    uint64_t cpu_id;
    uint64_t sample_time_ns;
    uint64_t clock_domain;
    uint64_t validity;
    uint64_t user_time_ns;
    uint64_t kernel_time_ns;
    uint64_t irq_time_ns;
    uint64_t idle_time_ns;
    uint64_t scheduler_time_ns;
    uint64_t context_switches;
    uint64_t preemptions;
    uint64_t migrations_in;
    uint64_t migrations_out;
    uint64_t interrupts;
    uint64_t ipis;
    uint64_t syscalls;
    uint64_t page_faults;
    uint64_t schedule_count;
    uint64_t voluntary_switches;
    uint64_t involuntary_switches;
    uint64_t idle_entries;
    uint64_t idle_exits;
    uint64_t wakeup_local;
    uint64_t wakeup_remote;
    uint64_t reschedule_ipis;
    uint64_t time_slice_expirations;
    uint64_t runqueue_length;
    uint64_t runqueue_wait_time_ns;
    uint64_t load_balance_count;
    uint64_t ipc_calls;
    uint64_t ipc_replies;
    uint64_t ipc_sends;
    uint64_t ipc_receives;
    uint64_t ipc_bytes_copied;
    uint64_t ipc_capabilities_transferred;
    uint64_t ipc_failures;
    uint64_t ipc_timeouts;
} na_cpu_status_t;

typedef struct na_slab_cache_status
{
    char name[32];
    uint64_t object_size;
    uint64_t active_objects;
    uint64_t total_objects;
    uint64_t empty_slabs;
    uint64_t allocations;
    uint64_t frees;
    uint64_t validity;
    uint64_t allocation_failures;
    uint64_t per_cpu_cache_objects;
} na_slab_cache_status_t;

typedef struct na_system_status
{
    uint32_t struct_size;
    uint32_t version;

    uint64_t sample_sequence;
    uint64_t sample_time_us;
    uint64_t page_size;

    uint64_t physical_pages;
    uint64_t usable_pages;
    uint64_t reserved_pages;
    uint64_t free_pages;
    uint64_t available_pages;

    uint64_t anonymous_pages;
    uint64_t file_cache_pages;
    uint64_t shared_pages;
    uint64_t reclaimable_pages;
    uint64_t kernel_reclaimable_pages;
    uint64_t kernel_unreclaimable_pages;
    uint64_t kernel_pages;
    uint64_t user_resident_pages;
    uint64_t user_committed_pages;

    uint64_t committed_pages;
    uint64_t commit_limit_pages;

    uint64_t swap_total_pages;
    uint64_t swap_free_pages;
    uint64_t swap_used_pages;

    uint64_t process_count;
    uint64_t thread_count;
    uint64_t vma_count;
    uint64_t page_faults;
    uint64_t allocation_failures;
    uint64_t flags;
    uint64_t sample_time_ns;
    uint64_t clock_domain;
    uint64_t allocation_requests;
    uint64_t requested_pages;
    uint64_t buddy_max_order;
    uint64_t buddy_free_blocks[NA_SYSTEM_BUDDY_ORDER_COUNT];
    uint64_t buddy_allocations[NA_SYSTEM_BUDDY_ORDER_COUNT];
    uint64_t buddy_frees[NA_SYSTEM_BUDDY_ORDER_COUNT];
    uint64_t cpu_count;
    uint64_t cow_faults;
    uint64_t tlb_shootdowns;
    uint64_t tlb_shootdown_cpus;
    uint64_t allocation_failures_by_order[NA_SYSTEM_BUDDY_FAILURE_ORDER_COUNT];
    uint64_t slab_cache_count;
    na_slab_cache_status_t slab_caches[NA_SYSTEM_SLAB_CACHE_CAPACITY];
    uint64_t dma_mapped_pages;
    uint64_t kernel_stack_pages;
    uint64_t ipc_calls;
    uint64_t ipc_replies;
    uint64_t ipc_sends;
    uint64_t ipc_receives;
    uint64_t ipc_bytes_copied;
    uint64_t ipc_capabilities_transferred;
    uint64_t ipc_failures;
    uint64_t ipc_timeouts;
    uint64_t kernel_heap_pages;
    uint64_t kernel_stack_owned_pages;
    uint64_t page_table_pages;
    uint64_t user_anonymous_owned_pages;
    uint64_t shared_memory_owned_pages;
    uint64_t kernel_other_pages;
    /* Cross-cutting subset of allocation categories; not additive. */
    uint64_t dma_unique_pinned_pages;
} na_system_status_t;

typedef struct na_system_cpu_list
{
    uint32_t struct_size;
    uint32_t version;
    uint64_t count;
    uint64_t required_bytes;
    uint64_t sample_sequence;
    uint64_t sample_time_ns;
    uint64_t clock_domain;
} na_system_cpu_list_t;

typedef struct na_process_status
{
    uint32_t struct_size;
    uint32_t version;
    uint64_t sample_sequence;
    uint64_t sample_time_us;
    uint64_t page_size;
    uint64_t pid;
    uint64_t parent_pid;
    uint64_t thread_count;
    uint64_t live_thread_count;
    uint64_t vma_count;
    uint64_t virtual_pages;
    uint64_t mapped_pages;
    uint64_t rss_pages;
    uint64_t private_pages;
    uint64_t shared_pages;
    uint64_t committed_pages;
    uint64_t anonymous_pages;
    uint64_t file_cache_pages;
    uint64_t kernel_stack_pages;
    uint64_t user_stack_pages;
    uint64_t page_faults;
    uint64_t peak_rss_pages;
    uint64_t user_time_us;
    uint64_t system_time_us;
    uint64_t sample_time_ns;
    uint64_t clock_domain;
    uint64_t instance_id;
    uint64_t start_time_ns;
    uint64_t capability_count;
    uint64_t context_switches;
    uint64_t voluntary_context_switches;
    uint64_t involuntary_context_switches;
    uint64_t validity;
    uint64_t ipc_calls;
    /* Points into the caller-supplied, mapped name buffer. */
    const char *name;
    uint64_t name_bytes;
    uint64_t name_required_bytes;
} na_process_status_t;

typedef struct na_thread_status
{
    uint32_t struct_size;
    uint32_t version;
    uint64_t tid;
    uint64_t state;
    uint64_t attributes;
    uint64_t cpu_id;
    uint64_t static_priority;
    int64_t dynamic_priority;
    uint64_t user_time_us;
    uint64_t system_time_us;
    uint64_t cpu_affinity_mask;
    uint64_t runnable_time_ns;
    uint64_t blocked_time_ns;
    uint64_t context_switches;
    uint64_t voluntary_context_switches;
    uint64_t involuntary_context_switches;
    uint64_t wait_reason;
    uint64_t validity;
    uint64_t page_faults;
    uint64_t syscalls;
    uint64_t ipc_calls;
    uint64_t wakeups;
    uint64_t preemptions;
    uint64_t migrations_in;
    uint64_t migrations_out;
    /* Points into the caller-supplied, mapped name buffer. */
    const char *name;
    uint64_t name_bytes;
} na_thread_status_t;

typedef struct na_process_thread_list
{
    uint32_t struct_size;
    uint32_t version;
    uint64_t after_tid;
    uint64_t next_after_tid;
    uint64_t name_bytes;
    uint64_t name_required_bytes;
    uint64_t sample_sequence;
    uint64_t sample_time_ns;
    uint64_t clock_domain;
    uint32_t count;
    uint32_t reserved0;
    na_thread_status_t entries[NA_SYSTEM_THREAD_LIST_CAPACITY];
} na_process_thread_list_t;

typedef struct na_system_process_entry
{
    uint64_t pid;
    na_handle_t handle;
} na_system_process_entry_t;

typedef struct na_system_process_list
{
    uint32_t struct_size;
    uint32_t version;
    uint64_t after_pid;
    uint64_t next_after_pid;
    uint32_t count;
    uint32_t reserved0;
    na_system_process_entry_t entries[NA_SYSTEM_PROCESS_LIST_CAPACITY];
} na_system_process_list_t;

/* SystemStatus convenience calls resolve through ServiceDirectory and return errno-style int values. */
int naos_system_status_open(na_handle_t *handle);
int naos_system_status_get(na_handle_t handle, na_system_status_t *status);
/* Write CPU records into a caller-owned writable MemoryObject already mapped
 * by the caller. Call naos_system_status_get first and allocate
 * cpu_count * sizeof(na_cpu_status_t) bytes. On a short buffer, no records are
 * written and list->required_bytes reports the needed size. */
int naos_system_status_cpus_get(na_handle_t handle, na_handle_t buffer, uint64_t buffer_size,
                                na_system_cpu_list_t *list);
/* Requires the SystemStatus process-list authority. Returned handles carry
 * process-inspect only and must be closed with naos_system_process_list_close. */
int naos_system_status_list_processes(na_handle_t handle, na_system_process_list_t *list);
void naos_system_process_list_close(na_system_process_list_t *list);
int naos_process_status_get(na_handle_t handle, na_process_status_t *status, na_handle_t name_buffer,
                            void *name_address, uint64_t name_buffer_size);
/* Copy the NUL-terminated argv command line into the caller-owned,
 * writable MemoryObject. The object must be mapped by the caller. The
 * required size is returned even when buffer_size is too small. */
int naos_process_command_line_get(na_handle_t process, na_handle_t buffer, uint64_t buffer_size, uint64_t *actual_bytes,
                                  uint64_t *required_bytes);
int naos_process_thread_list_get(na_handle_t process, na_handle_t name_buffer, void *name_address,
                                 uint64_t name_buffer_size, na_process_thread_list_t *list);

#ifdef __cplusplus
}
#endif
