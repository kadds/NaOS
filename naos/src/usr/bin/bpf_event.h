#pragma once

// Little-endian filter input. Clang's BPF target can include this without
// a target libc or any kernel headers.
struct naos_bpf_event_v1
{
    __UINT32_TYPE__ size;
    __UINT32_TYPE__ version;
    __UINT64_TYPE__ time_ns;
    __UINT32_TYPE__ cpu;
    __UINT32_TYPE__ reserved;
    __UINT64_TYPE__ tid;
    __UINT64_TYPE__ probe_id;
    __UINT64_TYPE__ exec_generation;
    __UINT64_TYPE__ entry;
    __UINT64_TYPE__ sequence;
};
