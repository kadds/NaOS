#include "observation.hpp"
#include <inttypes.h>
#include <stdio.h>
#include <string.h>
#include <sys/stat.h>

namespace
{
// Little-endian x86-64 v1. One immutable image snapshot, possibly several
// executable ranges. No recorded string is ever used as a file path.
struct session
{
    char magic[8];
    uint32_t version, bytes;
    uint64_t instance, exec_generation, mapping_generation, pid;
    uint32_t frequency, modes, mapping_count, id_size;
    uint8_t build_id[64];
    char comm[32];
};
struct mapping
{
    uint32_t type, bytes;
    uint64_t id, start, end, offset, bias;
};
struct sample
{
    uint32_t type, bytes;
    uint64_t time_ns, tid;
    uint32_t cpu, flags, user_count, kernel_count;
    // Followed by user PCs, then kernel PCs, each in leaf-to-root order.
};
struct summary
{
    uint32_t type, bytes;
    uint64_t samples, dropped, truncated;
};
static_assert(sizeof(session) == 160 && sizeof(mapping) == 48 && sizeof(sample) == 40 && sizeof(summary) == 32);

constexpr uint32_t syscall_anchor = 1, truncated = 2;
constexpr size_t max_samples = 262144, max_frames = 64, max_mappings = 128;

struct reader
{
    FILE *file;
    size_t remaining;

    bool take(void *output, size_t size)
    {
        if (size > remaining || fread(output, 1, size, file) != size)
            return false;
        remaining -= size;
        return true;
    }
};

bool valid_name(const char *name)
{
    if (!*name || !memchr(name, 0, 32))
        return false;
    for (; *name; ++name)
        if (*name <= ' ' || *name > '~' || *name == ';' || *name == '#')
            return false;
    return true;
}

struct recording
{
    session header{};
    mapping ranges[max_mappings]{};
    summary stats{};
    uint8_t *samples = nullptr;

    ~recording() { free(samples); }

    bool load(const char *path)
    {
        auto *file = fopen(path, "rb");
        if (!file)
            return false;
        struct stat st{};
        const bool ok = !fstat(fileno(file), &st) && st.st_size > 0 && st.st_size <= (64 << 20) &&
                        parse({file, static_cast<size_t>(st.st_size)});
        fclose(file);
        return ok;
    }

    const mapping *find(uint64_t pc) const
    {
        for (size_t i = 0; i < header.mapping_count; ++i)
            if (ranges[i].start <= pc && pc < ranges[i].end)
                return &ranges[i];
        return nullptr;
    }

