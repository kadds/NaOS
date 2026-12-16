#ifndef NAOS_LOADER_H
#define NAOS_LOADER_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

#define AT_NAOS_RUNTIME 0x60000002u
#define NAOS_LOADER_ABI_MAJOR 1u
#define NAOS_LOADER_ABI_MINOR 0u
#define NAOS_BASE_RUNTIME_SET_ID UINT64_C(1)
#define NAOS_LOADER_NOW 2u
#define NAOS_LOADER_MAX_NAME 1024u
#define NAOS_LOADER_IMAGE_ID_SIZE 48u
/* Opaque runtime identity, not a content digest or authorization token. */

#define NAOS_LOADER_FEATURE_NAME (UINT64_C(1) << 0)
#define NAOS_LOADER_FEATURE_IMAGE (UINT64_C(1) << 1)
#define NAOS_LOADER_FEATURE_MODULE_INFO (UINT64_C(1) << 2)
#define NAOS_LOADER_FEATURE_THREAD_LIFECYCLE (UINT64_C(1) << 3)
#define NAOS_LOADER_FEATURE_DYNAMIC_TLS (UINT64_C(1) << 4)
#define NAOS_LOADER_FEATURE_DIAGNOSTICS (UINT64_C(1) << 5)

enum naos_loader_error
{
    NAOS_LOADER_OK,
    NAOS_LOADER_UNSUPPORTED_RUNTIME,
    NAOS_LOADER_UNSUPPORTED_FEATURE,
    NAOS_LOADER_INVALID_ARGUMENT,
    NAOS_LOADER_ACCESS_DENIED,
    NAOS_LOADER_INVALID_ELF,
    NAOS_LOADER_MISSING_DEPENDENCY,
    NAOS_LOADER_UNRESOLVED_SYMBOL,
    NAOS_LOADER_LIMIT_EXCEEDED,
    NAOS_LOADER_OUT_OF_MEMORY,
    NAOS_LOADER_INVALID_HANDLE,
    NAOS_LOADER_REENTRANT_OPERATION,
    NAOS_LOADER_BUSY,
    NAOS_LOADER_IDENTITY_CONFLICT,
    NAOS_LOADER_DEPENDENCY_CYCLE,
    NAOS_LOADER_BUFFER_TOO_SMALL,
    NAOS_LOADER_SYSTEM_ERROR,
};

enum naos_loader_stage
{
    NAOS_LOADER_STAGE_NONE,
    NAOS_LOADER_STAGE_RUNTIME,
    NAOS_LOADER_STAGE_SOURCE,
    NAOS_LOADER_STAGE_PARSE,
    NAOS_LOADER_STAGE_DEPENDENCIES,
    NAOS_LOADER_STAGE_RESERVE,
    NAOS_LOADER_STAGE_MAP,
    NAOS_LOADER_STAGE_RELOCATE,
    NAOS_LOADER_STAGE_PROTECT,
    NAOS_LOADER_STAGE_TLS,
    NAOS_LOADER_STAGE_INIT,
    NAOS_LOADER_STAGE_LOOKUP,
    NAOS_LOADER_STAGE_SNAPSHOT,
    NAOS_LOADER_STAGE_CLOSE,
    NAOS_LOADER_STAGE_RELEASE,
};

typedef uint64_t naos_loader_module_t;

typedef struct naos_loader_result
{
    uint32_t error;
    uint32_t stage;
    uint32_t transport_status;
    uint32_t protocol_error;
} naos_loader_result_t;

typedef struct naos_loader_image
{
    uint32_t struct_size;
    uint32_t reserved;
    uint64_t view;
    uint64_t offset;
    uint64_t length;
} naos_loader_image_t;

/* Stable source identity for process-local module reuse. The returned handle
 * remains the authority for reading and mapping the image. Filesystem sources
 * provide st_dev/st_ino plus the snapshot's content generation. */
typedef struct naos_loader_source_identity
{
    uint32_t kind;
    uint32_t reserved;
    uint64_t device;
    uint64_t inode;
    uint64_t generation;
} naos_loader_source_identity_t;

enum naos_loader_source_kind
{
    NAOS_LOADER_SOURCE_SYSTEM_OBJECT,
    NAOS_LOADER_SOURCE_FILESYSTEM_FILE,
};

typedef struct naos_loader_address
{
    uint32_t struct_size;
    uint32_t reserved;
    const char *image_name;
    uintptr_t image_base;
    const char *symbol_name;
    uintptr_t symbol_address;
} naos_loader_address_t;

typedef struct naos_loader_phdr
{
    uint32_t struct_size;
    uint32_t phnum;
    uintptr_t load_bias;
    const char *name;
    const void *phdr;
    uint64_t adds;
    uint64_t subs;
    uint64_t tls_module;
    void *tls_address;
} naos_loader_phdr_t;

typedef int32_t (*naos_loader_phdr_callback_t)(const naos_loader_phdr_t *, void *);

