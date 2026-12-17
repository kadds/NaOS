// Explicitly opted-in Linux test target. The launcher supplies the private
// socket and immutable program. The controller cannot choose a library,
// thread, executable path, or any destination other than handle_request.
#include "bpf_attach.hpp"
#include "bpf_event.h"
#include <atomic>
#include <chrono>
#include <cstdio>
#include <cstdlib>
#include <dlfcn.h>
#include <fcntl.h>
#include <link.h>
#include <linux/hw_breakpoint.h>
#include <linux/perf_event.h>
#include <poll.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <thread>
#include <unistd.h>
#include <vector>

using namespace std::chrono_literals;
using clock_type = std::chrono::steady_clock;
static constexpr size_t calls = 37;
static std::atomic<bool> run_batch, complete;
static std::atomic<size_t> business_count;

extern "C" [[gnu::noinline]] void handle_request() { business_count.fetch_add(1, std::memory_order_relaxed); }

namespace
{
struct start
{
    uint32_t version, size;
    const void *object;
    size_t length;
    const char *section;
    size_t section_length;
    void *context;
    int (*send)(void *, const void *, size_t);
    int (*wait_writable)(void *);
    int (*next)(void *, void *, size_t, uint64_t *);
};

bpf::executable snapshot()
{
    bpf::executable out{};
    dl_iterate_phdr(
        [](dl_phdr_info *info, size_t, void *opaque) {
            if (*info->dlpi_name)
                return 0;
            auto &map = *static_cast<bpf::executable *>(opaque);
            map.instance = getpid();
            map.exec_generation = 1;
            map.mapping_generation = info->dlpi_adds + info->dlpi_subs;
            map.load_bias = info->dlpi_addr;
            for (size_t i = 0; i < info->dlpi_phnum; ++i)
            {
                const auto &ph = info->dlpi_phdr[i];
                const auto base = info->dlpi_addr + ph.p_vaddr;
                const auto entry = reinterpret_cast<uintptr_t>(handle_request);
                if (ph.p_type == PT_LOAD && (ph.p_flags & PF_X) && entry >= base && entry - base < ph.p_filesz)
                {
                    map.mapping_id = i + 1;
                    map.start = base;
                    map.file_offset = ph.p_offset;
                    map.file_bytes = ph.p_filesz;
                }
                if (ph.p_type == PT_NOTE)
                {
                    const auto *note = reinterpret_cast<const Elf64_Nhdr *>(base);
                    if (ph.p_filesz >= sizeof(*note) + 4 && note->n_type == NT_GNU_BUILD_ID && note->n_namesz == 4 &&
                        note->n_descsz <= sizeof(map.build_id) && note->n_descsz <= ph.p_filesz - sizeof(*note) - 4 &&
                        !memcmp(note + 1, "GNU", 4))
                    {
                        map.id_size = note->n_descsz;
                        memcpy(map.build_id, reinterpret_cast<const char *>(note + 1) + 4, map.id_size);
                    }
                }
            }
            return 1;
        },
        &out);
    return out;
}

struct reader
{
    int socket;
    int fd = -1;
    size_t length = sysconf(_SC_PAGESIZE) * 9;
    perf_event_mmap_page *page = nullptr;
    bool active = false, stopped = false;
    uint64_t sequence = 0;
    clock_type::time_point expiry = clock_type::now() + 10s;

    ~reader()
    {
        if (fd >= 0)
        {
            ioctl(fd, PERF_EVENT_IOC_DISABLE, 0);
            if (page)
                munmap(page, length);
            close(fd);
        }
    }

    bool wait(short events)
    {
        pollfd p{socket, events, 0};
        return poll(&p, 1, 2000) == 1 && (p.revents & events) && !(p.revents & (POLLERR | POLLHUP));
    }

