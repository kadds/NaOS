#pragma once

#include "freelibcxx/vector.hpp"
#include <cstdint>

/// ELF64 format constants, header validation and PT_LOAD range computation.
/// This header is deliberately free of kernel-only dependencies so the loader
/// admission logic stays unit-testable on the host (USERSPACE_FILESYSTEM_ADR
/// Phase 1 exit criteria).
namespace bin_handle::elf_format
{

#define NA_ELF_PACKED __attribute__((packed))

struct elf_header_64
{
    unsigned char ident[16];
    /// elf_type
    uint16_t type;
    uint16_t machine;
    uint32_t version;
    /// execute the entry point
    uint64_t entry;
    /// program header table offset
    uint64_t phoff;
    /// section header table offset
    uint64_t shoff;
    /// eflags
    uint32_t flags;
    /// header size. For 64-bit is 64
    uint16_t ehsize;
    /// the size of each entry in the program header table.
    uint16_t phentsize;
    uint16_t phnum;
    ///  a section header's size in bytes
    uint16_t shentsize;
    uint16_t shnum;
    /// section header string table index.
    uint16_t shstrndx;
} NA_ELF_PACKED;

struct section_64
{
    uint32_t name_index;
    uint32_t type;
    uint64_t flags;
    uint64_t addr;
    uint64_t offset;
    uint64_t size;
    uint32_t link;
    uint32_t info;
    uint64_t align;
    uint64_t entsize;
} NA_ELF_PACKED;

struct program_64
{
    /// Segment type (see program_type).
    uint32_t type;
    /// Segment flags: bit0 execute, bit1 write, bit2 read.
    uint32_t flags;
    /// File offset of the segment.
    uint64_t offset;
    /// Virtual address of the segment.
    uint64_t vaddr;
    /// Reserved physical address; unspecified for application programs.
    uint64_t paddr;
    /// Byte count of the segment in the file image.
    uint64_t file_size;
    /// Byte count of the segment in memory; BSS extends beyond file_size.
    uint64_t mm_size;
    /// Alignment of the segment.
    uint64_t align;
} NA_ELF_PACKED;

namespace program_type
{
enum : uint32_t
{
    null = 0,
    load = 1,
    dynamic = 2,
    interp = 3,
    note = 4,
    shlib = 5,
    phdr = 6,
    tls = 7,
    gnu_eh_frame = 0x6474e550,
    gnu_stack,
    gnu_relro,
};
} // namespace program_type

/// Failure reasons reported by the admission helpers. Callers translate them
/// into diagnostics; the helpers themselves stay side-effect free.
enum class status
{
    ok = 0,
    bad_ident,
    bad_entry_sizes,
    bad_program_table,
    bad_segment_offset,
    segment_out_of_range,
    bad_segment_order,
    unsupported_type,
    unsupported_machine,
    bad_elf_version,
    bad_segment_alignment,
    bad_segment_size,
    writable_executable_segment,
    no_load_segments,
    entry_not_executable,
    unsupported_interpreter,
    load_bias_out_of_range,
};

inline bool is_little_endian()
{
    const uint32_t data = 0x12345678;
    return (*reinterpret_cast<const uint8_t *>(&data)) == 0x78;
}

inline bool is_valid(const elf_header_64 &elf)
{
    if (elf.ident[0] != 0x7f)
        return false;
    if (elf.ident[1] != 'E' || elf.ident[2] != 'L' || elf.ident[3] != 'F')
        return false;
    if (elf.ident[4] != 2)
        return false;
    if (elf.ident[5] != static_cast<uint8_t>(!is_little_endian() + 1))
        return false;
    return elf.ident[6] == 1;
}

inline bool valid_entry_sizes(const elf_header_64 &elf)
{
    if (elf.ehsize != sizeof(elf_header_64) || elf.phentsize != sizeof(program_64))
        return false;
    if (elf.shnum == 0)
        return elf.shentsize == 0 || elf.shentsize == sizeof(section_64);
    return elf.shentsize == sizeof(section_64);
}

/// One contiguous PT_LOAD mapping request. data_length bytes starting at
/// object_offset back the range [start, start + map_length); anything beyond
/// data_length is anonymous zero-fill (ELF BSS).
struct segment_range
{
    uint64_t start;         ///< page-aligned virtual start
    uint64_t end;           ///< page-aligned virtual end (covers mem_size)
    uint64_t object_offset; ///< image offset backing 'start'
    uint64_t data_length;   ///< bytes taken from the image
    uint32_t p_flags;       ///< raw ELF p_flags (X=1, W=2, R=4)

