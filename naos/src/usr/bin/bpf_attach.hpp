#pragma once
#include <stdint.h>
#include <string.h>

namespace bpf
{
// A mapping selected before starting the agent. Module loads may change
// mapping_generation, but never authorize rebinding to another mapping.
struct executable
{
    uint64_t instance, exec_generation, mapping_generation, mapping_id;
    uint64_t start, file_offset, file_bytes, load_bias;
    uint32_t id_size;
    uint8_t build_id[64];

    bool valid() const
    {
        return instance && exec_generation && mapping_generation && mapping_id && id_size &&
               id_size <= sizeof(build_id) && start >= load_bias && file_bytes && file_bytes <= UINT64_MAX - start &&
               file_bytes <= UINT64_MAX - file_offset;
    }

    bool same_mapping(const executable &other) const
    {
        return valid() && other.valid() && instance == other.instance && exec_generation == other.exec_generation &&
               mapping_id == other.mapping_id && start == other.start && file_offset == other.file_offset &&
               file_bytes == other.file_bytes && load_bias == other.load_bias && id_size == other.id_size &&
               !memcmp(build_id, other.build_id, id_size);
    }
};

struct probe
{
    executable image;
    uint64_t offset;
    uint64_t elf_address;

    bool resolve(const executable &snapshot, uint64_t &address) const
    {
        if (!image.same_mapping(snapshot) || snapshot.mapping_generation < image.mapping_generation ||
            offset < image.file_offset || offset - image.file_offset >= image.file_bytes)
            return false;
        address = image.start + (offset - image.file_offset);
        return address - image.load_bias == elf_address;
    }

    bool commit(const executable &current, uint64_t &address) const
    {
        return current.mapping_generation == image.mapping_generation && resolve(current, address);
    }
};
} // namespace bpf
