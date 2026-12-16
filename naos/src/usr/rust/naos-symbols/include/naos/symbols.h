#ifndef NAOS_SYMBOLS_H
#define NAOS_SYMBOLS_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

#define NAOS_SYMBOLS_ABI_MAJOR 1u
#define NAOS_SYMBOLS_ABI_MINOR 0u

#define NAOS_SYMBOLS_FEATURE_BUILD_ID (UINT64_C(1) << 0)
#define NAOS_SYMBOLS_FEATURE_LOOKUP_PC (UINT64_C(1) << 1)
#define NAOS_SYMBOLS_FEATURE_LOOKUP_FUNCTION (UINT64_C(1) << 2)

enum naos_symbols_error
{
    NAOS_SYMBOLS_OK,
    NAOS_SYMBOLS_INVALID_ARGUMENT,
    NAOS_SYMBOLS_INVALID_ELF,
    NAOS_SYMBOLS_UNSUPPORTED_IMAGE,
    NAOS_SYMBOLS_IDENTITY_MISMATCH,
    NAOS_SYMBOLS_LIMIT_EXCEEDED,
    NAOS_SYMBOLS_OUT_OF_MEMORY,
    NAOS_SYMBOLS_NOT_FOUND,
    NAOS_SYMBOLS_INVALID_HANDLE,
    NAOS_SYMBOLS_BUFFER_TOO_SMALL,
};

/* Name sizes are byte counts without a trailing NUL, on success and on
 * BUFFER_TOO_SMALL. Output buffers must be writable and disjoint. Initialize
 * struct_size on input and output records and clear all reserved fields.
 * Hold the immutable input files until close, and close every index before
 * releasing the module. Handles are local to the loaded library instance. */
typedef struct naos_symbols_outcome
{
    uint32_t error;
    uint32_t reserved;
    uint64_t required_raw_name;
    uint64_t required_display_name;
} naos_symbols_outcome_t;

typedef struct naos_symbols_open_request
{
    uint32_t struct_size;
    uint32_t flags;
    const uint8_t *image;
    uint64_t image_len;
    const uint8_t *debug_image;
    uint64_t debug_image_len;
    const uint8_t *expected_build_id;
    uint32_t expected_build_id_len;
    uint32_t reserved;
} naos_symbols_open_request_t;

typedef struct naos_symbols_mapping
{
    uint32_t struct_size;
    uint32_t flags;
    uint64_t runtime_start;
    uint64_t runtime_end;
    uint64_t file_offset;
    uint64_t load_bias;
    const uint8_t *image_build_id;
    uint32_t image_build_id_len;
    uint32_t reserved;
} naos_symbols_mapping_t;

typedef struct naos_symbols_symbol_info
{
    uint32_t struct_size;
    uint32_t flags;
    uint64_t elf_address;
    uint64_t file_offset;
    uint64_t symbol_size;
    uint64_t function_offset;
} naos_symbols_symbol_info_t;

typedef naos_symbols_outcome_t (*naos_symbols_open_fn)(const naos_symbols_open_request_t *, uint64_t *);
typedef naos_symbols_outcome_t (*naos_symbols_close_fn)(uint64_t);
typedef naos_symbols_outcome_t (*naos_symbols_lookup_pc_fn)(uint64_t, const naos_symbols_mapping_t *, uint64_t,
                                                            naos_symbols_symbol_info_t *, uint8_t *, size_t, uint8_t *,
                                                            size_t);
typedef naos_symbols_outcome_t (*naos_symbols_function_count_fn)(uint64_t, const uint8_t *, size_t, uint64_t *);
typedef naos_symbols_outcome_t (*naos_symbols_function_candidate_fn)(uint64_t, const uint8_t *, size_t, uint64_t,
                                                                     naos_symbols_symbol_info_t *, uint8_t *, size_t,
                                                                     uint8_t *, size_t);

typedef struct naos_symbols_api_v1
{
    uint32_t struct_size;
    uint16_t abi_major;
    uint16_t abi_minor;
    uint64_t features;
    naos_symbols_open_fn open;
    naos_symbols_close_fn close;
    naos_symbols_lookup_pc_fn lookup_pc;
    naos_symbols_function_count_fn function_count;
    naos_symbols_function_candidate_fn function_candidate;
} naos_symbols_api_v1_t;

const naos_symbols_api_v1_t *naos_symbols_get_api_v1(void);

#ifdef __cplusplus
}
#endif

#endif
