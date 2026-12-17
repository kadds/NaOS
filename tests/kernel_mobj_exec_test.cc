#include <catch2/catch_test_macros.hpp>

#include "kernel/mm/vm.hpp"
#undef Section // Avoid colliding with Catch2's SECTION macro.
#include "kernel/task/binary_handle/elf_format.hpp"
#include "kernel/task/binary_handle/image_identity.hpp"
#include <cstring>
#include <malloc.h>
#include <naos/abi.h>

namespace
{

/// Minimal malloc-backed allocator for freelibcxx containers on the host.
class host_allocator final : public freelibcxx::Allocator
{
  public:
    void *allocate(size_t size, size_t align) noexcept override
    {
        (void)align;
        return ::malloc(size);
    }
    void deallocate(void *ptr) noexcept override { ::free(ptr); }
};

host_allocator allocator;

bin_handle::elf_format::elf_header_64 make_header(uint16_t phnum)
{
    bin_handle::elf_format::elf_header_64 header{};
    header.ident[0] = 0x7f;
    header.ident[1] = 'E';
    header.ident[2] = 'L';
    header.ident[3] = 'F';
    header.ident[4] = 2; // ELFCLASS64
    header.ident[5] = 1; // little endian
    header.ident[6] = 1; // SYSV version
    header.ehsize = sizeof(header);
    header.phentsize = sizeof(bin_handle::elf_format::program_64);
    header.phnum = phnum;
    header.shentsize = sizeof(bin_handle::elf_format::section_64);
    return header;
}

bin_handle::elf_format::program_64 make_load(uint64_t vaddr, uint64_t offset, uint64_t file_size, uint64_t mem_size,
                                             uint32_t flags)
{
    bin_handle::elf_format::program_64 entry{};
    entry.type = bin_handle::elf_format::program_type::load;
    entry.flags = flags;
    entry.vaddr = vaddr;
    entry.offset = offset;
    entry.file_size = file_size;
    entry.mm_size = mem_size;
    entry.align = 0x1000;
    return entry;
}

constexpr uint32_t kRx = 5; // R|X
constexpr uint32_t kW = 2;  // W

bin_handle::elf_format::elf_header_64 make_dyn_header(uint16_t phnum)
{
    auto header = make_header(phnum);
    header.type = 3;     // ET_DYN
    header.machine = 62; // EM_X86_64
    header.version = 1;
    header.entry = 0x1100;
    header.phoff = sizeof(header);
    return header;
}

} // namespace

TEST_CASE("ELF header validation", "[mobj]")
{
    using namespace bin_handle::elf_format;
    const auto header = make_header(1);
    REQUIRE(is_valid(header));
    REQUIRE(valid_entry_sizes(header));
    auto stripped = header;
    stripped.shentsize = 0;
    REQUIRE(valid_entry_sizes(stripped));

    auto broken = header;
    SECTION("bad magic")
    {
        broken.ident[0] = 'M';
        REQUIRE_FALSE(is_valid(broken));
    }
    SECTION("bad class")
    {
        broken.ident[4] = 1; // ELFCLASS32
        REQUIRE_FALSE(is_valid(broken));
    }
    SECTION("bad data encoding")
    {
        broken.ident[5] = 3;
        REQUIRE_FALSE(is_valid(broken));
    }
    SECTION("bad version")
    {
        broken.ident[6] = 0;
        REQUIRE_FALSE(is_valid(broken));
    }
    SECTION("bad entry sizes")
    {
        broken.phentsize = 32;
        REQUIRE_FALSE(valid_entry_sizes(broken));
        broken = header;
        broken.shentsize = 32;
        REQUIRE_FALSE(valid_entry_sizes(broken));
    }
}

