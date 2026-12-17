#include "observation.hpp"
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <sys/stat.h>
#include <unistd.h>

bool input_file::read_file(const char *path, size_t limit)
{
    const int fd = open(path, O_RDONLY);
    if (fd < 0)
        return false;
    struct stat st{};
    if (fstat(fd, &st) != 0 || st.st_size <= 0 || static_cast<uint64_t>(st.st_size) > limit)
    {
        close(fd);
        return false;
    }
    size = st.st_size;
    data = static_cast<uint8_t *>(malloc(size));
    size_t offset = 0;
    while (data && offset < size)
    {
        constexpr size_t chunk = 64 * 1024;
        const auto count = read(fd, data + offset, size - offset < chunk ? size - offset : chunk);
        if (count < 0 && errno == EINTR)
            continue;
        if (count <= 0)
            break;
        offset += count;
    }
    close(fd);
    return offset == size;
}

symbol_image::~symbol_image()
{
    if (index)
        api->close(index);
    if (module)
        dlclose(module);
}

bool symbol_image::load_files(const char *path, const char *debug_path, bool perf)
{
    const char *command = perf ? "/bin/perf" : "/bin/bpf";
    if (!image.read_file(path, 128 << 20) || (debug_path && !debug.read_file(debug_path, 128 << 20)))
    {
        fprintf(stderr, "%s: cannot read ELF or debug file\n", command);
        return false;
    }
    module = dlopen("libnaos_symbols.so", RTLD_NOW | RTLD_LOCAL);
    auto entry = module ? reinterpret_cast<decltype(&naos_symbols_get_api_v1)>(dlsym(module, "naos_symbols_get_api_v1"))
                        : nullptr;
    if (!entry)
    {
        const auto error = dlerror();
        fprintf(stderr, "%s: libnaos_symbols.so: %s\n", command, error ? error : "missing API");
        return false;
    }
    api = entry();
    const auto needed =
        NAOS_SYMBOLS_FEATURE_BUILD_ID | (perf ? NAOS_SYMBOLS_FEATURE_LOOKUP_PC : NAOS_SYMBOLS_FEATURE_LOOKUP_FUNCTION);
    if (!api || api->struct_size < sizeof(*api) || api->abi_major != NAOS_SYMBOLS_ABI_MAJOR ||
        (api->features & needed) != needed || !api->open || !api->close ||
        (perf ? !api->lookup_pc : !api->function_count || !api->function_candidate))
    {
        fprintf(stderr, "%s: incomplete symbol API\n", command);
        return false;
    }
    return true;
}

uint32_t symbol_image::try_identity()
{
    naos_symbols_open_request_t request{};
    request.struct_size = sizeof(request);
    request.image = image.data;
    request.image_len = image.size;
    request.debug_image = debug.data;
    request.debug_image_len = debug.size;
    request.expected_build_id = identity;
    request.expected_build_id_len = identity_size;
    return api->open(&request, &index).error;
}

bool symbol_image::open_index(const char *path, const char *debug_path, bool perf)
{
    const char *command = perf ? "/bin/perf" : "/bin/bpf";
    if (!load_files(path, debug_path, perf))
        return false;
    const auto error = try_identity();
    if (error == NAOS_SYMBOLS_OK)
        return true;
    if (error == NAOS_SYMBOLS_IDENTITY_MISMATCH)
        fprintf(stderr, "%s: ELF Build ID mismatch\n", command);
    else
        fprintf(stderr, "%s: cannot index ELF (error %u)\n", command, error);
    return false;
}
