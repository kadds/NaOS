#include <atomic>
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <link.h>
#include <naos/abi.h>
#include <naos/libnao.hpp>
#include <naos/loader.h>
#include <naos/syscall.h>
#include <pthread.h>
#include <signal.h>
#include <string.h>
#include <sys/auxv.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

extern "C" int naos_native_spawn(pid_t *, const char *, char *const[], char *const[]);
extern "C" int naos_dlopen_rust_probe(const naos_runtime_descriptor_v1_t *, uint64_t, size_t, na_handle_t, na_handle_t,
                                      na_handle_t);
extern "C" int __cxa_atexit(void (*)(void *), void *, void *);
extern "C" void __cxa_finalize(void *);
int64_t dlopen_smoke_seal(na_handle_t handle);
extern char **environ;

void smoke_log(const char *);
void smoke_printf(const char *format, ...);

namespace
{
int fail(const char *phase)
{
    auto error = dlerror();
    smoke_printf("dlopen smoke: %s failed (%s)\n", phase, error ? error : "no loader error");
    return 1;
}

volatile sig_atomic_t signal_probe_count = 0;
volatile sig_atomic_t signal_probe_number = 0;
volatile sig_atomic_t signal_probe_tp_valid = 0;
volatile sig_atomic_t signal_probe_tls_valid = 1;
volatile sig_atomic_t signal_probe_trap = -1;
uintptr_t signal_probe_expected_tp = 0;
int *signal_probe_tls = nullptr;
int signal_probe_tls_value = 0;

void signal_mask_probe(int signum)
{
    signal_probe_count = static_cast<sig_atomic_t>(signal_probe_count + 1);
    signal_probe_number = signum;
    signal_probe_tp_valid = reinterpret_cast<uintptr_t>(__builtin_thread_pointer()) == signal_probe_expected_tp;
    signal_probe_tls_valid = signal_probe_tls == nullptr || *signal_probe_tls == signal_probe_tls_value;
}

void signal_interrupt_probe(int signum, siginfo_t *, void *raw_context)
{
    signal_mask_probe(signum);
    auto *context = static_cast<ucontext_t *>(raw_context);
    signal_probe_trap = static_cast<sig_atomic_t>(context->uc_mcontext.gregs[REG_TRAPNO]);
}

struct signal_interrupt_state
{
    std::atomic<bool> main_running{false};
    std::atomic<int> sender_status{0};
};

void *signal_interrupt_sender(void *opaque)
{
    auto &state = *static_cast<signal_interrupt_state *>(opaque);
    sigset_t target{};
    sigemptyset(&target);
    sigaddset(&target, SIGUSR1);
    if (pthread_sigmask(SIG_BLOCK, &target, nullptr) != 0)
    {
        state.sender_status.store(-1, std::memory_order_release);
        return nullptr;
    }
    state.sender_status.store(1, std::memory_order_release);
    while (!state.main_running.load(std::memory_order_acquire))
        _s_yield();
    state.sender_status.store(kill(getpid(), SIGUSR1) == 0 ? 2 : -2, std::memory_order_release);
    return nullptr;
}

bool signal_interrupt_smoke()
{
    struct sigaction action{};
    struct sigaction previous{};
    sigemptyset(&action.sa_mask);
    action.sa_sigaction = signal_interrupt_probe;
    action.sa_flags = SA_SIGINFO;
    if (sigaction(SIGUSR1, &action, &previous) != 0)
        return false;

    sigset_t target{};
    sigemptyset(&target);
    sigaddset(&target, SIGUSR1);
    const bool unblocked = pthread_sigmask(SIG_UNBLOCK, &target, nullptr) == 0;
    signal_probe_count = 0;
    signal_probe_number = 0;
    signal_probe_trap = -1;
    signal_probe_expected_tp = reinterpret_cast<uintptr_t>(__builtin_thread_pointer());
    signal_probe_tls = nullptr;
    signal_probe_tls_valid = 1;

    signal_interrupt_state state;
    pthread_t sender{};
    const bool started = unblocked && pthread_create(&sender, nullptr, signal_interrupt_sender, &state) == 0;
    if (started)
    {
        state.main_running.store(true, std::memory_order_release);
        for (uint64_t spin = 0; signal_probe_count == 0 && spin < 300000000; ++spin)
            __asm__ __volatile__("pause" ::: "memory");
        pthread_join(sender, nullptr);
    }
    const bool delivered_on_interrupt = started && signal_probe_count == 1 && signal_probe_number == SIGUSR1 &&
                                        signal_probe_tp_valid && signal_probe_tls_valid && signal_probe_trap >= 32 &&
                                        signal_probe_trap != 256 &&
                                        state.sender_status.load(std::memory_order_acquire) == 2;
    const int restored = sigaction(SIGUSR1, &previous, nullptr);
    signal_probe_tls = nullptr;
    return delivered_on_interrupt && restored == 0;
}

bool signal_mask_smoke()
{
    struct sigaction action{};
    struct sigaction previous{};
    sigemptyset(&action.sa_mask);
    action.sa_handler = signal_mask_probe;
    if (sigaction(SIGUSR1, &action, &previous) != 0)
        return false;
    signal_probe_count = 0;
    signal_probe_number = 0;
    signal_probe_expected_tp = reinterpret_cast<uintptr_t>(__builtin_thread_pointer());
    signal_probe_tls = nullptr;
    signal_probe_tls_valid = 1;
    sigset_t target{}, original{}, current{};
    sigemptyset(&target);
    sigaddset(&target, SIGUSR1);
    const bool blocked = pthread_sigmask(SIG_BLOCK, &target, &original) == 0 && raise(SIGUSR1) == 0 &&
                         signal_probe_count == 0 && pthread_sigmask(SIG_SETMASK, nullptr, &current) == 0 &&
                         sigismember(&current, SIGUSR1) == 1;
    const bool delivered = pthread_sigmask(SIG_UNBLOCK, &target, nullptr) == 0 && signal_probe_count == 1 &&
                           signal_probe_number == SIGUSR1 && signal_probe_tp_valid && signal_probe_tls_valid;
    struct sigaction observed{};
    const bool handler_preserved =
        sigaction(SIGUSR1, nullptr, &observed) == 0 && observed.sa_handler == signal_mask_probe;
    const bool restored =
        pthread_sigmask(SIG_SETMASK, &original, nullptr) == 0 && sigaction(SIGUSR1, &previous, nullptr) == 0;
    return blocked && delivered && handler_preserved && restored;
}

constexpr const char *plugin_path = "/bin/dlopen-smoke-plugin.so";
constexpr const char *rust_plugin_path = "/bin/dlopen-rust-plugin.so";

struct cxa_finalize_probe
{
    void *dso;
    int events[4];
    size_t count;
};

void cxa_finalize_added(void *opaque)
{
    auto &probe = *static_cast<cxa_finalize_probe *>(opaque);
    probe.events[probe.count++] = 4;
}

void cxa_finalize_reentrant(void *opaque)
{
    auto &probe = *static_cast<cxa_finalize_probe *>(opaque);
    probe.events[probe.count++] = 2;
    __cxa_finalize(probe.dso);
    probe.events[probe.count++] = 3;
    if (__cxa_atexit(cxa_finalize_added, &probe, probe.dso) != 0)
        probe.events[probe.count++] = -1;
}

void cxa_finalize_older(void *opaque)
{
    auto &probe = *static_cast<cxa_finalize_probe *>(opaque);
    probe.events[probe.count++] = 1;
}

bool cxa_finalize_smoke()
{
    cxa_finalize_probe probe{};
    probe.dso = &probe;
    if (__cxa_atexit(cxa_finalize_older, &probe, probe.dso) != 0 ||
        __cxa_atexit(cxa_finalize_reentrant, &probe, probe.dso) != 0)
        return false;
    __cxa_finalize(probe.dso);
    if (probe.count != 4 || probe.events[0] != 2 || probe.events[1] != 1 || probe.events[2] != 3 ||
        probe.events[3] != 4)
        return false;
    __cxa_finalize(probe.dso);
    return probe.count == 4;
}

struct mapped_view
{
    uint64_t address = 0;
    uint64_t length = 0;

