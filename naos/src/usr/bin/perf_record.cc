#include "observation.hpp"
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <inttypes.h>
#include <naos/observation.hpp>
#include <naos/perf_sample.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

namespace
{
volatile sig_atomic_t g_stop_requested = 0;

void on_signal(int) { g_stop_requested = 1; }

uint64_t now_ns()
{
    struct timespec ts{};
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return static_cast<uint64_t>(ts.tv_sec) * 1'000'000'000ULL + static_cast<uint64_t>(ts.tv_nsec);
}

bool parse_u64(const char *s, uint64_t &out)
{
    if (!s || *s < '0' || *s > '9')
        return false;
    errno = 0;
    char *end = nullptr;
    out = strtoull(s, &end, 0);
    return !errno && *end == 0;
}

bool parse_duration_ns(const char *s, uint64_t &out_ns)
{
    if (!s || *s < '0' || *s > '9')
        return false;
    errno = 0;
    char *end = nullptr;
    uint64_t val = strtoull(s, &end, 10);
    if (errno || val == 0)
        return false;
    if (*end == 0 || !strcmp(end, "s"))
        out_ns = val * 1'000'000'000ULL;
    else if (!strcmp(end, "ms"))
        out_ns = val * 1'000'000ULL;
    else
        return false;
    return true;
}

bool parse_cpu_list(const char *s, uint32_t *cpus, uint32_t &count, uint32_t max_count)
{
    if (!s || !*s)
        return false;
    count = 0;
    const char *p = s;
    while (*p)
    {
        if (count >= max_count)
            return false;
        char *end = nullptr;
        errno = 0;
        unsigned long v = strtoul(p, &end, 10);
        if (errno || end == p || v >= 64)
            return false;
        cpus[count++] = static_cast<uint32_t>(v);
        if (*end == ',')
            p = end + 1;
        else if (*end == 0)
            break;
        else
            return false;
    }
    return count > 0;
}

// .naosperf v1 disk structures (exact match with perf_script.cc).
struct disk_session
{
    char magic[8];
    uint32_t version, bytes;
    uint64_t instance, exec_generation, mapping_generation, pid;
    uint32_t frequency, modes, mapping_count, id_size;
    uint8_t build_id[64];
    char comm[32];
};

struct disk_mapping
{
    uint32_t type, bytes;
    uint64_t id, start, end, offset, bias;
};

struct disk_sample
{
    uint32_t type, bytes;
    uint64_t time_ns, tid;
    uint32_t cpu, flags, user_count, kernel_count;
};

struct disk_summary
{
    uint32_t type, bytes;
    uint64_t samples, dropped, truncated;
};

static_assert(sizeof(disk_session) == 160 && sizeof(disk_mapping) == 48 && sizeof(disk_sample) == 40 &&
              sizeof(disk_summary) == 32);

bool write_all(int fd, const void *buf, size_t len)
{
    const auto *p = static_cast<const uint8_t *>(buf);
    size_t done = 0;
    while (done < len)
    {
        ssize_t n = write(fd, p + done, len - done);
        if (n <= 0)
            return false;
        done += static_cast<size_t>(n);
    }
    return true;
}

bool read_stack_u64(uint64_t stack_addr, const uint8_t *stack, size_t len, uint64_t addr, uint64_t &out)
{
    if (addr < stack_addr || addr - stack_addr > len || len - (addr - stack_addr) < 8)
        return false;
    memcpy(&out, stack + (addr - stack_addr), 8);
    return true;
}

size_t unwind_fp_fallback(const na_perf_sample_header_v1_t &hdr, const uint8_t *stack, size_t stack_len,
                          uint64_t *out_pcs, size_t max_pcs, bool &truncated)
{
    size_t count = 0;
    if (hdr.user_rip == 0 || max_pcs == 0)
        return 0;
    out_pcs[count++] = hdr.user_rip;
    if (stack_len == 0)
        return count;
    uint64_t rbp = hdr.user_rbp;
    while (count < max_pcs && rbp != 0 && (rbp & 7ULL) == 0)
    {
        uint64_t next_rbp = 0, ret_ip = 0;
        if (!read_stack_u64(hdr.user_stack_addr, stack, stack_len, rbp, next_rbp) ||
            !read_stack_u64(hdr.user_stack_addr, stack, stack_len, rbp + 8, ret_ip))
        {
            if (rbp >= hdr.user_stack_addr)
                truncated = true;
            break;
        }
        if (ret_ip == 0 || next_rbp <= rbp)
            break;
        out_pcs[count++] = ret_ip;
        rbp = next_rbp;
    }
    return count;
}

const disk_mapping *find_mapping(const disk_mapping *maps, uint32_t count, uint64_t pc)
{
    for (uint32_t i = 0; i < count; ++i)
    {
        if (maps[i].start <= pc && pc < maps[i].end)
            return &maps[i];
    }
    return nullptr;
}
} // namespace

