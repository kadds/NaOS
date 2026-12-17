#pragma once

#include <naos/symbols.h>
#include <stdlib.h>

struct input_file
{
    uint8_t *data = nullptr;
    size_t size = 0;

    input_file() = default;
    input_file(const input_file &) = delete;
    input_file &operator=(const input_file &) = delete;
    ~input_file() { free(data); }
    bool read_file(const char *path, size_t limit);
};

struct symbol_image
{
    input_file image;
    input_file debug;
    uint8_t identity[64]{};
    size_t identity_size = 0;
    void *module = nullptr;
    const naos_symbols_api_v1_t *api = nullptr;
    uint64_t index = 0;

    ~symbol_image();
    bool load_files(const char *path, const char *debug_path, bool perf);
    uint32_t try_identity();
    bool open_index(const char *path, const char *debug_path, bool perf);
};

struct naos_symbols_unwind_regs_t
{
    uint64_t rip;
    uint64_t rsp;
    uint64_t rbp;
    uint64_t rbx;
    uint64_t r12;
    uint64_t r13;
    uint64_t r14;
    uint64_t r15;
};

using naos_symbols_unwind_dwarf_fn = uint32_t (*)(uint64_t index_handle, uint64_t load_bias,
                                                  const naos_symbols_unwind_regs_t *regs, uint64_t stack_addr,
                                                  const uint8_t *stack_bytes, uint64_t stack_len, uint64_t *out_pcs,
                                                  uint64_t max_pcs, uint64_t *out_count, uint32_t *out_truncated);

int perf_script(int argc, char **argv);
int perf_record(int argc, char **argv);
int bpf_verify(int argc, char **argv);
int bpf_resolve(uint64_t instance, const char *symbol, const char *debug_path);
int bpf_attach_naos(uint64_t pid, const char *symbol, const char *program_path, const char *section_name,
                    uint64_t duration_ms, const char *debug_path, const char *agent_path);