    bool map(na_handle_t object, size_t size, uint32_t flags)
    {
        na_memory_map_frame_t frame{};
        frame.struct_size = sizeof(frame);
        frame.object = object;
        frame.flags = flags;
        frame.length = size;
        if (_na_memory_map(&frame) != NA_STATUS_OK)
            return false;
        address = frame.address;
        length = size;
        return true;
    }

    bool unmap()
    {
        if (!address)
            return true;
        na_memory_unmap_frame_t frame{};
        frame.struct_size = sizeof(frame);
        frame.address = address;
        frame.length = length;
        if (_na_memory_unmap(&frame) != NA_STATUS_OK)
            return false;
        address = 0;
        return true;
    }

    ~mapped_view() { unmap(); }
};

int open_sealed_from_rust(const naos_runtime_descriptor_v1_t *runtime, uint64_t generation)
{
    const int fd = open(rust_plugin_path, O_RDONLY);
    if (fd < 0)
        return -10;
    struct stat info{};
    na_handle_t executable = NA_HANDLE_INVALID;
    if (fstat(fd, &info) != 0 || info.st_size <= 0 ||
        _na_memory_create(info.st_size, NA_MEMORY_FLAG_SEALABLE | NA_MEMORY_FLAG_LOADER_IMAGE, &executable) !=
            NA_STATUS_OK)
    {
        close(fd);
        return -11;
    }
    nao::handle view(executable);
    auto size = static_cast<size_t>(info.st_size);
    mapped_view mapping;
    bool filled = mapping.map(view.get(), size, NA_MEMORY_MAP_READ | NA_MEMORY_MAP_WRITE | NA_MEMORY_MAP_SHARED);
    for (size_t offset = 0; filled && offset < size;)
    {
        auto count = read(fd, reinterpret_cast<void *>(mapping.address + offset), size - offset);
        if (count <= 0)
            filled = false;
        else
            offset += static_cast<size_t>(count);
    }
    close(fd);
    if (!filled || !mapping.unmap() || dlopen_smoke_seal(view.get()) != 0)
        return -12;

    na_handle_t restricted = NA_HANDLE_INVALID;
    na_handle_restriction_t restriction{};
    restriction.struct_size = sizeof(restriction);
    restriction.flags = NA_RESTRICTION_PROTOCOL_RIGHTS;
    restriction.protocol_rights = NA_MEMORY_RIGHT_READ | NA_MEMORY_RIGHT_MAP | NA_MEMORY_RIGHT_INFO;
    na_handle_t duplicate = NA_HANDLE_INVALID;
    if (_na_handle_duplicate(view.get(), 0, &duplicate) != NA_STATUS_OK)
        return -13;
    if (_na_handle_restrict(duplicate, &restriction, &restricted) != NA_STATUS_OK)
    {
        _na_handle_close(duplicate);
        return -14;
    }
    nao::handle denied(restricted);

    na_handle_t unsealed = NA_HANDLE_INVALID;
    if (_na_memory_create(size, NA_MEMORY_FLAG_SEALABLE | NA_MEMORY_FLAG_LOADER_IMAGE, &unsealed) != NA_STATUS_OK)
        return -15;
    nao::handle mutable_view(unsealed);
    return naos_dlopen_rust_probe(runtime, generation, size, view.get(), denied.get(), mutable_view.get());
}

struct concurrent_open
{
    std::atomic<bool> start{false};
    std::atomic<unsigned> ready{0};
    std::atomic<bool> finish{false};
    void *handles[2]{};
    bool thread_errors[2]{};
    bool closed[2]{};
};

struct worker_arg
{
    concurrent_open *test;
    unsigned index;
};

struct delayed_tls_exit
{
    std::atomic<bool> parked[2]{};
    std::atomic<bool> invoke[2]{};
    std::atomic<bool> ready[2]{};
    std::atomic<bool> finish[2]{};
    int destructors = 0;
    void *module = nullptr;
    int *instances[2]{};
    int (*touch_tls)(int, int *) = nullptr;
    int result[2]{};
};

struct delayed_tls_worker_arg
{
    delayed_tls_exit *test;
    unsigned index;
};

void *delayed_tls_worker(void *opaque)
{
    auto &args = *static_cast<delayed_tls_worker_arg *>(opaque);
    auto &test = *args.test;
    test.parked[args.index].store(true, std::memory_order_release);
    while (!test.invoke[args.index].load(std::memory_order_acquire) &&
           !test.finish[args.index].load(std::memory_order_acquire))
        _s_yield();
    if (test.finish[args.index].load(std::memory_order_acquire))
        return nullptr;
    test.result[args.index] = test.touch_tls(args.index == 0 ? 31 : 47, &test.destructors);
    auto instance = static_cast<int *>(dlsym(test.module, "initialized_tls"));
    auto zero_fill = static_cast<char *>(dlsym(test.module, "uninitialized_tls"));
    if (!zero_fill || *zero_fill != test.result[args.index] || zero_fill[31] || !instance ||
        *instance != test.result[args.index] || reinterpret_cast<uintptr_t>(instance) % 65536)
        test.result[args.index] = -1;
    test.instances[args.index] = instance;
    test.ready[args.index].store(true, std::memory_order_release);
    while (!test.finish[args.index].load(std::memory_order_acquire))
        _s_yield();
    return nullptr;
}

uint64_t plugin_tls_id(void *module)
{
    struct tls_view
    {
        void *data;
        uint64_t id;
    } view{dlsym(module, "initialized_tls"), 0};
    auto inspect = [](dl_phdr_info *info, size_t, void *opaque) {
        auto &view = *static_cast<tls_view *>(opaque);
        if (!strcmp(info->dlpi_name, plugin_path) && view.data && view.data == info->dlpi_tls_data)
            view.id = info->dlpi_tls_modid;
        return 0;
    };
    return dl_iterate_phdr(inspect, &view) == 0 ? view.id : 0;
}

struct module_counts
{
    uint64_t adds = 0;
    uint64_t subs = 0;
    size_t live = 0;
};

bool read_module_counts(module_counts &counts)
{
    auto visit = [](dl_phdr_info *info, size_t, void *opaque) {
        auto &counts = *static_cast<module_counts *>(opaque);
        counts.adds = info->dlpi_adds;
        counts.subs = info->dlpi_subs;
        ++counts.live;
        return 0;
    };
    return dl_iterate_phdr(visit, &counts) == 0 && counts.live != 0;
}

uint64_t monotonic_ns()
{
    timespec now{};
    if (clock_gettime(CLOCK_MONOTONIC, &now))
        return 0;
    return static_cast<uint64_t>(now.tv_sec) * 1000000000 + now.tv_nsec;
}

struct loader_usage
{
    naos_loader_stats_t stats{};
    naos_loader_module_info_t modules[8]{};