    bool parse(reader input)
    {
        if (!input.take(&header, sizeof(header)) || memcmp(header.magic, "NAOSPERF", 8) || header.version != 1 ||
            header.bytes != sizeof(header) || !header.instance || !header.exec_generation ||
            !header.mapping_generation || !header.pid || !header.frequency || !header.modes || header.modes > 3 ||
            !header.mapping_count || header.mapping_count > max_mappings || !header.id_size ||
            header.id_size > sizeof(header.build_id) || !valid_name(header.comm))
            return false;
        for (size_t i = 0; i < header.mapping_count; ++i)
        {
            auto &m = ranges[i];
            if (!input.take(&m, sizeof(m)) || m.type != 1 || m.bytes != sizeof(m) || !m.id || m.start >= m.end ||
                m.end > (1ULL << 47) || m.start < m.bias || m.end - m.start > UINT64_MAX - m.offset ||
                (i && ranges[i - 1].end > m.start))
                return false;
            for (size_t j = 0; j < i; ++j)
                if (ranges[j].id == m.id)
                    return false;
        }
        // Retain only validated records for rendering. Never allocate based on
        // an unverified length or reopen the path after validating its contents.
        const size_t limit = input.remaining;
        size_t count = 0, partial = 0, capacity = 0, used = 0;
        while (input.remaining > sizeof(stats))
        {
            sample s{};
            if (++count > max_samples || !input.take(&s, sizeof(s)) || s.type != 2 || !s.tid ||
                (s.flags & ~(syscall_anchor | truncated)) || s.user_count > max_frames || s.kernel_count > 32 ||
                !(s.user_count + s.kernel_count) || s.bytes != sizeof(s) + 8 * (s.user_count + s.kernel_count) ||
                !(header.modes & (s.kernel_count ? 2 : 1)) ||
                bool(s.flags & syscall_anchor) != bool(s.kernel_count && s.user_count))
                return false;
            partial += bool(s.flags & truncated);
            uint64_t pcs[max_frames + 32];
            if (!input.take(pcs, s.bytes - sizeof(s)))
                return false;
            for (size_t i = 0; i < s.user_count + s.kernel_count; ++i)
                if (i < s.user_count ? !find(pcs[i]) : pcs[i] < 0xffff800000000000ULL)
                    return false;
            if (used + s.bytes > capacity)
            {
                capacity = capacity ? capacity * 2 : 4096;
                if (capacity > limit)
                    capacity = limit;
                auto *buffer = static_cast<uint8_t *>(realloc(samples, capacity));
                if (!buffer)
                    return false;
                samples = buffer;
            }
            memcpy(samples + used, &s, sizeof(s));
            memcpy(samples + used + sizeof(s), pcs, s.bytes - sizeof(s));
            used += s.bytes;
        }
        return input.take(&stats, sizeof(stats)) && !input.remaining && stats.type == 3 &&
               stats.bytes == sizeof(stats) && stats.samples == count && stats.truncated == partial;
    }
};

bool user_label(symbol_image &image, const recording &record, uint64_t pc, char (&label)[4097])
{
    const auto &m = *record.find(pc);
    if (image.index)
    {
        naos_symbols_mapping_t map{sizeof(map),
                                   0,
                                   m.start,
                                   m.end,
                                   m.offset,
                                   m.bias,
                                   image.identity,
                                   static_cast<uint32_t>(image.identity_size),
                                   0};
        naos_symbols_symbol_info_t info{};
        info.struct_size = sizeof(info);
        uint8_t raw[4096];
        auto result = image.api->lookup_pc(image.index, &map, pc, &info, raw, sizeof(raw),
                                           reinterpret_cast<uint8_t *>(label), sizeof(label) - 1);
        if (result.error == NAOS_SYMBOLS_OK)
        {
            // Protect the line and folded delimiters even for arbitrary ELF strings.
            for (size_t i = 0; i < result.required_display_name; ++i)
                if (static_cast<unsigned char>(label[i]) < 32 || label[i] == 127 || label[i] == ';')
                    label[i] = '_';
            label[result.required_display_name] = 0;
            return true;
        }
        if (result.error != NAOS_SYMBOLS_NOT_FOUND)
            return false;
    }
    // A trailing "+0x..." is stripped by stackcollapse-perf as a function
    // offset. Keep the unresolved address distinct in both output formats.
    snprintf(label, sizeof(label), "%s+%" PRIx64, record.header.comm, pc - m.bias);
    return true;
}

struct folded_stacks
{
    char **lines = nullptr;
    size_t count = 0;
    size_t budget = 32 << 20;

    ~folded_stacks()
    {
        for (size_t i = 0; i < count; ++i)
            free(lines[i]);
        free(lines);
    }

    bool add(const char *line, size_t size)
    {
        if (size > budget)
            return false;
        auto *copy = static_cast<char *>(malloc(size));
        if (!copy)
            return false;
        memcpy(copy, line, size);
        lines[count++] = copy;
        budget -= size;
        return true;
    }

