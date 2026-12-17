#pragma once

#include "kernel/task/binary_handle/elf_format.hpp"

namespace bin_handle::elf_format
{
// Read only the bounded ELF metadata of a pinned, immutable object. The
// interval given by the mapper can be a surviving fragment or a tail page.
struct image_extent
{
    uint64_t start;
    uint64_t offset;
    uint64_t length;
    uint64_t bias = 0;
    uint8_t id_size = 0;
    uint8_t id[64]{};
};

template <typename Read> bool identify_extent(uint64_t size, image_extent &extent, Read read)
{
    elf_header_64 elf{};
    if (size < sizeof(elf) || !read(0, &elf, sizeof(elf)) || !is_valid(elf) || !valid_entry_sizes(elf) ||
        (elf.type != 2 && elf.type != 3) || elf.machine != 62 || elf.version != 1 || !elf.phnum || elf.phnum > 128 ||
        elf.phoff > size || elf.phnum > (size - elf.phoff) / sizeof(program_64) || extent.offset > size ||
        !extent.length || extent.length > size - extent.offset || extent.start > UINT64_MAX - extent.length)
        return false;
    bool matched = false;
    image_extent result{};
    unsigned notes_left = 64;
    for (unsigned i = 0; i < elf.phnum; ++i)
    {
        program_64 program{};
        if (!read(elf.phoff + i * sizeof(program), &program, sizeof(program)))
            return false;
        if (program.type != program_type::load && program.type != program_type::note)
            continue;
        if (program.offset > size || program.file_size > size - program.offset)
            return false;
        const uint64_t end = program.offset + program.file_size;
        if (program.type == program_type::load)
        {
            if (!(program.flags & 1))
                continue;
            if ((program.flags & 2) || program.mm_size < program.file_size ||
                program.vaddr > UINT64_MAX - program.mm_size || (program.vaddr & 4095) != (program.offset & 4095))
                return false;
            const auto begin = program.offset > extent.offset ? program.offset : extent.offset;
            const auto limit = end < extent.offset + extent.length ? end : extent.offset + extent.length;
            if (begin >= limit)
                continue;
            const uint64_t linked = program.vaddr + (begin - program.offset);
            const uint64_t runtime = extent.start + (begin - extent.offset);
            if (matched || runtime < linked || ((runtime - linked) & 4095) || (elf.type == 2 && runtime != linked))
                return false;
            result.start = runtime;
            result.offset = begin;
            result.length = limit - begin;
            result.bias = runtime - linked;
            matched = true;
            continue;
        }

        for (uint64_t pos = program.offset; pos < end;)
        {
            uint32_t note[3]{};
            if (!notes_left-- || sizeof(note) > end - pos || !read(pos, note, sizeof(note)))
                return false;
            pos += sizeof(note);
            const uint64_t names = (uint64_t(note[0]) + 3) & ~uint64_t(3);
            const uint64_t desc = (uint64_t(note[1]) + 3) & ~uint64_t(3);
            if (names + desc > end - pos)
                return false;
            if (note[0] == 4 && note[2] == 3)
            {
                char name[4];
                if (!read(pos, name, 4))
                    return false;
                if (name[0] == 'G' && name[1] == 'N' && name[2] == 'U' && name[3] == 0)
                {
                    if (result.id_size || !note[1] || note[1] > sizeof(result.id) ||
                        !read(pos + names, result.id, note[1]))
                        return false;
                    result.id_size = note[1];
                }
            }
            pos += names + desc;
        }
    }
    if (!matched || !result.id_size)
        return false;
    extent = result;
    return true;
}
} // namespace bin_handle::elf_format
