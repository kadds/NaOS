#include "observation.hpp"
#include <errno.h>
#include <naos/loader.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/auxv.h>
#include <sys/wait.h>
#include <unistd.h>

#ifdef NAOS
[[gnu::weak]] void *__dso_handle;
extern char __executable_start[];
[[gnu::weak]] void *__ehdr_start = __executable_start;
extern "C" int naos_native_spawn(pid_t *, const char *, char *const[], char *const[]);
extern char **environ;
#endif

namespace
{
#ifdef NAOS_PERF
constexpr bool perf = true;
constexpr const char *command = "/bin/perf";
constexpr const char *usage =
    "perf symbolize ELF BUILD_ID PC MAP_START MAP_END FILE_OFFSET LOAD_BIAS [--debug-file PATH]\n"
    "       perf script -i FILE [--format folded] [--debug-file PATH]"
#ifdef NAOS
    "\n       perf record -p PID [-t TID] [--filter-cpu C[,C...]] [-e cpu-clock:u|k|uk] [-F HZ] [-g|--call-graph dwarf] [--duration Ns] [-o FILE] [--elf PATH] [--debug-file PATH] [--comm NAME]"
#endif
    ;
#else
constexpr bool perf = false;
constexpr const char *command = "/bin/bpf";
constexpr const char *usage = "bpf lookup ELF BUILD_ID FUNCTION [--debug-file PATH]\n"
                              "       bpf verify --program FILE --section NAME"
#ifdef NAOS
                              "\n       bpf resolve --pid PID --symbol ELF!FUNCTION [--debug-file PATH]"
                              "\n       bpf attach --pid PID --symbol ELF!FUNCTION --program FILE [--section NAME] [--duration Ns] [--debug-file PATH] [--agent PATH]"
#endif
    ;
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

bool parse_id(symbol_image &image, const char *id)
{
    const size_t length = strlen(id);
    if (!length || length % 2 || length > 2 * sizeof(image.identity))
        return false;
    for (size_t i = 0; i < length; i += 2)
    {
        int high = digit(id[i]), low = digit(id[i + 1]);
        if (high < 0 || low < 0)
            return false;
        image.identity[i / 2] = high * 16 + low;
    }
    image.identity_size = length / 2;
    return true;
}
} // namespace

namespace
{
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
        map.image_build_id_len = image.identity_size;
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
    const int expected = perf ? 9 : 5;
    const bool offline = argc > 1 && !strcmp(argv[1], perf ? "script" : "verify");
    const bool with_debug = argc == expected + 2 && !strcmp(argv[expected], "--debug-file");
    bool live = false;
    bool attach = false;
    bool record = false;
#if defined(NAOS) && !defined(NAOS_PERF)
    live = (argc == 6 || (argc == 8 && !strcmp(argv[6], "--debug-file"))) && !strcmp(argv[1], "resolve") &&
           !strcmp(argv[2], "--pid") && !strcmp(argv[4], "--symbol");
    attach = argc > 1 && !strcmp(argv[1], "attach");
#endif
#if defined(NAOS) && defined(NAOS_PERF)
    record = argc > 1 && !strcmp(argv[1], "record");
#endif
    if (!live && !attach && !record && !offline &&
        ((argc != expected && !with_debug) || strcmp(argv[1], perf ? "symbolize" : "lookup")))
    {
        fprintf(stderr, "usage: %s\n", usage);
        return argc == 2 && !strcmp(argv[1], "--help") ? 0 : 2;
    }
#ifdef NAOS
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
#endif
#if defined(NAOS) && !defined(NAOS_PERF)
    if (live)
    {
        uint64_t instance = 0;
        if (!number(argv[3], instance))
            return 2;
        return bpf_resolve(instance, argv[5], argc == 8 ? argv[7] : nullptr);
    }
    if (attach)
    {
        uint64_t pid = 0;
        const char *sym = nullptr;
        const char *prog = nullptr;
        const char *sect = ".text";
        const char *dbg = nullptr;
        const char *agent = nullptr;
        uint64_t duration_ms = 2000;
        for (int i = 2; i < argc; ++i)
        {
            if (!strcmp(argv[i], "--pid") && i + 1 < argc)
            {
                if (!number(argv[++i], pid))
                    return 2;
            }
            else if (!strcmp(argv[i], "--symbol") && i + 1 < argc)
                sym = argv[++i];
            else if (!strcmp(argv[i], "--program") && i + 1 < argc)
                prog = argv[++i];
            else if (!strcmp(argv[i], "--section") && i + 1 < argc)
                sect = argv[++i];
            else if (!strcmp(argv[i], "--debug-file") && i + 1 < argc)
                dbg = argv[++i];
            else if (!strcmp(argv[i], "--agent") && i + 1 < argc)
                agent = argv[++i];
            else if (!strcmp(argv[i], "--duration") && i + 1 < argc)
            {
                const char *v = argv[++i];
                char *end = nullptr;
                unsigned long long n = strtoull(v, &end, 10);
                if (!end || end == v)
                    return 2;
                if (!strcmp(end, "ms"))
                    duration_ms = n;
                else if (!strcmp(end, "s") || !*end)
                    duration_ms = n * 1000ULL;
                else
                    return 2;
            }
            else
            {
                fprintf(stderr, "usage: %s\n", usage);
                return 2;
            }
        }
        return bpf_attach_naos(pid, sym, prog, sect, duration_ms, dbg, agent);
    }
#endif
#if defined(NAOS) && defined(NAOS_PERF)
    if (record)
        return perf_record(argc, argv);
#endif
    if (offline)
    {
#ifdef NAOS_PERF
        return perf_script(argc, argv);
#else
        return bpf_verify(argc, argv);
#endif
    }
    symbol_image image;
    if (!parse_id(image, argv[3]))
    {
        fprintf(stderr, "%s: invalid hexadecimal Build ID\n", command);
        return 1;
    }
    if (!image.open_index(argv[2], with_debug ? argv[expected + 1] : nullptr, perf))
        return 1;
    const auto error = query(image, argv);
    if (error)
        fprintf(stderr, "%s: symbol lookup failed (error %d)\n", command, error);
    return error ? 1 : 0;
}