TEST_CASE("restricted x86-64 ET_DYN admission and bias planning", "[mobj][dynamic-linker]")
{
    using namespace bin_handle::elf_format;
    auto header = make_dyn_header(2);
    const program_64 programs[] = {make_load(0x1000, 0x1000, 0x1000, 0x1000, kRx),
                                   make_load(0x3000, 0x3000, 0x400, 0x1000, kW)};
    dynamic_image_plan plan{};

    REQUIRE(plan_et_dyn(header, programs, 0x4000, 0x1000, 0x800000000000ULL, plan) == status::ok);
    CHECK(plan.image_start == 0x1000);
    CHECK(plan.image_end == 0x4000);
    CHECK(plan.entry == 0x1100);
    CHECK(plan.max_align == 0x1000);

    uint64_t bias = 0;
    REQUIRE(choose_load_bias(plan, 0x400001, 0x800000000000ULL, bias) == status::ok);
    CHECK(bias == 0x401000);
    CHECK(bias + plan.image_start == 0x402000);
    CHECK(bias + plan.image_end == 0x405000);

    SECTION("distinct biases produce distinct PT_LOAD map plans")
    {
        uint64_t first_bias = 0;
        uint64_t second_bias = 0;
        REQUIRE(choose_load_bias(plan, 0x500000, 0x800000000000ULL, first_bias) == status::ok);
        REQUIRE(choose_load_bias(plan, 0x700000, 0x800000000000ULL, second_bias) == status::ok);
        CHECK(first_bias != second_bias);

        auto first_header = header;
        first_header.entry += first_bias;
        program_64 first_programs[] = {programs[0], programs[1]};
        first_programs[0].vaddr += first_bias;
        first_programs[1].vaddr += first_bias;
        range_vector_t first_ranges(&allocator);
        first_ranges.ensure(2);
        uint64_t first_max_address = 0;
        REQUIRE(build_load_ranges(first_header, first_programs, first_ranges, first_max_address, nullptr, nullptr,
                                  0x1000, 0x800000000000ULL) == status::ok);
        CHECK(first_ranges.size() == 2);
        CHECK(first_ranges[0].start == first_bias + 0x1000);
        CHECK(first_ranges[1].start == first_bias + 0x3000);

        auto second_header = header;
        second_header.entry += second_bias;
        program_64 second_programs[] = {programs[0], programs[1]};
        second_programs[0].vaddr += second_bias;
        second_programs[1].vaddr += second_bias;
        range_vector_t second_ranges(&allocator);
        second_ranges.ensure(2);
        uint64_t second_max_address = 0;
        REQUIRE(build_load_ranges(second_header, second_programs, second_ranges, second_max_address, nullptr, nullptr,
                                  0x1000, 0x800000000000ULL) == status::ok);
        CHECK(second_ranges.size() == 2);
        CHECK(second_ranges[0].start == second_bias + 0x1000);
        CHECK(second_ranges[1].start == second_bias + 0x3000);
        CHECK(first_ranges[1].end < second_ranges[0].start);
    }
    SECTION("accepts only the x86-64 ET_DYN ABI")
    {
        auto invalid_header = header;
        invalid_header.type = 2;
        CHECK(plan_et_dyn(invalid_header, programs, 0x4000, 0x1000, 0x800000000000ULL, plan) ==
              status::unsupported_type);
        invalid_header = header;
        invalid_header.machine = 3;
        CHECK(plan_et_dyn(invalid_header, programs, 0x4000, 0x1000, 0x800000000000ULL, plan) ==
              status::unsupported_machine);
        invalid_header = header;
        invalid_header.version = 0;
        CHECK(plan_et_dyn(invalid_header, programs, 0x4000, 0x1000, 0x800000000000ULL, plan) ==
              status::bad_elf_version);
    }
    SECTION("rejects a truncated program header table")
    {
        auto invalid_header = header;
        invalid_header.phoff = 0x4000;
        CHECK(plan_et_dyn(invalid_header, programs, 0x4000, 0x1000, 0x800000000000ULL, plan) ==
              status::bad_program_table);
    }
    SECTION("rejects an image without PT_LOAD")
    {
        const program_64 non_loads[] = {{}, {}};
        CHECK(plan_et_dyn(header, non_loads, 0x4000, 0x1000, 0x800000000000ULL, plan) == status::no_load_segments);
    }
    SECTION("rejects writable executable segments")
    {
        auto invalid = programs[0];
        invalid.flags = kRx | kW;
        CHECK(plan_et_dyn(header, &invalid, 0x4000, 0x1000, 0x800000000000ULL, plan) ==
              status::writable_executable_segment);
    }
    SECTION("rejects malformed segment alignment")
    {
        auto invalid = programs[0];
        invalid.align = 3;
        CHECK(plan_et_dyn(header, &invalid, 0x4000, 0x1000, 0x800000000000ULL, plan) == status::bad_segment_alignment);
    }
    SECTION("rejects segment data outside the image")
    {
        auto invalid = programs[0];
        invalid.offset = 0x4000;
        CHECK(plan_et_dyn(header, &invalid, 0x4000, 0x1000, 0x800000000000ULL, plan) == status::bad_segment_size);
    }
    SECTION("entry must be executable")
    {
        header.entry = 0x3100;
        CHECK(plan_et_dyn(header, programs, 0x4000, 0x1000, 0x800000000000ULL, plan) == status::entry_not_executable);
    }
    SECTION("PT_INTERP does not alter the kernel load plan")
    {
        auto with_interpreter = header;
        with_interpreter.phnum = 3;
        const program_64 entries[] = {programs[0], programs[1], {program_type::interp}};
        CHECK(plan_et_dyn(with_interpreter, entries, 0x4000, 0x1000, 0x800000000000ULL, plan) == status::ok);
    }
    SECTION("load bias honors segment alignment and address limit")
    {
        auto aligned = plan;
        aligned.max_align = 0x200000;
        REQUIRE(choose_load_bias(aligned, 0x400001, 0x800000000000ULL, bias) == status::ok);
        CHECK(bias == 0x600000);
        CHECK(choose_load_bias(aligned, 0x400001, 0x600000, bias) == status::load_bias_out_of_range);
    }
}