    bool read(const naos_loader_api_v1_t *api)
    {
        return (api->features & NAOS_LOADER_FEATURE_DIAGNOSTICS) && api->diagnostics &&
               api->diagnostics(api->context, &stats, modules, sizeof(modules) / sizeof(modules[0])).error ==
                   NAOS_LOADER_OK;
    }

    bool back_to(const loader_usage &before) const
    {
        const auto &base = before.stats;
        return stats.module_count == base.module_count &&
               !memcmp(modules, before.modules, base.module_count * sizeof(modules[0])) &&
               stats.tls_blocks == base.tls_blocks && stats.tls_mapped_bytes == base.tls_mapped_bytes &&
               stats.tls_maps - base.tls_maps == stats.tls_unmaps - base.tls_unmaps;
    }
};

bool rollback_smoke(const naos_loader_api_v1_t *api)
{
    module_counts baseline;
    loader_usage before;
    if (!read_module_counts(baseline) || !before.read(api))
        return false;
    naos_loader_stats_t size{};
    if (api->diagnostics(api->context, &size, nullptr, 0).error != NAOS_LOADER_BUFFER_TOO_SMALL ||
        size.module_count != before.stats.module_count || !dlerror())
        return false;
    auto reject = [api](const char *path, uint32_t expected, uint32_t stage) {
        naos_loader_module_t handle = 0;
        auto result = api->open_name(api->context, reinterpret_cast<const uint8_t *>(path), strlen(path),
                                     NAOS_LOADER_NOW, &handle);
        if (result.error != expected || result.stage != stage || handle != 0)
        {
            smoke_printf("dlopen smoke: %s error=%u stage=%u\n", path, result.error, result.stage);
            return false;
        }
        const bool has_error = dlerror() != nullptr;
        const bool error_cleared = dlerror() == nullptr;
        return has_error && error_cleared;
    };
    // The scoped directory denies ungranted system names before lookup.
    if (!reject("/bin/dlopen-absent.so", NAOS_LOADER_MISSING_DEPENDENCY, NAOS_LOADER_STAGE_SOURCE) ||
        !reject("/bin/dlopen-denied.so", NAOS_LOADER_ACCESS_DENIED, NAOS_LOADER_STAGE_SOURCE) ||
        !reject("/bin/dlopen-cycle.so", NAOS_LOADER_DEPENDENCY_CYCLE, NAOS_LOADER_STAGE_DEPENDENCIES) ||
        !reject("/bin/dlopen-truncated.so", NAOS_LOADER_INVALID_ELF, NAOS_LOADER_STAGE_PARSE))
        return false;
    module_counts rejected;
    if (!read_module_counts(rejected) || rejected.live != baseline.live || rejected.adds != baseline.adds ||
        rejected.subs != baseline.subs)
        return false;
    for (unsigned i = 1; i <= 2; ++i)
    {
        if (!reject("/bin/dlopen-unresolved.so", NAOS_LOADER_UNRESOLVED_SYMBOL, NAOS_LOADER_STAGE_RELOCATE))
            return false;
        module_counts after;
        loader_usage usage;
        if (!read_module_counts(after) || after.live != baseline.live || after.adds != baseline.adds + i ||
            after.subs != baseline.subs + i || !usage.read(api) || !usage.back_to(before))
            return false;
    }
    auto left = dlopen("/bin/libdlopenlft.so", RTLD_NOW);
    if (!left || !reject("/bin/dlopen-conflict.so", NAOS_LOADER_IDENTITY_CONFLICT, NAOS_LOADER_STAGE_DEPENDENCIES) ||
        dlclose(left))
        return false;
    return true;
}

bool stage_failure_smoke(const naos_loader_api_v1_t *api)
{
    // Hold the dependency so each injected failure applies to the root
    // image and its temporary dependency reference must be rolled back.
    auto dependency = dlopen("libdlopendep.so", RTLD_NOW);
    if (!dependency)
        return false;
    auto arm = reinterpret_cast<bool (*)(unsigned)>(dlsym(dependency, "arm_loader_fault"));
    if (!arm)
        return false;
    if (!arm(NAOS_LOADER_STAGE_NONE))
        return dlclose(dependency) == 0;

    loader_usage baseline;
    if (!baseline.read(api))
        return false;
    struct failure
    {
        unsigned stage;
        unsigned error;
    };
    constexpr failure failures[] = {
        {NAOS_LOADER_STAGE_DEPENDENCIES, NAOS_LOADER_OUT_OF_MEMORY},
        {NAOS_LOADER_STAGE_RESERVE, NAOS_LOADER_SYSTEM_ERROR},
        {NAOS_LOADER_STAGE_MAP, NAOS_LOADER_SYSTEM_ERROR},
        {NAOS_LOADER_STAGE_TLS, NAOS_LOADER_OUT_OF_MEMORY},
        {NAOS_LOADER_STAGE_PROTECT, NAOS_LOADER_SYSTEM_ERROR},
    };
    for (auto expected : failures)
    {
        arm(expected.stage);
        naos_loader_module_t token = 0;
        auto result = api->open_name(api->context, reinterpret_cast<const uint8_t *>(plugin_path), strlen(plugin_path),
                                     NAOS_LOADER_NOW, &token);
        loader_usage after;
        if (token || result.stage != expected.stage || result.error != expected.error || !dlerror() ||
            !after.read(api) || !after.back_to(baseline) ||
            (expected.stage == NAOS_LOADER_STAGE_TLS && after.stats.tls_maps == baseline.stats.tls_maps))
        {
            smoke_printf("dlopen smoke: injected stage=%u got stage=%u error=%u modules=%lu tls_blocks=%lu\n",
                         expected.stage, result.stage, result.error, after.stats.module_count, after.stats.tls_blocks);
            return false;
        }
        baseline = after;
    }

    auto module = dlopen(plugin_path, RTLD_NOW);
    int finalized = 0;
    auto value = module ? reinterpret_cast<int (*)(int *)>(dlsym(module, "plugin_value")) : nullptr;
    Dl_info info{};
    if (!value || value(&finalized) != 42 || !dladdr(reinterpret_cast<void *>(value), &info))
        return false;
    na_memory_protect_frame_t probe{};
    probe.struct_size = sizeof(probe);
    probe.flags = NA_MEMORY_PROTECT_READ;
    probe.address = reinterpret_cast<uint64_t>(info.dli_fbase);
    probe.length = 4096;
    arm(NAOS_LOADER_STAGE_RELEASE);
    loader_usage pending;
    if (dlclose(module) || finalized != 1 || !dlerror() || !pending.read(api) ||
        pending.stats.module_count != baseline.stats.module_count + 1 || _na_memory_protect(&probe) != NA_STATUS_OK)
        return false;
    bool retained = false;
    for (size_t i = 0; i < pending.stats.module_count; ++i)
    {
        const auto &entry = pending.modules[i];
        if (entry.state == NAOS_LOADER_RELEASE_PENDING && entry.last_failure_stage == NAOS_LOADER_STAGE_RELEASE &&
            entry.generation && entry.reserved_bytes && !entry.opens)
            retained = true;
    }
    // The next open retries cleanup. A cache hit avoids reusing the freed address.
    auto hit = dlopen("libdlopendep.so", RTLD_NOW);
    loader_usage recovered;
    if (!retained || !hit || dlclose(hit) || finalized != 1 || _na_memory_protect(&probe) == NA_STATUS_OK ||
        !recovered.read(api) || !recovered.back_to(baseline) || dlclose(dependency))
        return false;
    smoke_log("dlopen smoke: stage failures and release retry passed\n");
    return true;
}

bool lifecycle_cancel_smoke(const naos_runtime_descriptor_v1_t *runtime, uint64_t module)
{
    const auto *lifecycle = runtime->lifecycle_api;
    if (!lifecycle || lifecycle->header.struct_size < sizeof(*lifecycle) || !lifecycle->thread_event)
        return false;
    uintptr_t pending_tp = reinterpret_cast<uintptr_t>(&lifecycle);
    const auto prepare = lifecycle->thread_event(runtime->loader_api->context, NAOS_RUNTIME_THREAD_PREPARE, pending_tp);
    if (prepare.error != NAOS_LOADER_OK)
        return false;
    uintptr_t address = 0;
    auto ready = runtime->loader_api->tls_get_addr(runtime->loader_api->context, module, 0, pending_tp, &address);
    const auto cancel = lifecycle->thread_event(runtime->loader_api->context, NAOS_RUNTIME_THREAD_CANCEL, pending_tp);
    auto retired = runtime->loader_api->tls_get_addr(runtime->loader_api->context, module, 0, pending_tp, &address);
    const auto duplicate =
        lifecycle->thread_event(runtime->loader_api->context, NAOS_RUNTIME_THREAD_CANCEL, pending_tp);
    return ready.error == NAOS_LOADER_OK && address != 0 && cancel.error == NAOS_LOADER_OK &&
           retired.error == NAOS_LOADER_INVALID_ARGUMENT && retired.stage == NAOS_LOADER_STAGE_TLS &&
           duplicate.error == NAOS_LOADER_INVALID_ARGUMENT;
}

bool diamond_smoke()
{
    module_counts before, loaded, after;
    if (!read_module_counts(before))
        return false;
    auto root = dlopen("/bin/dlopen-diamond.so", RTLD_NOW);
    if (!root)
        return false;
    auto value = reinterpret_cast<int (*)()>(dlsym(root, "graph_value"));
    // The two constructors register with the same leaf, left first.
    if (!value || value() != 19 || !read_module_counts(loaded) || loaded.live != before.live + 4 ||
        loaded.adds != before.adds + 4 || loaded.subs != before.subs)
        return false;
    return dlclose(root) == 0 && read_module_counts(after) && after.live == before.live && after.adds == loaded.adds &&
           after.subs == before.subs + 4;
}

bool tls_module_lifetime_smoke(const naos_loader_api_v1_t *api, uint64_t &instance_id)
{
    loader_usage before;
    if (!before.read(api))
        return false;
    delayed_tls_exit test;
    delayed_tls_worker_arg args[] = {{&test, 0}, {&test, 1}};
    pthread_t threads[2]{};
    if (pthread_create(&threads[0], nullptr, delayed_tls_worker, &args[0]) != 0)
        return false;
    while (!test.parked[0].load(std::memory_order_acquire))
        _s_yield();
    const auto start = monotonic_ns();
    auto module = dlopen(plugin_path, RTLD_NOW);
    const auto loaded = monotonic_ns();
    test.module = module;
    test.touch_tls = reinterpret_cast<int (*)(int, int *)>(dlsym(module, "tls_value"));
    if (!module || !test.touch_tls)
    {
        if (module)
            dlclose(module);
        test.finish[0].store(true, std::memory_order_release);
        pthread_join(threads[0], nullptr);
        return false;
    }
    if (pthread_create(&threads[1], nullptr, delayed_tls_worker, &args[1]) != 0)
    {
        test.finish[0].store(true, std::memory_order_release);
        pthread_join(threads[0], nullptr);
        return false;
    }
    while (!test.parked[1].load(std::memory_order_acquire))
        _s_yield();
    test.invoke[0].store(true, std::memory_order_release);
    test.invoke[1].store(true, std::memory_order_release);
    while (!test.ready[0].load(std::memory_order_acquire) || !test.ready[1].load(std::memory_order_acquire))
        _s_yield();
    instance_id = plugin_tls_id(module);
    auto main_tls = static_cast<int *>(dlsym(module, "initialized_tls"));
    auto main_zero_fill = static_cast<char *>(dlsym(module, "uninitialized_tls"));
    bool valid = main_zero_fill && !main_zero_fill[0] && instance_id && main_tls && *main_tls == 9 &&
                 test.result[0] == 31 && test.result[1] == 47 && test.instances[0] != test.instances[1] &&
                 test.destructors == 0;
    void *reopened = nullptr;
    if (dlclose(module) == 0 && valid)
    {
        loader_usage held;
        bool pinned = false;
        // The runtime may map TLS for other registered DSOs on the two worker
        // threads as well. The target module itself must contribute at least
        // one block for main and each worker while its TLS destructors pin it.
        if (held.read(api) && held.stats.tls_blocks >= before.stats.tls_blocks + 3)
        {
            for (size_t i = 0; i < held.stats.module_count; ++i)
            {
                const auto &entry = held.modules[i];
                if (entry.state == NAOS_LOADER_LIVE && !entry.resident && !entry.opens && entry.pins >= 2 &&
                    entry.reserved_bytes)
                    pinned = true;
            }
        }
        reopened = dlopen(plugin_path, RTLD_NOW);
        valid = pinned && reopened && reopened != module && !dlsym(module, "initialized_tls") && dlerror() &&
                plugin_tls_id(reopened) == instance_id && dlsym(reopened, "initialized_tls") == main_tls;
        if (reopened && dlclose(reopened))
            valid = false;
    }
    else
        valid = false;
    if (!valid)
    {
        test.finish[0].store(true, std::memory_order_release);
        test.finish[1].store(true, std::memory_order_release);
        pthread_join(threads[0], nullptr);
        pthread_join(threads[1], nullptr);
        return false;
    }
    test.finish[0].store(true, std::memory_order_release);
    if (pthread_join(threads[0], nullptr) != 0 || test.destructors != 1)
    {
        test.finish[1].store(true, std::memory_order_release);
        pthread_join(threads[1], nullptr);
        return false;
    }
    test.finish[1].store(true, std::memory_order_release);
    if (pthread_join(threads[1], nullptr) != 0)
        return false;
    loader_usage after;
    if (test.destructors != 3 || !after.read(api) || !after.back_to(before) || !start || loaded < start ||
        after.stats.tls_maps < before.stats.tls_maps + 3 || !after.stats.tls_peak_bytes)
    {
        return false;
    }
    smoke_printf("dlopen smoke: threads=2 open_ns=%lu tls_peak_bytes=%lu tls_maps=%lu tls_unmaps=%lu\n", loaded - start,
                 after.stats.tls_peak_bytes, after.stats.tls_maps, after.stats.tls_unmaps);
    return true;
}

struct detached_tls_test
{
    std::atomic<bool> returned{false};
    int result = 0;
    int destructors = 0;
};

void *detached_tls_worker(void *opaque)
{
    auto &test = *static_cast<detached_tls_test *>(opaque);
    auto module = dlopen(plugin_path, RTLD_NOW);
    auto touch_tls = module ? reinterpret_cast<int (*)(int, int *)>(dlsym(module, "tls_value")) : nullptr;
    test.result = touch_tls ? touch_tls(73, &test.destructors) : -1;
    if (module && dlclose(module) != 0)
        test.result = -2;
    test.returned.store(true, std::memory_order_release);
    return nullptr;
}

bool detached_tls_exit_smoke(const naos_loader_api_v1_t *api)
{
    loader_usage before;
    if (!before.read(api))
        return false;

    detached_tls_test test;
    pthread_attr_t attr{};
    if (pthread_attr_init(&attr) != 0 || pthread_attr_setdetachstate(&attr, PTHREAD_CREATE_DETACHED) != 0)
        return false;
    pthread_t thread{};
    const int create_status = pthread_create(&thread, &attr, detached_tls_worker, &test);
    pthread_attr_destroy(&attr);
    if (create_status != 0)
        return false;

    const auto deadline = monotonic_ns() + 5'000'000'000ULL;
    loader_usage after;
    while (monotonic_ns() < deadline)
    {
        if (test.returned.load(std::memory_order_acquire) && after.read(api) && after.back_to(before))
            return test.result == 73;
        _s_yield();
    }
    return false;
}

void *open_worker(void *opaque)
{
    auto &args = *static_cast<worker_arg *>(opaque);
    auto &test = *args.test;
    while (!test.start.load(std::memory_order_acquire))
        _s_yield();
    auto module = dlopen(plugin_path, RTLD_NOW);
    test.handles[args.index] = module;
    test.thread_errors[args.index] = module && !dlsym(module, "nonexistent_thread_symbol") && dlerror() && !dlerror();
    test.ready.fetch_add(1, std::memory_order_release);
    while (!test.finish.load(std::memory_order_acquire))
        _s_yield();
    test.closed[args.index] = module && dlclose(module) == 0;
    return nullptr;
}

bool concurrent_open_smoke()
{
    concurrent_open test;
    pthread_t threads[2]{};
    worker_arg args[] = {{&test, 0}, {&test, 1}};
    unsigned started = 0;
    while (started < 2 && pthread_create(&threads[started], nullptr, open_worker, &args[started]) == 0)
        ++started;
    test.start.store(true, std::memory_order_release);
    while (test.ready.load(std::memory_order_acquire) != started)
        _s_yield();
    int finalized = 0;
    auto module = test.handles[0];
    bool ok = started == 2 && module && module == test.handles[1] && test.thread_errors[0] && test.thread_errors[1] &&
              !dlerror();
    if (ok)
    {
        auto value = reinterpret_cast<int (*)(int *)>(dlsym(module, "plugin_value"));
        ok = value && value(&finalized) == 42;
    }
    test.finish.store(true, std::memory_order_release);
    for (unsigned index = 0; index < started; ++index)
        pthread_join(threads[index], nullptr);
    return ok && test.closed[0] && test.closed[1] && finalized == 1;
}
} // namespace

