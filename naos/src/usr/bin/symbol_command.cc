#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <naos/loader.h>
#include <naos/symbols.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/auxv.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <unistd.h>

[[gnu::weak]] void *__dso_handle;
extern char __executable_start[];
[[gnu::weak]] void *__ehdr_start = __executable_start;
extern "C" int naos_native_spawn(pid_t *, const char *, char *const[], char *const[]);
extern char **environ;

namespace
{
#ifdef NAOS_PERF
constexpr bool perf = true;
constexpr const char *command = "/bin/perf";
constexpr const char *usage = "perf symbolize ELF BUILD_ID PC MAP_START MAP_END FILE_OFFSET LOAD_BIAS";
#else
constexpr bool perf = false;
constexpr const char *command = "/bin/bpf";
constexpr const char *usage = "bpf lookup ELF BUILD_ID FUNCTION";
#endif

bool number(const char *value, uint64_t &result)
{
    if (*value < '0' || *value > '9')
        return false;
    errno = 0;
    char *end = nullptr;
    result = strtoull(value, &end, 0);
    return !errno && *end == 0;
}

int digit(char c)
{
    if (c >= '0' && c <= '9')
        return c - '0';
    if (c >= 'a' && c <= 'f')
        return c - 'a' + 10;
    if (c >= 'A' && c <= 'F')
        return c - 'A' + 10;
    return -1;
}

struct symbol_image
{
    naos_symbols_open_request_t request{};
    uint8_t identity[64]{};
    void *module = nullptr;
    const naos_symbols_api_v1_t *api = nullptr;
    uint64_t index = 0;

    ~symbol_image()
    {
        if (index)
            api->close(index);
        if (module)
            dlclose(module);
        free(const_cast<uint8_t *>(request.image));
    }

    bool load(const char *path, const char *id)
    {
        const size_t length = strlen(id);
        if (!length || length % 2 || length > 2 * sizeof(identity))
            return false;
        for (size_t i = 0; i < length; i += 2)
        {
            int high = digit(id[i]), low = digit(id[i + 1]);
            if (high < 0 || low < 0)
                return false;
            identity[i / 2] = high * 16 + low;
        }
        request.struct_size = sizeof(request);
        request.expected_build_id = identity;
        request.expected_build_id_len = length / 2;
        const int fd = open(path, O_RDONLY);
        if (fd < 0)
            return false;
        struct stat st{};
        if (fstat(fd, &st) != 0 || st.st_size <= 0 || st.st_size > (128 << 20))
        {
            close(fd);
            return false;
        }
        request.image_len = st.st_size;
        auto *bytes = static_cast<uint8_t *>(malloc(request.image_len));
        request.image = bytes;
        size_t offset = 0;
        while (bytes && offset < request.image_len)
        {
            const auto size = read(fd, bytes + offset, request.image_len - offset);
            if (size < 0 && errno == EINTR)
                continue;
            if (size <= 0)
                break;
            offset += size;
        }
        close(fd);
        return offset == request.image_len;
    }

