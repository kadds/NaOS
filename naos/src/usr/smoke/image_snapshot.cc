#include <errno.h>
#include <naos/observation.hpp>
#include <naos/system_status.h>
#include <stdio.h>
#include <string.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

extern char **environ;
extern "C" int naos_native_spawn(pid_t *, const char *, char *const[], char *const[]);
extern "C" int naos_native_spawn_stdio_deferred(pid_t *, na_handle_t *, const char *, char *const[], char *const[], int,
                                                int, int);
extern "C" int naos_native_start_process(na_handle_t);
extern "C" [[gnu::noinline]] unsigned observation_fixture(unsigned value) { return value + 1; }
extern "C" [[gnu::noinline]] uint64_t perf_workload_inner(uint64_t seed)
{
    uint64_t acc = seed;
    // Keep user work substantial relative to the per-iteration waitpid/
    // clock_gettime probes so timer-based profile sampling reliably captures
    // both user and syscall/kernel stacks in full-nohz runs.
    for (unsigned i = 0; i < 65536; ++i)
    {
        acc = acc * 6364136223846793005ULL + 1442695040888963407ULL;
        asm volatile("" : "+r"(acc));
    }
    return acc;
}
extern "C" [[gnu::noinline]] uint64_t perf_workload_outer(uint64_t seed)
{
    uint64_t acc = perf_workload_inner(seed);
    struct timespec ts{};
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return acc ^ static_cast<uint64_t>(ts.tv_nsec);
}
int image_snapshot_smoke();
void smoke_printf(const char *format, ...);