int dlopen_after_exec_smoke()
{
    const auto generation = getauxval(AT_NAOS_EXEC_GENERATION);
    auto runtime = reinterpret_cast<const naos_runtime_descriptor_v1_t *>(getauxval(AT_NAOS_RUNTIME));
    auto start = reinterpret_cast<const na_process_start_v1_t *>(getauxval(AT_NAOS_PROCESS_START));
    auto main = dlopen(nullptr, RTLD_NOW);
    const int close_status = main ? dlclose(main) : -1;
    if (generation != 2 || !runtime || !start || runtime->exec_generation != generation ||
        start->loader_generation != generation || !main || close_status != 0)
        return fail("fresh exec loader runtime");
    smoke_log("dlopen smoke: exec passed\n");
    return 0;
}

int dlopen_child_smoke()
{
    if (!cxa_finalize_smoke())
        return fail("reentrant C++ finalization");

    auto main = dlopen(nullptr, RTLD_NOW);
    if (!main || dlclose(main) != 0)
        return fail("resident main image");
    auto runtime = reinterpret_cast<const naos_runtime_descriptor_v1_t *>(getauxval(AT_NAOS_RUNTIME));
    auto start = reinterpret_cast<const na_process_start_v1_t *>(getauxval(AT_NAOS_PROCESS_START));
    if (!start || !runtime || getauxval(AT_NAOS_EXEC_GENERATION) != 1 || runtime->exec_generation != 1)
        return fail("startup descriptors");
    if (!signal_mask_smoke())
        return fail("signal mask and handler state");
    if (!signal_interrupt_smoke())
        return fail("asynchronous signal return context");
    if (!rollback_smoke(runtime->loader_api))
        return fail("dependency rollback");
    smoke_log("dlopen smoke: rollback passed\n");
    if (!stage_failure_smoke(runtime->loader_api))
        return fail("stage failure recovery");
    if (!diamond_smoke())
        return fail("diamond dependencies and weak imports");

    const auto path = plugin_path;
    const auto started = monotonic_ns();
    auto first = dlopen(path, RTLD_NOW);
    const auto loaded = monotonic_ns();
    auto second = dlopen(path, RTLD_NOW);
    const auto repeated = monotonic_ns();
    if (!first || first != second || !started || loaded < started || repeated < loaded)
        return fail("repeat open");
    smoke_printf("dlopen smoke: threads=1 cold_ns=%lu repeat_ns=%lu\n", loaded - started, repeated - loaded);
    auto dependency = dlopen("libdlopendep.so", RTLD_NOW);
    if (!dependency || dlclose(dependency) || !dlclose(dependency) || !dlerror() ||
        dlsym(dependency, "dependency_value") || !dlerror())
        return fail("private dependency reference");
    auto dependency_value = reinterpret_cast<int (*)()>(dlsym(first, "dependency_value"));
    if (!dependency_value || dependency_value() != 7)
        return fail("dependency lookup after public close");
    auto next_dependency = dlopen("libdlopendep.so", RTLD_NOW);
    if (!next_dependency || next_dependency == dependency ||
        dlsym(next_dependency, "dependency_value") != reinterpret_cast<void *>(dependency_value) ||
        dlclose(next_dependency))
        return fail("dependency handle renewal");

    if (dlopen(path, RTLD_LAZY) || !dlerror() || dlerror())
        return fail("one-shot flag error");
    if (dlsym(first, "zero_symbol") || dlerror())
        return fail("absolute zero symbol");

    auto value = reinterpret_cast<int (*)(int *)>(dlsym(first, "plugin_value"));
    int finalized = 0;
    if (!value || value(&finalized) != 42)
        return fail("constructor or symbol invocation");
    Dl_info info{};
    if (dladdr(reinterpret_cast<void *>(value), &info) != 1 || !info.dli_fname || !info.dli_sname ||
        strcmp(info.dli_fname, path) != 0 || strcmp(info.dli_sname, "plugin_value") != 0 ||
        info.dli_saddr != reinterpret_cast<void *>(value))
        return fail("symbol address information");
    na_memory_protect_frame_t probe{};
    probe.struct_size = sizeof(probe);
    probe.flags = NA_MEMORY_PROTECT_READ;
    probe.address = reinterpret_cast<uint64_t>(info.dli_fbase);
    probe.length = 4096;
    if (_na_memory_protect(&probe) != NA_STATUS_OK)
        return fail("read-only ELF header mapping");
    auto rust_handle = dlopen(rust_plugin_path, RTLD_NOW);
    auto rust_value = reinterpret_cast<int (*)()>(dlsym(rust_handle, "plugin_value"));
    if (!rust_handle || !rust_value || rust_value() != 42)
        return fail("Rust plugin constructor");
    const auto rust = open_sealed_from_rust(runtime, start->loader_generation);
    const int path_value = rust_value();
    const int close_result = dlclose(rust_handle);
    if (rust != 43 || path_value != 42 || close_result != 0)
    {
        smoke_printf("dlopen smoke: Rust ABI sealed image probe failed (sealed=%d path=%d close=%d)\n", rust,
                     path_value, close_result);
        return 1;
    }
    while (dlerror())
    {
    }
    auto tls = static_cast<int *>(dlsym(first, "initialized_tls"));
    if (!tls || *tls != 9)
        return fail("pre-fork TLS");
    if (!lifecycle_cancel_smoke(runtime, plugin_tls_id(first)))
        return fail("prepared thread cancellation and TLS cleanup");
    *tls = 29;
    auto child = fork();
    if (child == 0)
    {
        auto inherited = reinterpret_cast<int (*)(int *)>(dlsym(first, "plugin_value"));
        if (!inherited || dlsym(first, "initialized_tls") != tls || *tls != 29)
            _exit(11);
        *tls = 31;
        if (inherited(&finalized) != 42)
            _exit(12);
        if (dlclose(first) != 0)
            _exit(13);
        if (dlclose(second) != 0)
            _exit(14);
        if (finalized != 1)
            _exit(15);
        _exit(_na_memory_protect(&probe) != NA_STATUS_OK ? 0 : 16);
    }
    int child_status = 0;
    if (child < 0 || waitpid(child, &child_status, 0) != child || !WIFEXITED(child_status) ||
        WEXITSTATUS(child_status) != 0 || finalized != 0)
    {
        smoke_printf("dlopen smoke: fork child status=%d finalized=%d\n", child_status, finalized);
        return fail("forked module state and handle");
    }
    if (_na_memory_protect(&probe) != NA_STATUS_OK || value(&finalized) != 42 || *tls != 29)
        return fail("parent mapping after child unload");
    // A fatal fault in plugin code must terminate the child and wake
    // waitpid, even when the signal is delivered on exception return.
    child = fork();
    if (child == 0)
    {
        auto fault = reinterpret_cast<void (*)()>(dlsym(first, "plugin_fault"));
        if (fault)
            fault();
        _exit(17);
    }
    if (child < 0 || waitpid(child, &child_status, 0) != child || !WIFSIGNALED(child_status) ||
        WTERMSIG(child_status) != SIGILL || value(&finalized) != 42 || *tls != 29 || finalized != 0)
        return fail("fatal plugin signal isolation");
    smoke_log("dlopen smoke: fatal plugin signal isolated\n");
    child = fork();
    if (child == 0)
    {
        char script[] = "/etc/init.sh";
        char *invalid[] = {script, nullptr};
        if (execv(script, invalid) != -1 || errno != ENOEXEC)
            _exit(21);
        if (getauxval(AT_NAOS_EXEC_GENERATION) != 1 ||
            getauxval(AT_NAOS_RUNTIME) != reinterpret_cast<uintptr_t>(runtime) ||
            dlsym(first, "initialized_tls") != tls || *tls != 29 || value(&finalized) != 42 || finalized)
            _exit(22);
        *tls = 9;
        auto watch = reinterpret_cast<int (*)(void (*)(int))>(dlsym(first, "watch_exit"));
        if (!watch || watch([](int) { _exit(23); }))
            _exit(24);
        char executable[] = "/bin/naos-smoke-suite";
        char mode[] = "--dlopen-after-exec";
        char *args[] = {executable, mode, nullptr};
        execv(executable, args);
        _exit(25);
    }
    if (child < 0 || waitpid(child, &child_status, 0) != child || !WIFEXITED(child_status) ||
        WEXITSTATUS(child_status) != 0 || *tls != 29 || finalized != 0)
    {
        smoke_printf("dlopen smoke: exec child status=%d\n", child_status);
        return fail("exec lifecycle");
    }
    while (dlerror())
    {
    }
    if (dlclose(first) != 0 || finalized != 0 || value(&finalized) != 42)
        return fail("retained reference");
    struct iterate_state
    {
        const char *path;
        void *token;
        int *finalized;
        uintptr_t application_tp;
        void *tls_address;
        sigset_t expected_mask;
        bool seen;
        bool context_valid;
        bool signal_valid;
    };
    sigset_t blocked_mask{}, original_mask{};
    sigemptyset(&blocked_mask);
    sigaddset(&blocked_mask, SIGUSR1);
    if (pthread_sigmask(SIG_BLOCK, &blocked_mask, &original_mask) != 0)
        return fail("signal mask setup");
    iterate_state state{path,  second, &finalized, reinterpret_cast<uintptr_t>(__builtin_thread_pointer()), tls, {},
                        false, true,   false};
    if (pthread_sigmask(SIG_SETMASK, nullptr, &state.expected_mask) != 0)
    {
        pthread_sigmask(SIG_SETMASK, &original_mask, nullptr);
        return fail("signal mask observation setup");
    }
    struct sigaction signal_action{};
    struct sigaction signal_previous{};
    sigemptyset(&signal_action.sa_mask);
    signal_action.sa_handler = signal_mask_probe;
    signal_probe_count = 0;
    signal_probe_number = 0;
    signal_probe_expected_tp = state.application_tp;
    signal_probe_tls = static_cast<int *>(state.tls_address);
    signal_probe_tls_value = *signal_probe_tls;
    signal_probe_tls_valid = 1;
    if (sigaction(SIGUSR1, &signal_action, &signal_previous) != 0 || raise(SIGUSR1) != 0 || signal_probe_count != 0)
    {
        pthread_sigmask(SIG_SETMASK, &original_mask, nullptr);
        return fail("queue signal across loader TLS switch");
    }
    auto close_in_callback = [](dl_phdr_info *phdr, size_t size, void *context) {
        auto &state = *static_cast<iterate_state *>(context);
        if (size != sizeof(*phdr) || !phdr->dlpi_phdr || !phdr->dlpi_phnum)
            return -2;
        if (strcmp(phdr->dlpi_name, state.path))
            return 0;
        state.seen = true;
        sigset_t current{};
        state.context_valid = reinterpret_cast<uintptr_t>(__builtin_thread_pointer()) == state.application_tp &&
                              dlsym(state.token, "initialized_tls") == state.tls_address &&
                              pthread_sigmask(SIG_SETMASK, nullptr, &current) == 0 &&
                              memcmp(&current, &state.expected_mask, sizeof(current)) == 0;
        sigset_t signal_target{};
        sigemptyset(&signal_target);
        sigaddset(&signal_target, SIGUSR1);
        state.signal_valid = pthread_sigmask(SIG_UNBLOCK, &signal_target, nullptr) == 0 && signal_probe_count == 1 &&
                             signal_probe_number == SIGUSR1 && signal_probe_tp_valid && signal_probe_tls_valid &&
                             reinterpret_cast<uintptr_t>(__builtin_thread_pointer()) == state.application_tp;
        return dlclose(state.token) == 0 && *state.finalized == 0 ? 17 : -3;
    };
    const int iterated = dl_iterate_phdr(close_in_callback, &state);
    const int restored = pthread_sigmask(SIG_SETMASK, &original_mask, nullptr);
    const int signal_action_restored = sigaction(SIGUSR1, &signal_previous, nullptr);
    signal_probe_tls = nullptr;
    if (iterated != 17 || !state.seen || !state.context_valid || !state.signal_valid || restored != 0 ||
        signal_action_restored != 0 || finalized != 1)
        return fail("snapshot retention and callback result");
    if (dladdr(reinterpret_cast<void *>(value), &info) != 0 || _na_memory_protect(&probe) == NA_STATUS_OK)
        return fail("unloaded address");

    auto reopened = dlopen(path, RTLD_NOW);
    if (!reopened || reopened == first || dlsym(first, "plugin_value") || !dlerror())
        return fail("stale token");
    value = reinterpret_cast<int (*)(int *)>(dlsym(reopened, "plugin_value"));
    if (!value || value(&finalized) != 42 || dlclose(reopened) != 0 || finalized != 2)
        return fail("reopen lifecycle");
    if (!concurrent_open_smoke())
        return fail("concurrent open and thread-local errors");
    uint64_t old_id = 0;
    if (!tls_module_lifetime_smoke(runtime->loader_api, old_id))
        return fail("dynamic TLS and deferred DSO destructors");
    if (!detached_tls_exit_smoke(runtime->loader_api))
        return fail("detached thread TLS cleanup");
    // Deliberately leave this instance open for normal process teardown.
    auto remaining = dlopen(plugin_path, RTLD_NOW);
    auto new_id = remaining ? plugin_tls_id(remaining) : 0;
    uintptr_t stale_address = 0;
    auto api = runtime->loader_api;
    if (!new_id || new_id == old_id ||
        api->tls_get_addr(api->context, old_id, 0, reinterpret_cast<uintptr_t>(__builtin_thread_pointer()),
                          &stale_address)
                .error == NAOS_LOADER_OK)
        return fail("stale TLS module ID");
    dlerror();
    auto watch = reinterpret_cast<int (*)(void (*)(int))>(dlsym(remaining, "watch_exit"));
    if (!remaining || !watch || watch([](int order) {
            if (order == 12343)
                smoke_log("dlopen smoke: process exit passed\n");
            else
                smoke_printf("dlopen smoke: process exit order failed (%d)\n", order);
        }))
        return fail("process exit registration");
    smoke_log("dlopen smoke: guest child passed\n");
    return 0;
}