int perf_record(int argc, char **argv)
{
    using namespace nao::observation;
    uint64_t pid = 0;
    uint64_t filter_tid = 0;
    uint32_t filter_cpus[64]{};
    uint32_t filter_cpu_count = 0;
    uint32_t sample_hz = 99;
    uint64_t duration_ns = 5'000'000'000ULL;
    uint8_t mode_mask = NA_PERF_MODE_USER;
    bool call_graph = false;
    const char *output_path = "perf.naosperf";
    const char *elf_path = nullptr;
    const char *debug_path = nullptr;
    const char *comm_name = "target";

    for (int i = 2; i < argc; ++i)
    {
        if ((!strcmp(argv[i], "-p") || !strcmp(argv[i], "--pid")) && i + 1 < argc)
        {
            if (!parse_u64(argv[++i], pid) || pid == 0)
            {
                fprintf(stderr, "perf record: invalid pid\n");
                return 2;
            }
        }
        else if ((!strcmp(argv[i], "-t") || !strcmp(argv[i], "--tid")) && i + 1 < argc)
        {
            if (!parse_u64(argv[++i], filter_tid) || filter_tid == 0)
            {
                fprintf(stderr, "perf record: invalid tid\n");
                return 2;
            }
        }
        else if (!strcmp(argv[i], "--filter-cpu") && i + 1 < argc)
        {
            if (!parse_cpu_list(argv[++i], filter_cpus, filter_cpu_count, 64))
            {
                fprintf(stderr, "perf record: invalid --filter-cpu list\n");
                return 2;
            }
        }
        else if ((!strcmp(argv[i], "-e") || !strcmp(argv[i], "--event")) && i + 1 < argc)
        {
            const char *ev = argv[++i];
            if (!strcmp(ev, "cpu-clock:u") || !strcmp(ev, "cpu-clock"))
                mode_mask = NA_PERF_MODE_USER;
            else if (!strcmp(ev, "cpu-clock:k"))
                mode_mask = NA_PERF_MODE_KERNEL;
            else if (!strcmp(ev, "cpu-clock:uk") || !strcmp(ev, "cpu-clock:ku"))
                mode_mask = NA_PERF_MODE_USER | NA_PERF_MODE_KERNEL;
            else
            {
                fprintf(stderr, "perf record: unsupported event '%s' (supported: cpu-clock:u, cpu-clock:k, cpu-clock:uk)\n",
                        ev);
                return 2;
            }
        }
        else if ((!strcmp(argv[i], "-F") || !strcmp(argv[i], "--freq")) && i + 1 < argc)
        {
            uint64_t hz = 0;
            if (!parse_u64(argv[++i], hz) || hz == 0 || hz > 1000)
            {
                fprintf(stderr, "perf record: invalid frequency (1..1000)\n");
                return 2;
            }
            sample_hz = static_cast<uint32_t>(hz);
        }
        else if (!strcmp(argv[i], "--duration") && i + 1 < argc)
        {
            if (!parse_duration_ns(argv[++i], duration_ns) || duration_ns > 60'000'000'000ULL)
            {
                fprintf(stderr, "perf record: invalid --duration (e.g. 2s, 500ms; max 60s)\n");
                return 2;
            }
        }
        else if (!strcmp(argv[i], "-g"))
        {
            call_graph = true;
        }
        else if (!strcmp(argv[i], "--call-graph") && i + 1 < argc)
        {
            const char *cg = argv[++i];
            if (!strcmp(cg, "dwarf") || !strcmp(cg, "fp"))
                call_graph = true;
            else
            {
                fprintf(stderr, "perf record: unsupported --call-graph '%s' (supported: dwarf, fp)\n", cg);
                return 2;
            }
        }
        else if ((!strcmp(argv[i], "-o") || !strcmp(argv[i], "--output")) && i + 1 < argc)
        {
            output_path = argv[++i];
        }
        else if (!strcmp(argv[i], "--elf") && i + 1 < argc)
        {
            elf_path = argv[++i];
        }
        else if (!strcmp(argv[i], "--debug-file") && i + 1 < argc)
        {
            debug_path = argv[++i];
        }
        else if (!strcmp(argv[i], "--comm") && i + 1 < argc)
        {
            comm_name = argv[++i];
        }
        else
        {
            fprintf(stderr,
                    "usage: perf record -p PID [-t TID] [--filter-cpu C[,C...]] [-e cpu-clock:u|k|uk] [-F HZ] "
                    "[-g|--call-graph dwarf] [--duration Ns] [-o FILE] [--elf PATH] [--debug-file PATH] [--comm NAME]\n");
            return 2;
        }
    }

    if (pid == 0)
    {
        fprintf(stderr, "perf record: -p PID is required\n");
        return 2;
    }

    // 1. Claim profile-authorized Process view.
    nao::handle root, view;
    int err = open(root);
    if (!err)
        err = claim_profile(root, pid, view);
    if (err)
    {
        fprintf(stderr, "perf record: profile lease unavailable for pid %llu (error %d)\n",
                static_cast<unsigned long long>(pid), err);
        return 1;
    }

    // 2. Capture executable mapping snapshot at current exec/mapping generation.
    nao::handle snap;
    process::snapshot_images_response meta{};
    err = capture(view, meta, snap);
    if (err || meta.count == 0)
    {
        fprintf(stderr, "perf record: snapshot_images failed (error %d)\n", err);
        return 1;
    }

    // Optional DWARF unwinder index when --elf or --debug-file is provided.
    symbol_image unwind_img;
    naos_symbols_unwind_dwarf_fn unwind_fn = nullptr;
    const bool filter_by_elf = (elf_path != nullptr || debug_path != nullptr);
    if (filter_by_elf)
    {
        const char *img_file = elf_path ? elf_path : debug_path;
        if (!unwind_img.load_files(img_file, elf_path ? debug_path : nullptr, true))
        {
            fprintf(stderr, "perf record: failed to load '%s'\n", img_file);
            return 1;
        }
    }

    disk_mapping maps[128]{};
    uint32_t map_count = 0;
    uint8_t primary_build_id[64]{};
    uint32_t primary_id_size = 0;

    for (uint32_t offset = 0; offset < meta.count && map_count < 128;)
    {
        images::read_page_response page{};
        err = read_page(snap, offset, static_cast<uint32_t>(page.entries_storage.size()), page);
        if (err || page.entries.count == 0)
            break;
        for (uint32_t i = 0; i < page.entries.count && map_count < 128; ++i)
        {
            const auto &e = page.entries.data[i];
            if (e.source != 2 || e.build_id_size == 0 || e.build_id_size > 64 || e.file_bytes == 0)
                continue;
            if (primary_id_size == 0)
            {
                if (filter_by_elf)
                {
                    unwind_img.identity_size = e.build_id_size;
                    memcpy(unwind_img.identity, e.build_id.data(), e.build_id_size);
                    const uint32_t st = unwind_img.try_identity();
                    if (st == NAOS_SYMBOLS_IDENTITY_MISMATCH)
                        continue;
                    if (st != NAOS_SYMBOLS_OK)
                    {
                        fprintf(stderr, "perf record: symbol index failed (error %u)\n", st);
                        return 1;
                    }
                    if (call_graph && unwind_img.module != nullptr)
                    {
                        unwind_fn = reinterpret_cast<naos_symbols_unwind_dwarf_fn>(
                            dlsym(unwind_img.module, "naos_symbols_unwind_dwarf_v1"));
                    }
                }
                primary_id_size = e.build_id_size;
                memcpy(primary_build_id, e.build_id.data(), primary_id_size);
            }
            if (e.build_id_size != primary_id_size || memcmp(e.build_id.data(), primary_build_id, primary_id_size) != 0)
                continue;
            disk_mapping m{};
            m.type = 1;
            m.bytes = sizeof(disk_mapping);
            m.id = e.mapping_id;
            m.start = e.file_start;
            m.end = e.file_start + e.file_bytes;
            m.offset = e.file_offset;
            m.bias = e.load_bias;
            maps[map_count++] = m;
        }
        offset = page.next_cursor;
    }
    if (map_count == 0 || primary_id_size == 0)
    {
        fprintf(stderr, "perf record: no file-backed executable mappings with Build ID found\n");
        return 1;
    }

    // Sort mappings by start address (required by .naosperf v1).
    for (uint32_t i = 1; i < map_count; ++i)
    {
        disk_mapping key = maps[i];
        uint32_t j = i;
        while (j > 0 && maps[j - 1].start > key.start)
        {
            maps[j] = maps[j - 1];
            --j;
        }
        maps[j] = key;
    }

    // 3. Open output file with owner-only permissions (0600) before starting sampling.
    int out_fd = ::open(output_path, O_CREAT | O_TRUNC | O_RDWR, 0600);
    if (out_fd < 0)
    {
        fprintf(stderr, "perf record: cannot open output '%s'\n", output_path);
        return 1;
    }

    // 4. Open ProfileSession on the exact snapshot generation.
    process::open_profile_request req{};
    req.exec_generation = meta.exec_generation;
    req.mapping_generation = meta.mapping_generation;
    req.sample_hz = sample_hz;
    req.duration_ns = duration_ns;
    if (filter_tid != 0)
    {
        req.tids.data = &filter_tid;
        req.tids.count = 1;
    }
    if (filter_cpu_count > 0)
    {
        req.cpus.data = filter_cpus;
        req.cpus.count = filter_cpu_count;
    }
    req.mode_mask = mode_mask;
    req.user_stack_bytes = call_graph ? NA_PERF_MAX_USER_STACK_BYTES : 0;
    req.kernel_max_frames = call_graph ? NA_PERF_MAX_KERNEL_FRAMES : ((mode_mask & NA_PERF_MODE_KERNEL) ? 1 : 0);

    process::open_profile_response open_rep{};
    nao::handle session;
    err = open_profile(view, req, open_rep, session);
    if (err)
    {
        close(out_fd);
        fprintf(stderr, "perf record: open_profile failed (error %d)\n", err);
        return 1;
    }

    disk_session shdr{};
    memcpy(shdr.magic, "NAOSPERF", 8);
    shdr.version = 1;
    shdr.bytes = sizeof(shdr);
    shdr.instance = meta.instance_id;
    shdr.exec_generation = open_rep.exec_generation;
    shdr.mapping_generation = open_rep.mapping_generation;
    shdr.pid = pid;
    shdr.frequency = open_rep.effective_sample_hz;
    shdr.modes = mode_mask;
    shdr.mapping_count = map_count;
    shdr.id_size = primary_id_size;
    memcpy(shdr.build_id, primary_build_id, primary_id_size);
    snprintf(shdr.comm, sizeof(shdr.comm), "%s", comm_name);

    if (!write_all(out_fd, &shdr, sizeof(shdr)) || !write_all(out_fd, maps, map_count * sizeof(disk_mapping)))
    {
        close(out_fd);
        uint8_t reason = 0;
        (void)stop_profile(session, reason);
        fprintf(stderr, "perf record: failed writing header\n");
        return 1;
    }

    // 5. Create 64 KiB scratch MemoryObject for ProfileSession.read_batch().
    constexpr uint64_t scratch_bytes = 65536;
    na_handle_t raw_scratch = NA_HANDLE_INVALID;
    if (_na_memory_create(scratch_bytes, 0, &raw_scratch) != NA_STATUS_OK)
    {
        close(out_fd);
        uint8_t reason = 0;
        (void)stop_profile(session, reason);
        return 1;
    }
    nao::handle scratch(raw_scratch);
    na_memory_map_frame_t mmap_f{};
    mmap_f.struct_size = sizeof(mmap_f);
    mmap_f.flags = NA_MEMORY_MAP_READ | NA_MEMORY_MAP_WRITE | NA_MEMORY_MAP_SHARED;
    mmap_f.object = scratch.get();
    mmap_f.pager = NA_HANDLE_INVALID;
    mmap_f.length = scratch_bytes;
    if (_na_memory_map(&mmap_f) != NA_STATUS_OK || mmap_f.address == 0)
    {
        close(out_fd);
        return 1;
    }
    const auto *scratch_ptr = reinterpret_cast<const uint8_t *>(mmap_f.address);

    na_handle_t raw_epoll = NA_HANDLE_INVALID;
    if (_na_epoll_create(&raw_epoll) != NA_STATUS_OK)
    {
        close(out_fd);
        return 1;
    }
    nao::handle epoll(raw_epoll);
    na_epoll_event_t ev{};
    ev.events = NA_EPOLL_EVENT_READABLE | NA_EPOLL_EVENT_HANGUP | NA_EPOLL_EVENT_ERROR;
    ev.data = 1;
    (void)_na_epoll_ctl(epoll.get(), NA_EPOLL_CTL_ADD, session.get(), &ev);

    g_stop_requested = 0;
    signal(SIGINT, on_signal);
    signal(SIGTERM, on_signal);

    uint64_t written_samples = 0;
    uint64_t dropped_samples = 0;
    uint64_t truncated_samples = 0;
    uint8_t last_stop_reason = NA_PERF_STOP_NONE;
    bool stopped = false;
    const uint64_t end_ns = now_ns() + duration_ns;

    for (;;)
    {
        if (!stopped && (g_stop_requested || now_ns() >= end_ns))
        {
            (void)stop_profile(session, last_stop_reason);
            stopped = true;
        }

        profile::read_batch_response rep{};
        err = read_profile_batch(session, scratch.get(), 0, scratch_bytes, rep);
        if (err != 0)
        {
            // Revoked or expired lease: stop immediately without writing partial records.
            profile::status_response pst{};
            if (profile_status(session, pst) == 0)
            {
                dropped_samples = pst.dropped_samples;
                truncated_samples = pst.truncated_samples;
                last_stop_reason = pst.stop_reason;
            }
            break;
        }

        dropped_samples = rep.dropped_samples;
        last_stop_reason = rep.stop_reason;

        uint64_t pos = 0;
        while (pos + sizeof(na_perf_sample_header_v1_t) <= rep.written_bytes)
        {
            na_perf_sample_header_v1_t hdr{};
            memcpy(&hdr, scratch_ptr + pos, sizeof(hdr));
            if (hdr.version != NA_PERF_SAMPLE_VERSION || hdr.record_size < sizeof(hdr) ||
                hdr.record_size > rep.written_bytes - pos)
                break;

            const size_t kpc_bytes = static_cast<size_t>(hdr.kernel_frames) * sizeof(uint64_t);
            const size_t min_bytes = sizeof(hdr) + kpc_bytes + hdr.user_stack_bytes;
            if (min_bytes > hdr.record_size)
                break;

            const auto *kpc_ptr = reinterpret_cast<const uint64_t *>(scratch_ptr + pos + sizeof(hdr));
            const uint8_t *ustack_ptr = scratch_ptr + pos + sizeof(hdr) + kpc_bytes;

            uint64_t user_pcs[64]{};
            uint64_t user_count = 0;
            bool trunc = (hdr.flags & (NA_PERF_SAMPLE_FLAG_USER_TRUNCATED | NA_PERF_SAMPLE_FLAG_KERNEL_TRUNCATED)) != 0;

            if ((hdr.flags & NA_PERF_SAMPLE_FLAG_HAS_USER_REGS) != 0 && hdr.user_rip != 0)
            {
                if (hdr.user_stack_bytes > 0 && unwind_fn != nullptr && unwind_img.index != 0)
                {
                    const disk_mapping *m = find_mapping(maps, map_count, hdr.user_rip);
                    const uint64_t load_bias = m ? m->bias : 0;
                    naos_symbols_unwind_regs_t uregs{
                        hdr.user_rip, hdr.user_rsp, hdr.user_rbp, hdr.user_rbx,
                        hdr.user_r12, hdr.user_r13, hdr.user_r14, hdr.user_r15,
                    };
                    uint32_t u_trunc = 0;
                    if (unwind_fn(unwind_img.index, load_bias, &uregs, hdr.user_stack_addr, ustack_ptr,
                                  hdr.user_stack_bytes, user_pcs, 64, &user_count, &u_trunc) == NAOS_SYMBOLS_OK &&
                        user_count > 0)
                    {
                        if (u_trunc != 0)
                            trunc = true;
                    }
                    else
                    {
                        user_count = unwind_fp_fallback(hdr, ustack_ptr, hdr.user_stack_bytes, user_pcs, 64, trunc);
                    }
                }
                else if (hdr.user_stack_bytes > 0)
                {
                    user_count = unwind_fp_fallback(hdr, ustack_ptr, hdr.user_stack_bytes, user_pcs, 64, trunc);
                }
                else
                {
                    user_pcs[0] = hdr.user_rip;
                    user_count = 1;
                }
            }

            if (trunc)
                ++truncated_samples;

            const uint32_t kcount = hdr.kernel_frames <= 32 ? hdr.kernel_frames : 32;
            if (user_count > 0 || kcount > 0)
            {
                disk_sample ds{};
                ds.type = 2;
                ds.bytes = static_cast<uint32_t>(sizeof(disk_sample) + (user_count + kcount) * sizeof(uint64_t));
                ds.time_ns = hdr.time_ns;
                ds.tid = hdr.tid;
                ds.cpu = hdr.cpu;
                ds.flags = 0;
                if ((hdr.flags & NA_PERF_SAMPLE_FLAG_SYSCALL_ANCHOR) != 0 && user_count > 0 && kcount > 0)
                    ds.flags |= 1u; // syscall_anchor
                if (trunc)
                    ds.flags |= 2u; // truncated
                ds.user_count = static_cast<uint32_t>(user_count);
                ds.kernel_count = kcount;

                (void)write_all(out_fd, &ds, sizeof(ds));
                if (user_count > 0)
                    (void)write_all(out_fd, user_pcs, user_count * sizeof(uint64_t));
                if (kcount > 0)
                    (void)write_all(out_fd, kpc_ptr, kcount * sizeof(uint64_t));
                ++written_samples;
            }
            pos += hdr.record_size;
        }

        if (rep.state != NA_PERF_STATE_ACTIVE && rep.next_record_bytes == 0)
            break;
        if (rep.written_bytes > 0 || rep.next_record_bytes > 0)
            continue;

        const uint64_t cur = now_ns();
        uint64_t wait_until = cur + 50'000'000ULL;
        if (!stopped && end_ns < wait_until)
            wait_until = end_ns;
        struct timespec abs_dl{};
        abs_dl.tv_sec = static_cast<time_t>(wait_until / 1'000'000'000ULL);
        abs_dl.tv_nsec = static_cast<long>(wait_until % 1'000'000'000ULL);
        na_epoll_event_t ready{};
        uint64_t actual = 0;
        (void)_na_epoll_wait(epoll.get(), &ready, 1, &actual, &abs_dl);
    }

    disk_summary sum{};
    sum.type = 3;
    sum.bytes = sizeof(sum);
    sum.samples = written_samples;
    sum.dropped = dropped_samples;
    sum.truncated = truncated_samples;
    (void)write_all(out_fd, &sum, sizeof(sum));
    close(out_fd);

    na_memory_unmap_frame_t unmap_f{};
    unmap_f.struct_size = sizeof(unmap_f);
    unmap_f.address = mmap_f.address;
    unmap_f.length = scratch_bytes;
    (void)_na_memory_unmap(&unmap_f);

    printf("recorded pid=%llu samples=%llu dropped=%llu truncated=%llu stop_reason=%u output=%s\n",
           static_cast<unsigned long long>(pid), static_cast<unsigned long long>(written_samples),
           static_cast<unsigned long long>(dropped_samples), static_cast<unsigned long long>(truncated_samples),
           static_cast<unsigned>(last_stop_reason), output_path);
    fflush(stdout);
    return 0;
}
