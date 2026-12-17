#include "bpf_program.h"
#include "bpf_event.h"
#include <elf.h>
#include <stdlib.h>
#include <string.h>

namespace
{
constexpr uint16_t bpf_machine = 247;
struct file_view
{
    const uint8_t *data;
    size_t size;
};
constexpr size_t max_instructions = 4096;
static_assert(sizeof(naos_bpf_event_v1) == 64);
constexpr size_t stack_bytes = 512;

struct instruction
{
    uint8_t opcode;
    uint8_t registers;
    int16_t offset;
    int32_t immediate;
};
static_assert(sizeof(instruction) == 8);

bool contains(size_t size, uint64_t offset, uint64_t length) { return offset <= size && length <= size - offset; }

const char *select_program(file_view file, const char *name, const uint8_t *&code, size_t &count)
{
    Elf64_Ehdr header{};
    if (file.size < sizeof(header))
        return "truncated ELF header";
    memcpy(&header, file.data, sizeof(header));
    if (memcmp(header.e_ident, ELFMAG, SELFMAG) || header.e_ident[EI_CLASS] != ELFCLASS64 ||
        header.e_ident[EI_DATA] != ELFDATA2LSB || header.e_ident[EI_VERSION] != EV_CURRENT ||
        header.e_version != EV_CURRENT || header.e_type != ET_REL || header.e_machine != bpf_machine ||
        header.e_ehsize != sizeof(header) || header.e_phnum || header.e_flags)
        return "expected little-endian ELF64 ET_REL EM_BPF";
    if (header.e_shentsize != sizeof(Elf64_Shdr) || !header.e_shnum || header.e_shnum > 256 || !header.e_shstrndx ||
        header.e_shstrndx >= header.e_shnum || header.e_shoff < sizeof(header) ||
        !contains(file.size, header.e_shoff, header.e_shnum * sizeof(Elf64_Shdr)))
        return "invalid section table";
    auto section = [&](size_t index) {
        Elf64_Shdr sh{};
        memcpy(&sh, file.data + header.e_shoff + index * sizeof(sh), sizeof(sh));
        return sh;
    };
    const auto first = section(0);
    if (first.sh_type != SHT_NULL || first.sh_size || first.sh_flags || first.sh_name)
        return "invalid null section";
    const auto names = section(header.e_shstrndx);
    if (names.sh_type != SHT_STRTAB || !names.sh_size || !contains(file.size, names.sh_offset, names.sh_size) ||
        file.data[names.sh_offset + names.sh_size - 1] || file.data[names.sh_offset])
        return "invalid section names";
    for (size_t i = 0; i < header.e_shnum; ++i)
    {
        const auto sh = section(i);
        if (sh.sh_name >= names.sh_size || (sh.sh_type != SHT_NOBITS && !contains(file.size, sh.sh_offset, sh.sh_size)))
            return "invalid section bounds";
        if (sh.sh_type != SHT_NOBITS && sh.sh_size)
        {
            const uint64_t end = sh.sh_offset + sh.sh_size;
            if (sh.sh_offset < sizeof(header) ||
                (sh.sh_offset < header.e_shoff + header.e_shnum * sizeof(sh) && end > header.e_shoff))
                return "section overlaps ELF metadata";
            for (size_t j = 1; j < i; ++j)
            {
                const auto other = section(j);
                if (other.sh_type != SHT_NOBITS && other.sh_size && other.sh_offset < end &&
                    sh.sh_offset < other.sh_offset + other.sh_size)
                    return "overlapping sections";
            }
        }
        if (sh.sh_type == SHT_REL || sh.sh_type == SHT_RELA || sh.sh_type == 19 /* SHT_RELR */)
            return "relocations are not supported";
        const bool selected = !strcmp(name, reinterpret_cast<const char *>(file.data + names.sh_offset + sh.sh_name));
        if (!selected && !(sh.sh_flags & SHF_EXECINSTR))
            continue;
        if (!selected || code || sh.sh_type != SHT_PROGBITS || sh.sh_flags != (SHF_EXECINSTR | SHF_ALLOC))
            return "expected one named executable section";
        if (!sh.sh_size || sh.sh_size % sizeof(instruction) || sh.sh_size / sizeof(instruction) > max_instructions)
            return "invalid program length";
        code = file.data + sh.sh_offset;
        count = sh.sh_size / sizeof(instruction);
    }
    return code ? nullptr : "section not found";
}

// Only r1 at entry and the immutable r10 can be pointers. No pointer
// arithmetic, pointer spills or helper calls are in this filter subset.
struct state
{
    bool reachable;
    bool event_pointer;
    unsigned scalars;
    uint8_t initialized[stack_bytes / 8];

