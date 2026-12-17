#include "bpf_attach.hpp"
#include "observation.hpp"
#include <naos/observation.hpp>
#include <stdio.h>

namespace
{
using namespace nao::observation;

bool lookup(symbol_image &image, const char *name, bpf::probe &probe)
{
    const auto *key = reinterpret_cast<const uint8_t *>(name);
    const size_t length = strlen(name);
    uint64_t count = 0;
    if (image.api->function_count(image.index, key, length, &count).error || count != 1)
    {
        fprintf(stderr, "bpf: expected a unique function, found %llu\n", (unsigned long long)count);
        return false;
    }
    naos_symbols_symbol_info_t info{};
    info.struct_size = sizeof(info);
    auto candidate = image.api->function_candidate;
    auto sizes = candidate(image.index, key, length, 0, &info, nullptr, 0, nullptr, 0);
    if (sizes.error != NAOS_SYMBOLS_BUFFER_TOO_SMALL)
        return false;
    auto *raw = static_cast<uint8_t *>(malloc(sizes.required_raw_name));
    auto *display = static_cast<uint8_t *>(malloc(sizes.required_display_name));
    const bool ok = raw && display &&
                    !candidate(image.index, key, length, 0, &info, raw, sizes.required_raw_name, display,
                               sizes.required_display_name)
                         .error;
    free(raw);
    free(display);
    if (ok)
    {
        probe.offset = info.file_offset;
        probe.elf_address = info.elf_address;
    }
    return ok;
}

// The caller supplies its own path. A kernel snapshot never grants file access.
int select_probe(const nao::handle &view, uint64_t instance, symbol_image &image, const char *name,
                 bpf::probe &selected)
{
    process::snapshot_images_response header{};
    nao::handle snapshot;
    int error = capture(view, header, snapshot);
    if (error)
        return error;
    if (header.instance_id != instance || !header.count || header.count > 128)
        return NA_STATUS_INVALID_MESSAGE;
    bool found = false;
    for (uint32_t cursor = 0; cursor < header.count;)
    {
        images::read_page_response page{};
        error = read_page(snapshot, cursor, page.entries_storage.size(), page);
        if (error)
            return error;
        if (!page.entries.count || page.next_cursor != cursor + page.entries.count || page.next_cursor > header.count ||
            page.done != (page.next_cursor == header.count))
            return NA_STATUS_INVALID_MESSAGE;
        cursor = page.next_cursor;
        for (uint32_t i = 0; i < page.entries.count; ++i)
        {
            const auto &entry = page.entries.data[i];
            if (entry.source != 2)
                continue;
            if (!entry.build_id_size || entry.build_id_size > sizeof(image.identity) ||
                entry.file_start < entry.start || entry.file_start >= entry.end ||
                entry.file_bytes > entry.end - entry.file_start)
                return NA_STATUS_INVALID_MESSAGE;
            if (!image.index)
            {
                image.identity_size = entry.build_id_size;
                memcpy(image.identity, entry.build_id.data(), image.identity_size);
                const auto status = image.try_identity();
                if (status == NAOS_SYMBOLS_IDENTITY_MISMATCH)
                    continue;
                if (status || !lookup(image, name, selected))
                    return NA_STATUS_INVALID_ARGUMENT;
            }
            if (image.identity_size != entry.build_id_size ||
                memcmp(image.identity, entry.build_id.data(), image.identity_size))
                continue;
            bpf::executable map{instance,
                                header.exec_generation,
                                header.mapping_generation,
                                entry.mapping_id,
                                entry.file_start,
                                entry.file_offset,
                                entry.file_bytes,
                                entry.load_bias,
                                entry.build_id_size,
                                {}};
            memcpy(map.build_id, image.identity, image.identity_size);
            bpf::probe candidate{map, selected.offset, selected.elf_address};
            uint64_t address = 0;
            if (!candidate.resolve(map, address))
                continue;
            if (found)
            {
                fprintf(stderr, "bpf: multiple matching executable mappings\n");
                return NA_STATUS_INVALID_ARGUMENT;
            }
            selected = candidate;
            found = true;
        }
    }
    if (!found)
    {
        fprintf(stderr, "bpf: no executable mapping matches this Build ID and function offset\n");
        return NA_STATUS_INVALID_ARGUMENT;
    }
    return 0;
}
} // namespace

int bpf_resolve(uint64_t instance, const char *symbol, const char *debug_path)
{
    const char *separator = strchr(symbol, '!');
    if (!instance || !separator || separator == symbol || !separator[1] || separator - symbol > 4095)
        return 2;
    nao::handle root, view;
    int error = nao::observation::open(root);
    if (!error)
        error = claim(root, instance, view);
    if (error)
    {
        fprintf(stderr, "bpf: image lease unavailable for pid %llu (error %d)\n", (unsigned long long)instance, error);
        return 1;
    }
    char path[4096]{};
    memcpy(path, symbol, separator - symbol);
    symbol_image image;
    if (!image.load_files(path, debug_path, false))
        return 1;
    bpf::probe selected{};
    error = select_probe(view, instance, image, separator + 1, selected);
    if (error)
    {
        fprintf(stderr, "bpf: resolve failed (error %d)\n", error);
        return 1;
    }
    const auto &map = selected.image;
    uint64_t address = 0;
    if (!selected.resolve(map, address))
        return 1;
    printf("resolved %s pid=%llu exec=%llu generation=%llu mapping=%llu file=0x%llx pc=0x%llx\n", symbol,
           (unsigned long long)instance, (unsigned long long)map.exec_generation,
           (unsigned long long)map.mapping_generation, (unsigned long long)map.mapping_id,
           (unsigned long long)selected.offset, (unsigned long long)address);
    fflush(stdout);
    return 0;
}
