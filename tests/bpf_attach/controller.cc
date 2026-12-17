// Linux preflight controller. The inherited socket is a one-shot grant from
// the launcher. A PID alone never opens a target or a perf endpoint.
#include "bpf_attach.hpp"
#include "bpf_event.h"
#include "observation.hpp"
#include <chrono>
#include <cstdio>
#include <poll.h>
#include <sys/socket.h>
#include <unistd.h>

namespace
{
using clock_type = std::chrono::steady_clock;
using namespace std::chrono_literals;

struct header
{
    uint16_t version, kind;
    uint32_t size;
};
struct counters
{
    uint64_t lost, filtered, dropped, delivered;
};
struct result
{
    naos_bpf_event_v1 event;
    uint64_t value;
};

struct frame
{
    header h;
    uint8_t payload[40 + 16 * sizeof(result)];
};
static_assert(sizeof(frame) == 1200);

int endpoint;

bool packet(void *dest, size_t len)
{
    pollfd p{endpoint, POLLIN, 0};
    return poll(&p, 1, 2000) == 1 && recv(endpoint, dest, len, MSG_TRUNC) == ssize_t(len);
}

bool message(frame &msg)
{
    pollfd p{endpoint, POLLIN, 0};
    if (poll(&p, 1, 2000) != 1)
        return false;
    auto n = recv(endpoint, &msg, sizeof(msg), MSG_TRUNC);
    if (n < ssize_t(sizeof(header)) || n > ssize_t(sizeof(msg)) || msg.h.version != 1 || msg.h.size != n)
        return false;
    if (msg.h.kind == 2 && n > 12 && n <= 268)
    {
        uint32_t stage;
        memcpy(&stage, msg.payload, 4);
        fprintf(stderr, "agent error stage=%u: %.*s\n", stage, int(n - 12), msg.payload + 4);
        return false;
    }
    return true;
}

bool collect(uint64_t entry, const bpf::probe &probe, uint64_t id, int seconds)
{
    auto end = clock_type::now() + std::chrono::seconds(seconds);
    bool stopped = false;
    uint64_t batch = 0, last = 0;
    counters previous{};
    for (;;)
    {
        if (!stopped)
        {
            auto ms = std::chrono::duration_cast<std::chrono::milliseconds>(end - clock_type::now()).count();
            pollfd p{endpoint, POLLIN, 0};
            if (ms <= 0 || poll(&p, 1, int(ms)) == 0)
            {
                const header stop{1, 4, 8};
                if (send(endpoint, &stop, sizeof(stop), MSG_NOSIGNAL) != sizeof(stop))
                    return false;
                stopped = true;
            }
        }
        frame msg{};
        if (!message(msg))
            return false;
        const bool done = msg.h.kind == 5;
        if (done ? (!stopped || msg.h.size != 40)
                 : (msg.h.kind != 3 || msg.h.size <= 48 || (msg.h.size - 48) % sizeof(result)))
            return false;
        counters stats;
        memcpy(&stats, msg.payload + (done ? 0 : 8), sizeof(stats));
        const size_t count = done ? 0 : (msg.h.size - 48) / sizeof(result);
        if (stats.lost < previous.lost || stats.filtered < previous.filtered || stats.dropped < previous.dropped ||
            stats.delivered < previous.delivered || stats.delivered - previous.delivered != count)
            return false;
        previous = stats;
        if (done)
        {
            printf("done delivered=%lu filtered=%lu kernel_dropped=%lu output_dropped=%lu\n", stats.delivered,
                   stats.filtered, stats.lost, stats.dropped);
            return true;
        }
        uint64_t index;
        memcpy(&index, msg.payload, 8);
        if (index != ++batch)
            return false;
        for (size_t i = 0; i < count; ++i)
        {
            result row;
            memcpy(&row, msg.payload + 40 + i * sizeof(row), sizeof(row));
            const auto &e = row.event;
            if (e.version != 1 || e.size != 64 || e.reserved || e.probe_id != id ||
                e.exec_generation != probe.image.exec_generation || e.entry != entry || e.sequence <= last ||
                !row.value)
                return false;
            last = e.sequence;
            printf("hit seq=%lu tid=%lu cpu=%u value=%lu\n", last, e.tid, e.cpu, row.value);
        }
    }
}

bool attach(uint64_t pid, const char *name, const char *path, int seconds)
{
    input_file object;
    if (!object.read_file(path, 65536) || send(endpoint, "A", 1, MSG_NOSIGNAL) != 1)
        return false;
    bpf::probe selected{};
    auto &map = selected.image;
    if (!packet(&map, sizeof(map)) || !map.valid() || map.instance != pid)
        return false;
    symbol_image target;
    target.identity_size = map.id_size;
    memcpy(target.identity, map.build_id, map.id_size);
    if (!target.open_index("./fixture", nullptr, false))
        return false;
    uint64_t count = 0;
    const auto *key = reinterpret_cast<const uint8_t *>(name);
    auto n = strlen(name);
    if (target.api->function_count(target.index, key, n, &count).error || count != 1)
    {
        fprintf(stderr, "expected one function, found %lu\n", count);
        return false;
    }
    naos_symbols_symbol_info_t info{};
    info.struct_size = sizeof(info);
    uint8_t raw[4096], display[4096];
    if (target.api->function_candidate(target.index, key, n, 0, &info, raw, sizeof(raw), display, sizeof(display))
            .error)
        return false;
    selected.offset = info.file_offset;
    selected.elf_address = info.elf_address;
    uint64_t entry = 0;
    if (!selected.resolve(map, entry) || send(endpoint, object.data, object.size, MSG_NOSIGNAL) != ssize_t(object.size))
        return false;
    frame ready{};
    if (!message(ready) || ready.h.kind != 1 || ready.h.size != 12)
        return false;
    uint32_t insns;
    memcpy(&insns, ready.payload, sizeof(insns));
    bpf::executable after{};
    if (!insns || insns > 4096 || !packet(&after, sizeof(after)) || !selected.resolve(after, entry))
        return false;
    map = after;
    uint64_t id = 0;
    if (send(endpoint, &selected, sizeof(selected), MSG_NOSIGNAL) != sizeof(selected) || !packet(&id, sizeof(id)) ||
        !id)
        return false;
    printf("attached pid=%lu function=%s instructions=%u\n", pid, name, insns);
    fflush(stdout);
    return collect(entry, selected, id, seconds);
}
} // namespace

int main(int argc, char **argv)
{
    const char *grant = getenv("NAOS_TEST_BPF_ENDPOINT");
    if (!grant || argc != 12 || strcmp(argv[1], "attach") || strcmp(argv[2], "--pid") || strcmp(argv[4], "--symbol") ||
        strncmp(argv[5], "fixture!", 8) || !argv[5][8] || strcmp(argv[6], "--program") ||
        strcmp(argv[8], "--section") || strcmp(argv[9], ".text") || strcmp(argv[10], "--duration") ||
        strlen(argv[11]) != 2 || argv[11][1] != 's' || argv[11][0] < '1' || argv[11][0] > '5')
        return 2;
    endpoint = atoi(grant);
    char *end = nullptr;
    const auto pid = strtoul(argv[3], &end, 10);
    return pid && !*end && attach(pid, argv[5] + 8, argv[7], argv[11][0] - '0') ? 0 : 1;
}