TEST_CASE("single PT_LOAD with BSS produces zero-fill tail", "[mobj]")
{
    using namespace bin_handle::elf_format;
    const auto header = make_header(1);
    // text at 0x200000: 0x800 bytes of file data, 0x1800 bytes in memory (BSS)
    const program_64 programs[] = {make_load(0x200000, 0x1000, 0x800, 0x1800, kRx)};

    range_vector_t ranges(&allocator);
    uint64_t max_address = 0;
    uint64_t phdr_vaddr = 0;
    bool phdr_found = false;
    const auto status =
        build_load_ranges(header, programs, ranges, max_address, &phdr_vaddr, &phdr_found, 0x1000, 0x800000000000UL);

    REQUIRE(status == status::ok);
    REQUIRE(ranges.size() == 1);
    const auto &range = ranges[0];
    CHECK(range.start == 0x200000);
    CHECK(range.end == 0x202000); // one page short of two pages
    CHECK(range.object_offset == 0x1000);
    CHECK(range.data_length == 0x800);
    CHECK(range.map_length() == 0x2000); // BSS extends past the image data
    CHECK(range.p_flags == kRx);
    CHECK(max_address == 0x202000);
    CHECK_FALSE(phdr_found);
}

TEST_CASE("program header table inside a load segment is located", "[mobj]")
{
    using namespace bin_handle::elf_format;
    auto header = make_header(1);
    const program_64 programs[] = {make_load(0x200000, 0x1000, 0x2000, 0x2000, kRx)};
    header.phoff = 0x1040;

    range_vector_t ranges(&allocator);
    uint64_t max_address = 0;
    uint64_t phdr_vaddr = 0;
    bool phdr_found = false;
    REQUIRE(build_load_ranges(header, programs, ranges, max_address, &phdr_vaddr, &phdr_found, 0x1000,
                              0x800000000000UL) == status::ok);
    REQUIRE(phdr_found);
    CHECK(phdr_vaddr == 0x200040);
}

TEST_CASE("overlapping non-executable segments preserve stricter page rights", "[mobj]")
{
    using namespace bin_handle::elf_format;
    constexpr uint32_t kRead = 4;
    const auto header = make_header(2);
    // A read-only range overlaps a read-write data segment. The shared page
    // remains writable but never executable.
    const program_64 programs[] = {
        make_load(0x200000, 0x1000, 0x1800, 0x1800, kRead),
        make_load(0x201800, 0x2800, 0x800, 0x800, kW | kRead),
    };

    range_vector_t ranges(&allocator);
    uint64_t max_address = 0;
    const auto status =
        build_load_ranges(header, programs, ranges, max_address, nullptr, nullptr, 0x1000, 0x800000000000UL);
    REQUIRE(status == status::ok);
    REQUIRE(ranges.size() == 2);
    CHECK(ranges[0].start == 0x200000);
    CHECK(ranges[0].end == 0x201000);
    CHECK(ranges[0].p_flags == kRead);
    CHECK(ranges[1].start == 0x201000);
    CHECK(ranges[1].end == 0x202000);
    CHECK(ranges[1].p_flags == (kW | kRead));
    CHECK(max_address == 0x202000);
}

TEST_CASE("overlapping segment rights cannot create a writable executable page", "[mobj]")
{
    using namespace bin_handle::elf_format;
    const auto header = make_header(2);
    const program_64 programs[] = {
        make_load(0x200000, 0x1000, 0x2000, 0x2800, kW | 4),
        make_load(0x201000, 0x2000, 0x2800, 0x2800, kRx),
    };

    range_vector_t ranges(&allocator);
    uint64_t max_address = 0;
    CHECK(build_load_ranges(header, programs, ranges, max_address, nullptr, nullptr, 0x1000, 0x800000000000UL) ==
          status::writable_executable_segment);

    program_64 writable_executable[] = {programs[0], programs[1]};
    writable_executable[0].flags |= kRx;
    range_vector_t invalid_ranges(&allocator);
    uint64_t invalid_max_address = 0;
    CHECK(build_load_ranges(header, writable_executable, invalid_ranges, invalid_max_address, nullptr, nullptr, 0x1000,
                            0x800000000000UL) == status::writable_executable_segment);
}

TEST_CASE("misaligned segment offsets are rejected", "[mobj]")
{
    using namespace bin_handle::elf_format;
    const auto header = make_header(1);
    // offset 0x100 is smaller than the vaddr page displacement 0x800.
    const program_64 programs[] = {make_load(0x200800, 0x100, 0x800, 0x800, kRx)};

    range_vector_t ranges(&allocator);
    uint64_t max_address = 0;
    REQUIRE(build_load_ranges(header, programs, ranges, max_address, nullptr, nullptr, 0x1000, 0x800000000000UL) ==
            status::bad_segment_offset);
}