    void print()
    {
        if (!count)
            return;
        qsort(lines, count, sizeof(char *), [](const void *a, const void *b) {
            return strcmp(*static_cast<char *const *>(a), *static_cast<char *const *>(b));
        });
        for (size_t i = 0, j; i < count; i = j)
        {
            j = i + 1;
            while (j < count && !strcmp(lines[i], lines[j]))
                ++j;
            printf("%s %zu\n", lines[i], j - i);
        }
    }
};

bool render(const recording &record, symbol_image &image, bool folded)
{
    const auto &h = record.header;
    folded_stacks stacks;
    if (folded && record.stats.samples)
    {
        stacks.lines = static_cast<char **>(calloc(record.stats.samples, sizeof(char *)));
        if (!stacks.lines)
            return false;
    }
    const auto *cursor = record.samples;
    for (size_t n = 0; n < record.stats.samples; ++n)
    {
        sample s{};
        uint64_t pcs[max_frames + 32];
        memcpy(&s, cursor, sizeof(s));
        memcpy(pcs, cursor + sizeof(s), s.bytes - sizeof(s));
        cursor += s.bytes;
        char line[16384];
        size_t used = strlen(h.comm);
        memcpy(line, h.comm, used + 1);
        if (!folded)
            printf("%s %" PRIu64 "/%" PRIu64 " [%03u] %" PRIu64 ".%09" PRIu64 ": cpu-clock:\n", h.comm, h.pid, s.tid,
                   s.cpu, s.time_ns / 1000000000, s.time_ns % 1000000000);
        const size_t frames = s.user_count + s.kernel_count + bool(s.flags & syscall_anchor);
        for (size_t i = 0; i < frames; ++i)
        {
            const size_t position = folded ? frames - 1 - i : i;
            char label[4097];
            uint64_t pc = 0;
            const char *module = "[kernel]";
            if (position < s.kernel_count)
            {
                pc = pcs[s.user_count + position];
                snprintf(label, sizeof(label), "[kernel] 0x%" PRIx64, pc);
            }
            else if (position == s.kernel_count && (s.flags & syscall_anchor))
                strcpy(label, "[syscall]");
            else
            {
                pc = pcs[position - s.kernel_count - bool(s.flags & syscall_anchor)];
                module = h.comm;
                if (!user_label(image, record, pc, label))
                    return false;
            }
            if (!folded)
                printf("\t%016" PRIx64 " %s (%s)\n", pc, label, module);
            else
            {
                const size_t len = strlen(label);
                if (used + len + 2 > sizeof(line))
                    return false;
                line[used++] = ';';
                memcpy(line + used, label, len + 1);
                used += len;
            }
        }
        if (!folded)
            putchar('\n');
        else if (!stacks.add(line, used + 1))
            return false;
    }
    stacks.print();
    return fflush(stdout) == 0 && !ferror(stdout);
}
} // namespace

int perf_script(int argc, char **argv)
{
    const char *path = nullptr, *debug = nullptr;
    bool folded = false;
    for (int i = 2; i < argc; i += 2)
    {
        if (i + 1 < argc && !path && !strcmp(argv[i], "-i"))
            path = argv[i + 1];
        else if (i + 1 < argc && !debug && !strcmp(argv[i], "--debug-file"))
            debug = argv[i + 1];
        else if (i + 1 < argc && !folded && !strcmp(argv[i], "--format") && !strcmp(argv[i + 1], "folded"))
            folded = true;
        else
        {
            path = nullptr;
            break;
        }
    }
    if (!path)
    {
        fprintf(stderr, "usage: perf script -i FILE [--format folded] [--debug-file PATH]\n");
        return 2;
    }
    recording record;
    if (!record.load(path))
    {
        fprintf(stderr, "perf: unreadable, invalid or unsupported .naosperf recording\n");
        return 1;
    }
    symbol_image image;
    if (debug)
    {
        image.identity_size = record.header.id_size;
        memcpy(image.identity, record.header.build_id, image.identity_size);
        if (!image.open_index(debug, nullptr, true))
            return 1;
    }
    if (!render(record, image, folded))
    {
        fprintf(stderr, "perf: cannot resolve or export stacks (check mapping offsets and output size)\n");
        return 1;
    }
    if (record.stats.dropped || record.stats.truncated)
        fprintf(stderr, "perf: dropped=%" PRIu64 " truncated=%" PRIu64 "\n", record.stats.dropped,
                record.stats.truncated);
    return 0;
}