    uint64_t map_length() const { return end - start; }

    void move_start(int64_t offset)
    {
        start += offset;
        object_offset += offset;
    }

    void move_end(int64_t offset) { end += offset; }
};

using range_vector_t = freelibcxx::vector<segment_range>;

/// Collect every PT_LOAD entry of the program header table into page-aligned
/// mapping requests, then coalesce adjacent/overlapping requests the same way
/// the kernel file loader always did. On success ranges is filled and
/// loaded_max_address holds the highest mapped byte.
///
/// When the program header table lives inside a loaded segment,
/// *program_header_vaddr receives its in-memory address and
/// *program_header_found is set; callers must initialize the flag to false
/// and may pass null pointers to skip the lookup.
///
/// address_limit bounds both virtual starts and image offsets (the kernel
/// passes its user-space top address); page_size must be a power of two.
inline status build_load_ranges(const elf_header_64 &header, const program_64 *programs, range_vector_t &ranges,
                                uint64_t &loaded_max_address, uint64_t *program_header_vaddr,
                                bool *program_header_found, uint64_t page_size, uint64_t address_limit)
{
    const auto roundup = [page_size](uint64_t value) { return (value + page_size - 1) & ~(page_size - 1); };

    const uint64_t program_header_size = static_cast<uint64_t>(header.phentsize) * header.phnum;
    const uint64_t program_header_end = header.phoff + program_header_size;
    if (program_header_end < header.phoff)
        return status::bad_program_table;

    for (uint16_t index = 0; index < header.phnum; index++)
    {
        const program_64 &entry = programs[index];
        if (entry.type != program_type::load)
            continue;

        constexpr uint32_t pf_write = 2;
        constexpr uint32_t pf_execute = 1;
        if ((entry.flags & (pf_write | pf_execute)) == (pf_write | pf_execute))
            return status::writable_executable_segment;

        // Overflowing file extents reject the whole image.
        const uint64_t program_file_end = entry.offset + entry.file_size;
        if (program_file_end < entry.offset)
            return status::bad_program_table;
        if (program_header_vaddr != nullptr && program_header_found != nullptr && !*program_header_found &&
            header.phoff >= entry.offset && program_header_end <= program_file_end)
        {
            *program_header_vaddr = entry.vaddr + (header.phoff - entry.offset);
            *program_header_found = true;
        }

        const uint64_t start = entry.vaddr & ~(page_size - 1);
        const uint64_t align_offset = entry.vaddr - start;
        if (entry.offset < align_offset)
            return status::bad_segment_offset;

        const uint64_t object_offset = entry.offset - align_offset;
        if (start >= address_limit || object_offset >= address_limit)
            return status::segment_out_of_range;

        const uint64_t memory_size = entry.mm_size + align_offset;
        const uint64_t data_length = entry.file_size + align_offset;
        if (data_length < align_offset || memory_size < data_length)
            return status::bad_segment_offset;
        const uint64_t end = roundup(start + memory_size);
        if (end < start)
            return status::segment_out_of_range;
        if (loaded_max_address < end)
            loaded_max_address = end;

        ranges.push_back(segment_range{start, end, object_offset, data_length, entry.flags});
    }

    // Coalesce neighbouring mappings whose page windows touch. Subset checks
    // on p_flags are invariant under the later bit-permuting conversion to VM
    // flags, so this runs on the raw ELF rights.
    for (int64_t i = 0; ranges.size() > 0 && i < static_cast<int64_t>(ranges.size()) - 1; i++)
    {
        segment_range &cur = ranges[i];
        segment_range &next = ranges[i + 1];
        if (cur.end <= next.start)
            continue;
        const uint32_t overlap_flags = cur.p_flags | next.p_flags;
        if ((overlap_flags & 3u) == 3u)
            return status::writable_executable_segment;
        const int64_t oversize = static_cast<int64_t>(cur.end - next.start);
        if (cur.start > next.start || cur.end > next.end)
            return status::bad_segment_order;
        if (static_cast<int64_t>(cur.start) - static_cast<int64_t>(cur.object_offset) !=
            static_cast<int64_t>(next.start) - static_cast<int64_t>(next.object_offset))
            return status::bad_segment_order;
        if (cur.p_flags & ~next.p_flags)
        {
            if (next.p_flags & ~cur.p_flags)
            {
                // Split into three pieces so each range keeps its own rights.
                const segment_range middle{next.start, cur.end, next.object_offset, static_cast<uint64_t>(oversize),
                                           cur.p_flags | next.p_flags};
                cur.move_end(-oversize);
                cur.data_length = cur.data_length > static_cast<uint64_t>(oversize)
                                      ? cur.data_length - static_cast<uint64_t>(oversize)
                                      : cur.map_length();

                next.move_start(oversize);
                next.data_length -= oversize;

                ranges.insert_at(i + 1, middle);
                i++;
            }
            else
            {
                next.move_start(oversize);
                cur.data_length -= oversize;
            }
        }
        else
        {
            if (next.p_flags & ~cur.p_flags)
            {
                cur.move_end(-oversize);
                cur.data_length = cur.data_length > static_cast<uint64_t>(oversize)
                                      ? cur.data_length - static_cast<uint64_t>(oversize)
                                      : cur.map_length();
            }
            else
            {
                // Safe to merge: same backing window and no extra rights.
                cur.move_end(static_cast<int64_t>(next.end - cur.end));
                cur.data_length = next.object_offset + next.data_length - cur.object_offset;
                ranges.remove_at(i + 1);
            }
        }
    }

    return status::ok;
}

/// Checked bounds for a restricted x86-64 ET_DYN image. The plan describes
/// the link-time PT_LOAD span; callers still must reserve the complete biased
/// span before installing any segment mappings.
struct dynamic_image_plan
{
    uint64_t image_start; ///< page-aligned lowest PT_LOAD address
    uint64_t image_end;   ///< page-aligned exclusive highest PT_LOAD address
    uint64_t entry;       ///< link-time entry point
    uint64_t max_align;   ///< alignment required of the load bias
};

/// Validate the admission contract shared by the kernel's future ET_DYN
/// loader and host tests. This deliberately does not parse PT_DYNAMIC or apply
/// relocations: those remain the responsibility of ld-naos.
inline status plan_et_dyn(const elf_header_64 &header, const program_64 *programs, uint64_t file_size,
                          uint64_t page_size, uint64_t address_limit, dynamic_image_plan &plan)
{
    constexpr uint16_t et_dyn = 3;
    constexpr uint16_t em_x86_64 = 62;
    constexpr uint32_t pf_execute = 1;
    constexpr uint32_t pf_write = 2;
    constexpr uint32_t pf_read = 4;

    if (!is_valid(header))
        return status::bad_ident;
    if (header.type != et_dyn)
        return status::unsupported_type;
    if (header.machine != em_x86_64)
        return status::unsupported_machine;
    if (header.version != 1)
        return status::bad_elf_version;
    if (page_size == 0 || (page_size & (page_size - 1)) != 0 || header.ehsize != sizeof(elf_header_64) ||
        header.phentsize != sizeof(program_64) || header.phnum == 0 || header.phnum > 128 || programs == nullptr)
        return status::bad_entry_sizes;

    const uint64_t table_size = static_cast<uint64_t>(header.phentsize) * header.phnum;
    const uint64_t table_end = header.phoff + table_size;
    if (table_end < header.phoff || table_end > file_size)
        return status::bad_program_table;

    bool found_load = false;
    bool entry_executable = false;
    uint64_t image_start = UINT64_MAX;
    uint64_t image_end = 0;
    uint64_t max_align = page_size;

    for (uint16_t index = 0; index < header.phnum; ++index)
    {
        const program_64 &segment = programs[index];
        if (segment.type == program_type::interp)
            return status::unsupported_interpreter;
        if (segment.type != program_type::load)
            continue;

        if ((segment.flags & ~(pf_read | pf_write | pf_execute)) != 0)
            return status::bad_segment_size;
        if ((segment.flags & (pf_write | pf_execute)) == (pf_write | pf_execute))
            return status::writable_executable_segment;
        if (segment.file_size > segment.mm_size)
            return status::bad_segment_size;

        const uint64_t file_end = segment.offset + segment.file_size;
        const uint64_t memory_end = segment.vaddr + segment.mm_size;
        if (file_end < segment.offset || file_end > file_size || memory_end < segment.vaddr)
            return status::bad_segment_size;
        if ((segment.vaddr & (page_size - 1)) != (segment.offset & (page_size - 1)))
            return status::bad_segment_alignment;
        if (segment.align > 1)
        {
            if ((segment.align & (segment.align - 1)) != 0 ||
                (segment.vaddr & (segment.align - 1)) != (segment.offset & (segment.align - 1)))
                return status::bad_segment_alignment;
            if (max_align < segment.align)
                max_align = segment.align;
        }

        uint64_t rounded_end_input = memory_end;
        if (rounded_end_input > UINT64_MAX - (page_size - 1))
            return status::bad_segment_size;
        const uint64_t segment_start = segment.vaddr & ~(page_size - 1);
        const uint64_t segment_end = (rounded_end_input + page_size - 1) & ~(page_size - 1);
        if (segment_start >= address_limit || segment_end > address_limit)
            return status::segment_out_of_range;

        found_load = true;
        if (segment_start < image_start)
            image_start = segment_start;
        if (segment_end > image_end)
            image_end = segment_end;
        if ((segment.flags & pf_execute) != 0 && header.entry >= segment.vaddr && header.entry < memory_end)
            entry_executable = true;
    }

    if (!found_load)
        return status::no_load_segments;
    if (!entry_executable)
        return status::entry_not_executable;

    plan = dynamic_image_plan{image_start, image_end, header.entry, max_align};
    return status::ok;
}

/// Choose a checked, aligned load bias at or above minimum_bias. The caller
/// must reserve [bias + image_start, bias + image_end) as one indivisible span.
inline status choose_load_bias(const dynamic_image_plan &plan, uint64_t minimum_bias, uint64_t address_limit,
                               uint64_t &bias)
{
    if (plan.image_start >= plan.image_end || plan.max_align == 0 || (plan.max_align & (plan.max_align - 1)) != 0 ||
        minimum_bias == 0)
        return status::load_bias_out_of_range;

    if (minimum_bias > UINT64_MAX - (plan.max_align - 1))
        return status::load_bias_out_of_range;
    const uint64_t selected = (minimum_bias + plan.max_align - 1) & ~(plan.max_align - 1);
    if (selected > UINT64_MAX - plan.image_start || selected > UINT64_MAX - plan.image_end ||
        selected + plan.image_end > address_limit)
        return status::load_bias_out_of_range;

    bias = selected;
    return status::ok;
}

#undef NA_ELF_PACKED

} // namespace bin_handle::elf_format