enum naos_loader_module_state
{
    NAOS_LOADER_LOADING,
    NAOS_LOADER_LIVE,
    NAOS_LOADER_FAILED,
    NAOS_LOADER_RETIRING,
    NAOS_LOADER_RELEASE_PENDING,
};

/* Local diagnostic copies. No pointers into loader state or new module references. */
typedef struct naos_loader_module_info
{
    uint8_t image_id[NAOS_LOADER_IMAGE_ID_SIZE];
    uint64_t generation;
    uint64_t reserved_bytes;
    uint32_t state;
    uint32_t last_failure_stage;
    uint32_t resident;
    uint32_t opens;
    uint32_t dependents;
    uint32_t waiters;
    uint32_t pins;
    uint32_t reserved;
} naos_loader_module_info_t;

typedef struct naos_loader_stats
{
    uint64_t module_count;
    uint64_t tls_blocks;
    uint64_t tls_mapped_bytes;
    uint64_t tls_peak_bytes;
    uint64_t tls_maps;
    uint64_t tls_unmaps;
} naos_loader_stats_t;

typedef struct naos_loader_api_v1
{
    uint32_t struct_size;
    uint16_t abi_major;
    uint16_t abi_minor;
    uint64_t features;
    void *context;
    naos_loader_result_t (*open_name)(void *, const uint8_t *, size_t, uint32_t, naos_loader_module_t *);
    naos_loader_result_t (*open_image)(void *, const naos_loader_image_t *, uint32_t, naos_loader_module_t *);
    naos_loader_result_t (*open_main)(void *, uint32_t, naos_loader_module_t *);
    naos_loader_result_t (*lookup)(void *, naos_loader_module_t, const uint8_t *, size_t, uintptr_t *);
    naos_loader_result_t (*close)(void *, naos_loader_module_t);
    naos_loader_result_t (*address_info)(void *, uintptr_t, naos_loader_address_t *);
    naos_loader_result_t (*iterate_phdr)(void *, naos_loader_phdr_callback_t, void *, int32_t *);
    naos_loader_result_t (*take_error)(void *, uint8_t *, size_t, size_t *);
    naos_loader_result_t (*tls_get_addr)(void *, uint64_t, uint64_t, uintptr_t, uintptr_t *);
    naos_loader_result_t (*dso_retain)(void *, uintptr_t, uint64_t *);
    naos_loader_result_t (*dso_release)(void *, uint64_t);
    /* A short buffer returns the required module_count without writing any rows. */
    naos_loader_result_t (*diagnostics)(void *, naos_loader_stats_t *, naos_loader_module_info_t *, size_t);
} naos_loader_api_v1_t;

/* Each optional table starts with this prefix. */
typedef struct naos_runtime_table_header
{
    uint32_t struct_size;
    uint16_t abi_major;
    uint16_t abi_minor;
} naos_runtime_table_header_t;

/* The application CRT installs a resolver for its live filesystem namespace.
 * On success snapshot_path transfers one immutable File.materialize view. */
typedef naos_loader_result_t (*naos_loader_snapshot_path_t)(const uint8_t *, size_t, uint64_t *,
                                                            naos_loader_source_identity_t *);

typedef int (*naos_thread_exit_register_t)(void (*)(void *), void *, void *);

enum naos_runtime_thread_event
{
    NAOS_RUNTIME_THREAD_PREPARE = 1,
    NAOS_RUNTIME_THREAD_START,
    NAOS_RUNTIME_THREAD_CANCEL,
    NAOS_RUNTIME_THREAD_EXIT,
    NAOS_RUNTIME_PROCESS_EXIT,
};

typedef struct naos_runtime_lifecycle_v1
{
    naos_runtime_table_header_t header;
    naos_loader_result_t (*install_path_resolver)(void *, naos_loader_snapshot_path_t);
    naos_loader_result_t (*thread_event)(void *, uint32_t, uintptr_t);
    naos_loader_result_t (*begin_fork)(void *);
    naos_loader_result_t (*finish_fork)(void *, uint32_t child);
    naos_loader_result_t (*install_thread_exit)(void *, naos_thread_exit_register_t);
} naos_runtime_lifecycle_v1_t;

typedef struct naos_runtime_descriptor_v1
{
    uint32_t struct_size;
    uint16_t abi_major;
    uint16_t abi_minor;
    uint64_t required_features;
    uint64_t supported_features;
    uint64_t exec_generation;
    uint64_t runtime_set_id;
    const naos_loader_api_v1_t *loader_api;
    const naos_runtime_table_header_t *tls_provider;
    const naos_runtime_lifecycle_v1_t *lifecycle_api;
    uint32_t tls_layout_id;
    uint32_t allocator_abi;
    uint8_t main_image_id[NAOS_LOADER_IMAGE_ID_SIZE];
} naos_runtime_descriptor_v1_t;

#ifdef __cplusplus
}
#endif

#endif