    void merge(const state &incoming)
    {
        if (!reachable)
        {
            *this = incoming;
            return;
        }
        event_pointer &= incoming.event_pointer;
        scalars &= incoming.scalars;
        for (size_t i = 0; i < sizeof(initialized); ++i)
            initialized[i] &= incoming.initialized[i];
    }
};

const char *verify(const uint8_t *code, size_t count, state *states, size_t &pc)
{
    states[0].reachable = states[0].event_pointer = true;
    // Forward edges make instruction order a topological order. Every read
    // must be initialized on all paths, including both sides of a branch.
    for (pc = 0; pc < count; ++pc)
    {
        instruction ins{};
        memcpy(&ins, code + pc * sizeof(ins), sizeof(ins));
        auto current = states[pc];
        if (!current.reachable)
            return "unreachable instruction";
        const unsigned dst = ins.registers & 15, src = ins.registers >> 4;
        if (dst > 10 || src > 10)
            return "invalid register";
        const unsigned cls = ins.opcode & 7, op = ins.opcode & 0xf0;
        const bool reg = ins.opcode & 8;
        const auto scalar = [&](unsigned r) { return current.scalars & (1u << r); };
        const auto write = [&] {
            current.scalars |= 1u << dst;
            if (dst == 1)
                current.event_pointer = false;
        };
        if (ins.opcode == 0x95)
        {
            if (ins.registers || ins.offset || ins.immediate || !scalar(0))
                return "invalid exit or uninitialized return value";
            continue;
        }
        if (cls == 1 || cls == 2 || cls == 3) // LDX, ST, STX
        {
            constexpr unsigned widths[] = {4, 2, 1, 8};
            const unsigned width = widths[(ins.opcode >> 3) & 3];
            const unsigned base = cls == 1 ? src : dst;
            if ((ins.opcode & 0xe0) != 0x60 || (cls == 1 && dst == 10) || (cls == 2 ? src != 0 : ins.immediate != 0) ||
                (cls == 3 && !scalar(src)) || ins.offset % int(width))
                return "invalid memory instruction";
            if (base == 10)
            {
                if (ins.offset < -int(stack_bytes) || ins.offset > -int(width))
                    return "stack access out of bounds";
                unsigned position = int(stack_bytes) + ins.offset;
                auto &bits = current.initialized[position / 8];
                const unsigned mask = ((1u << width) - 1) << (position % 8);
                if (cls == 1 && (bits & mask) != mask)
                    return "uninitialized stack read";
                bits |= mask;
            }
            else if (cls != 1 || base != 1 || !current.event_pointer || ins.offset < 0 ||
                     unsigned(ins.offset) + width > sizeof(naos_bpf_event_v1))
                return "invalid event access";
            if (cls == 1)
                write();
        }
        else if (cls == 4 || cls == 7) // ALU32, ALU64
        {
            if (dst == 10 || ins.offset || (reg ? !scalar(src) || ins.immediate : src != 0) ||
                (op != 0xb0 && !scalar(dst)))
                return "invalid ALU operands";
            switch (op)
            {
                case 0x00:
                case 0x10:
                case 0x20:
                case 0x40:
                case 0x50:
                case 0xa0:
                case 0xb0:
                    break;
                case 0x60:
                case 0x70:
                case 0xc0:
                    if (reg || unsigned(ins.immediate) >= (cls == 4 ? 32u : 64u))
                        return "invalid shift";
                    break;
                default:
                    return "unsupported ALU operation";
            }
            write();
        }
        else if (cls == 5 || cls == 6) // JMP, JMP32
        {
            if (ins.offset < 0 || pc + 1 + ins.offset >= count)
                return "backward or out-of-range jump";
            const bool always = ins.opcode == 0x05;
            if (always ? ins.registers || ins.immediate
                       : !op || op == 0x80 || op == 0x90 || op > 0xd0 || !scalar(dst) ||
                             (reg ? !scalar(src) || ins.immediate : src != 0))
                return "unsupported jump or invalid operands";
            states[pc + 1 + ins.offset].merge(current);
            if (always)
                continue;
        }
        else
            return "unsupported opcode";
        if (pc + 1 == count)
            return "execution falls off program";
        states[pc + 1].merge(current);
    }
    return nullptr;
}
} // namespace

extern "C" const char *naos_bpf_program(const uint8_t *data, size_t size, const char *section, size_t *offset,
                                        size_t *count, size_t *pc)
{
    *pc = SIZE_MAX;
    if (!data || size > NAOS_BPF_MAX_OBJECT_BYTES || !section || !*section)
        return "invalid program input";
    const uint8_t *code = nullptr;
    if (const auto error = select_program({data, size}, section, code, *count))
        return error;
    auto *states = static_cast<state *>(calloc(*count, sizeof(state)));
    if (!states)
        return "out of memory";
    const auto error = verify(code, *count, states, *pc);
    free(states);
    if (!error)
        *offset = code - data;
    return error;
}
