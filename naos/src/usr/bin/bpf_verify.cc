#include "bpf_program.h"
#include "observation.hpp"
#include <stdio.h>
#include <string.h>

int bpf_verify(int argc, char **argv)
{
    const char *path = nullptr, *section = nullptr;
    for (int i = 2; i + 1 < argc; i += 2)
    {
        if (!strcmp(argv[i], "--program") && !path)
            path = argv[i + 1];
        else if (!strcmp(argv[i], "--section") && !section)
            section = argv[i + 1];
        else
            break;
    }
    if (argc != 6 || !path || !section || !*section)
    {
        fprintf(stderr, "usage: bpf verify --program FILE --section NAME\n");
        return 2;
    }
    input_file file;
    if (!file.read_file(path, NAOS_BPF_MAX_OBJECT_BYTES))
    {
        fprintf(stderr, "bpf: cannot read object (limit 1 MiB)\n");
        return 1;
    }
    size_t offset = 0, count = 0, pc = 0;
    if (const auto error = naos_bpf_program(file.data, file.size, section, &offset, &count, &pc))
    {
        if (pc == SIZE_MAX)
            fprintf(stderr, "bpf: ELF: %s\n", error);
        else
            fprintf(stderr, "bpf: instruction %zu: %s\n", pc, error);
        return 1;
    }
    printf("verified %zu instructions (offline)\n", count);
    return 0;
}