    bool prepare()
    {
        perf_event_attr attr{};
        attr.type = PERF_TYPE_BREAKPOINT;
        attr.size = sizeof(attr);
        attr.bp_type = HW_BREAKPOINT_X;
        attr.bp_len = sizeof(long);
        attr.bp_addr = reinterpret_cast<uintptr_t>(handle_request);
        attr.disabled = attr.pinned = attr.exclude_kernel = attr.exclude_hv = 1;
        attr.sample_period = 1;
        attr.sample_type = PERF_SAMPLE_IP | PERF_SAMPLE_TID | PERF_SAMPLE_TIME | PERF_SAMPLE_CPU;
        attr.wakeup_events = 1;
        // The main business thread is the sole authorized TID.
        fd = syscall(SYS_perf_event_open, &attr, getpid(), -1, -1, PERF_FLAG_FD_CLOEXEC);
        if (fd < 0)
            return false;
        auto *p = mmap(nullptr, length, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
        if (p == MAP_FAILED)
            return false;
        page = static_cast<perf_event_mmap_page *>(p);
        return page->data_size && page->data_offset + page->data_size == length;
    }

    bool install()
    {
        const auto now = snapshot();
        bpf::probe probe{};
        uint64_t entry = 0;
        if (send(socket, &now, sizeof(now), MSG_NOSIGNAL) != sizeof(now) || !wait(POLLIN) ||
            recv(socket, &probe, sizeof(probe), MSG_TRUNC) != sizeof(probe) || !probe.commit(snapshot(), entry) ||
            entry != reinterpret_cast<uintptr_t>(handle_request) || ioctl(fd, PERF_EVENT_IOC_ENABLE, 0) != 0)
            return false;
        active = true;
        const uint64_t probe_id = 1;
        if (send(socket, &probe_id, sizeof(probe_id), MSG_NOSIGNAL) != sizeof(probe_id))
            return false;
        run_batch.store(true);
        return true;
    }

    void copy(uint64_t tail, void *dest, size_t n)
    {
        auto *data = reinterpret_cast<char *>(page) + page->data_offset;
        size_t at = tail % page->data_size;
        size_t first = std::min(n, size_t(page->data_size) - at);
        memcpy(dest, data + at, first);
        memcpy(static_cast<char *>(dest) + first, data, n - first);
    }

    int next(void *out, size_t capacity, uint64_t *lost)
    {
        if (!active && !install())
            return -1;
        while (clock_type::now() < expiry)
        {
            pollfd fds[] = {{socket, POLLIN, 0}, {fd, POLLIN, 0}};
            if (poll(fds, 2, stopped ? 0 : 20) < 0 || (fds[0].revents & (POLLHUP | POLLERR)) ||
                (fds[1].revents & (POLLHUP | POLLERR)))
                return -1;
            if (!stopped && (fds[0].revents & POLLIN))
            {
                uint64_t stop = 0;
                if (recv(socket, &stop, sizeof(stop), MSG_TRUNC) != sizeof(stop) || stop != 0x0000000800040001ULL ||
                    ioctl(fd, PERF_EVENT_IOC_DISABLE, 0) != 0)
                    return -1;
                stopped = true;
            }
            size_t n = 0;
            uint64_t head = __atomic_load_n(&page->data_head, __ATOMIC_ACQUIRE);
            uint64_t tail = page->data_tail;
            if (head - tail > page->data_size)
                return -1;
            while (tail != head && n < capacity)
            {
                perf_event_header header{};
                if (head - tail < sizeof(header))
                    return -1;
                copy(tail, &header, sizeof(header));
                if (header.size < sizeof(header) || header.size > head - tail)
                    return -1;
                if (header.type == PERF_RECORD_SAMPLE)
                {
                    struct sample
                    {
                        uint64_t ip;
                        uint32_t pid, tid;
                        uint64_t time;
                        uint32_t cpu, reserved;
                    } s{};
                    if (header.size != sizeof(header) + sizeof(s))
                        return -1;
                    copy(tail + sizeof(header), &s, sizeof(s));
                    if (s.ip != reinterpret_cast<uintptr_t>(handle_request) || s.pid != unsigned(getpid()) ||
                        s.tid != s.pid)
                        return -1;
                    naos_bpf_event_v1 event{64, 1, s.time, s.cpu, 0, s.tid, 1, 1, s.ip, ++sequence};
                    memcpy(static_cast<char *>(out) + n * sizeof(event), &event, sizeof(event));
                    ++n;
                }
                tail += header.size;
            }
            __atomic_store_n(&page->data_tail, tail, __ATOMIC_RELEASE);
            if (n)
                return int(n);
            if (stopped)
            {
                uint64_t total = 0;
                if (read(fd, &total, sizeof(total)) != sizeof(total) || total < sequence)
                    return -1;
                *lost = total - sequence;
                return 0;
            }
        }
        return -1;
    }
};

int attach(int socket, int program)
{
    struct stat st{};
    const int seals = F_SEAL_WRITE | F_SEAL_GROW | F_SEAL_SHRINK;
    int actual = fcntl(program, F_GET_SEALS);
    if (actual < 0 || (actual & seals) != seals || fstat(program, &st) || st.st_size <= 0 || st.st_size > 65536)
        return 1;
    const auto mapping = snapshot();
    reader input{socket};
    std::vector<char> requested(st.st_size);
    if (!mapping.valid() || send(socket, &mapping, sizeof(mapping), MSG_NOSIGNAL) != sizeof(mapping) ||
        !input.wait(POLLIN) || recv(socket, requested.data(), requested.size(), MSG_TRUNC) != st.st_size)
        return 1;
    void *object = mmap(nullptr, st.st_size, PROT_READ, MAP_PRIVATE, program, 0);
    if (object == MAP_FAILED)
        return 1;
    int result = 1;
    if (!memcmp(requested.data(), object, st.st_size) && input.prepare())
    {
        auto *module = dlopen("./libnaos_bpf_agent.so", RTLD_NOW | RTLD_LOCAL);
        auto run = module ? reinterpret_cast<int (*)(const start *)>(dlsym(module, "naos_bpf_agent_run_v1")) : nullptr;
        if (run)
        {
            start args{1,
                       sizeof(start),
                       object,
                       size_t(st.st_size),
                       ".text",
                       6,
                       &input,
                       [](void *ctx, const void *data, size_t size) {
                           int fd = static_cast<reader *>(ctx)->socket;
                           if (send(fd, data, size, MSG_DONTWAIT | MSG_NOSIGNAL) == ssize_t(size))
                               return 0;
                           return errno == EAGAIN ? 1 : -1;
                       },
                       [](void *ctx) { return static_cast<reader *>(ctx)->wait(POLLOUT) ? 0 : -1; },
                       [](void *ctx, void *out, size_t count, uint64_t *lost) {
                           return static_cast<reader *>(ctx)->next(out, count, lost);
                       }};
            result = run(&args);
        }
        else
            fprintf(stderr, "fixture: %s\n", dlerror());
        if (module)
            dlclose(module);
    }
    munmap(object, st.st_size);
    return result;
}
} // namespace

int main(int argc, char **argv)
{
    if (argc != 3)
        return 2;
    handle_request();
    puts("business started");
    fflush(stdout);
    int socket = atoi(argv[1]);
    pollfd request{socket, POLLIN, 0};
    char begin = 0;
    if (poll(&request, 1, 5000) != 1 || recv(socket, &begin, 1, MSG_TRUNC) != 1 || begin != 'A')
        return 1;
    int result = 1;
    std::thread helper([&] {
        result = attach(socket, atoi(argv[2]));
        complete.store(true);
    });
    bool called = false;
    while (!complete.load())
    {
        if (!called && run_batch.load())
        {
            for (size_t i = 0; i < calls; ++i)
                handle_request();
            called = true;
        }
        std::this_thread::sleep_for(1ms);
    }
    helper.join();
    handle_request();
    printf("business finished calls=%zu\n", business_count.load());
    return result || business_count.load() != calls + 2;
}
