#pragma once

#include <stddef.h>
#include <stdint.h>

#define NAOS_BPF_MAX_OBJECT_BYTES (1u << 20)

// On success, offset and count describe a borrowed slice of the immutable
// input. Errors are static strings. SIZE_MAX means failure before instruction
// verification. The caller must not execute bytes from a different mapping.
#ifdef __cplusplus
extern "C"
#endif
    const char *naos_bpf_program(const uint8_t *data, size_t size, const char *section, size_t *offset, size_t *count,
                                 size_t *pc);