    bool open_index()
    {
        module = dlopen("libnaos_symbols.so", RTLD_NOW | RTLD_LOCAL);
        auto entry =
            module ? reinterpret_cast<decltype(&naos_symbols_get_api_v1)>(dlsym(module, "naos_symbols_get_api_v1"))
                   : nullptr;
        if (!entry)
        {
            const auto error = dlerror();
            fprintf(stderr, "%s: libnaos_symbols.so: %s\n", command, error ? error : "missing API");
            return false;
        }
        api = entry();
        const auto needed = NAOS_SYMBOLS_FEATURE_BUILD_ID |
                            (perf ? NAOS_SYMBOLS_FEATURE_LOOKUP_PC : NAOS_SYMBOLS_FEATURE_LOOKUP_FUNCTION);
        if (!api || api->struct_size < sizeof(*api) || (api->features & needed) != needed || !api->open ||
            !api->close || (perf ? !api->lookup_pc : !api->function_count || !api->function_candidate))
        {
            fprintf(stderr, "%s: incomplete symbol API\n", command);
            return false;
        }
        const auto result = api->open(&request, &index);
        if (result.error == NAOS_SYMBOLS_OK)
            return true;
        if (result.error == NAOS_SYMBOLS_IDENTITY_MISMATCH)
            fprintf(stderr, "%s: ELF Build ID mismatch\n", command);
        else
            fprintf(stderr, "%s: cannot index ELF (error %u)\n", command, result.error);
        return false;
    }
};

template <typename Lookup> int print_symbol(Lookup lookup)
{
    naos_symbols_symbol_info_t info{};
    info.struct_size = sizeof(info);
    auto lengths = lookup(&info, nullptr, 0, nullptr, 0);
    if (lengths.error != NAOS_SYMBOLS_BUFFER_TOO_SMALL)
        return lengths.error;
    auto *raw = static_cast<uint8_t *>(malloc(lengths.required_raw_name));
    auto *display = static_cast<uint8_t *>(malloc(lengths.required_display_name));
    if (!raw || !display)
    {
        free(raw);
        free(display);
        return NAOS_SYMBOLS_OUT_OF_MEMORY;
    }
    auto result = lookup(&info, raw, lengths.required_raw_name, display, lengths.required_display_name);
    if (result.error == NAOS_SYMBOLS_OK)
    {
        printf("%.*s", int(result.required_display_name), reinterpret_cast<char *>(display));
        if (perf)
            printf("+0x%llx\n", static_cast<unsigned long long>(info.function_offset));
        else
            printf(" [%.*s] elf=0x%llx file=0x%llx\n", int(result.required_raw_name), reinterpret_cast<char *>(raw),
                   static_cast<unsigned long long>(info.elf_address),
                   static_cast<unsigned long long>(info.file_offset));
        fflush(stdout);
    }
    free(raw);
    free(display);
    return result.error;
}

int query(symbol_image &image, char **args)
{
    if (perf)
    {
        uint64_t pc = 0;
        naos_symbols_mapping_t map{};
        map.struct_size = sizeof(map);
        map.image_build_id = image.identity;
        map.image_build_id_len = image.request.expected_build_id_len;
        if (!number(args[4], pc) || !number(args[5], map.runtime_start) || !number(args[6], map.runtime_end) ||
            !number(args[7], map.file_offset) || !number(args[8], map.load_bias))
            return NAOS_SYMBOLS_INVALID_ARGUMENT;
        return print_symbol([&](auto *info, uint8_t *raw, size_t nr, uint8_t *display, size_t nd) {
            return image.api->lookup_pc(image.index, &map, pc, info, raw, nr, display, nd);
        });
    }
    auto *name = reinterpret_cast<const uint8_t *>(args[4]);
    size_t length = strlen(args[4]);
    uint64_t count = 0;
    auto result = image.api->function_count(image.index, name, length, &count);
    if (result.error)
        return result.error;
    if (!count)
        return NAOS_SYMBOLS_NOT_FOUND;
    for (uint64_t i = 0; i < count; ++i)
    {
        auto error = print_symbol([&](auto *info, uint8_t *raw, size_t nr, uint8_t *display, size_t nd) {
            return image.api->function_candidate(image.index, name, length, i, info, raw, nr, display, nd);
        });
        if (error)
            return error;
    }
    if (count > 1)
    {
        fprintf(stderr, "bpf: ambiguous function, specify a unique link name\n");
        return NAOS_SYMBOLS_INVALID_ARGUMENT;
    }
    return NAOS_SYMBOLS_OK;
}
} // namespace

int main(int argc, char **argv)
{
    if (argc != (perf ? 9 : 5) || strcmp(argv[1], perf ? "symbolize" : "lookup"))
    {
        fprintf(stderr, "usage: %s\n", usage);
        return argc == 2 && !strcmp(argv[1], "--help") ? 0 : 2;
    }
    if (!getauxval(AT_NAOS_RUNTIME))
    {
        pid_t pid = -1;
        int status = 0;
        if (getauxval(AT_BASE) || naos_native_spawn(&pid, command, argv, environ) != 0 ||
            waitpid(pid, &status, 0) != pid || !WIFEXITED(status))
        {
            fprintf(stderr, "%s: failed to start with ld-naos\n", command);
            return 1;
        }
        return WEXITSTATUS(status);
    }
    symbol_image image;
    if (!image.load(argv[2], argv[3]))
    {
        fprintf(stderr, "%s: cannot read ELF or invalid hexadecimal Build ID\n", command);
        return 1;
    }
    if (!image.open_index())
        return 1;
    const auto error = query(image, argv);
    if (error)
        fprintf(stderr, "%s: symbol lookup failed (error %d)\n", command, error);
    return error ? 1 : 0;
}