int dlopen_symbols_smoke(char **args)
{
    char bpf[] = "/bin/bpf", lookup[] = "lookup", symbol[] = "plugin_value";
    char perf[] = "/bin/perf", symbolize[] = "symbolize";
    char *bpf_args[] = {bpf, lookup, args[0], args[1], symbol, nullptr};
    char *perf_args[] = {perf, symbolize, args[0], args[1], args[2], args[3], args[4], args[5], args[6], nullptr};
    pid_t children[2] = {-1, -1};
    bool ok = naos_native_spawn(&children[0], bpf, bpf_args, environ) == 0 &&
              naos_native_spawn(&children[1], perf, perf_args, environ) == 0;
    for (const auto pid : children)
    {
        int status = 0;
        if (pid <= 0 || waitpid(pid, &status, 0) != pid || !WIFEXITED(status) || WEXITSTATUS(status))
            ok = false;
    }
    return ok ? 0 : fail("parallel symbol commands");
}

int dlopen_smoke()
{
    const auto generation = getauxval(AT_NAOS_EXEC_GENERATION);
    auto runtime = reinterpret_cast<const naos_runtime_descriptor_v1_t *>(getauxval(AT_NAOS_RUNTIME));
    auto start = reinterpret_cast<const na_process_start_v1_t *>(getauxval(AT_NAOS_PROCESS_START));
    auto main = dlopen(nullptr, RTLD_NOW);
    if (!generation || !runtime || !start || runtime->exec_generation != generation ||
        start->loader_generation != generation || !main || dlclose(main) != 0)
        return fail("resident loader runtime");
    char path[] = "/bin/naos-smoke-suite";
    char argument[] = "--dlopen-child";
    char *args[] = {path, argument, nullptr};
    pid_t child = -1;
    const int spawn = naos_native_spawn(&child, path, args, environ);
    if (spawn != 0)
    {
        smoke_printf("dlopen smoke: spawn failed (%d)\n", spawn);
        return 1;
    }
    int status = 0;
    if (waitpid(child, &status, 0) != child || !WIFEXITED(status) || WEXITSTATUS(status))
    {
        smoke_printf("dlopen smoke: child failed (%d)\n", status);
        return 1;
    }
    char rust_path[] = "/bin/rust-smoke-suite";
    char rust_argument[] = "--dlopen-native";
    char *rust_args[] = {rust_path, rust_argument, nullptr};
    const int rust_spawn = naos_native_spawn(&child, rust_path, rust_args, environ);
    if (rust_spawn != 0)
    {
        smoke_printf("dlopen smoke: Rust native spawn failed (%d)\n", rust_spawn);
        return 1;
    }
    if (waitpid(child, &status, 0) != child || !WIFEXITED(status) || WEXITSTATUS(status))
    {
        smoke_printf("dlopen smoke: Rust native child failed (%d)\n", status);
        return 1;
    }
    char abort_argument[] = "--abort";
    char *abort_args[] = {rust_path, rust_argument, abort_argument, nullptr};
    if (naos_native_spawn(&child, rust_path, abort_args, environ) || waitpid(child, &status, 0) != child ||
        !WIFEXITED(status) || WEXITSTATUS(status) != 134)
    {
        smoke_printf("dlopen smoke: Rust abort failed (%d)\n", status);
        return 1;
    }
    smoke_log("dlopen smoke: passed\n");
    return 0;
}