namespace
{
using namespace nao::observation;
using nao::handle;

bool send_step(int fd, char step) { return write(fd, &step, 1) == 1; }
bool expect(int fd, char step)
{
    char value = 0;
    return read(fd, &value, 1) == 1 && value == step;
}

bool unique(const handle &object)
{
    na_handle_info_t info{};
    info.struct_size = sizeof(info);
    handle duplicate;
    return _na_handle_get_info(object.get(), &info) == NA_STATUS_OK &&
           !(info.meta_rights & (NA_RIGHT_DUPLICATE | NA_RIGHT_TRANSFER)) &&
           object.duplicate(0, duplicate) != NA_STATUS_OK;
}

int observer(pid_t parent, int input, int output)
{
    handle root, view, old, current;
    process::snapshot_images_response before{}, after{};
    images::read_page_response page{};
    int error = nao::observation::open(root);
    if (error || claim(root, parent, view) != -EACCES || !send_step(output, 'g') || !expect(input, 'g'))
        return 11;
    if ((error = claim(root, parent, view)) || !unique(view) || (error = capture(view, before, old)) || !unique(old))
    {
        smoke_printf("image snapshot: claim or capture error=%d\n", error);
        return 12;
    }
    if (before.instance_id != uint64_t(parent) || !before.exec_generation || !before.mapping_generation ||
        !before.count || read_page(old, 0, 0, page) != -EINVAL || read_page(old, before.count + 1, 1, page) != -EINVAL)
        return 13;
    if (!send_step(output, 'm') || !expect(input, 'm') || capture(view, after, current) ||
        after.mapping_generation <= before.mapping_generation || after.count != before.count + 1 ||
        after.exec_generation != before.exec_generation)
        return 14;
    const auto pc = reinterpret_cast<uintptr_t>(&image_snapshot_smoke);
    bool found = false;
    for (uint32_t i = 0; i < before.count; ++i)
    {
        if (read_page(old, i, 1, page) || page.entries.count != 1 || page.next_cursor != i + 1 ||
            page.done != (i + 1 == before.count))
            return 15;
        auto &entry = page.entries.data[0];
        if (entry.start <= pc && pc < entry.end)
        {
            smoke_printf("image snapshot: main mapping=%llu source=%u build_id_bytes=%u\n",
                         (unsigned long long)entry.mapping_id, unsigned(entry.source), unsigned(entry.build_id_size));
            found = entry.mapping_id && entry.source == 2 && entry.build_id_size == 20 && pc >= entry.file_start &&
                    pc - entry.file_start < entry.file_bytes;
        }
    }
    if (!found)
        return 16;
    handle extra;
    process::snapshot_images_response unused{};
    if (capture(view, unused, extra) != -EBUSY)
        return 17;

    // Hold a completed invocation past revocation. No page bytes may escape
    // through a delayed take of an otherwise valid response.
    auto native = transport();
    images::client client(native.async(), old.get());
    uint8_t wire[2048]{};
    na_handle_t pending = NA_HANDLE_INVALID;
    if (client.submit_read_page({0, 1}, nullptr, 0, &pending, wire, sizeof(wire)) ||
        nao::event_loop::wait_invocation(pending))
        return 18;
    handle invocation(pending);
    if (!send_step(output, 'r') || !expect(input, 'r'))
        return 19;
    na_result_frame_t result{};
    if (client.take_read_page(pending, page, wire, sizeof(wire), nullptr, 0, result) != NA_STATUS_OBJECT_REVOKED ||
        read_page(old, 0, 1, page) != -EACCES || capture(view, unused, extra) != -EACCES ||
        claim(root, parent, extra) != -EACCES)
        return 20;
    return 0;
}

bool lease_boundaries()
{
    const uint64_t self = getpid();
    handle root, view, control, snapshot;
    process::snapshot_images_response header{};
    images::read_page_response page{};
    na_handle_t raw = NA_HANDLE_INVALID;
    if (naos_system_status_open(&raw))
        return false;
    handle status(raw);
    na_system_process_list_t list{};
    list.struct_size = sizeof(list);
    list.version = NA_SYSTEM_PROCESS_LIST_API_VERSION;
    list.after_pid = self - 1;
    if (naos_system_status_list_processes(status.get(), &list))
        return false;
    handle ordinary;
    if (list.count && list.entries[0].pid == self)
    {
        ordinary.reset(list.entries[0].handle);
        list.entries[0].handle = NA_HANDLE_INVALID;
    }
    naos_system_process_list_close(&list);
    if (!ordinary.valid() || nao::observation::open(root) || grant(root, self, 60'000'000'001, control) != -EINVAL ||
        grant(root, self, 30'000'000'000, control) || claim(root, self, view) ||
        capture(ordinary, header, snapshot) != -EACCES || capture(view, header, snapshot))
        return false;
    const auto child = fork();
    if (child < 0)
        return false;
    if (!child)
    {
        na_handle_info_t info{};
        info.struct_size = sizeof(info);
        for (auto value : {control.get(), view.get(), snapshot.get()})
            if (_na_handle_get_info(value, &info) != NA_STATUS_INVALID_HANDLE)
                _exit(1);
        _exit(0);
    }
    int result = 0;
    if (waitpid(child, &result, 0) != child || !WIFEXITED(result) || WEXITSTATUS(result) ||
        read_page(snapshot, 0, 1, page))
        return false;
    control.reset();
    if (read_page(snapshot, 0, 1, page) != -EACCES || claim(root, self, view) != -EACCES)
        return false;
    handle fresh;
    if (grant(root, self, 250'000'000, control) || claim(root, self, fresh) ||
        capture(view, header, snapshot) != -EACCES || capture(fresh, header, snapshot))
        return false;
    timespec delay{0, 300'000'000};
    return !nanosleep(&delay, nullptr) && read_page(snapshot, 0, 1, page) == -EACCES &&
           claim(root, self, fresh) == -EACCES;
}

bool resolve_cli()
{
    char path[] = "/bin/bpf";
    char command[] = "resolve", pid_option[] = "--pid", pid[32]{}, symbol_option[] = "--symbol";
    char symbol[] = "/bin/naos-smoke-suite!observation_fixture";
    snprintf(pid, sizeof(pid), "%d", int(getpid()));
    char *args[] = {path, command, pid_option, pid, symbol_option, symbol, nullptr};
    pid_t child = -1;
    na_handle_t deferred = NA_HANDLE_INVALID;
    if (naos_native_spawn_stdio_deferred(&child, &deferred, path, args, environ, 0, 1, 1))
        return false;
    handle process_handle(deferred), root, control;
    if (nao::observation::open(root) || grant(root, child, 30'000'000'000, control) ||
        naos_native_start_process(process_handle.get()))
        return false;
    smoke_printf("image snapshot: expected pc=0x%llx\n",
                 (unsigned long long)reinterpret_cast<uintptr_t>(&observation_fixture));
    int status = 0;
    return waitpid(child, &status, 0) == child && WIFEXITED(status) && !WEXITSTATUS(status);
}

bool attach_cli()
{
    // 1. Unauthorized NA_MEMORY_MAP_JIT on a normal business thread must be denied.
    na_memory_map_frame_t jit_try{};
    jit_try.struct_size = sizeof(jit_try);
    jit_try.flags = NA_MEMORY_MAP_READ | NA_MEMORY_MAP_WRITE | NA_MEMORY_MAP_JIT;
    jit_try.object = NA_HANDLE_INVALID;
    jit_try.pager = NA_HANDLE_INVALID;
    jit_try.length = 4096;
    if (_na_memory_map(&jit_try) != NA_STATUS_ACCESS_DENIED)
    {
        smoke_printf("bpf attach: unauthorized MAP_JIT was not denied\n");
        return false;
    }

    // 2. Spawn /bin/bpf attach using standard console stdio (0, 1, 2).
    char path[] = "/bin/bpf";
    char cmd[] = "attach";
    char opt_pid[] = "--pid";
    char pid_buf[32]{};
    snprintf(pid_buf, sizeof(pid_buf), "%d", int(getpid()));
    char opt_sym[] = "--symbol";
    char sym[] = "/bin/naos-smoke-suite!observation_fixture";
    char opt_prog[] = "--program";
    char prog[] = "/bin/count.o";
    char opt_sec[] = "--section";
    char sec[] = ".text";
    char opt_dur[] = "--duration";
    char dur[] = "1200ms";
    char *args[] = {path, cmd, opt_pid, pid_buf, opt_sym, sym, opt_prog, prog, opt_sec, sec, opt_dur, dur, nullptr};

    pid_t child = -1;
    na_handle_t deferred = NA_HANDLE_INVALID;
    if (naos_native_spawn_stdio_deferred(&child, &deferred, path, args, environ, 0, 1, 1))
        return false;

    handle process_handle(deferred), root, control;
    if (nao::observation::open(root) || grant_attach(root, child, 30'000'000'000ULL, grant_attach_all, control) ||
        naos_native_start_process(process_handle.get()))
        return false;

    // Wait briefly for the agent thread to compile JIT, emit READY, and install the hardware breakpoint.
    timespec warmup{0, 450'000'000};
    nanosleep(&warmup, nullptr);

    unsigned sum = 0;
    for (unsigned i = 0; i < 37; ++i)
        sum += observation_fixture(i);

    int status = 0;
    const bool exited_ok = waitpid(child, &status, 0) == child && WIFEXITED(status) && !WEXITSTATUS(status);
    if (!exited_ok || sum == 0)
    {
        smoke_printf("bpf attach: failed exited_ok=%d status=%d sum=%u\n", int(exited_ok), status, sum);
        return false;
    }
    smoke_printf("bpf attach: live in-target JIT attach passed\n");
    return true;
}

bool perf_record_cli()
{
    using namespace nao::observation;
    char pid_buf[32]{};
    snprintf(pid_buf, sizeof(pid_buf), "%lld", static_cast<long long>(getpid()));

    // 1. Verify kernel-mode profiling is denied when only user-mode profiling is granted.
    {
        char path[] = "/bin/perf";
        char cmd[] = "record";
        char opt_p[] = "-p";
        char opt_e[] = "-e";
        char ev_k[] = "cpu-clock:k";
        char opt_d[] = "--duration";
        char dur[] = "300ms";
        char opt_o[] = "-o";
        char out[] = "/bin/denied.naosperf";
        char *args[] = {path, cmd, opt_p, pid_buf, opt_e, ev_k, opt_d, dur, opt_o, out, nullptr};

        pid_t child = -1;
        na_handle_t deferred = NA_HANDLE_INVALID;
        if (naos_native_spawn_stdio_deferred(&child, &deferred, path, args, environ, 0, 1, 1))
            return false;
        handle process_handle(deferred), root, control;
        if (nao::observation::open(root) ||
            grant_profile(root, child, 10'000'000'000ULL, grant_profile_user, control) ||
            naos_native_start_process(process_handle.get()))
            return false;
        int status = 0;
        if (waitpid(child, &status, 0) != child || !WIFEXITED(status) || WEXITSTATUS(status) == 0)
        {
            smoke_printf("perf record: kernel-mode denial test failed status=%d\n", status);
            return false;
        }
    }

    // 2. Live mixed-stack (user + kernel) profiling with DWARF call-graph + folded export.
    {
        char path[] = "/bin/perf";
        char cmd[] = "record";
        char opt_p[] = "-p";
        char opt_e[] = "-e";
        char ev_uk[] = "cpu-clock:uk";
        char opt_f[] = "-F";
        char hz[] = "200";
        char opt_cg[] = "--call-graph";
        char dwarf[] = "dwarf";
        char opt_d[] = "--duration";
        char dur[] = "700ms";
        char opt_o[] = "-o";
        char out[] = "/bin/live.naosperf";
        char opt_elf[] = "--elf";
        char elf[] = "/bin/naos-smoke-suite";
        char opt_comm[] = "--comm";
        char comm[] = "naos-smoke-suite";
        char *args[] = {path,  cmd, opt_p, pid_buf, opt_e,   ev_uk, opt_f,    hz,   opt_cg, dwarf,
                        opt_d, dur, opt_o, out,     opt_elf, elf,   opt_comm, comm, nullptr};

        pid_t child = -1;
        na_handle_t deferred = NA_HANDLE_INVALID;
        if (naos_native_spawn_stdio_deferred(&child, &deferred, path, args, environ, 0, 1, 1))
            return false;
        handle process_handle(deferred), root, control;
        if (nao::observation::open(root) || grant_profile(root, child, 30'000'000'000ULL, grant_profile_all, control) ||
            naos_native_start_process(process_handle.get()))
            return false;

        // Run a mixed user-CPU + syscall workload until perf record exits (bounded at 4s).
        uint64_t sink = 1;
        int status = 0;
        pid_t done_pid = 0;
        struct timespec t0{}, tc{};
        clock_gettime(CLOCK_MONOTONIC, &t0);
        const uint64_t start_ns = static_cast<uint64_t>(t0.tv_sec) * 1'000'000'000ULL + t0.tv_nsec;
        for (;;)
        {
            sink ^= perf_workload_outer(sink);
            done_pid = waitpid(child, &status, WNOHANG);
            if (done_pid == child)
                break;
            clock_gettime(CLOCK_MONOTONIC, &tc);
            const uint64_t cur_ns = static_cast<uint64_t>(tc.tv_sec) * 1'000'000'000ULL + tc.tv_nsec;
            if (cur_ns - start_ns >= 4'000'000'000ULL)
                break;
        }
        asm volatile("" : : "r"(sink));

        if (done_pid != child)
            done_pid = waitpid(child, &status, 0);
        if (done_pid != child || !WIFEXITED(status) || WEXITSTATUS(status) != 0)
        {
            smoke_printf("perf record: failed status=%d\n", status);
            return false;
        }
    }

    // 3. Export the live recording to folded format using perf script.
    {
        char path[] = "/bin/perf";
        char cmd[] = "script";
        char opt_i[] = "-i";
        char in[] = "/bin/live.naosperf";
        char opt_fmt[] = "--format";
        char fmt[] = "folded";
        char opt_dbg[] = "--debug-file";
        char dbg[] = "/bin/naos-smoke-suite.dbg";
        char *args[] = {path, cmd, opt_i, in, opt_fmt, fmt, opt_dbg, dbg, nullptr};
        pid_t child = -1;
        int status = 0;
        if (naos_native_spawn(&child, path, args, environ) != 0 || waitpid(child, &status, 0) != child ||
            !WIFEXITED(status) || WEXITSTATUS(status) != 0)
        {
            smoke_printf("perf script: live folded export failed status=%d\n", status);
            return false;
        }
    }

    smoke_printf("perf record: live mixed-stack profiling passed\n");
    return true;
}

int target(pid_t child, int input, int output)
{
    handle root, control, other;
    int error = nao::observation::open(root);
    if (error || !expect(input, 'g'))
        return 21;
    error = grant(root, child, 30'000'000'000, control);
    if (error || !unique(control) || claim(root, getpid(), other) != -EACCES ||
        grant(root, child, 1000, other) != -EBUSY)
    {
        smoke_printf("image snapshot: grant error=%d\n", error);
        return 22;
    }
    if (!send_step(output, 'g') || !expect(input, 'm'))
        return 23;
    na_memory_map_frame_t frame{};
    frame.struct_size = sizeof(frame);
    frame.flags = NA_MEMORY_MAP_READ | NA_MEMORY_MAP_EXEC;
    frame.length = 4096;
    if (_na_memory_map(&frame) != NA_STATUS_OK || !send_step(output, 'm') || !expect(input, 'r'))
        return 24;
    na_memory_unmap_frame_t unmap{};
    unmap.struct_size = sizeof(unmap);
    unmap.address = frame.address;
    unmap.length = frame.length;
    if (_na_memory_unmap(&unmap) || revoke(control) || revoke(control) || !send_step(output, 'r'))
        return 25;
    return 0;
}
} // namespace

int image_snapshot_smoke()
{
    int to_child[2], to_parent[2];
    const auto parent = getpid();
    if (pipe(to_child) || pipe(to_parent))
        return 1;
    const auto child = fork();
    if (child < 0)
        return 2;
    if (!child)
    {
        close(to_parent[0]);
        close(to_child[1]);
        _exit(observer(parent, to_child[0], to_parent[1]));
    }
    close(to_child[0]);
    close(to_parent[1]);
    int status = target(child, to_parent[0], to_child[1]);
    close(to_parent[0]);
    close(to_child[1]);
    int result = 0;
    if (waitpid(child, &result, 0) != child || !WIFEXITED(result) || WEXITSTATUS(result) || status)
    {
        smoke_printf("image snapshot: target=%d observer=%d\n", status, result);
        return 1;
    }
    if (!lease_boundaries())
    {
        smoke_printf("image snapshot: lease boundary test failed\n");
        return 1;
    }
    if (observation_fixture(6) != 7 || !resolve_cli())
    {
        smoke_printf("image snapshot: live CLI resolution failed\n");
        return 1;
    }
    if (!attach_cli())
    {
        smoke_printf("image snapshot: live BPF attach failed\n");
        return 1;
    }
    if (!perf_record_cli())
    {
        smoke_printf("image snapshot: live perf record failed\n");
        return 1;
    }
    smoke_printf("image snapshot: live grant, pagination and revocation passed\n");
    return 0;
}