TEST_CASE("segments beyond the address limit are rejected", "[mobj]")
{
    using namespace bin_handle::elf_format;
    const auto header = make_header(1);
    const program_64 programs[] = {make_load(0x900000000000ULL, 0x1000, 0x800, 0x800, kRx)};

    range_vector_t ranges(&allocator);
    uint64_t max_address = 0;
    REQUIRE(build_load_ranges(header, programs, ranges, max_address, nullptr, nullptr, 0x1000, 0x800000000000UL) ==
            status::segment_out_of_range);
}

TEST_CASE("user VM mappings default to non-executable", "[mobj]")
{
    using namespace memory::vm;
    const u64 user_read_write = to_paging_flags(flags::user_mode | flags::readable | flags::writeable);
    CHECK((user_read_write & arch::paging::flags::user_mode) != 0);
    CHECK((user_read_write & arch::paging::flags::writable) != 0);
    CHECK((user_read_write & arch::paging::flags::no_execute) != 0);

    const u64 user_read_execute = to_paging_flags(flags::user_mode | flags::readable | flags::executeable);
    CHECK((user_read_execute & arch::paging::flags::writable) == 0);
    CHECK((user_read_execute & arch::paging::flags::no_execute) == 0);
}

TEST_CASE("executable mapping generations survive split and reject same address reuse", "[mobj][observation]")
{
    using namespace memory::vm;
    executable_map mappings;
    vm_t original(0x4000, 0x8000, flags::executeable | flags::user_mode);
    REQUIRE(mappings.generation() == 1);
    REQUIRE(mappings.publish(original.mapping_id));
    const auto first = original.mapping_id;
    REQUIRE(first != 0);
    REQUIRE(mappings.invalidate());
    auto left = original.fragment(0x4000, 0x5000);
    auto right = original.fragment(0x6000, 0x8000);
    CHECK(left.mapping_id == first);
    CHECK(right.mapping_id == first);
    CHECK(mappings.generation() == 3);
    auto child = mappings.fork_child();
    CHECK(child.generation() == 1);
    uint64_t new_id = 0;
    REQUIRE(child.publish(new_id));
    CHECK(new_id != first);
    CHECK(mappings.generation() == 3);
    REQUIRE(mappings.invalidate());
    REQUIRE(mappings.publish(original.mapping_id));
    CHECK(original.mapping_id != first);
    CHECK(mappings.generation() == 5);
}

TEST_CASE("ELF observation uses the real file bytes of one immutable executable extent", "[mobj]")
{
    using namespace bin_handle::elf_format;
    unsigned char bytes[0x4000]{};
    auto header = make_dyn_header(2);
    auto load = make_load(0x3100, 0x1100, 0x1100, 0x2000, kRx);
    program_64 note{};
    note.type = program_type::note;
    note.offset = 0x200;
    uint32_t words[]{4, 4, 3, 0x00554e47, 0x12345678};
    note.file_size = sizeof(words);
    auto identify = [&](image_extent &extent) {
        memcpy(bytes, &header, sizeof(header));
        memcpy(bytes + header.phoff, &load, sizeof(load));
        memcpy(bytes + header.phoff + sizeof(load), &note, sizeof(note));
        memcpy(bytes + note.offset, words, sizeof(words));
        return identify_extent(sizeof(bytes), extent, [&](uint64_t offset, void *data, uint64_t length) {
            if (offset > sizeof(bytes) || length > sizeof(bytes) - offset)
                return false;
            memcpy(data, bytes + offset, length);
            return true;
        });
    };
    image_extent first{0x103000, 0x1000, 0x1000};
    REQUIRE(identify(first));
    CHECK(first.id_size == 4);
    CHECK(first.id[0] == 0x78);
    CHECK(first.bias == 0x100000);
    CHECK(first.start == 0x103100);
    CHECK(first.offset == 0x1100);
    CHECK(first.length == 0xf00);
    image_extent last{0x104000, 0x2000, 0x1000};
    REQUIRE(identify(last));
    CHECK(last.length == 0x200);
    CHECK(last.bias == first.bias);
    image_extent bss{0x104200, 0x2200, 0x100};
    CHECK_FALSE(identify(bss));
    words[1] = UINT32_MAX;
    CHECK_FALSE(identify(first));
    words[1] = 4;
    words[3] = 0;
    CHECK_FALSE(identify(first));
    words[3] = 0x00554e47;
    load.flags |= kW;
    CHECK_FALSE(identify(first));
    load.flags = kRx;
    load.file_size = UINT64_MAX;
    CHECK_FALSE(identify(first));
}
