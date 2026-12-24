#include <abi-bits/ioctls.h>
#include <algorithm>
#include <arpa/inet.h>
#include <atomic>
#include <errno.h>
#include <fcntl.h>
#include <linux/fb.h>
#include <netdb.h>
#include <netinet/in.h>
#include <netinet/tcp.h>
#include <naos/generated/system/ConsoleFrontend_client.hpp>
#include <naos/generated/system/ConsoleFrontend_server.hpp>
#include <naos/generated/system/Directory.hpp>
#include <naos/generated/system/MemoryObject_client.hpp>
#include <naos/generated/system/SystemInfo_client.hpp>
#include <naos/generated/system/SystemStatus.hpp>
#include <naos/generated/system/TerminalManager.hpp>
#include <naos/generated/system/TerminalManager_client.hpp>
#include <naos/generated/system/TerminalMaster.hpp>
#include <naos/generated/system/TerminalMaster_client.hpp>
#include <naos/generated/system/TerminalSlave.hpp>
#include <naos/generated/system/TerminalSlave_client.hpp>
#include <naos/ipc_metrics.h>
#include <naos/libnao.hpp>
#include <naos/service_directory.hpp>
#include <naos/syscall.h>
#include <naos/system_status.h>
#include <poll.h>
#include <pthread.h>
#include <signal.h>
#include <spawn.h>
#include <stdarg.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <termios.h>
#include <time.h>
#include <unistd.h>

[[gnu::weak]] void *__dso_handle;
extern char **environ;

extern "C" {
int run_mlibc_tls_smoke();
int ioctl(int fd, unsigned long request, ...);
int naos_native_spawn(pid_t *pid, const char *path, char *const argv[], char *const envp[]);
int naos_native_spawn_stdio(pid_t *pid, const char *path, char *const argv[], char *const envp[], int stdin_fd,
                            int stdout_fd, int stderr_fd);
int naos_native_spawn_stdio_deferred(pid_t *pid, na_handle_t *process, const char *path, char *const argv[],
                                     char *const envp[], int stdin_fd, int stdout_fd, int stderr_fd);
int naos_native_start_process(na_handle_t process);
}

int image_snapshot_smoke();
int dlopen_smoke();
int dlopen_child_smoke();
int dlopen_after_exec_smoke();
int dlopen_symbols_smoke(char **args);

void smoke_log(const char *message)
{
    _s_log(message);
    fputs(message, stdout);
    fflush(stdout);
}

void smoke_printf(const char *format, ...)
{
    char message[512]{};
    va_list arguments;
    va_start(arguments, format);
    const int result = vsnprintf(message, sizeof(message), format, arguments);
    va_end(arguments);
    if (result < 0)
    {
        smoke_log("smoke: output formatting failed\n");
        return;
    }
    smoke_log(message);
}

namespace
{
void *system_metrics_cpu_load_worker(void *opaque)
{
    auto &stop = *static_cast<std::atomic<bool> *>(opaque);
    while (!stop.load(std::memory_order_relaxed))
    {
    }
    return nullptr;
}

struct system_metrics_futex_context
{
    volatile int value = 0;
    std::atomic_uint64_t tid{0};
    std::atomic_uint64_t started_at_ns{0};
    int result = -1;
};

void *system_metrics_futex_wait_worker(void *opaque)
{
    auto &context = *static_cast<system_metrics_futex_context *>(opaque);
    timespec started{};
    if (clock_gettime(CLOCK_MONOTONIC, &started) == 0)
        context.started_at_ns.store(static_cast<uint64_t>(started.tv_sec) * 1'000'000'000 + started.tv_nsec,
                                    std::memory_order_release);
    context.tid.store(static_cast<uint64_t>(_s_current_tid()), std::memory_order_release);
    context.result = _s_futex(const_cast<int *>(&context.value), 2, 0, nullptr);
    return nullptr;
}

uint64_t find_single_live_process(na_handle_t system, const char *name, uint64_t parent, na_handle_t buffer,
                                  void *names, uint64_t names_size)
{
    uint64_t cursor = 0;
    uint64_t target = 0;
    bool complete = true;
    do
    {
        na_system_process_list_t list{};
        list.struct_size = sizeof(list);
        list.version = NA_SYSTEM_PROCESS_LIST_API_VERSION;
        list.after_pid = cursor;
        if (naos_system_status_list_processes(system, &list) != 0)
        {
            naos_system_process_list_close(&list);
            complete = false;
            break;
        }
        for (uint32_t index = 0; index < list.count; index++)
        {
            na_process_status_t status{};
            status.struct_size = sizeof(status);
            status.version = NA_PROCESS_STATUS_API_VERSION;
            if (naos_process_status_get(list.entries[index].handle, &status, buffer, names, names_size) == 0 &&
                status.name != nullptr && status.live_thread_count != 0 &&
                (parent == 0 || status.parent_pid == parent) && strcmp(status.name, name) == 0)
            {
                if (target != 0)
                    complete = false;
                target = status.pid;
            }
        }
        const uint64_t next = list.next_after_pid;
        naos_system_process_list_close(&list);
        if (next != 0 && next <= cursor)
            complete = false;
        cursor = next;
    } while (complete && cursor != 0);

    return complete && target <= INT32_MAX ? target : 0;
}

int stop_peer_for_smoke(const char *subject, const char *peer, bool wait_for_shell)
{
    na_handle_t system = NA_HANDLE_INVALID;
    if (naos_system_status_open(&system) != 0)
    {
        smoke_printf("%s fault injection: system status unavailable\n", subject);
        return 1;
    }
    na_handle_t buffer = NA_HANDLE_INVALID;
    constexpr uint64_t buffer_size = 4096;
    na_memory_map_frame_t mapping{};
    mapping.struct_size = sizeof(mapping);
    mapping.flags = NA_MEMORY_MAP_READ | NA_MEMORY_MAP_WRITE | NA_MEMORY_MAP_SHARED;
    mapping.length = buffer_size;
    if (_na_memory_create(buffer_size, 0, &buffer) == NA_STATUS_OK)
        mapping.object = buffer;
    if (buffer == NA_HANDLE_INVALID || _na_memory_map(&mapping) != NA_STATUS_OK || mapping.address == 0)
    {
        if (buffer != NA_HANDLE_INVALID)
            (void)naos_handle_close(buffer);
        (void)naos_handle_close(system);
        smoke_printf("%s fault injection: process name buffer unavailable\n", subject);
        return 1;
    }

    auto *names = reinterpret_cast<void *>(mapping.address + mapping.data_offset);
    const auto find = [&](const char *name, uint64_t parent) {
        return find_single_live_process(system, name, parent, buffer, names, buffer_size);
    };
    uint64_t target = 0;
    if (wait_for_shell)
    {
        // The hook leaves this helper in the background so the interactive
        // session can start. Select the shell by its actual initd parent.
        for (unsigned attempt = 0; attempt < 600; ++attempt)
        {
            const auto initd = find("initd", 0);
            if (initd != 0 && find("busybox", initd) != 0)
            {
                target = strcmp(peer, "initd") == 0 ? initd : find(peer, initd);
                if (target != 0)
                    break;
            }
            usleep(25'000);
        }
    }
    else
    {
        target = find(peer, 0);
    }

    na_memory_unmap_frame_t unmap{};
    unmap.struct_size = sizeof(unmap);
    unmap.address = mapping.address;
    unmap.length = buffer_size;
    (void)_na_memory_unmap(&unmap);
    (void)naos_handle_close(buffer);
    (void)naos_handle_close(system);
    if (target == 0)
    {
        smoke_printf("%s fault injection: unable to identify one %s process\n", subject, peer);
        return 1;
    }
    smoke_printf("%s fault injection stopping %s pid=%llu\n", subject, peer, static_cast<unsigned long long>(target));
    if (kill(static_cast<pid_t>(target), SIGKILL) != 0)
    {
        smoke_printf("%s fault injection: kill failed errno=%d\n", subject, errno);
        return 1;
    }
    return 0;
}

int root_peer_exit_smoke(const char *peer)
{
    if (strcmp(peer, "exfatd") == 0 || strcmp(peer, "virtioblkd") == 0)
        return stop_peer_for_smoke("root", peer, false);
    smoke_log("root fault injection: unsupported peer\n");
    return 1;
}

int initd_peer_exit_smoke(const char *peer)
{
    if (strcmp(peer, "ttyd") != 0 && strcmp(peer, "consoled") != 0 && strcmp(peer, "initd") != 0)
    {
        smoke_log("initd fault injection: unsupported peer\n");
        return 1;
    }

    const pid_t child = fork();
    if (child < 0)
    {
        smoke_printf("initd fault injection: helper fork failed errno=%d\n", errno);
        return 1;
    }
    if (child == 0)
        _exit(stop_peer_for_smoke("initd", peer, true));

    return 0;
}

int initd_fd_stdio_child_smoke()
{
    char input[64]{};
    constexpr char expected[] = "initd-exec-fd0-marker";
    constexpr char error_output[] = "initd-exec-fd2-marker";
    const ssize_t input_size = read(STDIN_FILENO, input, sizeof(input));
    if (input_size != static_cast<ssize_t>(sizeof(expected) - 1) || strcmp(input, expected) != 0)
        return 122;
    if (write(STDOUT_FILENO, input, static_cast<size_t>(input_size)) != input_size)
        return 123;
    if (write(STDERR_FILENO, error_output, sizeof(error_output) - 1) != sizeof(error_output) - 1)
        return 124;
    return 0;
}

int initd_shell_contract_smoke(const char *value)
{
    const char *environment = getenv("INITD_SMOKE_ENV");
    if (strcmp(value, "initd-smoke-argv") != 0 || environment == nullptr ||
        strcmp(environment, "sealed-shell-environment") != 0)
    {
        smoke_log("initd shell contract: argv or environment mismatch\n");
        return 1;
    }
    const auto group = getpgrp();
    const auto parent = getppid();
    const auto stdin_group = tcgetpgrp(STDIN_FILENO);
    const auto stdout_group = tcgetpgrp(STDOUT_FILENO);
    const auto stderr_group = tcgetpgrp(STDERR_FILENO);
    if (group <= 0 || group != parent || stdin_group != group || stdout_group != group || stderr_group != group)
    {
        smoke_printf("initd shell contract: group=%d parent=%d stdio groups=%d/%d/%d errno=%d\n", group, parent,
                     stdin_group, stdout_group, stderr_group, errno);
        return 1;
    }
    const int original = fcntl(STDIN_FILENO, F_GETFL);
    if (original < 0 || fcntl(STDIN_FILENO, F_SETFL, original ^ O_NONBLOCK) != 0)
    {
        smoke_log("initd shell contract: unable to toggle stdin status flags\n");
        return 1;
    }
    const int output_flags = fcntl(STDOUT_FILENO, F_GETFL);
    const int error_flags = fcntl(STDERR_FILENO, F_GETFL);
    const bool restored = fcntl(STDIN_FILENO, F_SETFL, original) == 0;
    const int expected = (original ^ O_NONBLOCK) & O_NONBLOCK;
    if (!restored || output_flags < 0 || error_flags < 0 || (output_flags & O_NONBLOCK) != expected ||
        (error_flags & O_NONBLOCK) != expected)
    {
        smoke_log("initd shell contract: stdio does not share status flags\n");
        return 1;
    }
    const int alias = dup(STDIN_FILENO);
    if (alias < 0 || tcgetpgrp(alias) != group)
    {
        if (alias >= 0)
            close(alias);
        smoke_log("initd shell contract: unable to duplicate the terminal descriptor\n");
        return 1;
    }
    close(alias);

    char applet[] = "sh";
    char command[] = "-c";
    char exit_code[] = "exit 13";
    char *const child_argv[] = {applet, command, exit_code, nullptr};
    pid_t child = 0;
    int status = 0;
    char invalid_program[] = "initd-invalid-elf";
    char *const invalid_argv[] = {invalid_program, nullptr};
    const int invalid_spawn_error =
        posix_spawn(&child, "/bin/initd-invalid-elf", nullptr, nullptr, invalid_argv, environ);
    if (invalid_spawn_error != ENOEXEC || child != 0)
    {
        smoke_printf("initd shell contract: rejected exec spawn_error=%d child=%d expected=%d\n", invalid_spawn_error,
                     child, ENOEXEC);
        return 1;
    }

    const int spawn_error = posix_spawn(&child, "/bin/busybox", nullptr, nullptr, child_argv, environ);
    const pid_t waited = spawn_error == 0 ? waitpid(child, &status, 0) : -1;
    if (spawn_error != 0 || waited != child || !WIFEXITED(status) || WEXITSTATUS(status) != 13)
    {
        smoke_printf("initd shell contract: spawn_error=%d child=%d waited=%d status=%d errno=%d\n", spawn_error, child,
                     waited, status, errno);
        return 1;
    }

    na_handle_t invalid_namespace_image = NA_HANDLE_INVALID;
    na_handle_t invalid_namespace_sender = NA_HANDLE_INVALID;
    na_handle_t invalid_namespace_receiver = NA_HANDLE_INVALID;
    if (_na_memory_create(4096, 0, &invalid_namespace_image) != NA_STATUS_OK ||
        _na_channel_create(nullptr, &invalid_namespace_sender, &invalid_namespace_receiver) != NA_STATUS_OK)
    {
        if (invalid_namespace_image != NA_HANDLE_INVALID)
            (void)_na_handle_close(invalid_namespace_image);
        if (invalid_namespace_sender != NA_HANDLE_INVALID)
            (void)_na_handle_close(invalid_namespace_sender);
        if (invalid_namespace_receiver != NA_HANDLE_INVALID)
            (void)_na_handle_close(invalid_namespace_receiver);
        smoke_log("initd shell contract: exec namespace rejection setup failed\n");
        return 1;
    }
    na_process_fd_entry_t unscoped_inherited_fd{};
    unscoped_inherited_fd.fd = 3;
    unscoped_inherited_fd.handle = invalid_namespace_sender;
    char exec_path[] = "/bin/busybox";
    char *exec_argv[] = {exec_path, nullptr};
    na_process_exec_frame_t invalid_namespace_exec{};
    invalid_namespace_exec.struct_size = sizeof(invalid_namespace_exec);
    invalid_namespace_exec.executable = invalid_namespace_image;
    invalid_namespace_exec.path = reinterpret_cast<uint64_t>(exec_path);
    invalid_namespace_exec.argv = reinterpret_cast<uint64_t>(exec_argv);
    invalid_namespace_exec.envp = reinterpret_cast<uint64_t>(environ);
    invalid_namespace_exec.inherited_fds = reinterpret_cast<uint64_t>(&unscoped_inherited_fd);
    invalid_namespace_exec.inherited_fd_count = 1;
    const na_status_t invalid_namespace_status = _na_process_exec(&invalid_namespace_exec);
    (void)_na_handle_close(invalid_namespace_image);
    (void)_na_handle_close(invalid_namespace_sender);
    (void)_na_handle_close(invalid_namespace_receiver);
    if (invalid_namespace_status != NA_STATUS_INVALID_ARGUMENT)
    {
        smoke_printf("initd shell contract: namespace-less exec status=%lld\n",
                     static_cast<long long>(invalid_namespace_status));
        return 1;
    }
    smoke_log("initd shell contract: namespace-less exec rejected\n");

    int stdin_pipe[2] = {-1, -1};
    int stdout_pipe[2] = {-1, -1};
    int stderr_pipe[2] = {-1, -1};
    if (pipe(stdin_pipe) != 0 || pipe(stdout_pipe) != 0 || pipe(stderr_pipe) != 0)
    {
        int *all_pipes[] = {stdin_pipe, stdout_pipe, stderr_pipe};
        for (int *pipe_fds : all_pipes)
        {
            if (pipe_fds[0] >= 0)
                close(pipe_fds[0]);
            if (pipe_fds[1] >= 0)
                close(pipe_fds[1]);
        }
        smoke_printf("initd shell contract: stdio exec pipe setup failed errno=%d\n", errno);
        return 1;
    }
    constexpr char stdin_marker[] = "initd-exec-fd0-marker";
    constexpr char stderr_marker[] = "initd-exec-fd2-marker";
    if (write(stdin_pipe[1], stdin_marker, sizeof(stdin_marker) - 1) != sizeof(stdin_marker) - 1)
    {
        smoke_log("initd shell contract: stdio exec input setup failed\n");
        return 1;
    }
    close(stdin_pipe[1]);
    stdin_pipe[1] = -1;

    const pid_t stdio_child = fork();
    if (stdio_child == 0)
    {
        if (dup2(stdin_pipe[0], STDIN_FILENO) < 0 || dup2(stdout_pipe[1], STDOUT_FILENO) < 0 ||
            dup2(stderr_pipe[1], STDERR_FILENO) < 0)
            _exit(120);
        close(stdin_pipe[0]);
        close(stdout_pipe[0]);
        close(stdout_pipe[1]);
        close(stderr_pipe[0]);
        close(stderr_pipe[1]);
        char executable[] = "/bin/naos-smoke-suite";
        char mode[] = "--initd-fd-stdio-child";
        char *const child_argv[] = {executable, mode, nullptr};
        execv(executable, child_argv);
        _exit(121);
    }
    close(stdin_pipe[0]);
    stdin_pipe[0] = -1;
    close(stdout_pipe[1]);
    stdout_pipe[1] = -1;
    close(stderr_pipe[1]);
    stderr_pipe[1] = -1;
    if (stdio_child < 0)
    {
        close(stdout_pipe[0]);
        close(stderr_pipe[0]);
        smoke_printf("initd shell contract: stdio exec fork failed errno=%d\n", errno);
        return 1;
    }
    auto read_pipe = [](int fd, char *buffer, size_t capacity) -> ssize_t {
        size_t count = 0;
        while (count + 1 < capacity)
        {
            const ssize_t result = read(fd, buffer + count, capacity - count - 1);
            if (result == 0)
                break;
            if (result < 0)
                return result;
            count += static_cast<size_t>(result);
        }
        buffer[count] = '\0';
        return static_cast<ssize_t>(count);
    };
    char stdout_result[64]{};
    char stderr_result[64]{};
    const ssize_t stdout_size = read_pipe(stdout_pipe[0], stdout_result, sizeof(stdout_result));
    const ssize_t stderr_size = read_pipe(stderr_pipe[0], stderr_result, sizeof(stderr_result));
    close(stdout_pipe[0]);
    close(stderr_pipe[0]);
    int stdio_status = 0;
    const pid_t stdio_waited = waitpid(stdio_child, &stdio_status, 0);
    const bool stdio_exec_ok =
        stdout_size == static_cast<ssize_t>(sizeof(stdin_marker) - 1) && strcmp(stdout_result, stdin_marker) == 0 &&
        stderr_size == static_cast<ssize_t>(sizeof(stderr_marker) - 1) && strcmp(stderr_result, stderr_marker) == 0 &&
        stdio_waited == stdio_child && WIFEXITED(stdio_status) && WEXITSTATUS(stdio_status) == 0;
    if (!stdio_exec_ok)
    {
        smoke_printf("initd shell contract: exec stdio stdout=%s (%d) stderr=%s (%d) status=%d waited=%d\n",
                     stdout_result, static_cast<int>(stdout_size), stderr_result, static_cast<int>(stderr_size),
                     stdio_status, stdio_waited);
        return 1;
    }
    smoke_log("initd shell contract: exec fd 0/1/2 passed\n");

    int nonblocking_pipe[2] = {-1, -1};
    if (pipe2(nonblocking_pipe, O_NONBLOCK) != 0)
    {
        smoke_printf("initd shell contract: pipe2 failed errno=%d\n", errno);
        return 1;
    }
    char pipe_payload[8192];
    for (size_t index = 0; index < sizeof(pipe_payload); ++index)
        pipe_payload[index] = static_cast<char>(index * 17u);
    const ssize_t pipe_written = write(nonblocking_pipe[1], pipe_payload, sizeof(pipe_payload));
    char pipe_received[8192]{};
    const ssize_t pipe_read = read(nonblocking_pipe[0], pipe_received, sizeof(pipe_received));
    char extra_byte = 0;
    errno = 0;
    const ssize_t empty_read = read(nonblocking_pipe[0], &extra_byte, sizeof(extra_byte));
    const bool partial_write_ok = pipe_written == 4096 && pipe_read == pipe_written &&
                                  memcmp(pipe_payload, pipe_received, static_cast<size_t>(pipe_read)) == 0 &&
                                  empty_read == -1 && (errno == EAGAIN || errno == EWOULDBLOCK);
    close(nonblocking_pipe[0]);
    close(nonblocking_pipe[1]);
    if (!partial_write_ok)
    {
        smoke_printf("initd shell contract: nonblocking pipe write=%d read=%d empty=%d errno=%d\n",
                     static_cast<int>(pipe_written), static_cast<int>(pipe_read), static_cast<int>(empty_read), errno);
        return 1;
    }

    int readiness_pipe[2] = {-1, -1};
    if (pipe(readiness_pipe) != 0)
    {
        smoke_printf("initd shell contract: readiness pipe failed errno=%d\n", errno);
        return 1;
    }
    struct delayed_pipe_writer_context
    {
        int fd;
        int result;
    } delayed_writer{readiness_pipe[1], -1};
    auto delayed_pipe_writer = [](void *argument) -> void * {
        auto &context = *static_cast<delayed_pipe_writer_context *>(argument);
        timespec started{};
        timespec now{};
        if (clock_gettime(CLOCK_MONOTONIC, &started) != 0)
            return nullptr;
        do
        {
            if (clock_gettime(CLOCK_MONOTONIC, &now) != 0)
                return nullptr;
        } while ((now.tv_sec - started.tv_sec) * 1000 + (now.tv_nsec - started.tv_nsec) / 1000000 < 250);
        const char byte = 'r';
        context.result = static_cast<int>(write(context.fd, &byte, 1));
        return nullptr;
    };
    pthread_t delayed_thread{};
    if (pthread_create(&delayed_thread, nullptr, delayed_pipe_writer, &delayed_writer) != 0)
    {
        close(readiness_pipe[0]);
        close(readiness_pipe[1]);
        smoke_log("initd shell contract: readiness writer thread failed\n");
        return 1;
    }
    pollfd watched_pipe{readiness_pipe[0], POLLIN, 0};
    timespec poll_started{};
    timespec poll_finished{};
    const bool clock_started = clock_gettime(CLOCK_MONOTONIC, &poll_started) == 0;
    const int poll_result = poll(&watched_pipe, 1, 1500);
    const bool clock_finished = clock_gettime(CLOCK_MONOTONIC, &poll_finished) == 0;
    const auto poll_elapsed_ms = clock_started && clock_finished
                                     ? (poll_finished.tv_sec - poll_started.tv_sec) * 1000 +
                                           (poll_finished.tv_nsec - poll_started.tv_nsec) / 1000000
                                     : 1500;
    const bool writer_joined = pthread_join(delayed_thread, nullptr) == 0;
    char ready_byte = 0;
    const ssize_t readiness_read = read(readiness_pipe[0], &ready_byte, 1);
    close(readiness_pipe[0]);
    close(readiness_pipe[1]);
    if (poll_result != 1 || (watched_pipe.revents & POLLIN) == 0 || poll_elapsed_ms >= 1000 || !writer_joined ||
        delayed_writer.result != 1 || readiness_read != 1 || ready_byte != 'r')
    {
        smoke_printf("initd shell contract: pipe readiness poll=%d revents=%x elapsed=%d writer=%d read=%d\n",
                     poll_result, watched_pipe.revents, static_cast<int>(poll_elapsed_ms), delayed_writer.result,
                     static_cast<int>(readiness_read));
        return 1;
    }

    constexpr int blocked_readers = 5;
    struct blocked_pipe_reader_context
    {
        int fd;
        volatile int *ready_count;
        char value;
        ssize_t result;
    } reader_contexts[blocked_readers]{};
    int blocked_pipes[blocked_readers][2];
    pthread_t reader_threads[blocked_readers]{};
    volatile int readers_ready = 0;
    auto blocked_pipe_reader = [](void *argument) -> void * {
        auto &context = *static_cast<blocked_pipe_reader_context *>(argument);
        __atomic_add_fetch(context.ready_count, 1, __ATOMIC_RELEASE);
        context.result = read(context.fd, &context.value, 1);
        return nullptr;
    };
    int created_readers = 0;
    for (; created_readers < blocked_readers; ++created_readers)
    {
        blocked_pipes[created_readers][0] = -1;
        blocked_pipes[created_readers][1] = -1;
        reader_contexts[created_readers].ready_count = &readers_ready;
        if (pipe(blocked_pipes[created_readers]) != 0)
            break;
        reader_contexts[created_readers].fd = blocked_pipes[created_readers][0];
        if (pthread_create(&reader_threads[created_readers], nullptr, blocked_pipe_reader,
                           &reader_contexts[created_readers]) != 0)
            break;
    }
    if (created_readers != blocked_readers)
    {
        for (int index = 0; index <= created_readers && index < blocked_readers; ++index)
        {
            if (blocked_pipes[index][0] >= 0)
                close(blocked_pipes[index][0]);
            if (blocked_pipes[index][1] >= 0)
                close(blocked_pipes[index][1]);
        }
        for (int index = 0; index < created_readers; ++index)
            (void)pthread_join(reader_threads[index], nullptr);
        smoke_log("initd shell contract: blocking pipe reader setup failed\n");
        return 1;
    }
    timespec readers_started{};
    timespec readers_now{};
    (void)clock_gettime(CLOCK_MONOTONIC, &readers_started);
    while (__atomic_load_n(&readers_ready, __ATOMIC_ACQUIRE) != blocked_readers &&
           clock_gettime(CLOCK_MONOTONIC, &readers_now) == 0 &&
           (readers_now.tv_sec - readers_started.tv_sec) * 1000 +
                   (readers_now.tv_nsec - readers_started.tv_nsec) / 1000000 <
               3000)
    {
    }
    if (__atomic_load_n(&readers_ready, __ATOMIC_ACQUIRE) == blocked_readers)
    {
        (void)clock_gettime(CLOCK_MONOTONIC, &readers_started);
        do
        {
            (void)clock_gettime(CLOCK_MONOTONIC, &readers_now);
        } while ((readers_now.tv_sec - readers_started.tv_sec) * 1000 +
                     (readers_now.tv_nsec - readers_started.tv_nsec) / 1000000 <
                 100);
    }
    bool blocked_writes_ok = true;
    for (int index = 0; index < blocked_readers; ++index)
    {
        const char byte = static_cast<char>('a' + index);
        if (write(blocked_pipes[index][1], &byte, 1) != 1)
        {
            smoke_printf("initd shell contract: blocked pipe write %d failed errno=%d\n", index, errno);
            blocked_writes_ok = false;
        }
    }
    if (!blocked_writes_ok)
    {
        for (int index = 0; index < blocked_readers; ++index)
        {
            close(blocked_pipes[index][1]);
            blocked_pipes[index][1] = -1;
        }
    }
    bool blocked_reads_ok = blocked_writes_ok && __atomic_load_n(&readers_ready, __ATOMIC_ACQUIRE) == blocked_readers;
    for (int index = 0; index < blocked_readers; ++index)
    {
        if (pthread_join(reader_threads[index], nullptr) != 0 || reader_contexts[index].result != 1 ||
            reader_contexts[index].value != static_cast<char>('a' + index))
            blocked_reads_ok = false;
        if (blocked_pipes[index][0] >= 0)
            close(blocked_pipes[index][0]);
        if (blocked_pipes[index][1] >= 0)
            close(blocked_pipes[index][1]);
    }
    if (!blocked_reads_ok)
    {
        smoke_log("initd shell contract: blocking pipe reads starved their writers\n");
        return 1;
    }

    smoke_log("initd shell contract passed\n");
    return 0;
}

int initd_daemon_authority_smoke()
{
    const pid_t forked = fork();
    if (forked == 0)
        _exit(23);
    if (forked > 0)
        (void)waitpid(forked, nullptr, 0);
    if (forked >= 0 || errno != EACCES)
    {
        smoke_log("initd daemon authority: expected fork EACCES\n");
        return 1;
    }

    // Exercise kernel admission with live capabilities. POSIX spawn may fail
    // earlier while resolving the executable or duplicating stdio.
    na_handle_t image = NA_HANDLE_INVALID;
    na_handle_t sender = NA_HANDLE_INVALID;
    na_handle_t receiver = NA_HANDLE_INVALID;
    const auto image_status = _na_memory_create(4096, 0, &image);
    const auto channel_status = _na_channel_create(nullptr, &sender, &receiver);
    if (image_status != NA_STATUS_OK || channel_status != NA_STATUS_OK)
    {
        if (image != NA_HANDLE_INVALID)
            (void)_na_handle_close(image);
        if (sender != NA_HANDLE_INVALID)
            (void)_na_handle_close(sender);
        if (receiver != NA_HANDLE_INVALID)
            (void)_na_handle_close(receiver);
        smoke_log("initd daemon authority: unable to prepare spawn arguments\n");
        return 1;
    }

    const char path[] = "/bin/busybox";
    const char *const argv[] = {"sh", "-c", "exit 23", nullptr};
    na_handle_t child = NA_HANDLE_INVALID;
    na_process_spawn_frame_t spawn{};
    spawn.struct_size = sizeof(spawn);
    spawn.flags = NA_PROCESS_SPAWN_DEFERRED_START;
    spawn.executable = image;
    spawn.bootstrap_endpoint = receiver;
    spawn.path = reinterpret_cast<uint64_t>(path);
    spawn.argv = reinterpret_cast<uint64_t>(argv);
    spawn.envp = reinterpret_cast<uint64_t>(environ);
    spawn.process = reinterpret_cast<uint64_t>(&child);
    const auto spawned = _na_process_spawn(&spawn);
    if (child != NA_HANDLE_INVALID)
        (void)_na_handle_close(child);
    (void)_na_handle_close(sender);
    (void)_na_handle_close(receiver);

    na_process_exec_frame_t exec{};
    exec.struct_size = sizeof(exec);
    exec.executable = image;
    exec.path = spawn.path;
    exec.argv = spawn.argv;
    exec.envp = spawn.envp;
    const auto executed = _na_process_exec(&exec);
    (void)_na_handle_close(image);
    if (spawned != NA_STATUS_ACCESS_DENIED || executed != NA_STATUS_ACCESS_DENIED)
    {
        smoke_printf("initd daemon authority: spawn status=%lld exec status=%lld\n", static_cast<long long>(spawned),
                     static_cast<long long>(executed));
        return 1;
    }
    smoke_log("initd daemon authority passed\n");
    return 0;
}

naoidl::native_transport make_native_transport()
{
    naoidl::native_transport_api api{};
    api.handle_close = [](void *, na_handle_t handle) { return static_cast<na_status_t>(_na_handle_close(handle)); };
    api.handle_get_info = [](void *, na_handle_t handle, na_handle_info_t *info) {
        return static_cast<na_status_t>(_na_handle_get_info(handle, info));
    };
    api.invoke_submit = [](void *, na_handle_t target, const na_submit_frame_t *frame, na_handle_t *invocation) {
        return static_cast<na_status_t>(_na_invoke_submit(target, frame, invocation));
    };
    api.invocation_take_result = [](void *, na_handle_t invocation, na_result_frame_t *frame) {
        return static_cast<na_status_t>(_na_invocation_take_result(invocation, frame));
    };
    return naoidl::native_transport(api);
}

int wait_invocation(na_handle_t invocation)
{
    const auto status = nao::event_loop::wait_invocation(invocation);
    return status == NA_STATUS_OK ? 0 : static_cast<int>(status);
}

int64_t seal_memory_object(na_handle_t object)
{
    namespace memory_object = naos::system::MemoryObject;
    auto transport = make_native_transport();
    memory_object::MemoryObjectClient client(transport.async(), object);
    na_handle_t invocation = NA_HANDLE_INVALID;
    const auto submitted = client.submit_seal({}, nullptr, 0, &invocation, nullptr, 0);
    if (submitted != NA_STATUS_OK)
        return -EIO;
    nao::handle pending(invocation);
    if (wait_invocation(invocation) != 0)
        return -EIO;
    memory_object::seal_response response{};
    na_result_frame_t result{};
    const auto status = client.take_seal(invocation, response, nullptr, 0, nullptr, 0, result);
    return status == NA_STATUS_OK && result.execution_outcome == NA_EXECUTION_NONE ? result.protocol_error : -EIO;
}

int wait_readable(na_handle_t handle, const struct timespec *deadline)
{
    na_handle_t epoll = NA_HANDLE_INVALID;
    auto status = nao::event_loop::create(epoll);
    if (status == NA_STATUS_OK)
    {
        const na_epoll_event_t event{NA_EPOLL_EVENT_READABLE | NA_EPOLL_EVENT_HANGUP, 0};
        status = nao::event_loop::control(epoll, NA_EPOLL_CTL_ADD, handle, &event);
        if (status == NA_STATUS_OK)
        {
            na_epoll_event_t returned{};
            std::uint64_t actual = 0;
            status = nao::event_loop::wait(epoll, &returned, 1, actual, deadline);
        }
        (void)_na_handle_close(epoll);
    }
    return static_cast<int>(status);
}

struct wait_deadline_wakeup_context
{
    na_handle_t endpoint;
};

struct parallel_wait_context
{
    na_handle_t receiver;
    int result;
};

void *send_wait_deadline_wakeup(void *raw_context)
{
    auto *context = static_cast<wait_deadline_wakeup_context *>(raw_context);
    usleep(1'000);
    na_channel_send_frame_t frame{};
    frame.struct_size = sizeof(frame);
    return reinterpret_cast<void *>(static_cast<uintptr_t>(_na_channel_send(context->endpoint, &frame)));
}

void *wait_for_message_with_deadline(void *raw_context)
{
    auto *context = static_cast<parallel_wait_context *>(raw_context);
    context->result = -1;
    for (int attempt = 0; attempt < 8; attempt++)
    {
        struct timespec deadline{};
        if (clock_gettime(CLOCK_MONOTONIC, &deadline) != 0)
        {
            context->result = -2;
            return nullptr;
        }
        deadline.tv_nsec += 100'000'000;
        if (deadline.tv_nsec >= 1'000'000'000)
        {
            deadline.tv_sec++;
            deadline.tv_nsec -= 1'000'000'000;
        }

        const auto wait_status = wait_readable(context->receiver, &deadline);
        if (wait_status == NA_STATUS_OK && _na_channel_discard(context->receiver) == NA_STATUS_OK)
        {
            context->result = 0;
            return nullptr;
        }
        if (wait_status != NA_STATUS_WAIT_TIMED_OUT && wait_status != NA_STATUS_OK)
        {
            context->result = static_cast<int>(wait_status);
            return nullptr;
        }
    }
    return nullptr;
}

bool wait_deadline_smoke()
{
    smoke_log("smoke: wait deadline cancellation stress begin\n");
    na_handle_t receiver = NA_HANDLE_INVALID;
    na_handle_t sender = NA_HANDLE_INVALID;
    if (_na_channel_create(nullptr, &receiver, &sender) != NA_STATUS_OK)
    {
        smoke_log("smoke: wait deadline channel create failed\n");
        return false;
    }

    bool ok = true;
    for (int iteration = 0; iteration < 512 && ok; iteration++)
    {
        wait_deadline_wakeup_context context{sender};
        pthread_t thread{};
        if (pthread_create(&thread, nullptr, send_wait_deadline_wakeup, &context) != 0)
        {
            ok = false;
            break;
        }

        struct timespec deadline{};
        if (clock_gettime(CLOCK_MONOTONIC, &deadline) != 0)
        {
            ok = false;
        }
        else
        {
            deadline.tv_nsec += 50'000'000;
            if (deadline.tv_nsec >= 1'000'000'000)
            {
                deadline.tv_sec++;
                deadline.tv_nsec -= 1'000'000'000;
            }
            const auto wait_status = wait_readable(receiver, &deadline);
            if (wait_status != NA_STATUS_OK)
                ok = false;
            if (ok && _na_channel_discard(receiver) != NA_STATUS_OK)
                ok = false;
        }

        void *thread_result = nullptr;
        if (pthread_join(thread, &thread_result) != 0 ||
            static_cast<na_status_t>(reinterpret_cast<uintptr_t>(thread_result)) != NA_STATUS_OK)
            ok = false;
    }

    constexpr int parallel_waiter_count = 32;
    constexpr int parallel_round_count = 64;
    for (int round = 0; round < parallel_round_count && ok; round++)
    {
        parallel_wait_context contexts[parallel_waiter_count]{};
        pthread_t threads[parallel_waiter_count]{};
        int created = 0;
        for (; created < parallel_waiter_count; created++)
        {
            contexts[created].receiver = receiver;
            if (pthread_create(&threads[created], nullptr, wait_for_message_with_deadline, &contexts[created]) != 0)
            {
                ok = false;
                break;
            }
        }
        usleep(1'000);

        na_channel_send_frame_t frame{};
        frame.struct_size = sizeof(frame);
        for (int sent = 0; sent < created && ok; sent++)
        {
            for (;;)
            {
                const auto send_status = _na_channel_send(sender, &frame);
                if (send_status == NA_STATUS_OK)
                    break;
                if (send_status != NA_STATUS_WOULD_BLOCK)
                {
                    ok = false;
                    break;
                }
                usleep(1'000);
            }
            usleep(1'000);
        }
        for (int joined = 0; joined < created; joined++)
        {
            if (pthread_join(threads[joined], nullptr) != 0 || contexts[joined].result != 0)
                ok = false;
        }
    }

    (void)_na_handle_close(sender);
    (void)_na_handle_close(receiver);
    smoke_log(ok ? "smoke: wait deadline cancellation stress ok\n"
                 : "smoke: wait deadline cancellation stress failed\n");
    return ok;
}

struct futex_smoke_context
{
    volatile int gate = 0;
    volatile int target = 0;
    volatile int entered = 0;
    int result = -1;
};

void *futex_waiter(void *raw_context)
{
    auto *context = static_cast<futex_smoke_context *>(raw_context);
    while (__atomic_load_n(&context->gate, __ATOMIC_ACQUIRE) == 0)
    {
        const na_time_clock_t timeout{0, 50'000'000};
        const int status = _s_futex(const_cast<int *>(&context->gate), 2, 0, &timeout);
        if (status != 0 && status != -EAGAIN && status != -ETIMEDOUT)
        {
            context->result = status;
            return nullptr;
        }
    }

    __atomic_store_n(&context->entered, 1, __ATOMIC_RELEASE);
    const na_time_clock_t timeout{0, 100'000'000};
    context->result = _s_futex(const_cast<int *>(&context->target), 2, 0, &timeout);
    return nullptr;
}

bool futex_smoke()
{
    smoke_log("smoke: futex wake-without-value-change begin\n");
    bool ok = true;
    for (int iteration = 0; iteration < 64 && ok; iteration++)
    {
        futex_smoke_context context{};
        pthread_t waiter{};
        if (pthread_create(&waiter, nullptr, futex_waiter, &context) != 0)
        {
            ok = false;
            break;
        }

        __atomic_store_n(&context.gate, 1, __ATOMIC_RELEASE);
        (void)_s_futex(const_cast<int *>(&context.gate), 1, 1, nullptr);
        for (int attempt = 0; attempt < 32 && __atomic_load_n(&context.entered, __ATOMIC_ACQUIRE) == 0; attempt++)
            usleep(1'000);

        // Keep the value at zero: a successful wake must come from the
        // notification, not from the wait predicate observing a changed word.
        for (int attempt = 0; attempt < 32; attempt++)
        {
            (void)_s_futex(const_cast<int *>(&context.target), 1, 1, nullptr);
            usleep(1'000);
        }
        if (pthread_join(waiter, nullptr) != 0 || context.result != 0)
            ok = false;
    }
    smoke_log(ok ? "smoke: futex wake-without-value-change ok\n" : "smoke: futex wake-without-value-change failed\n");
    return ok;
}

struct smp_futex_group
{
    int generation = 0;
    std::atomic<unsigned> arrived{0};
    std::atomic<bool> failed{false};
};

constexpr unsigned smp_futex_rounds = 64;

void *smp_futex_worker(void *opaque)
{
    auto &group = *static_cast<smp_futex_group *>(opaque);
    for (unsigned round = 0; round < smp_futex_rounds; ++round)
    {
        group.arrived.fetch_add(1, std::memory_order_release);
        while (__atomic_load_n(&group.generation, __ATOMIC_ACQUIRE) == static_cast<int>(round))
        {
            const na_time_clock_t timeout{2, 0};
            const int result = _s_futex(&group.generation, 2, round, &timeout);
            if (result != 0 && result != -EAGAIN)
            {
                smoke_printf("smp-scheduler: futex round=%u result=%d\n", round, result);
                group.failed.store(true, std::memory_order_release);
                return nullptr;
            }
        }
        // Exercise capability admission, channel send/receive, and reclamation
        // concurrently with peer wakeups and scheduler migrations.
        na_handle_t sender = NA_HANDLE_INVALID, receiver = NA_HANDLE_INVALID;
        auto result = _na_channel_create(nullptr, &sender, &receiver);
        if (result == NA_STATUS_OK)
        {
            na_channel_send_frame_t send{};
            send.struct_size = sizeof(send);
            na_channel_receive_frame_t receive{};
            receive.struct_size = sizeof(receive);
            result = _na_channel_send(sender, &send);
            if (result == NA_STATUS_OK)
                result = _na_channel_receive(receiver, &receive);
            (void)_na_handle_close(sender);
            (void)_na_handle_close(receiver);
        }
        if (result != NA_STATUS_OK)
        {
            smoke_printf("smp-scheduler: channel round=%u result=%d\n", round, static_cast<int>(result));
            group.failed.store(true, std::memory_order_release);
            return nullptr;
        }
    }
    return nullptr;
}

int smp_scheduler_smoke()
{
    na_handle_t system = NA_HANDLE_INVALID, buffer = NA_HANDLE_INVALID;
    na_memory_map_frame_t mapping{};
    auto cleanup = [&] {
        if (mapping.address != 0)
        {
            na_memory_unmap_frame_t unmap{};
            unmap.struct_size = sizeof(unmap);
            unmap.address = mapping.address;
            unmap.length = mapping.length;
            (void)_na_memory_unmap(&unmap);
        }
        if (buffer != NA_HANDLE_INVALID)
            (void)_na_handle_close(buffer);
        if (system != NA_HANDLE_INVALID)
            (void)_na_handle_close(system);
    };
    auto fail = [&](const char *reason) {
        smoke_printf("smp-scheduler: FAIL %s\n", reason);
        cleanup();
        return 1;
    };
    na_system_status_t status{};
    status.struct_size = sizeof(status);
    status.version = NA_SYSTEM_STATUS_API_VERSION;
    if (naos_system_status_open(&system) != 0 || naos_system_status_get(system, &status) != 0 ||
        status.cpu_count == 0 || status.cpu_count > 32)
        return fail("CPU topology");
    const uint64_t bytes = std::max<uint64_t>(4096, status.cpu_count * sizeof(na_cpu_status_t));
    if (_na_memory_create(bytes, 0, &buffer) != NA_STATUS_OK)
        return fail("snapshot allocation");
    mapping.struct_size = sizeof(mapping);
    mapping.flags = NA_MEMORY_MAP_READ | NA_MEMORY_MAP_WRITE | NA_MEMORY_MAP_SHARED;
    mapping.length = bytes;
    mapping.object = buffer;
    if (_na_memory_map(&mapping) != NA_STATUS_OK)
        return fail("snapshot mapping");
    auto *records = reinterpret_cast<const na_cpu_status_t *>(mapping.address + mapping.data_offset);
    auto snapshot = [&] {
        na_system_cpu_list_t list{};
        list.struct_size = sizeof(list);
        list.version = NA_SYSTEM_CPU_LIST_API_VERSION;
        return naos_system_status_cpus_get(system, buffer, bytes, &list) == 0 && list.count == status.cpu_count;
    };
    if (!snapshot())
        return fail("initial CPU snapshot");
    uint64_t before[32]{};
    for (unsigned i = 0; i < status.cpu_count; ++i)
        before[i] = records[i].user_time_ns;
    pthread_t workers[64]{};
    const unsigned worker_count = static_cast<unsigned>(status.cpu_count) * 2;
    std::atomic<bool> stop{false};
    unsigned created = 0;
    for (; created < worker_count; ++created)
        if (pthread_create(&workers[created], nullptr, system_metrics_cpu_load_worker, &stop) != 0)
            break;
    usleep(500'000);
    stop.store(true, std::memory_order_release);
    bool joined = true;
    for (unsigned i = 0; i < created; ++i)
        joined &= pthread_join(workers[i], nullptr) == 0;
    if (created != worker_count || !joined || !snapshot())
        return fail("CPU load workers");
    uint64_t migrations = 0;
    for (unsigned i = 0; i < status.cpu_count; ++i)
    {
        const auto &cpu = records[i];
        smoke_printf(
            "smp-scheduler: cpu=%llu user_delta=%llu switches=%llu migrations_in=%llu migrations_out=%llu\n",
            static_cast<unsigned long long>(cpu.cpu_id), static_cast<unsigned long long>(cpu.user_time_ns - before[i]),
            static_cast<unsigned long long>(cpu.context_switches), static_cast<unsigned long long>(cpu.migrations_in),
            static_cast<unsigned long long>(cpu.migrations_out));
        if (cpu.user_time_ns <= before[i] || cpu.context_switches == 0)
            return fail("CPU did not execute user work");
        migrations += cpu.migrations_in;
    }
    for (unsigned batch = 0; batch < 4; ++batch)
    {
        smp_futex_group group;
        created = 0;
        for (; created < worker_count; ++created)
            if (pthread_create(&workers[created], nullptr, smp_futex_worker, &group) != 0)
                break;
        for (unsigned round = 0; round < smp_futex_rounds && !group.failed.load(std::memory_order_acquire); ++round)
        {
            unsigned attempts = 0;
            while (group.arrived.load(std::memory_order_acquire) < created * (round + 1) && attempts++ < 2000 &&
                   !group.failed.load(std::memory_order_acquire))
                usleep(1000);
            if (attempts >= 2000)
            {
                smoke_printf("smp-scheduler: arrival timeout round=%u arrivals=%u expected=%u\n", round,
                             group.arrived.load(), created * (round + 1));
                group.failed.store(true, std::memory_order_release);
                break;
            }
            __atomic_store_n(&group.generation, static_cast<int>(round + 1), __ATOMIC_RELEASE);
            (void)_s_futex(&group.generation, 1, created, nullptr);
        }
        __atomic_store_n(&group.generation, static_cast<int>(smp_futex_rounds), __ATOMIC_RELEASE);
        (void)_s_futex(&group.generation, 1, created, nullptr);
        joined = true;
        for (unsigned i = 0; i < created; ++i)
            joined &= pthread_join(workers[i], nullptr) == 0;
        if (created != worker_count || !joined || group.failed.load(std::memory_order_acquire))
        {
            smoke_printf("smp-scheduler: batch=%u created=%u joined=%d arrivals=%u\n", batch, created, joined,
                         group.arrived.load());
            return fail("concurrent futex/IPC/thread lifecycle");
        }
    }
    for (unsigned batch = 0; batch < 4; ++batch)
    {
        pid_t children[8]{};
        unsigned count = 0;
        for (; count < 8; ++count)
        {
            const auto pid = fork();
            if (pid == 0)
            {
                char program[] = "/bin/busybox";
                char command[] = "true";
                char *args[] = {program, command, nullptr};
                execv(program, args);
                smoke_printf("smp-scheduler: exec failed errno=%d\n", errno);
                _exit(127);
            }
            if (pid < 0)
            {
                smoke_printf("smp-scheduler: fork batch=%u child=%u errno=%d\n", batch, count, errno);
                break;
            }
            children[count] = pid;
        }
        bool passed = count == 8;
        for (unsigned i = 0; i < count; ++i)
        {
            int child_status = 0;
            const auto waited = waitpid(children[i], &child_status, 0);
            if (waited != children[i] || !WIFEXITED(child_status) || WEXITSTATUS(child_status) != 0)
            {
                smoke_printf("smp-scheduler: wait child=%d waited=%d status=%d errno=%d\n", children[i], waited,
                             child_status, errno);
                passed = false;
            }
        }
        if (!passed)
            return fail("concurrent fork/exec/exit");
    }
    if (!snapshot())
        return fail("final CPU snapshot");
    migrations = 0;
    for (unsigned i = 0; i < status.cpu_count; ++i)
        migrations += records[i].migrations_in;
    if (status.cpu_count > 1 && migrations == 0)
        return fail("automatic migration did not occur");
    // Every softirq daemon must retain its creation CPU, including after
    // automatic migrations under load. Query the production observation API.
    bool found_softirq = false;
    uint64_t pinned_mask = 0;
    uint64_t cursor = 0;
    do
    {
        na_system_process_list_t list{};
        list.struct_size = sizeof(list);
        list.version = NA_SYSTEM_PROCESS_LIST_API_VERSION;
        list.after_pid = cursor;
        if (naos_system_status_list_processes(system, &list) != 0)
            return fail("process snapshot");
        for (uint32_t i = 0; i < list.count; ++i)
        {
            na_process_status_t process{};
            process.struct_size = sizeof(process);
            process.version = NA_PROCESS_STATUS_API_VERSION;
            auto *names = reinterpret_cast<void *>(mapping.address + mapping.data_offset);
            if (naos_process_status_get(list.entries[i].handle, &process, buffer, names, bytes) != 0 || !process.name ||
                strcmp(process.name, "softirqd") != 0)
                continue;
            found_softirq = true;
            na_process_thread_list_t threads{};
            threads.struct_size = sizeof(threads);
            threads.version = NA_PROCESS_THREAD_LIST_API_VERSION;
            if (naos_process_thread_list_get(list.entries[i].handle, buffer, names, bytes, &threads) != 0 ||
                threads.count != status.cpu_count)
                break;
            for (uint32_t j = 0; j < threads.count; ++j)
            {
                const auto &thread = threads.entries[j];
                if (thread.cpu_id >= status.cpu_count || thread.cpu_affinity_mask != (1ull << thread.cpu_id) ||
                    thread.migrations_in != 0 || thread.migrations_out != 0)
                    break;
                pinned_mask |= 1ull << thread.cpu_id;
            }
            break;
        }
        cursor = list.next_after_pid;
        naos_system_process_list_close(&list);
    } while (!found_softirq && cursor != 0);
    if (!found_softirq || pinned_mask != ((1ull << status.cpu_count) - 1))
        return fail("per-CPU softirqd affinity");

    // Exercise 2 MiB anonymous big-page mapping, fork COW splitting, and unmap.
    {
        constexpr uint64_t large_page_size = 2 * 1024 * 1024;
        na_memory_map_frame_t large_map{};
        large_map.struct_size = sizeof(large_map);
        large_map.object = NA_HANDLE_INVALID;
        large_map.hint = large_page_size;
        large_map.length = large_page_size;
        large_map.flags = NA_MEMORY_MAP_READ | NA_MEMORY_MAP_WRITE;
        if (_na_memory_map(&large_map) != NA_STATUS_OK || (large_map.address & (large_page_size - 1)) != 0)
            return fail("2MiB anonymous mapping");
        auto *base = reinterpret_cast<volatile uint64_t *>(large_map.address);
        constexpr uint64_t offsets[] = {0, 4096 / sizeof(uint64_t), (large_page_size / 2) / sizeof(uint64_t),
                                        (large_page_size - 4096) / sizeof(uint64_t)};
        for (size_t i = 0; i < sizeof(offsets) / sizeof(offsets[0]); ++i)
            base[offsets[i]] = 0x5a5a0000ull + i;

        const pid_t child = fork();
        if (child < 0)
        {
            na_memory_unmap_frame_t unmap{};
            unmap.struct_size = sizeof(unmap);
            unmap.address = large_map.address;
            unmap.length = large_map.length;
            (void)_na_memory_unmap(&unmap);
            return fail("2MiB COW fork");
        }
        if (child == 0)
        {
            for (size_t i = 0; i < sizeof(offsets) / sizeof(offsets[0]); ++i)
            {
                if (base[offsets[i]] != 0x5a5a0000ull + i)
                    _exit(2);
                base[offsets[i]] = 0xa5a50000ull + i;
            }
            for (size_t i = 0; i < sizeof(offsets) / sizeof(offsets[0]); ++i)
            {
                if (base[offsets[i]] != 0xa5a50000ull + i)
                    _exit(3);
            }
            _exit(0);
        }
        int child_status = 0;
        const pid_t waited = waitpid(child, &child_status, 0);
        bool cow_ok = waited == child && WIFEXITED(child_status) && WEXITSTATUS(child_status) == 0;
        if (cow_ok)
        {
            for (size_t i = 0; i < sizeof(offsets) / sizeof(offsets[0]); ++i)
            {
                if (base[offsets[i]] != 0x5a5a0000ull + i)
                    cow_ok = false;
                base[offsets[i]] = 0xc3c30000ull + i;
                if (base[offsets[i]] != 0xc3c30000ull + i)
                    cow_ok = false;
            }
        }
        na_memory_unmap_frame_t unmap{};
        unmap.struct_size = sizeof(unmap);
        unmap.address = large_map.address;
        unmap.length = large_map.length;
        const auto unmap_status = _na_memory_unmap(&unmap);
        if (!cow_ok || unmap_status != NA_STATUS_OK)
            return fail("2MiB big-page COW");
    }

    na_system_status_t after{};
    after.struct_size = sizeof(after);
    after.version = NA_SYSTEM_STATUS_API_VERSION;
    if (naos_system_status_get(system, &after) != 0 || after.tlb_shootdowns <= status.tlb_shootdowns ||
        after.tlb_shootdown_cpus < status.tlb_shootdown_cpus || after.cow_faults <= status.cow_faults)
        return fail("VM counters");
    const auto shootdowns = after.tlb_shootdowns - status.tlb_shootdowns;
    const auto remote_cpus = after.tlb_shootdown_cpus - status.tlb_shootdown_cpus;
    if (status.cpu_count > 1 && remote_cpus >= shootdowns * (status.cpu_count - 1))
        return fail("TLB shootdowns reached every remote CPU");
    uint64_t cached_slots = 0;
    for (uint64_t i = 0; i < after.slab_cache_count; ++i)
    {
        const auto &cache = after.slab_caches[i];
        if (cache.active_objects > cache.total_objects || cache.per_cpu_cache_objects > cache.total_objects)
            return fail("slab accounting");
        cached_slots += cache.per_cpu_cache_objects;
    }
    smoke_printf("smp-scheduler: softirqd_mask=%llx tlb_shootdowns=%llu remote_cpus=%llu cached_slots=%llu\n",
                 static_cast<unsigned long long>(pinned_mask), static_cast<unsigned long long>(shootdowns),
                 static_cast<unsigned long long>(remote_cpus), static_cast<unsigned long long>(cached_slots));
    smoke_printf("smp-scheduler: PASS cpus=%llu workers=%u migrations=%llu\n",
                 static_cast<unsigned long long>(status.cpu_count), worker_count,
                 static_cast<unsigned long long>(migrations));
    cleanup();
    return 0;
}

struct exec_sibling_context
{
    volatile int stop = 0;
};

void *exec_sibling(void *raw_context)
{
    auto *context = static_cast<exec_sibling_context *>(raw_context);
    while (__atomic_load_n(&context->stop, __ATOMIC_ACQUIRE) == 0)
        usleep(1'000);
    return nullptr;
}

bool exec_rejects_multithread_smoke()
{
    smoke_log("smoke: multithread exec rejection begin\n");
    na_handle_t image = NA_HANDLE_INVALID;
    if (_na_memory_create(128, 0, &image) != NA_STATUS_OK)
    {
        smoke_log("smoke: multithread exec memory create failed\n");
        return false;
    }

    na_memory_map_frame_t map{};
    map.struct_size = sizeof(map);
    map.flags = NA_MEMORY_MAP_READ | NA_MEMORY_MAP_WRITE;
    map.object = image;
    map.length = 128;
    if (_na_memory_map(&map) != NA_STATUS_OK || map.address == 0)
    {
        (void)_na_handle_close(image);
        smoke_log("smoke: multithread exec memory map failed\n");
        return false;
    }

    auto *header = reinterpret_cast<unsigned char *>(map.address);
    memset(header, 0, 128);
    header[0] = 0x7f;
    header[1] = 'E';
    header[2] = 'L';
    header[3] = 'F';
    header[4] = 2;
    header[5] = 1;
    header[6] = 1;
    const uint16_t type = 2;
    const uint16_t machine = 0x3e;
    const uint32_t version = 1;
    const uint16_t ehsize = 64;
    const uint16_t phentsize = 56;
    const uint16_t shentsize = 64;
    memcpy(header + 16, &type, sizeof(type));
    memcpy(header + 18, &machine, sizeof(machine));
    memcpy(header + 20, &version, sizeof(version));
    memcpy(header + 52, &ehsize, sizeof(ehsize));
    memcpy(header + 54, &phentsize, sizeof(phentsize));
    memcpy(header + 58, &shentsize, sizeof(shentsize));

    na_memory_unmap_frame_t unmap{};
    unmap.struct_size = sizeof(unmap);
    unmap.address = map.address;
    unmap.length = map.length;
    (void)_na_memory_unmap(&unmap);

    exec_sibling_context context{};
    pthread_t sibling{};
    if (pthread_create(&sibling, nullptr, exec_sibling, &context) != 0)
    {
        (void)_na_handle_close(image);
        smoke_log("smoke: multithread exec sibling create failed\n");
        return false;
    }

    char path[] = "/bin/busybox";
    char *argv[] = {path, nullptr};
    char *envp[] = {nullptr};
    na_process_exec_frame_t frame{};
    frame.struct_size = sizeof(frame);
    frame.executable = image;
    frame.path = reinterpret_cast<uint64_t>(path);
    frame.argv = reinterpret_cast<uint64_t>(argv);
    frame.envp = reinterpret_cast<uint64_t>(envp);
    const na_status_t status = _na_process_exec(&frame);

    __atomic_store_n(&context.stop, 1, __ATOMIC_RELEASE);
    const bool joined = pthread_join(sibling, nullptr) == 0;
    na_handle_info_t info{};
    info.struct_size = sizeof(info);
    const bool handle_preserved = _na_handle_get_info(image, &info) == NA_STATUS_OK;
    (void)_na_handle_close(image);
    const bool ok = status == NA_STATUS_IO_ERROR && joined && handle_preserved;
    smoke_printf("smoke: multithread exec status=%d handle_preserved=%d\n", static_cast<int>(status),
                 handle_preserved ? 1 : 0);
    smoke_log(ok ? "smoke: multithread exec rejection ok\n" : "smoke: multithread exec rejection failed\n");
    return ok;
}

void ttyd_smoke()
{
    smoke_log("smoke: connecting existing terminal manager\n");

    na_handle_t manager = NA_HANDLE_INVALID;
    int error = naos_service_connect_versioned("naos://system/terminal", &naos::system::TerminalManager::protocol_uuid,
                                               NA_PROTOCOL_RIGHT_INVOKE, naos::system::TerminalManager::revision,
                                               naos::system::TerminalManager::features, &manager);
    if (error != 0)
    {
        smoke_printf("smoke: connect terminal manager failed %d\n", error);
        smoke_log("smoke: connect terminal manager failed\n");
        return;
    }
    smoke_log("smoke: connected terminal manager\n");

    auto transport = make_native_transport();
    auto client = naos::system::TerminalManager::TerminalManagerClient(transport.async(), manager);
    std::uint8_t wire[NA_CHANNEL_MAX_MESSAGE_BYTES]{};
    naos::system::TerminalManager::create_pty_request request{};
    request.locked = 0;
    request.mode = 1 | 2;
    na_handle_t invocation = NA_HANDLE_INVALID;
    auto status = client.submit_create_pty(request, nullptr, 0, &invocation, wire, sizeof(wire));
    if (status != NA_STATUS_OK)
    {
        smoke_printf("smoke: create_pty submit failed %d\n", static_cast<int>(status));
        smoke_log("smoke: create_pty submit failed\n");
        (void)naos_handle_close(manager);
        return;
    }
    smoke_log("smoke: create_pty submitted\n");
    if (wait_invocation(invocation) != 0)
    {
        smoke_printf("smoke: create_pty wait failed\n");
        smoke_log("smoke: create_pty wait failed\n");
        (void)naos_handle_close(invocation);
        (void)naos_handle_close(manager);
        return;
    }
    smoke_log("smoke: create_pty completed\n");
    naos::system::TerminalManager::create_pty_response response{};
    na_handle_t resources[NA_CHANNEL_MAX_RESOURCES]{};
    na_result_frame_t result{};
    status =
        client.take_create_pty(invocation, response, wire, sizeof(wire), resources, NA_CHANNEL_MAX_RESOURCES, result);
    (void)naos_handle_close(invocation);
    if (status == NA_STATUS_OK && result.execution_outcome == NA_EXECUTION_NONE && result.protocol_error == 0 &&
        result.actual_resources == 2)
    {
        smoke_printf("smoke: ttyd create_pty ok number=%llu\n", static_cast<unsigned long long>(response.number));
        smoke_log("smoke: ttyd create_pty ok\n");

        const na_handle_t master_handle = resources[response.master.value];
        if (response.job_control.value < result.actual_resources)
            (void)naos_handle_close(resources[response.job_control.value]);
        auto master_client = naos::system::TerminalMaster::TerminalMasterClient(transport.async(), master_handle);

        naos::system::TerminalManager::open_pty_slave_request open_request{};
        open_request.locator = response.slave_locator;
        open_request.mode = 1 | 2;
        na_handle_t open_invocation = NA_HANDLE_INVALID;
        status = client.submit_open_pty_slave(open_request, nullptr, 0, &open_invocation, wire, sizeof(wire));
        if (status != NA_STATUS_OK || wait_invocation(open_invocation) != 0)
        {
            smoke_log("smoke: open_pty_slave failed\n");
            (void)naos_handle_close(master_handle);
            (void)naos_handle_close(manager);
            return;
        }
        naos::system::TerminalManager::open_pty_slave_response open_response{};
        na_handle_t slave_resources[NA_CHANNEL_MAX_RESOURCES]{};
        na_result_frame_t open_result{};
        status = client.take_open_pty_slave(open_invocation, open_response, wire, sizeof(wire), slave_resources,
                                            NA_CHANNEL_MAX_RESOURCES, open_result);
        (void)naos_handle_close(open_invocation);
        if (status != NA_STATUS_OK || open_result.actual_resources != 2)
        {
            smoke_log("smoke: open_pty_slave take failed\n");
            (void)naos_handle_close(master_handle);
            (void)naos_handle_close(manager);
            return;
        }
        const na_handle_t slave_handle = slave_resources[open_response.slave.value];
        if (open_response.job_control.value < open_result.actual_resources)
            (void)naos_handle_close(slave_resources[open_response.job_control.value]);
        auto slave_client = naos::system::TerminalSlave::TerminalSlaveClient(transport.async(), slave_handle);
        smoke_log("smoke: pty master/slave opened\n");

        // Terminal payloads travel in a caller-owned MemoryObject region now.
        // One reusable region per transfer direction serves every read and
        // write below; it is mapped shared so the service observes the
        // client's stores and the client observes the service's.
        constexpr std::uint64_t kBulkRegionAllocationBytes = 4096;
        auto create_region = [&](na_handle_t &object, std::uint8_t *&address) {
            if (_na_memory_create(kBulkRegionAllocationBytes, 0, &object) != NA_STATUS_OK)
                return false;
            na_memory_map_frame_t mapping{};
            mapping.struct_size = sizeof(mapping);
            mapping.flags = NA_MEMORY_MAP_READ | NA_MEMORY_MAP_WRITE | NA_MEMORY_MAP_SHARED;
            mapping.object = object;
            mapping.length = kBulkRegionAllocationBytes;
            if (_na_memory_map(&mapping) != NA_STATUS_OK || mapping.address == 0)
            {
                (void)_na_handle_close(object);
                object = NA_HANDLE_INVALID;
                return false;
            }
            address = reinterpret_cast<std::uint8_t *>(static_cast<uintptr_t>(mapping.address));
            return true;
        };
        na_handle_t write_object = NA_HANDLE_INVALID;
        na_handle_t read_object = NA_HANDLE_INVALID;
        std::uint8_t *write_bytes = nullptr;
        std::uint8_t *read_bytes = nullptr;
        auto release_regions = [&]() {
            na_memory_unmap_frame_t unmap{};
            unmap.struct_size = sizeof(unmap);
            unmap.length = kBulkRegionAllocationBytes;
            if (write_bytes != nullptr)
            {
                unmap.address = reinterpret_cast<std::uint64_t>(write_bytes);
                (void)_na_memory_unmap(&unmap);
            }
            if (read_bytes != nullptr)
            {
                unmap.address = reinterpret_cast<std::uint64_t>(read_bytes);
                (void)_na_memory_unmap(&unmap);
            }
            (void)naos_handle_close(write_object);
            (void)naos_handle_close(read_object);
        };
        if (!create_region(write_object, write_bytes) || !create_region(read_object, read_bytes))
        {
            smoke_log("smoke: pty bulk region create failed\n");
            // release_regions tolerates the unmapped/never-created half, so it
            // also cleans up a failure between the two create_region calls.
            release_regions();
            (void)naos_handle_close(master_handle);
            (void)naos_handle_close(slave_handle);
            (void)naos_handle_close(manager);
            return;
        }
        na_resource_disposition_t write_resource{};
        write_resource.handle = write_object;
        write_resource.operation = NA_RESOURCE_DUPLICATE;
        write_resource.scope = NA_SCOPE_MEMORY_OBJECT;
        na_resource_disposition_t read_resource{};
        read_resource.handle = read_object;
        read_resource.operation = NA_RESOURCE_DUPLICATE;
        read_resource.scope = NA_SCOPE_MEMORY_OBJECT;

        const std::uint8_t hello[] = {'h', 'e', 'l', 'l', 'o', '\n'};
        memcpy(write_bytes, hello, sizeof(hello));
        naos::system::TerminalMaster::write_request master_write{};
        master_write.size = sizeof(hello);
        master_write.flags = 0;
        master_write.buffer.value = 0;
        na_handle_t write_invocation = NA_HANDLE_INVALID;
        status = master_client.submit_write(master_write, &write_resource, 1, &write_invocation, wire, sizeof(wire));
        if (status == NA_STATUS_OK)
            status = wait_invocation(write_invocation) == 0 ? NA_STATUS_OK : NA_STATUS_PEER_CLOSED;
        if (status == NA_STATUS_OK)
        {
            naos::system::TerminalMaster::write_response write_response{};
            na_result_frame_t write_result{};
            status = master_client.take_write(write_invocation, write_response, wire, sizeof(wire), nullptr, 0,
                                              write_result);
        }
        (void)naos_handle_close(write_invocation);
        if (status != NA_STATUS_OK)
        {
            smoke_log("smoke: master write failed\n");
            release_regions();
            (void)naos_handle_close(master_handle);
            (void)naos_handle_close(slave_handle);
            (void)naos_handle_close(manager);
            return;
        }

        naos::system::TerminalSlave::read_request slave_read{};
        slave_read.size = sizeof(hello);
        slave_read.flags = 0;
        slave_read.buffer.value = 0;
        na_handle_t read_invocation = NA_HANDLE_INVALID;
        status = slave_client.submit_read(slave_read, &read_resource, 1, &read_invocation, wire, sizeof(wire));
        if (status == NA_STATUS_OK)
            status = wait_invocation(read_invocation) == 0 ? NA_STATUS_OK : NA_STATUS_PEER_CLOSED;
        std::uint8_t slave_data[64]{};
        std::size_t slave_data_size = 0;
        if (status == NA_STATUS_OK)
        {
            naos::system::TerminalSlave::read_response read_response{};
            na_result_frame_t read_result{};
            status =
                slave_client.take_read(read_invocation, read_response, wire, sizeof(wire), nullptr, 0, read_result);
            if (status == NA_STATUS_OK && read_response.count <= sizeof(slave_data))
            {
                memcpy(slave_data, read_bytes, read_response.count);
                slave_data_size = read_response.count;
            }
        }
        (void)naos_handle_close(read_invocation);
        if (status == NA_STATUS_OK && slave_data_size == sizeof(hello) && memcmp(slave_data, hello, sizeof(hello)) == 0)
        {
            smoke_log("smoke: pty master->slave data ok\n");
        }
        else
        {
            smoke_log("smoke: pty master->slave data mismatch\n");
        }

        const std::uint8_t output[] = {'o', 'k'};
        memcpy(write_bytes, output, sizeof(output));
        naos::system::TerminalSlave::write_request slave_write{};
        slave_write.size = sizeof(output);
        slave_write.flags = 0;
        slave_write.buffer.value = 0;
        na_handle_t slave_write_invocation = NA_HANDLE_INVALID;
        status =
            slave_client.submit_write(slave_write, &write_resource, 1, &slave_write_invocation, wire, sizeof(wire));
        if (status == NA_STATUS_OK)
            status = wait_invocation(slave_write_invocation) == 0 ? NA_STATUS_OK : NA_STATUS_PEER_CLOSED;
        (void)naos_handle_close(slave_write_invocation);

        naos::system::TerminalMaster::read_request master_read{};
        master_read.size = sizeof(output);
        master_read.flags = 0;
        master_read.buffer.value = 0;
        na_handle_t master_read_invocation = NA_HANDLE_INVALID;
        status = master_client.submit_read(master_read, &read_resource, 1, &master_read_invocation, wire, sizeof(wire));
        if (status == NA_STATUS_OK)
            status = wait_invocation(master_read_invocation) == 0 ? NA_STATUS_OK : NA_STATUS_PEER_CLOSED;
        std::uint8_t master_data[64]{};
        std::size_t master_data_size = 0;
        if (status == NA_STATUS_OK)
        {
            naos::system::TerminalMaster::read_response read_response{};
            na_result_frame_t read_result{};
            status = master_client.take_read(master_read_invocation, read_response, wire, sizeof(wire), nullptr, 0,
                                             read_result);
            if (status == NA_STATUS_OK && read_response.count <= sizeof(master_data))
            {
                memcpy(master_data, read_bytes, read_response.count);
                master_data_size = read_response.count;
            }
        }
        (void)naos_handle_close(master_read_invocation);
        if (status == NA_STATUS_OK && master_data_size == sizeof(output) &&
            memcmp(master_data, output, sizeof(output)) == 0)
        {
            smoke_log("smoke: pty slave->master data ok\n");
        }
        else
        {
            smoke_log("smoke: pty slave->master data mismatch\n");
        }

        release_regions();
        (void)naos_handle_close(master_handle);
        (void)naos_handle_close(slave_handle);
    }
    else
    {
        smoke_printf("smoke: ttyd create_pty failed status=%d outcome=%d reason=%d res=%llu error=%lld\n",
                     static_cast<int>(status), static_cast<int>(result.execution_outcome),
                     static_cast<int>(result.outcome_reason), static_cast<unsigned long long>(result.actual_resources),
                     static_cast<long long>(result.protocol_error));
        char message[160]{};
        snprintf(message, sizeof(message),
                 "smoke: create_pty status=%d outcome=%d reason=%d res=%llu error=%lld bytes=%llu number=%llu\n",
                 static_cast<int>(status), static_cast<int>(result.execution_outcome),
                 static_cast<int>(result.outcome_reason), static_cast<unsigned long long>(result.actual_resources),
                 static_cast<long long>(result.protocol_error), static_cast<unsigned long long>(result.actual_bytes),
                 static_cast<unsigned long long>(response.number));
        smoke_log(message);
    }
    smoke_log("smoke: ttyd smoke done\n");
    (void)naos_handle_close(manager);
}

void malformed_message_smoke()
{
    smoke_log("smoke: malformed message smoke begin\n");
    na_handle_t manager = NA_HANDLE_INVALID;
    if (naos_service_connect_versioned("naos://system/terminal", &naos::system::TerminalManager::protocol_uuid,
                                       NA_PROTOCOL_RIGHT_INVOKE, naos::system::TerminalManager::revision,
                                       naos::system::TerminalManager::features, &manager) != 0)
    {
        smoke_log("smoke: malformed smoke connect failed\n");
        return;
    }
    std::uint8_t garbage[8] = {1, 2, 3, 4, 5, 6, 7, 8};
    na_submit_frame_t frame{};
    frame.struct_size = sizeof(frame);
    frame.method_id = NA_METHOD_TERMINAL_MANAGER_CREATE_PTY;
    frame.request = reinterpret_cast<std::uint64_t>(garbage);
    frame.request_bytes = 3;
    na_handle_t invocation = NA_HANDLE_INVALID;
    const auto status = _na_invoke_submit(manager, &frame, &invocation);
    if (status == NA_STATUS_OK && wait_invocation(invocation) == 0)
    {
        na_result_frame_t result{};
        (void)_na_invocation_take_result(invocation, &result);
        (void)naos_handle_close(invocation);
    }
    (void)naos_handle_close(manager);

    const int probe = open("/dev/ptmx", O_RDWR);
    if (probe >= 0)
    {
        close(probe);
        smoke_log("smoke: malformed message isolation ok\n");
    }
    else
    {
        smoke_log("smoke: malformed message isolation failed\n");
    }
}

void tty_fuzz_smoke()
{
    smoke_log("smoke: tty fuzz smoke begin\n");
    const int master = open("/dev/ptmx", O_RDWR);
    if (master < 0)
    {
        smoke_log("smoke: fuzz ptmx failed\n");
        return;
    }
    int number = -1;
    int unlock = 0;
    if (ioctl(master, TIOCGPTN, &number) != 0 || grantpt(master) != 0 || ioctl(master, TIOCSPTLCK, &unlock) != 0)
    {
        close(master);
        return;
    }
    char path[32]{};
    snprintf(path, sizeof(path), "/dev/pts/%d", number);
    const int slave = open(path, O_RDWR);
    if (slave < 0)
    {
        close(master);
        return;
    }
    struct termios raw{};
    if (ioctl(master, TCGETS, &raw) == 0)
    {
        raw.c_iflag = 0;
        raw.c_oflag = 0;
        raw.c_cflag = CS8 | CREAD;
        raw.c_lflag = 0;
        (void)ioctl(master, TCSETS, &raw);
    }
    (void)fcntl(slave, F_SETFL, O_NONBLOCK);

    std::uint32_t seed = 0x12345678;
    bool ok = true;
    std::uint8_t chunk[64]{};
    for (int round = 0; round < 64 && ok; round++)
    {
        for (int i = 0; i < 64; i++)
        {
            seed = seed * 1664525u + 1013904223u;
            chunk[i] = static_cast<std::uint8_t>(seed >> 24);
        }
        const ssize_t written = write(master, chunk, sizeof(chunk));
        if (written != static_cast<ssize_t>(sizeof(chunk)))
            ok = false;
    }
    for (int i = 0; i < 64; i++)
    {
        std::uint8_t drain[128]{};
        const ssize_t n = read(slave, drain, sizeof(drain));
        if (n < 0 && errno == EAGAIN)
            break;
        if (n < 0)
        {
            ok = false;
            break;
        }
    }
    close(slave);
    close(master);
    smoke_log(ok ? "smoke: tty fuzz smoke ok\n" : "smoke: tty fuzz smoke failed\n");
}

void framebuffer_lifetime_smoke()
{
    smoke_log("smoke: framebuffer lifetime smoke begin\n");
    const int fd = open("/dev/fb0", O_RDWR | O_EXCL);
    if (fd < 0)
    {
        smoke_log("smoke: fb0 open failed\n");
        return;
    }
    fb_fix_screeninfo fix{};
    fb_var_screeninfo var{};
    if (ioctl(fd, FBIOGET_FSCREENINFO, &fix) != 0 || ioctl(fd, FBIOGET_VSCREENINFO, &var) != 0)
    {
        close(fd);
        return;
    }
    const std::size_t visible_frame_bytes = static_cast<std::size_t>(fix.line_length) * var.yres;
    if (fix.smem_len < visible_frame_bytes)
    {
        close(fd);
        smoke_log("smoke: fb0 memory is smaller than visible frame\n");
        return;
    }
    const std::size_t mapped_bytes = fix.smem_len;
    void *mapping = mmap(nullptr, mapped_bytes, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    if (mapping == MAP_FAILED)
    {
        close(fd);
        smoke_log("smoke: fb0 mmap failed\n");
        return;
    }
    close(fd);

    bool busy_before_unmap = false;
    const int second = open("/dev/fb0", O_RDWR | O_EXCL);
    if (second < 0)
    {
        busy_before_unmap = true;
    }
    else
    {
        close(second);
    }
    (void)munmap(mapping, mapped_bytes);

    const int third = open("/dev/fb0", O_RDWR | O_EXCL);
    const bool free_after_unmap = third >= 0;
    if (third >= 0)
        close(third);

    if (busy_before_unmap && free_after_unmap)
        smoke_log("smoke: framebuffer lifetime ok\n");
    else
        smoke_log("smoke: framebuffer lifetime failed\n");
}

// W1 acceptance: a NA_MEMORY_MAP_SHARED mapping is backed by the object's own
// page frames rather than a private per-process page.  Two independent shared
// mappings of one object range must therefore alias the same physical pages:
// a write through either is visible through the other with no unmap and no
// remap, and it reaches the object itself.
int mobj_share_smoke()
{
    constexpr uint64_t kPageBytes = 4096;
    constexpr uint64_t kObjectBytes = kPageBytes * 2;
    constexpr uint32_t kSharedRw = NA_MEMORY_MAP_READ | NA_MEMORY_MAP_WRITE | NA_MEMORY_MAP_SHARED;
    constexpr uint32_t kPrivateRw = NA_MEMORY_MAP_READ | NA_MEMORY_MAP_WRITE;

    auto map_region = [](na_handle_t object, uint64_t offset, uint64_t length, uint32_t flags, uint64_t &address,
                         uint64_t *data_offset = nullptr) {
        na_memory_map_frame_t frame{};
        frame.struct_size = sizeof(frame);
        frame.flags = flags;
        frame.object = object;
        frame.offset = offset;
        frame.length = length;
        if (_na_memory_map(&frame) != NA_STATUS_OK || frame.address == 0)
            return false;
        address = frame.address;
        if (data_offset != nullptr)
            *data_offset = frame.data_offset;
        return true;
    };
    auto unmap_region = [](uint64_t address, uint64_t length) {
        na_memory_unmap_frame_t frame{};
        frame.struct_size = sizeof(frame);
        frame.address = address;
        frame.length = length;
        return _na_memory_unmap(&frame) == NA_STATUS_OK;
    };
    auto write_byte = [](uint64_t address, uint64_t index, unsigned char value) {
        reinterpret_cast<volatile unsigned char *>(static_cast<uintptr_t>(address))[index] = value;
    };
    auto read_byte = [](uint64_t address, uint64_t index) {
        return reinterpret_cast<volatile unsigned char *>(static_cast<uintptr_t>(address))[index];
    };

    na_handle_t object = NA_HANDLE_INVALID;
    if (_na_memory_create(kObjectBytes, 0, &object) != NA_STATUS_OK)
    {
        smoke_log("mobj-share: create failed\n");
        return 1;
    }

    // A1: two mappings of the same range alias one frame.
    uint64_t first = 0;
    uint64_t second = 0;
    if (!map_region(object, 0, kPageBytes, kSharedRw, first) || !map_region(object, 0, kPageBytes, kSharedRw, second) ||
        first == second)
    {
        smoke_log("mobj-share: shared map failed\n");
        (void)_na_handle_close(object);
        return 1;
    }
    write_byte(first, 0, 0x5a);
    write_byte(first, kPageBytes - 1, 0x3c);
    const bool aliased = read_byte(second, 0) == 0x5a && read_byte(second, kPageBytes - 1) == 0x3c;

    // A7: a subspan is a bounded capability over the same storage identity.
    // Its byte range is deliberately unaligned so the kernel must keep the
    // page edges private and only copy the logical bytes back on unmap.
    bool view_ok = false;
    bool view_info_ok = false;
    bool view_mapped = false;
    bool view_rejected_tail = false;
    bool view_edge_private = false;
    bool view_wrote_back = false;
    bool view_nested_rejected = false;
    bool info_short_size_rejected = false;
    bool info_extended_size_rejected = false;
    na_handle_t view_source = NA_HANDLE_INVALID;
    na_handle_t view = NA_HANDLE_INVALID;
    if (_na_handle_duplicate(object, 0, &view_source) == NA_STATUS_OK)
    {
        na_handle_restriction_t restriction{};
        restriction.struct_size = sizeof(restriction);
        restriction.flags = NA_RESTRICTION_RANGE;
        restriction.view_offset = 3;
        restriction.view_length = 17;
        if (_na_handle_restrict(view_source, &restriction, &view) == NA_STATUS_OK)
        {
            na_handle_info_t object_info{};
            na_handle_info_t view_info{};
            object_info.struct_size = sizeof(object_info);
            view_info.struct_size = sizeof(view_info);
            view_info_ok = _na_handle_get_info(object, &object_info) == NA_STATUS_OK &&
                           _na_handle_get_info(view, &view_info) == NA_STATUS_OK &&
                           object_info.object_id == view_info.object_id && view_info.view_offset == 3 &&
                           view_info.view_length == 17;

            na_handle_info_t malformed_info{};
            malformed_info.struct_size = sizeof(malformed_info) - sizeof(uint64_t);
            info_short_size_rejected = _na_handle_get_info(object, &malformed_info) == NA_STATUS_INVALID_ARGUMENT;
            malformed_info.struct_size = sizeof(malformed_info) + sizeof(uint64_t);
            info_extended_size_rejected = _na_handle_get_info(object, &malformed_info) == NA_STATUS_INVALID_ARGUMENT;

            // Make both sides of the view distinguishable from the logical
            // range.  The mapping must not expose either adjacent byte.
            write_byte(first, 2, 0xa1);
            write_byte(first, 3, 0xa3);
            write_byte(first, 19, 0xa4);
            write_byte(first, 20, 0xa2);

            uint64_t view_mapping = 0;
            uint64_t view_data_offset = 0;
            view_mapped = map_region(view, 0, 17, kSharedRw, view_mapping, &view_data_offset);
            view_rejected_tail = !map_region(view, 17, 1, kSharedRw, view_mapping);
            if (view_mapped)
            {
                // map_region returns the page-aligned VMA base.  The logical
                // view starts three bytes into that page.
                const uint64_t logical = view_mapping + view_data_offset;
                view_edge_private = view_data_offset == 3 && read_byte(logical, 0) == 0xa3 &&
                                    read_byte(logical, 16) == 0xa4 && read_byte(view_mapping, 2) == 0 &&
                                    read_byte(logical, 17) == 0;
                write_byte(logical, 8, 0xb5);
                const bool unmapped = unmap_region(view_mapping, kPageBytes);
                view_wrote_back = unmapped && read_byte(first, 11) == 0xb5 && read_byte(first, 2) == 0xa1 &&
                                  read_byte(first, 20) == 0xa2;
            }

            na_handle_t nested_source = NA_HANDLE_INVALID;
            na_handle_t widened = NA_HANDLE_INVALID;
            if (_na_handle_duplicate(view, 0, &nested_source) == NA_STATUS_OK)
            {
                na_handle_restriction_t widen{};
                widen.struct_size = sizeof(widen);
                widen.flags = NA_RESTRICTION_RANGE;
                widen.view_offset = 16;
                widen.view_length = 2;
                view_nested_rejected = _na_handle_restrict(nested_source, &widen, &widened) != NA_STATUS_OK;
            }
            if (widened != NA_HANDLE_INVALID)
                (void)_na_handle_close(widened);
            if (nested_source != NA_HANDLE_INVALID)
                (void)_na_handle_close(nested_source);
            view_ok = view_info_ok && info_short_size_rejected && info_extended_size_rejected && view_mapped &&
                      view_rejected_tail && view_edge_private && view_wrote_back && view_nested_rejected;
        }
    }
    if (view != NA_HANDLE_INVALID)
        (void)_na_handle_close(view);
    if (view_source != NA_HANDLE_INVALID)
        (void)_na_handle_close(view_source);
    smoke_printf("mobj-share: view=%d info=%d short=%d extended=%d mapped=%d tail=%d edges=%d writeback=%d nested=%d\n",
                 view_ok ? 1 : 0, view_info_ok ? 1 : 0, info_short_size_rejected ? 1 : 0,
                 info_extended_size_rejected ? 1 : 0, view_mapped ? 1 : 0, view_rejected_tail ? 1 : 0,
                 view_edge_private ? 1 : 0, view_wrote_back ? 1 : 0, view_nested_rejected ? 1 : 0);

    // A6: the steady state is the same mapping again and again; every round
    // must observe the peer mapping without a page-table update.
    bool steady = true;
    for (unsigned int round = 0; round < 64 && steady; round++)
    {
        const unsigned char value = static_cast<unsigned char>(round + 1);
        write_byte(first, 32, value);
        steady = read_byte(second, 32) == value;
    }

    // A2: the second object page is likewise one frame per (object, page) and
    // that frame belongs to the object, not to the mapping that faulted it in.
    uint64_t page_two = 0;
    uint64_t page_two_alias = 0;
    uint64_t page_two_again = 0;
    bool page_two_ok = false;
    const bool page_two_mapped = map_region(object, kPageBytes, kPageBytes, kSharedRw, page_two) &&
                                 map_region(object, kPageBytes, kPageBytes, kSharedRw, page_two_alias);
    if (page_two_mapped)
    {
        write_byte(page_two, 16, 0x77);
        const bool page_two_aliased = read_byte(page_two_alias, 16) == 0x77;
        const bool page_two_reused = unmap_region(page_two, kPageBytes) &&
                                     map_region(object, kPageBytes, kPageBytes, kSharedRw, page_two_again) &&
                                     read_byte(page_two_again, 16) == 0x77;
        const bool page_two_isolated = read_byte(first, 0) == 0x5a && read_byte(page_two_alias, 0) == 0;
        page_two_ok = page_two_aliased && page_two_reused && page_two_isolated;
        // page_two is already gone; only the remaining aliases need release.
        page_two = 0;
        if (page_two_again != 0)
            (void)unmap_region(page_two_again, kPageBytes);
        (void)unmap_region(page_two_alias, kPageBytes);
    }

    // A3: a private mapping neither observes shared writes nor publishes its
    // own, and unmapping it writes nothing back into the object.
    uint64_t private_address = 0;
    bool private_ok = false;
    const bool private_mapped = map_region(object, 0, kPageBytes, kPrivateRw, private_address);
    if (private_mapped)
    {
        write_byte(private_address, 0, 0x55);
        const bool isolated = read_byte(first, 0) == 0x5a && read_byte(second, 0) == 0x5a;
        const bool unmapped = unmap_region(private_address, kPageBytes);
        uint64_t fresh = 0;
        const bool published = !map_region(object, 0, kPageBytes, kSharedRw, fresh) || read_byte(fresh, 0) != 0x55;
        if (fresh != 0)
            (void)unmap_region(fresh, kPageBytes);
        private_ok = isolated && unmapped && published;
    }

    // A4: fork() must keep a private mapping private while the shared mapping
    // stays shared, so the child's write lands in the object for the parent.
    uint64_t cow_address = 0;
    bool fork_ok = false;
    if (map_region(object, 0, kPageBytes, kPrivateRw, cow_address))
    {
        write_byte(cow_address, 8, 0x11);
        write_byte(first, 8, 0x44);
        const pid_t child = fork();
        if (child == 0)
        {
            write_byte(cow_address, 8, 0x22);
            write_byte(first, 8, 0x33);
            _exit(0);
        }
        if (child > 0)
        {
            int child_status = 0;
            (void)waitpid(child, &child_status, 0);
            fork_ok = read_byte(cow_address, 8) == 0x11 && read_byte(first, 8) == 0x33 && read_byte(second, 8) == 0x33;
        }
        if (!fork_ok)
            smoke_log("mobj-share: fork isolation failed\n");
        (void)unmap_region(cow_address, kPageBytes);
    }
    else
    {
        smoke_log("mobj-share: private fork map failed\n");
    }

    // A5 (admission half): a read-only object refuses a writable mapping, and
    // a permitted read-only mapping neither publishes a store nor lets the
    // object change.  The page-table fault witness lives in
    // `mobj_protect_smoke`, which a gated boot cannot host: the deliberate
    // user-space SIGSEGV is logged as a fault, so that case is driven
    // explicitly and judged from the kernel log.
    na_handle_t read_only = NA_HANDLE_INVALID;
    bool read_only_ok = false;
    if (_na_memory_create(kPageBytes, NA_MEMORY_FLAG_READ_ONLY, &read_only) == NA_STATUS_OK)
    {
        na_memory_map_frame_t denied{};
        denied.struct_size = sizeof(denied);
        denied.flags = kSharedRw;
        denied.object = read_only;
        denied.length = kPageBytes;
        const bool denied_writable = _na_memory_map(&denied) != NA_STATUS_OK;

        uint64_t read_only_address = 0;
        const bool read_only_mapped = map_region(read_only, 0, kPageBytes, NA_MEMORY_MAP_READ, read_only_address);
        bool unchanged = false;
        if (read_only_mapped)
        {
            // The object stays zero because a read-only mapping carries no
            // writable page: a store here cannot reach the object's frame.
            uint64_t shared_view = 0;
            if (map_region(read_only, 0, kPageBytes, NA_MEMORY_MAP_READ, shared_view))
            {
                unchanged = read_byte(shared_view, 0) == 0;
                (void)unmap_region(shared_view, kPageBytes);
            }
            (void)unmap_region(read_only_address, kPageBytes);
        }
        read_only_ok = denied_writable && read_only_mapped && unchanged;
        smoke_printf("mobj-share: ro denied=%d mapped=%d unchanged=%d\n", denied_writable ? 1 : 0,
                     read_only_mapped ? 1 : 0, unchanged ? 1 : 0);
        (void)_na_handle_close(read_only);
    }
    else
    {
        smoke_log("mobj-share: read-only create failed\n");
    }

    bool seal_ok = false;
    const bool missing_seal_denied = seal_memory_object(object) == -EACCES;
    na_handle_t sealable = NA_HANDLE_INVALID;
    na_handle_t alias = NA_HANDLE_INVALID;
    if (_na_memory_create(kPageBytes, NA_MEMORY_FLAG_SEALABLE, &sealable) == NA_STATUS_OK &&
        _na_handle_duplicate(sealable, 0, &alias) == NA_STATUS_OK)
    {
        nao::memory_object source{nao::handle(sealable)};
        sealable = NA_HANDLE_INVALID;
        const auto bounded = source.subspan(0, kPageBytes - 1);
        const bool bounded_denied = bounded.valid() && seal_memory_object(bounded.get()) == -EACCES;
        const uint32_t immutable_flags = NA_MEMORY_MAP_READ | NA_MEMORY_MAP_SHARED | NA_MEMORY_MAP_IMMUTABLE;
        uint64_t address = 0;
        const bool initially_denied = !map_region(alias, 0, kPageBytes, immutable_flags, address);
        if (!initially_denied)
            (void)unmap_region(address, kPageBytes);
        if (map_region(alias, 0, kPageBytes, kSharedRw, address))
        {
            write_byte(address, 0, 0x42);
            const bool writer_blocks_seal = seal_memory_object(source.get()) == -EBUSY;
            const bool unmapped = unmap_region(address, kPageBytes);
            const bool sealed = seal_memory_object(source.get()) == 0 && seal_memory_object(alias) == 0;
            const bool write_denied = !map_region(alias, 0, kPageBytes, kSharedRw, address);
            if (!write_denied)
                (void)unmap_region(address, kPageBytes);
            const bool mapped = map_region(alias, 0, kPageBytes, immutable_flags, address);
            seal_ok = missing_seal_denied && bounded_denied && initially_denied && writer_blocks_seal && unmapped &&
                      sealed && write_denied && mapped && read_byte(address, 0) == 0x42;
            if (mapped)
                (void)unmap_region(address, kPageBytes);
        }
    }
    if (alias != NA_HANDLE_INVALID)
        (void)_na_handle_close(alias);
    if (sealable != NA_HANDLE_INVALID)
        (void)_na_handle_close(sealable);
    smoke_printf("mobj-share: seal %s\n", seal_ok ? "PASS" : "FAIL");

    (void)unmap_region(first, kPageBytes);
    (void)unmap_region(second, kPageBytes);
    if (page_two_mapped)
        (void)unmap_region(page_two, kPageBytes);
    (void)_na_handle_close(object);

    const bool ok = aliased && view_ok && steady && page_two_ok && private_ok && fork_ok && read_only_ok && seal_ok;
    // One line, emitted last, so the console ring keeps the whole verdict.
    smoke_printf("mobj-share: %s alias=%d view=%d steady=%d page2=%d private=%d fork=%d readonly=%d\n",
                 ok ? "PASS" : "FAIL", aliased ? 1 : 0, view_ok ? 1 : 0, steady ? 1 : 0, page_two_ok ? 1 : 0,
                 private_ok ? 1 : 0, fork_ok ? 1 : 0, read_only_ok ? 1 : 0);
    return ok ? 0 : 1;
}

// A5 (page-table half), driven explicitly rather than from the gated boot
// assertion: a store through a read-only mapping of a read-only object must
// fault in the page tables instead of landing on the object's frame.  The
// kernel reports that fault on the console and delivers SIGSEGV, so the
// verdict is read from the kernel log; the exit status only says whether the
// harness itself got far enough to observe all three outcomes.
int mobj_protect_smoke()
{
    constexpr uint64_t kPageBytes = 4096;
    bool denied_writable = false;
    bool witnessed = false;
    int child_status = -1;
    bool object_unchanged = false;

    na_handle_t read_only = NA_HANDLE_INVALID;
    if (_na_memory_create(kPageBytes, NA_MEMORY_FLAG_READ_ONLY, &read_only) != NA_STATUS_OK)
    {
        smoke_log("mobj-protect: create failed\n");
        return 1;
    }

    na_memory_map_frame_t denied{};
    denied.struct_size = sizeof(denied);
    denied.flags = NA_MEMORY_MAP_READ | NA_MEMORY_MAP_WRITE | NA_MEMORY_MAP_SHARED;
    denied.object = read_only;
    denied.length = kPageBytes;
    denied_writable = _na_memory_map(&denied) != NA_STATUS_OK;

    na_memory_map_frame_t mapping{};
    mapping.struct_size = sizeof(mapping);
    mapping.flags = NA_MEMORY_MAP_READ;
    mapping.object = read_only;
    mapping.length = kPageBytes;
    if (_na_memory_map(&mapping) != NA_STATUS_OK || mapping.address == 0)
    {
        smoke_log("mobj-protect: read-only map failed\n");
        (void)_na_handle_close(read_only);
        return 1;
    }

    // A shared witness page lets the parent distinguish "the child's store
    // landed" from "the child faulted before reaching the marker".  This libc
    // has no pipe(2), so the two processes rendezvous through mmap instead.
    void *witness = mmap(nullptr, kPageBytes, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_ANONYMOUS, -1, 0);
    if (witness == MAP_FAILED)
    {
        smoke_log("mobj-protect: witness mmap failed\n");
        (void)_na_handle_close(read_only);
        return 1;
    }
    auto *marker = static_cast<volatile unsigned char *>(witness);
    *marker = 0;

    const pid_t child = fork();
    if (child == 0)
    {
        auto *target = reinterpret_cast<volatile unsigned char *>(static_cast<uintptr_t>(mapping.address));
        target[0] = 0xcc;
        *marker = 0xa5;
        _exit(0);
    }
    if (child > 0)
    {
        int status = 0;
        (void)waitpid(child, &status, 0);
        witnessed = *marker == 0;
        // The wait status only carries the exit code, so a child killed by the
        // protection fault reads as exit 0 here.  The fault itself is the
        // kernel's "exception 14 occurred at ... pid ..." line in the log;
        // what this case can assert on its own is that the store never landed.
        // Re-read the read-only mapping: the object must still be zero.
        object_unchanged = reinterpret_cast<volatile unsigned char *>(static_cast<uintptr_t>(mapping.address))[0] == 0;
        child_status = status;
    }

    (void)munmap(witness, kPageBytes);
    na_memory_unmap_frame_t release{};
    release.struct_size = sizeof(release);
    release.address = mapping.address;
    release.length = mapping.length;
    (void)_na_memory_unmap(&release);
    (void)_na_handle_close(read_only);

    const bool ok = denied_writable && witnessed && object_unchanged;
    // "PASS" is the marker the operator greps for in the kernel log; the
    // fault line that precedes it is the page-table evidence.
    smoke_printf("mobj-protect: %s denied=%d witness=%d unchanged=%d child_status=%d\n", ok ? "PASS" : "FAIL",
                 denied_writable ? 1 : 0, witnessed ? 1 : 0, object_unchanged ? 1 : 0, child_status);
    return ok ? 0 : 1;
}

int vfs_data_plane_smoke()
{
    smoke_log("vfs-data-smoke: waiting for /data mount\n");
    int directory = -1;
    for (int attempt = 0; attempt < 100; attempt++)
    {
        directory = open("/data", O_RDONLY | O_DIRECTORY);
        if (directory >= 0)
            break;
        (void)usleep(100'000);
    }
    if (directory < 0)
    {
        smoke_printf("vfs-data-smoke: /data open failed errno=%d\n", errno);
        return 1;
    }

    constexpr char first_name[] = "vfs-data-smoke.txt";
    constexpr char payload[] = "userspace-vfs-data\n";
    int file = openat(directory, first_name, O_CREAT | O_RDWR | O_TRUNC, 0644);
    if (file < 0)
    {
        smoke_printf("vfs-data-smoke: openat create failed errno=%d\n", errno);
        close(directory);
        return 1;
    }

    bool ok = write(file, payload, sizeof(payload) - 1) == static_cast<ssize_t>(sizeof(payload) - 1);
    ok = ok && fsync(file) == 0;
    ok = ok && lseek(file, 0, SEEK_SET) == 0;
    char buffer[sizeof(payload)]{};
    const ssize_t read_count = read(file, buffer, sizeof(buffer) - 1);
    ok = ok && read_count == static_cast<ssize_t>(sizeof(payload) - 1) &&
         memcmp(buffer, payload, sizeof(payload) - 1) == 0;

    errno = 0;
    const int exclusive = openat(directory, first_name, O_CREAT | O_EXCL | O_RDWR, 0644);
    ok = ok && exclusive < 0 && errno == EEXIST;
    if (exclusive >= 0)
        close(exclusive);

    ok = ok && ftruncate(file, 4) == 0;
    struct stat file_stat{};
    ok = ok && fstat(file, &file_stat) == 0 && file_stat.st_size == 4;
    ok = ok && rename("/data/vfs-data-smoke.txt", "/data/vfs-data-smoke-renamed.txt") == 0;
    ok = ok && fsync(directory) == 0;
    ok = ok && access("/data/vfs-data-smoke-renamed.txt", F_OK) == 0;
    // The path-reopen FAT worker rejects unlink while an active File binding
    // still owns that pathname (EBUSY). Close the renamed description before
    // removing it, while the preceding stat/access checks still prove that
    // rename preserved the open description's visibility.
    close(file);
    file = -1;
    ok = ok && unlink("/data/vfs-data-smoke-renamed.txt") == 0;
    ok = ok && access("/data/vfs-data-smoke-renamed.txt", F_OK) != 0 && errno == ENOENT;

    if (file >= 0)
        close(file);
    close(directory);
    if (!ok)
    {
        smoke_printf("vfs-data-smoke: FAIL errno=%d\n", errno);
        return 1;
    }
    smoke_log("vfs-data-smoke: PASS\n");
    return 0;
}

bool wait_for_job_control_stop(pid_t child, int expected_signal, const char *signal_name)
{
    int child_status = 0;
    for (int attempt = 0; attempt < 100; attempt++)
    {
        const pid_t waited = waitpid(child, &child_status, WUNTRACED | WNOHANG);
        if (waited == child)
        {
            if (WIFSTOPPED(child_status) && WSTOPSIG(child_status) == expected_signal)
            {
                smoke_printf("smoke: %s stop ok\n", signal_name);
                return true;
            }
            smoke_printf("smoke: %s stop missing status=%d\n", signal_name, child_status);
            return false;
        }
        if (waited < 0)
        {
            if (errno == EINTR)
                continue;
            smoke_printf("smoke: %s wait failed errno=%d\n", signal_name, errno);
            return false;
        }
        (void)usleep(10'000);
    }
    smoke_printf("smoke: %s wait timed out\n", signal_name);
    return false;
}

void openpty_smoke()
{
    smoke_log("smoke: openpty begin\n");
    const int master = open("/dev/ptmx", O_RDWR);
    if (master < 0)
    {
        smoke_log("smoke: openpty master failed\n");
        return;
    }
    smoke_log("smoke: openpty master opened\n");
    int number = -1;
    if (ioctl(master, TIOCGPTN, &number) != 0)
    {
        smoke_log("smoke: TIOCGPTN failed\n");
        close(master);
        return;
    }
    int unlock = 0;
    if (grantpt(master) != 0 || ioctl(master, TIOCSPTLCK, &unlock) != 0)
    {
        smoke_log("smoke: TIOCSPTLCK failed\n");
        close(master);
        return;
    }
    char path[32]{};
    snprintf(path, sizeof(path), "/dev/pts/%d", number);
    const int slave = open(path, O_RDWR);
    if (slave < 0)
    {
        smoke_log("smoke: openpty slave failed\n");
        close(master);
        return;
    }
    smoke_log("smoke: openpty opened\n");

    smoke_log("smoke: job control begin\n");
    const pid_t session_id = setsid();
    if (session_id < 0)
    {
        smoke_printf("smoke: setsid failed errno=%d\n", errno);
        close(slave);
        close(master);
        return;
    }
    smoke_printf("smoke: job control session=%d\n", static_cast<int>(session_id));
    if (ioctl(slave, TIOCSCTTY, 0) != 0)
        smoke_log("smoke: TIOCSCTTY failed\n");
    else
        smoke_log("smoke: TIOCSCTTY ok\n");
    const pid_t self_pid = getpid();
    if (ioctl(master, TIOCSPGRP, &self_pid) != 0)
        smoke_log("smoke: TIOCSPGRP failed\n");
    else
        smoke_log("smoke: TIOCSPGRP ok\n");
    int pgrp = -1;
    if (ioctl(master, TIOCGPGRP, &pgrp) != 0)
        smoke_log("smoke: TIOCGPGRP failed\n");
    else if (pgrp == static_cast<int>(self_pid))
        smoke_log("smoke: TIOCGPGRP ok\n");
    else
        smoke_log("smoke: TIOCGPGRP mismatch\n");
    struct winsize smoke_ws{};
    smoke_ws.ws_row = 24;
    smoke_ws.ws_col = 80;
    if (ioctl(master, TIOCSWINSZ, &smoke_ws) != 0)
        smoke_log("smoke: TIOCSWINSZ failed\n");
    else
        smoke_log("smoke: TIOCSWINSZ ok\n");

    smoke_log("smoke: SIGTTIN smoke begin\n");
    const pid_t bg = fork();
    if (bg == 0)
    {
        if (setpgid(0, 0) != 0)
            _exit(120);
        char bg_char = 0;
        const ssize_t bg_n = read(slave, &bg_char, 1);
        _exit(bg_n >= 0 ? 121 : 122);
    }
    if (bg > 0)
    {
        if (setpgid(bg, bg) != 0)
            smoke_log("smoke: bg setpgid failed\n");
        (void)wait_for_job_control_stop(bg, SIGTTIN, "SIGTTIN");
        (void)kill(bg, SIGKILL);
        (void)waitpid(bg, nullptr, 0);
    }

    smoke_log("smoke: SIGTTOU smoke begin\n");
    struct termios bg_termios{};
    if (ioctl(master, TCGETS, &bg_termios) == 0)
    {
        bg_termios.c_lflag |= TOSTOP;
        if (ioctl(slave, TCSETS, &bg_termios) != 0)
            smoke_printf("smoke: TCSETS TOSTOP failed errno=%d\n", errno);
    }
    const pid_t bgw = fork();
    if (bgw == 0)
    {
        if (setpgid(0, 0) != 0)
            _exit(130);
        const char bgw_char = 'x';
        const ssize_t bgw_n = write(slave, &bgw_char, 1);
        if (bgw_n != 1)
        {
            char bgw_message[64]{};
            snprintf(bgw_message, sizeof(bgw_message), "smoke: bgw write errno=%d\n", errno);
            smoke_log(bgw_message);
        }
        _exit(bgw_n == 1 ? 131 : 132);
    }
    if (bgw > 0)
    {
        if (setpgid(bgw, bgw) != 0)
            smoke_log("smoke: bgw setpgid failed\n");
        (void)wait_for_job_control_stop(bgw, SIGTTOU, "SIGTTOU");
        (void)kill(bgw, SIGKILL);
        (void)waitpid(bgw, nullptr, 0);
    }
    bg_termios.c_lflag &= ~TOSTOP;
    (void)ioctl(master, TCSETS, &bg_termios);

    const char hello[] = "hi\n";
    const ssize_t written_hello = write(master, hello, sizeof(hello) - 1);
    if (written_hello != static_cast<ssize_t>(sizeof(hello) - 1))
    {
        smoke_log("smoke: openpty master write failed\n");
    }
    else
    {
        char buffer[16]{};
        const ssize_t n = read(slave, buffer, sizeof(buffer));
        if (n == static_cast<ssize_t>(sizeof(hello) - 1) && memcmp(buffer, hello, sizeof(hello) - 1) == 0)
            smoke_log("smoke: openpty master->slave ok\n");
        else
            smoke_log("smoke: openpty master->slave mismatch\n");
    }

    const char out[] = "ok";
    const ssize_t written_out = write(slave, out, sizeof(out) - 1);
    if (written_out != static_cast<ssize_t>(sizeof(out) - 1))
    {
        smoke_log("smoke: openpty slave write failed\n");
    }
    else
    {
        char buffer[16]{};
        const ssize_t n = read(master, buffer, sizeof(buffer));
        if (n >= static_cast<ssize_t>(sizeof(out) - 1) &&
            memcmp(buffer + n - (sizeof(out) - 1), out, sizeof(out) - 1) == 0)
            smoke_log("smoke: openpty slave->master ok\n");
        else
            smoke_log("smoke: openpty slave->master mismatch\n");
    }

    const int duplicate = dup(master);
    if (duplicate < 0)
    {
        smoke_log("smoke: openpty dup failed\n");
    }
    else
    {
        close(duplicate);
    }

    const pid_t child = fork();
    if (child == 0)
    {
        const char child_data[] = "c\n";
        (void)write(master, child_data, sizeof(child_data) - 1);
        _exit(0);
    }
    if (child > 0)
    {
        int child_status = 0;
        (void)waitpid(child, &child_status, 0);
        char buffer[16]{};
        const ssize_t n = read(slave, buffer, sizeof(buffer));
        if (n == 2 && memcmp(buffer, "c\n", 2) == 0)
            smoke_log("smoke: openpty fork shared ok\n");
        else
            smoke_log("smoke: openpty fork shared mismatch\n");
    }

    if (ioctl(slave, TIOCNOTTY) != 0)
        smoke_printf("smoke: TIOCNOTTY failed errno=%d\n", errno);
    close(slave);
    close(master);
    smoke_log("smoke: openpty closed\n");
}

void pty_shell_smoke()
{
    smoke_log("smoke: pty shell begin\n");
    const int master = open("/dev/ptmx", O_RDWR);
    if (master < 0)
    {
        smoke_log("smoke: pty shell master failed\n");
        return;
    }
    int number = -1;
    if (ioctl(master, TIOCGPTN, &number) != 0 || number < 0)
    {
        smoke_log("smoke: pty shell TIOCGPTN failed\n");
        close(master);
        return;
    }
    int unlock = 0;
    if (grantpt(master) != 0 || ioctl(master, TIOCSPTLCK, &unlock) != 0)
    {
        smoke_log("smoke: pty shell TIOCSPTLCK failed\n");
        close(master);
        return;
    }
    char path[32]{};
    snprintf(path, sizeof(path), "/dev/pts/%d", number);
    const int slave = open(path, O_RDWR);
    if (slave < 0)
    {
        smoke_log("smoke: pty shell slave failed\n");
        close(master);
        return;
    }
    smoke_log("smoke: pty shell slave opened\n");

    char *shell_argv[] = {const_cast<char *>("sh"), nullptr};
    pid_t pid = -1;
    const int spawn_error = naos_native_spawn_stdio(&pid, "/bin/busybox", shell_argv, environ, slave, slave, slave);
    if (spawn_error != 0 || pid <= 0)
    {
        smoke_log("smoke: pty shell spawn failed\n");
        close(slave);
        close(master);
        return;
    }
    smoke_log("smoke: pty shell forked\n");

    const char command[] = "echo PTY_SHELL_OK\n";
    (void)write(master, command, sizeof(command) - 1);
    char output[512]{};
    std::size_t output_size = 0;
    bool ok = false;
    for (int i = 0; i < 12 && !ok; i++)
    {
        char chunk[128]{};
        const ssize_t n = read(master, chunk, sizeof(chunk) - 1);
        if (n > 0)
        {
            if (output_size + static_cast<std::size_t>(n) < sizeof(output))
            {
                memcpy(output + output_size, chunk, static_cast<std::size_t>(n));
                output_size += static_cast<std::size_t>(n);
            }
            output[output_size] = 0;
            if (strstr(output, "PTY_SHELL_OK") != nullptr)
                ok = true;
        }
        sleep(1);
    }
    if (ok)
        smoke_log("smoke: pty shell output ok\n");
    else
        smoke_log("smoke: pty shell output missing\n");

    (void)kill(pid, SIGKILL);
    (void)waitpid(pid, nullptr, 0);
    close(slave);
    close(master);
}

int capability_capacity_child_smoke(uint64_t bootstrap_resources)
{
    constexpr uint64_t source_resources = 1;
    if (bootstrap_resources != NA_BOOTSTRAP_MIN_RESOURCE_COUNT && bootstrap_resources != NA_BOOTSTRAP_RESOURCE_COUNT)
    {
        smoke_printf("capability-capacity: invalid bootstrap resource count=%llu\n",
                     static_cast<unsigned long long>(bootstrap_resources));
        return 1;
    }
    constexpr uint64_t channel_resources = 2;
    const uint64_t duplicate_capacity =
        NA_CAPABILITY_MAX_PER_PROCESS - bootstrap_resources - source_resources - channel_resources;

    na_handle_t sender = NA_HANDLE_INVALID;
    na_handle_t receiver = NA_HANDLE_INVALID;
    if (_na_channel_create(nullptr, &sender, &receiver) != NA_STATUS_OK)
    {
        smoke_log("capability-capacity: channel creation failed\n");
        return 1;
    }
    na_handle_t object = NA_HANDLE_INVALID;
    if (_na_memory_create(64, 0, &object) != NA_STATUS_OK)
    {
        (void)_na_handle_close(sender);
        (void)_na_handle_close(receiver);
        smoke_log("capability-capacity: source object creation failed\n");
        return 1;
    }

    auto *duplicates = static_cast<na_handle_t *>(calloc(static_cast<size_t>(duplicate_capacity), sizeof(na_handle_t)));
    if (duplicates == nullptr)
    {
        (void)_na_handle_close(object);
        (void)_na_handle_close(sender);
        (void)_na_handle_close(receiver);
        smoke_log("capability-capacity: handle storage allocation failed\n");
        return 1;
    }

    size_t duplicated = 0;
    for (; duplicated < duplicate_capacity; duplicated++)
    {
        const auto status = _na_handle_duplicate(object, 0, &duplicates[duplicated]);
        if (status == NA_STATUS_OK)
            continue;

        smoke_printf("capability-capacity: duplicate stopped at %zu of %llu status=%lld\n", duplicated,
                     static_cast<unsigned long long>(duplicate_capacity), static_cast<long long>(status));
        for (size_t index = 0; index < duplicated; index++)
            (void)_na_handle_close(duplicates[index]);
        free(duplicates);
        (void)_na_handle_close(object);
        (void)_na_handle_close(sender);
        (void)_na_handle_close(receiver);
        return 1;
    }

    na_handle_t overflow = NA_HANDLE_INVALID;
    const auto overflow_status = _na_handle_duplicate(object, 0, &overflow);
    const bool overflow_rejected = overflow_status == NA_STATUS_RESOURCE_EXHAUSTED && overflow == NA_HANDLE_INVALID;

    na_resource_disposition_t disposition{};
    disposition.handle = object;
    disposition.operation = NA_RESOURCE_DUPLICATE;
    na_channel_send_frame_t send_frame{};
    send_frame.struct_size = sizeof(send_frame);
    send_frame.resources = reinterpret_cast<uint64_t>(&disposition);
    send_frame.resource_count = 1;
    const auto send_status = _na_channel_send(sender, &send_frame);

    na_handle_t received = NA_HANDLE_INVALID;
    na_channel_receive_frame_t receive_frame{};
    receive_frame.struct_size = sizeof(receive_frame);
    receive_frame.resources = reinterpret_cast<uint64_t>(&received);
    receive_frame.resource_capacity = 1;
    const auto full_receive_status =
        send_status == NA_STATUS_OK ? _na_channel_receive(receiver, &receive_frame) : send_status;

    // A full receiver must leave the message queued. Freeing one unrelated
    // slot and retrying should deliver the duplicated resource exactly once.
    bool close_ok = _na_handle_close(duplicates[0]) == NA_STATUS_OK;
    if (close_ok)
        duplicates[0] = NA_HANDLE_INVALID;

    receive_frame = {};
    receive_frame.struct_size = sizeof(receive_frame);
    receive_frame.resources = reinterpret_cast<uint64_t>(&received);
    receive_frame.resource_capacity = 1;
    const auto retry_receive_status = _na_channel_receive(receiver, &receive_frame);
    na_handle_info_t received_info{};
    received_info.struct_size = sizeof(received_info);
    const bool receive_recovered = retry_receive_status == NA_STATUS_OK && received != NA_HANDLE_INVALID &&
                                   receive_frame.actual_resources == 1 &&
                                   _na_handle_get_info(received, &received_info) == NA_STATUS_OK;
    if (received != NA_HANDLE_INVALID)
        close_ok = _na_handle_close(received) == NA_STATUS_OK && close_ok;

    na_channel_receive_frame_t empty_receive{};
    empty_receive.struct_size = sizeof(empty_receive);
    const auto empty_receive_status = _na_channel_receive(receiver, &empty_receive);

    na_handle_t after_close = NA_HANDLE_INVALID;
    const auto after_close_status = _na_handle_duplicate(object, 0, &after_close);
    const bool recovered = after_close_status == NA_STATUS_OK && after_close != NA_HANDLE_INVALID;
    if (recovered)
        close_ok = _na_handle_close(after_close) == NA_STATUS_OK && close_ok;
    for (size_t index = 0; index < duplicated; index++)
    {
        if (duplicates[index] != NA_HANDLE_INVALID)
            close_ok = _na_handle_close(duplicates[index]) == NA_STATUS_OK && close_ok;
    }
    free(duplicates);
    close_ok = _na_handle_close(object) == NA_STATUS_OK && close_ok;
    close_ok = _na_handle_close(sender) == NA_STATUS_OK && close_ok;
    close_ok = _na_handle_close(receiver) == NA_STATUS_OK && close_ok;

    const bool exact_limit = duplicated == duplicate_capacity && overflow_rejected && recovered && close_ok;
    if (!exact_limit)
    {
        smoke_printf("capability-capacity: failed duplicated=%zu expected=%llu overflow_status=%lld recovered=%d "
                     "close_ok=%d\n",
                     duplicated, static_cast<unsigned long long>(duplicate_capacity),
                     static_cast<long long>(overflow_status), recovered, close_ok);
        return 1;
    }
    if (send_status != NA_STATUS_OK || full_receive_status != NA_STATUS_RESOURCE_EXHAUSTED || !receive_recovered ||
        empty_receive_status != NA_STATUS_WOULD_BLOCK)
    {
        smoke_printf("capability-capacity: receive rollback failed send=%lld full=%lld retry=%lld resources=%llu "
                     "empty=%lld recovered=%d\n",
                     static_cast<long long>(send_status), static_cast<long long>(full_receive_status),
                     static_cast<long long>(retry_receive_status),
                     static_cast<unsigned long long>(receive_frame.actual_resources),
                     static_cast<long long>(empty_receive_status), receive_recovered);
        return 1;
    }

    smoke_printf(
        "capability-capacity: PASS entries=%llu limit=%llu receive-rollback=PASS\n",
        static_cast<unsigned long long>(bootstrap_resources + source_resources + channel_resources + duplicated),
        static_cast<unsigned long long>(NA_CAPABILITY_MAX_PER_PROCESS));
    return 0;
}

int capability_capacity_smoke()
{
    if (isatty(STDIN_FILENO))
    {
        smoke_log("capability-capacity: must run from the non-terminal opt-in init hook\n");
        return 1;
    }

    char program[] = "naos-smoke-suite";
    char mode[] = "--capability-capacity-child";
    char bootstrap_count[4]{};
    // The opt-in hook has EOF stdin and Klog output. Passing stdin as all three
    // child streams therefore duplicates the three streams independently.
    constexpr uint64_t bootstrap_resources = NA_BOOTSTRAP_RESOURCE_COUNT;
    snprintf(bootstrap_count, sizeof(bootstrap_count), "%llu", static_cast<unsigned long long>(bootstrap_resources));
    char *arguments[] = {program, mode, bootstrap_count, nullptr};
    pid_t child = -1;
    const int spawn_error = naos_native_spawn_stdio(&child, "/bin/naos-smoke-suite", arguments, environ, STDIN_FILENO,
                                                    STDIN_FILENO, STDIN_FILENO);
    int child_status = 0;
    const pid_t waited = spawn_error == 0 ? waitpid(child, &child_status, 0) : -1;
    const bool passed =
        spawn_error == 0 && waited == child && WIFEXITED(child_status) && WEXITSTATUS(child_status) == 0;
    if (!passed)
    {
        smoke_printf("capability-capacity: child failed spawn_error=%d child=%d waited=%d status=%d\n", spawn_error,
                     child, waited, child_status);
        return 1;
    }

    smoke_log("capability-capacity: guest acceptance passed\n");
    return 0;
}

int service_directory_scope_smoke()
{
    constexpr const char *protected_uris[] = {
        NAOS_SERVICE_FIRMWARE_ROOT, NAOS_SERVICE_ACPI_FIXED_HARDWARE,   NAOS_SERVICE_ACPI_RESOURCE_AUTHORITY,
        NAOS_SERVICE_PCI_DISCOVERY, NAOS_SERVICE_PLATFORM_PCI_TOPOLOGY,
    };
    bool ok = true;
    for (const auto *uri : protected_uris)
    {
        na_handle_t handle = NA_HANDLE_INVALID;
        const int error = naos_service_resolve(uri, &handle);
        if (error == EACCES && handle == NA_HANDLE_INVALID)
            continue;
        if (handle != NA_HANDLE_INVALID)
            (void)_na_handle_close(handle);
        smoke_printf("service-directory-scope: denied %s error=%d\n", uri, error);
        ok = false;
    }

    na_handle_t vfs = NA_HANDLE_INVALID;
    const int vfs_resolve_error = naos_service_resolve(NAOS_SERVICE_VFS, &vfs);
    if (vfs_resolve_error != EACCES || vfs != NA_HANDLE_INVALID)
    {
        smoke_printf("service-directory-scope: VFS resolve should be denied error=%d\n", vfs_resolve_error);
        ok = false;
    }

    const int vfs_connect_error = naos_service_connect_versioned(
        NAOS_SERVICE_VFS, &naos::system::Directory::protocol_uuid, NA_PROTOCOL_RIGHT_INVOKE,
        naos::system::Directory::revision, naos::system::Directory::features, &vfs);
    if (vfs_connect_error != 0 || vfs == NA_HANDLE_INVALID)
    {
        smoke_printf("service-directory-scope: granted VFS connect failed error=%d\n", vfs_connect_error);
        ok = false;
    }
    if (vfs != NA_HANDLE_INVALID)
        (void)naos_handle_close(vfs);

    smoke_log(ok ? "service-directory-scope: PASS\n" : "service-directory-scope: FAIL\n");
    return ok ? 0 : 1;
}

int endpoint_histogram_permission_smoke()
{
    na_handle_t descriptor = NA_HANDLE_INVALID;
    na_handle_t client = NA_HANDLE_INVALID;
    na_handle_t server = NA_HANDLE_INVALID;
    na_handle_t no_inspect = NA_HANDLE_INVALID;
    auto fail = [&](const char *operation, na_status_t status) {
        smoke_printf("system-metrics: endpoint histogram %s failed status=%lld\n", operation,
                     static_cast<long long>(status));
        if (server != NA_HANDLE_INVALID)
            (void)_na_handle_close(server);
        if (no_inspect != NA_HANDLE_INVALID)
            (void)_na_handle_close(no_inspect);
        if (client != NA_HANDLE_INVALID)
            (void)_na_handle_close(client);
        if (descriptor != NA_HANDLE_INVALID)
            (void)_na_handle_close(descriptor);
        return 1;
    };

    auto status = _na_protocol_descriptor_create(&naos::system::SystemStatus::descriptor, &descriptor);
    if (status != NA_STATUS_OK)
        return fail("descriptor create", status);

    na_protocol_endpoint_options_t options{};
    options.struct_size = sizeof(options);
    options.client_meta_rights = NA_RIGHT_DUPLICATE | NA_RIGHT_TRANSFER | NA_RIGHT_WAIT | NA_RIGHT_INSPECT;
    options.server_meta_rights = NA_RIGHT_TRANSFER | NA_RIGHT_WAIT | NA_RIGHT_INSPECT | NA_RIGHT_METRICS_CONTROL;
    status = _na_protocol_endpoint_create(descriptor, &options, &client, &server);
    (void)_na_handle_close(descriptor);
    descriptor = NA_HANDLE_INVALID;
    if (status != NA_STATUS_OK)
        return fail("endpoint create", status);

    na_handle_info_t client_info{};
    client_info.struct_size = sizeof(client_info);
    na_handle_info_t server_info{};
    server_info.struct_size = sizeof(server_info);
    if (_na_handle_get_info(client, &client_info) != NA_STATUS_OK ||
        _na_handle_get_info(server, &server_info) != NA_STATUS_OK ||
        (client_info.meta_rights & NA_RIGHT_METRICS_CONTROL) != 0 ||
        (server_info.meta_rights & NA_RIGHT_METRICS_CONTROL) == 0 ||
        (server_info.meta_rights & NA_RIGHT_DUPLICATE) != 0)
        return fail("endpoint metadata rights", NA_STATUS_INVALID_ARGUMENT);

    na_ipc_endpoint_metrics_t metrics{};
    metrics.struct_size = sizeof(metrics);
    metrics.version = NA_IPC_ENDPOINT_METRICS_API_VERSION;
    status = _na_protocol_endpoint_metrics_get(client, &metrics);
    if (status != NA_STATUS_OK || (metrics.validity & NA_IPC_ENDPOINT_METRICS_VALID_COUNTERS) == 0)
        return fail("inspect snapshot", status == NA_STATUS_OK ? NA_STATUS_INVALID_ARGUMENT : status);
    status = _na_protocol_endpoint_metrics_control(client, NA_IPC_METRICS_HISTOGRAMS_ENABLE);
    if (status != NA_STATUS_ACCESS_DENIED)
        return fail("INSPECT must not control histograms", status);

    status = _na_protocol_endpoint_metrics_control(server, NA_IPC_METRICS_HISTOGRAMS_ENABLE);
    if (status != NA_STATUS_OK)
        return fail("METRICS_CONTROL enable", status);
    metrics = {};
    metrics.struct_size = sizeof(metrics);
    metrics.version = NA_IPC_ENDPOINT_METRICS_API_VERSION;
    status = _na_protocol_endpoint_metrics_get(server, &metrics);
    constexpr uint64_t supported_histograms = NA_IPC_ENDPOINT_HISTOGRAM_BIT(NA_IPC_HISTOGRAM_ROUND_TRIP) |
                                              NA_IPC_ENDPOINT_HISTOGRAM_BIT(NA_IPC_HISTOGRAM_QUEUE_WAIT) |
                                              NA_IPC_ENDPOINT_HISTOGRAM_BIT(NA_IPC_HISTOGRAM_RECEIVER_WAKEUP) |
                                              NA_IPC_ENDPOINT_HISTOGRAM_BIT(NA_IPC_HISTOGRAM_MESSAGE_COPY) |
                                              NA_IPC_ENDPOINT_HISTOGRAM_BIT(NA_IPC_HISTOGRAM_CAPABILITY_TRANSFER);
    if (status != NA_STATUS_OK || metrics.histogram_validity != supported_histograms ||
        (metrics.histogram_validity & NA_IPC_ENDPOINT_HISTOGRAM_BIT(NA_IPC_HISTOGRAM_SCHEDULER_HANDOFF)) != 0)
        return fail("enabled histogram validity", status == NA_STATUS_OK ? NA_STATUS_INVALID_ARGUMENT : status);

    status = _na_protocol_endpoint_metrics_control(server, NA_IPC_METRICS_HISTOGRAMS_DISABLE);
    if (status != NA_STATUS_OK)
        return fail("METRICS_CONTROL disable", status);
    metrics = {};
    metrics.struct_size = sizeof(metrics);
    metrics.version = NA_IPC_ENDPOINT_METRICS_API_VERSION;
    status = _na_protocol_endpoint_metrics_get(server, &metrics);
    if (status != NA_STATUS_OK || metrics.histogram_validity != 0)
        return fail("disabled histogram validity", status == NA_STATUS_OK ? NA_STATUS_INVALID_ARGUMENT : status);

    na_handle_restriction_t restriction{};
    restriction.struct_size = sizeof(restriction);
    restriction.flags = NA_RESTRICTION_META_RIGHTS;
    restriction.meta_rights = NA_RIGHT_TRANSFER | NA_RIGHT_WAIT;
    status = _na_handle_restrict(client, &restriction, &no_inspect);
    if (status != NA_STATUS_OK)
        return fail("restrict endpoint without INSPECT", status);
    client = NA_HANDLE_INVALID;
    metrics = {};
    metrics.struct_size = sizeof(metrics);
    metrics.version = NA_IPC_ENDPOINT_METRICS_API_VERSION;
    status = _na_protocol_endpoint_metrics_get(no_inspect, &metrics);
    if (status != NA_STATUS_ACCESS_DENIED)
        return fail("endpoint metrics require INSPECT", status);
    (void)_na_handle_close(no_inspect);
    no_inspect = NA_HANDLE_INVALID;

    (void)_na_handle_close(server);
    smoke_log("system-metrics: endpoint histogram permission and control PASS\n");
    return 0;
}

int endpoint_invocation_outcome_metrics_smoke()
{
    na_handle_t descriptor = NA_HANDLE_INVALID;
    na_handle_t client_handle = NA_HANDLE_INVALID;
    na_handle_t server_handle = NA_HANDLE_INVALID;
    na_handle_t invocation = NA_HANDLE_INVALID;
    auto cleanup = [&]() {
        if (invocation != NA_HANDLE_INVALID)
        {
            (void)_na_handle_close(invocation);
            invocation = NA_HANDLE_INVALID;
        }
        if (client_handle != NA_HANDLE_INVALID)
        {
            (void)_na_handle_close(client_handle);
            client_handle = NA_HANDLE_INVALID;
        }
        if (server_handle != NA_HANDLE_INVALID)
        {
            (void)_na_handle_close(server_handle);
            server_handle = NA_HANDLE_INVALID;
        }
        if (descriptor != NA_HANDLE_INVALID)
        {
            (void)_na_handle_close(descriptor);
            descriptor = NA_HANDLE_INVALID;
        }
    };
    auto fail = [&](const char *operation, int error) {
        smoke_printf("system-metrics: endpoint invocation outcomes %s failed error=%d\n", operation, error);
        cleanup();
        return 1;
    };

    auto status = _na_protocol_descriptor_create(&naos::system::ConsoleFrontend::descriptor, &descriptor);
    if (status != NA_STATUS_OK)
        return fail("descriptor create", static_cast<int>(status));
    na_protocol_endpoint_options_t options{};
    options.struct_size = sizeof(options);
    options.client_meta_rights =
        NA_RIGHT_DUPLICATE | NA_RIGHT_TRANSFER | NA_RIGHT_WAIT | NA_RIGHT_INSPECT | NA_RIGHT_METRICS_CONTROL;
    options.server_meta_rights = NA_RIGHT_TRANSFER | NA_RIGHT_WAIT | NA_RIGHT_INSPECT;
    status = _na_protocol_endpoint_create(descriptor, &options, &client_handle, &server_handle);
    (void)_na_handle_close(descriptor);
    descriptor = NA_HANDLE_INVALID;
    if (status != NA_STATUS_OK)
        return fail("endpoint create", static_cast<int>(status));

    naoidl::native_transport transport = make_native_transport();
    naos::system::ConsoleFrontend::client client(transport.async(), client_handle);
    const naos::system::ConsoleFrontend::get_status_request request{};
    std::uint8_t response_bytes[128]{};
    naos::system::ConsoleFrontend::get_status_response response{};
    na_result_frame_t result{};

    status = client.submit_get_status(request, nullptr, 0, &invocation, nullptr, 0);
    if (status != NA_STATUS_OK)
        return fail("submit cancellable invocation", static_cast<int>(status));
    status = _na_invocation_cancel(invocation);
    if (status != NA_STATUS_OK)
        return fail("cancel queued invocation", static_cast<int>(status));
    if (wait_invocation(invocation) != 0)
        return fail("wait cancelled invocation", EIO);
    status = client.take_get_status(invocation, response, response_bytes, sizeof(response_bytes), nullptr, 0, result);
    (void)_na_handle_close(invocation);
    invocation = NA_HANDLE_INVALID;
    if (status != NA_STATUS_OK || result.execution_outcome != NA_EXECUTION_NOT_DELIVERED ||
        result.outcome_reason != NA_OUTCOME_REASON_CANCEL_REQUESTED)
    {
        smoke_printf("system-metrics: cancel result status=%d outcome=%u reason=%u\n", static_cast<int>(status),
                     result.execution_outcome, result.outcome_reason);
        return fail("cancelled invocation result", status == NA_STATUS_OK ? EPROTO : static_cast<int>(status));
    }

    constexpr std::uint64_t operation_budget_us = 100'000;
    status = client.submit_get_status(request, nullptr, 0, &invocation, nullptr, 0, operation_budget_us);
    if (status != NA_STATUS_OK)
        return fail("submit deadline invocation", static_cast<int>(status));
    if (wait_invocation(invocation) != 0)
        return fail("wait deadline invocation", EIO);
    result = {};
    status = client.take_get_status(invocation, response, response_bytes, sizeof(response_bytes), nullptr, 0, result);
    (void)_na_handle_close(invocation);
    invocation = NA_HANDLE_INVALID;
    if (status != NA_STATUS_OK || result.execution_outcome != NA_EXECUTION_NOT_DELIVERED ||
        result.outcome_reason != NA_OUTCOME_REASON_OPERATION_DEADLINE)
    {
        smoke_printf("system-metrics: deadline result status=%d outcome=%u reason=%u\n", static_cast<int>(status),
                     result.execution_outcome, result.outcome_reason);
        return fail("deadline invocation result", status == NA_STATUS_OK ? EPROTO : static_cast<int>(status));
    }

    na_ipc_endpoint_metrics_t metrics{};
    metrics.struct_size = sizeof(metrics);
    metrics.version = NA_IPC_ENDPOINT_METRICS_API_VERSION;
    status = _na_protocol_endpoint_metrics_get(client_handle, &metrics);
    if (status != NA_STATUS_OK || metrics.calls != 2 || metrics.failed_calls != 1 || metrics.timed_out_calls != 1)
        return fail("failure and timeout counters", status == NA_STATUS_OK ? EPROTO : static_cast<int>(status));

    cleanup();
    smoke_log("system-metrics: endpoint invocation outcome metrics PASS\n");
    return 0;
}

int endpoint_backpressure_resource_rollback_smoke()
{
    na_handle_t descriptor = NA_HANDLE_INVALID;
    na_handle_t client = NA_HANDLE_INVALID;
    na_handle_t server = NA_HANDLE_INVALID;
    na_handle_t queued_invocation = NA_HANDLE_INVALID;
    na_handle_t moved_object = NA_HANDLE_INVALID;
    auto cleanup = [&]() {
        if (queued_invocation != NA_HANDLE_INVALID)
        {
            (void)_na_invocation_cancel(queued_invocation);
            (void)wait_invocation(queued_invocation);
            (void)_na_handle_close(queued_invocation);
            queued_invocation = NA_HANDLE_INVALID;
        }
        na_handle_t *handles[] = {&moved_object, &client, &server, &descriptor};
        for (auto *handle : handles)
        {
            if (*handle != NA_HANDLE_INVALID)
            {
                (void)_na_handle_close(*handle);
                *handle = NA_HANDLE_INVALID;
            }
        }
    };
    auto fail = [&](const char *operation, int error) {
        smoke_printf("system-metrics: endpoint backpressure %s failed error=%d\n", operation, error);
        cleanup();
        return 1;
    };

    auto protocol = naos::system::ConsoleFrontend::descriptor;
    protocol.max_resources = 2;
    auto status = _na_protocol_descriptor_create(&protocol, &descriptor);
    if (status != NA_STATUS_OK)
        return fail("descriptor create", static_cast<int>(status));
    na_protocol_endpoint_options_t options{};
    options.struct_size = sizeof(options);
    options.client_meta_rights = NA_RIGHT_DUPLICATE | NA_RIGHT_TRANSFER | NA_RIGHT_WAIT | NA_RIGHT_INSPECT;
    options.server_meta_rights = NA_RIGHT_TRANSFER | NA_RIGHT_WAIT | NA_RIGHT_INSPECT;
    options.max_messages = 2;
    options.max_bytes = 128;
    options.max_resources = 2;
    status = _na_protocol_endpoint_create(descriptor, &options, &client, &server);
    (void)_na_handle_close(descriptor);
    descriptor = NA_HANDLE_INVALID;
    if (status != NA_STATUS_OK)
        return fail("endpoint create", static_cast<int>(status));

    if ((status = _na_memory_create(4096, 0, &moved_object)) != NA_STATUS_OK)
        return fail("create resource fixture", static_cast<int>(status));

    na_submit_frame_t submit{};
    submit.struct_size = sizeof(submit);
    submit.method_id = naos::system::ConsoleFrontend::method_get_status;
    status = _na_invoke_submit(client, &submit, &queued_invocation);
    if (status != NA_STATUS_OK)
        return fail("queue first invocation", static_cast<int>(status));

    na_resource_disposition_t rejected_move{};
    rejected_move.handle = moved_object;
    rejected_move.operation = NA_RESOURCE_MOVE;
    rejected_move.scope = NA_SCOPE_MEMORY_OBJECT;
    submit.resources = reinterpret_cast<std::uint64_t>(&rejected_move);
    submit.resource_count = 1;
    // The rejected submission also races an effectively expired deadline. It
    // was never admitted, so it must remain a backpressure event only.
    submit.operation_budget = 1;
    na_handle_t rejected_invocation = NA_HANDLE_INVALID;
    status = _na_invoke_submit(client, &submit, &rejected_invocation);
    if (status != NA_STATUS_WOULD_BLOCK || rejected_invocation != NA_HANDLE_INVALID)
        return fail("reject full queue without admitting MOVE",
                    status == NA_STATUS_OK ? EPROTO : static_cast<int>(status));

    na_handle_info_t moved_info{};
    moved_info.struct_size = sizeof(moved_info);
    if (_na_handle_get_info(moved_object, &moved_info) != NA_STATUS_OK ||
        moved_info.binding != NA_BINDING_MEMORY_OBJECT || moved_info.scope != NA_SCOPE_MEMORY_OBJECT)
        return fail("preserve rejected MOVE source", EPROTO);

    na_ipc_endpoint_metrics_t metrics{};
    metrics.struct_size = sizeof(metrics);
    metrics.version = NA_IPC_ENDPOINT_METRICS_API_VERSION;
    status = _na_protocol_endpoint_metrics_get(client, &metrics);
    if (status != NA_STATUS_OK || metrics.calls != 1 || metrics.sends != 1 || metrics.blocked_calls != 1 ||
        metrics.failed_calls != 0 || metrics.timed_out_calls != 0)
    {
        smoke_printf("system-metrics: endpoint counters status=%d calls=%llu sends=%llu blocked=%llu failed=%llu "
                     "timed_out=%llu validity=%llu\n",
                     static_cast<int>(status), static_cast<unsigned long long>(metrics.calls),
                     static_cast<unsigned long long>(metrics.sends),
                     static_cast<unsigned long long>(metrics.blocked_calls),
                     static_cast<unsigned long long>(metrics.failed_calls),
                     static_cast<unsigned long long>(metrics.timed_out_calls),
                     static_cast<unsigned long long>(metrics.validity));
        return fail("separate backpressure from accepted calls",
                    status == NA_STATUS_OK ? EPROTO : static_cast<int>(status));
    }

    status = _na_invocation_cancel(queued_invocation);
    if (status != NA_STATUS_OK)
        return fail("cancel queued resource invocation", static_cast<int>(status));
    if (wait_invocation(queued_invocation) != 0)
        return fail("wait canceled resource invocation", EIO);
    na_result_frame_t result{};
    result.struct_size = sizeof(result);
    status = _na_invocation_take_result(queued_invocation, &result);
    (void)_na_handle_close(queued_invocation);
    queued_invocation = NA_HANDLE_INVALID;
    if (status != NA_STATUS_OK || result.execution_outcome != NA_EXECUTION_NOT_DELIVERED ||
        result.outcome_reason != NA_OUTCOME_REASON_CANCEL_REQUESTED)
        return fail("complete queued resource cancellation",
                    status == NA_STATUS_OK ? EPROTO : static_cast<int>(status));

    metrics = {};
    metrics.struct_size = sizeof(metrics);
    metrics.version = NA_IPC_ENDPOINT_METRICS_API_VERSION;
    status = _na_protocol_endpoint_metrics_get(client, &metrics);
    if (status != NA_STATUS_OK || metrics.calls != 1 || metrics.blocked_calls != 1 || metrics.failed_calls != 1 ||
        metrics.timed_out_calls != 0)
    {
        smoke_printf("system-metrics: endpoint final counters status=%d calls=%llu sends=%llu blocked=%llu "
                     "failed=%llu timed_out=%llu validity=%llu\n",
                     static_cast<int>(status), static_cast<unsigned long long>(metrics.calls),
                     static_cast<unsigned long long>(metrics.sends),
                     static_cast<unsigned long long>(metrics.blocked_calls),
                     static_cast<unsigned long long>(metrics.failed_calls),
                     static_cast<unsigned long long>(metrics.timed_out_calls),
                     static_cast<unsigned long long>(metrics.validity));
        return fail("verify accepted/canceled/backpressured counters",
                    status == NA_STATUS_OK ? EPROTO : static_cast<int>(status));
    }

    cleanup();
    smoke_log("system-metrics: endpoint backpressure and resource rollback PASS\n");
    return 0;
}

struct histogram_benchmark_server_context
{
    na_handle_t endpoint = NA_HANDLE_INVALID;
    std::atomic<bool> ready{false};
    int result = 0;
};

constexpr std::uint8_t histogram_transport_probe_request[] = {0x48, 0x49, 0x53, 0x54, 0x01, 0x02, 0x03, 0x04};
constexpr std::uint8_t histogram_transport_probe_response[] = {0x52, 0x45, 0x50, 0x4c, 0x01, 0x02, 0x03, 0x04};

class histogram_benchmark_handler
{
  public:
    void set_dispatch_context(na_handle_t, na_resource_disposition_t *, std::uint64_t, const na_handle_t *,
                              std::uint64_t, std::uint64_t)
    {
    }

    naoidl::dispatch_outcome dispatch_outcome() const { return naoidl::dispatch_outcome::failed; }
    na_outcome_reason_t dispatch_failure_reason() const { return NA_OUTCOME_REASON_PROTOCOL_VIOLATION; }
    std::int64_t dispatch_failure_error() const { return 0; }
    void rollback_dispatch() {}
    void commit_dispatch() {}

    bool get_status(const naos::system::ConsoleFrontend::get_status_request &,
                    naos::system::ConsoleFrontend::get_status_response &response)
    {
        response.rows = 24;
        response.columns = 80;
        response.display_online = 1;
        response.input_online = 1;
        return true;
    }
};

void *histogram_benchmark_server(void *opaque)
{
    auto &context = *static_cast<histogram_benchmark_server_context *>(opaque);
    na_handle_t epoll = NA_HANDLE_INVALID;
    auto status = nao::event_loop::create(epoll);
    if (status != NA_STATUS_OK)
    {
        context.result = static_cast<int>(status);
        context.ready.store(true, std::memory_order_release);
        return nullptr;
    }
    const na_epoll_event_t interest{NA_EPOLL_EVENT_READABLE | NA_EPOLL_EVENT_HANGUP, 0};
    status = nao::event_loop::control(epoll, NA_EPOLL_CTL_ADD, context.endpoint, &interest);
    if (status != NA_STATUS_OK)
    {
        context.result = static_cast<int>(status);
        context.ready.store(true, std::memory_order_release);
        (void)_na_handle_close(epoll);
        return nullptr;
    }
    context.ready.store(true, std::memory_order_release);

    naoidl::native_transport_api api{};
    api.handle_close = [](void *, na_handle_t handle) { return static_cast<na_status_t>(_na_handle_close(handle)); };
    api.handle_get_info = [](void *, na_handle_t handle, na_handle_info_t *info) {
        return static_cast<na_status_t>(_na_handle_get_info(handle, info));
    };
    api.responder_reply = [](void *, na_handle_t responder, const na_reply_frame_t *frame) {
        return static_cast<na_status_t>(_na_responder_reply(responder, frame));
    };
    api.responder_fail = [](void *, na_handle_t responder, const na_fail_frame_t *frame) {
        return static_cast<na_status_t>(_na_responder_fail(responder, frame));
    };
    naoidl::native_transport transport(api);

    std::uint8_t request_bytes[128]{};
    std::uint8_t response_bytes[128]{};
    na_handle_t request_resources[NA_CHANNEL_MAX_RESOURCES]{};
    for (;;)
    {
        na_epoll_event_t observed{};
        std::uint64_t actual = 0;
        status = nao::event_loop::wait(epoll, &observed, 1, actual, nullptr);
        if (status != NA_STATUS_OK)
        {
            context.result = static_cast<int>(status);
            break;
        }
        if ((observed.events & NA_EPOLL_EVENT_HANGUP) != 0)
            break;
        if (actual == 0 || (observed.events & NA_EPOLL_EVENT_READABLE) == 0)
            continue;

        na_channel_receive_frame_t frame{};
        frame.struct_size = sizeof(frame);
        frame.byte_capacity = sizeof(request_bytes);
        frame.resource_capacity = NA_CHANNEL_MAX_RESOURCES;
        frame.bytes = reinterpret_cast<std::uint64_t>(request_bytes);
        frame.resources = reinterpret_cast<std::uint64_t>(request_resources);
        status = _na_channel_receive(context.endpoint, &frame);
        if (status == NA_STATUS_PEER_CLOSED)
            break;
        if (status == NA_STATUS_WOULD_BLOCK)
            continue;
        if (status != NA_STATUS_OK)
        {
            context.result = static_cast<int>(status);
            break;
        }

        if (frame.method_id == naos::system::ConsoleFrontend::method_get_status &&
            frame.actual_bytes == sizeof(histogram_transport_probe_request) &&
            memcmp(request_bytes, histogram_transport_probe_request, sizeof(histogram_transport_probe_request)) == 0)
        {
            na_reply_frame_t reply{};
            reply.struct_size = sizeof(reply);
            reply.bytes = reinterpret_cast<std::uint64_t>(histogram_transport_probe_response);
            reply.byte_count = sizeof(histogram_transport_probe_response);
            status = _na_responder_reply(frame.responder, &reply);
            (void)_na_handle_close(frame.responder);
            if (status != NA_STATUS_OK)
            {
                context.result = static_cast<int>(status);
                break;
            }
            continue;
        }

        histogram_benchmark_handler handler;
        status = naos::system::ConsoleFrontend::server::dispatch(
            handler, transport.responder(), context.endpoint, frame.responder, frame.method_id, request_bytes,
            frame.actual_bytes, request_resources, frame.actual_resources, response_bytes, sizeof(response_bytes),
            nullptr, 0, frame.caller_pid);
        for (std::uint64_t index = 0; index < frame.actual_resources && index < NA_CHANNEL_MAX_RESOURCES; ++index)
        {
            if (request_resources[index] != NA_HANDLE_INVALID)
                (void)_na_handle_close(request_resources[index]);
            request_resources[index] = NA_HANDLE_INVALID;
        }
        if (status != NA_STATUS_OK)
        {
            context.result = static_cast<int>(status);
            break;
        }
    }
    (void)_na_handle_close(epoll);
    return nullptr;
}

std::uint64_t monotonic_time_ns()
{
    timespec now{};
    if (clock_gettime(CLOCK_MONOTONIC, &now) != 0)
        return 0;
    return static_cast<std::uint64_t>(now.tv_sec) * 1'000'000'000 + static_cast<std::uint64_t>(now.tv_nsec);
}

int histogram_benchmark_batch(const naos::system::ConsoleFrontend::client &client, std::uint64_t *samples,
                              std::uint32_t count, std::uint64_t &elapsed_ns)
{
    const auto batch_start_ns = monotonic_time_ns();
    if (batch_start_ns == 0)
        return EIO;
    std::uint8_t response_bytes[128]{};
    for (std::uint32_t index = 0; index < count; ++index)
    {
        const auto start_ns = monotonic_time_ns();
        if (start_ns == 0)
            return EIO;
        na_handle_t invocation = NA_HANDLE_INVALID;
        naos::system::ConsoleFrontend::get_status_request request{};
        auto status = client.submit_get_status(request, nullptr, 0, &invocation, nullptr, 0);
        if (status != NA_STATUS_OK)
            return static_cast<int>(status);
        if (wait_invocation(invocation) != 0)
        {
            (void)_na_handle_close(invocation);
            return EIO;
        }
        naos::system::ConsoleFrontend::get_status_response response{};
        na_result_frame_t result{};
        status =
            client.take_get_status(invocation, response, response_bytes, sizeof(response_bytes), nullptr, 0, result);
        (void)_na_handle_close(invocation);
        if (status != NA_STATUS_OK || result.execution_outcome != NA_EXECUTION_NONE || result.protocol_error != 0 ||
            response.rows != 24 || response.columns != 80 || response.display_online == 0 || response.input_online == 0)
            return status == NA_STATUS_OK ? EPROTO : static_cast<int>(status);
        if (samples != nullptr)
        {
            const auto finish_ns = monotonic_time_ns();
            if (finish_ns <= start_ns)
                return EPROTO;
            samples[index] = finish_ns - start_ns;
        }
    }
    const auto batch_finish_ns = monotonic_time_ns();
    if (batch_finish_ns <= batch_start_ns)
        return EPROTO;
    elapsed_ns = batch_finish_ns - batch_start_ns;
    return 0;
}

int histogram_transport_probe(na_handle_t endpoint)
{
    na_submit_frame_t submit{};
    submit.struct_size = sizeof(submit);
    submit.method_id = naos::system::ConsoleFrontend::method_get_status;
    submit.request = reinterpret_cast<std::uint64_t>(histogram_transport_probe_request);
    submit.request_bytes = sizeof(histogram_transport_probe_request);
    na_handle_t invocation = NA_HANDLE_INVALID;
    auto status = _na_invoke_submit(endpoint, &submit, &invocation);
    if (status != NA_STATUS_OK)
        return static_cast<int>(status);
    const int wait_error = wait_invocation(invocation);
    if (wait_error != 0)
    {
        (void)_na_handle_close(invocation);
        return wait_error;
    }

    std::uint8_t response_bytes[sizeof(histogram_transport_probe_response)]{};
    na_result_frame_t result{};
    result.struct_size = sizeof(result);
    result.bytes = reinterpret_cast<std::uint64_t>(response_bytes);
    result.byte_capacity = sizeof(response_bytes);
    status = _na_invocation_take_result(invocation, &result);
    (void)_na_handle_close(invocation);
    if (status != NA_STATUS_OK)
        return static_cast<int>(status);
    if (result.actual_bytes != sizeof(histogram_transport_probe_response) ||
        result.execution_outcome != NA_EXECUTION_NONE || result.protocol_error != 0 ||
        memcmp(response_bytes, histogram_transport_probe_response, sizeof(response_bytes)) != 0)
        return EPROTO;
    return 0;
}

bool histogram_metrics_snapshot(na_handle_t endpoint, na_ipc_endpoint_metrics_t &metrics)
{
    metrics = {};
    metrics.struct_size = sizeof(metrics);
    metrics.version = NA_IPC_ENDPOINT_METRICS_API_VERSION;
    return _na_protocol_endpoint_metrics_get(endpoint, &metrics) == NA_STATUS_OK;
}

int endpoint_histogram_overhead_smoke()
{
    constexpr std::uint32_t batch_count = 15;
    constexpr std::uint32_t batch_size = 1024;
    constexpr std::uint32_t warmup_count = 64;
    constexpr std::uint32_t total_samples = batch_count * batch_size;
    static std::uint64_t disabled_samples[total_samples];
    static std::uint64_t enabled_samples[total_samples];
    na_handle_t descriptor = NA_HANDLE_INVALID;
    na_handle_t client_handle = NA_HANDLE_INVALID;
    na_handle_t server_handle = NA_HANDLE_INVALID;
    histogram_benchmark_server_context server_context{};
    pthread_t server_thread{};
    bool server_started = false;
    auto cleanup = [&]() {
        if (client_handle != NA_HANDLE_INVALID)
        {
            (void)_na_handle_close(client_handle);
            client_handle = NA_HANDLE_INVALID;
        }
        if (server_started)
        {
            (void)pthread_join(server_thread, nullptr);
            server_started = false;
        }
        if (server_handle != NA_HANDLE_INVALID)
        {
            (void)_na_handle_close(server_handle);
            server_handle = NA_HANDLE_INVALID;
        }
        if (descriptor != NA_HANDLE_INVALID)
        {
            (void)_na_handle_close(descriptor);
            descriptor = NA_HANDLE_INVALID;
        }
    };
    auto fail = [&](const char *operation, int error) {
        smoke_printf("system-metrics: histogram overhead %s failed error=%d\n", operation, error);
        cleanup();
        return 1;
    };

    auto status = _na_protocol_descriptor_create(&naos::system::ConsoleFrontend::descriptor, &descriptor);
    if (status != NA_STATUS_OK)
        return fail("descriptor create", static_cast<int>(status));
    na_protocol_endpoint_options_t options{};
    options.struct_size = sizeof(options);
    options.client_meta_rights =
        NA_RIGHT_DUPLICATE | NA_RIGHT_TRANSFER | NA_RIGHT_WAIT | NA_RIGHT_INSPECT | NA_RIGHT_METRICS_CONTROL;
    options.server_meta_rights = NA_RIGHT_TRANSFER | NA_RIGHT_WAIT | NA_RIGHT_INSPECT;
    status = _na_protocol_endpoint_create(descriptor, &options, &client_handle, &server_handle);
    (void)_na_handle_close(descriptor);
    descriptor = NA_HANDLE_INVALID;
    if (status != NA_STATUS_OK)
        return fail("endpoint create", static_cast<int>(status));
    status = _na_protocol_endpoint_metrics_control(client_handle, NA_IPC_METRICS_HISTOGRAMS_DISABLE);
    if (status != NA_STATUS_OK)
        return fail("disable before warmup", static_cast<int>(status));

    server_context.endpoint = server_handle;
    if (pthread_create(&server_thread, nullptr, histogram_benchmark_server, &server_context) != 0)
        return fail("start responder", EAGAIN);
    server_started = true;
    for (std::uint32_t attempt = 0; attempt < 100 && !server_context.ready.load(std::memory_order_acquire); ++attempt)
        usleep(1'000);
    if (!server_context.ready.load(std::memory_order_acquire))
        return fail("responder startup timeout", ETIMEDOUT);
    if (server_context.result != 0)
        return fail("responder startup", server_context.result);

    naoidl::native_transport transport = make_native_transport();
    naos::system::ConsoleFrontend::client client(transport.async(), client_handle);
    std::uint64_t elapsed_ns = 0;
    auto error = histogram_benchmark_batch(client, nullptr, warmup_count, elapsed_ns);
    if (error != 0)
        return fail("disabled warmup", error);
    na_ipc_endpoint_metrics_t metrics{};
    if (!histogram_metrics_snapshot(client_handle, metrics) ||
        metrics.histogram_samples[NA_IPC_HISTOGRAM_ROUND_TRIP] != 0)
        return fail("disabled histogram sample count", EPROTO);

    status = _na_protocol_endpoint_metrics_control(client_handle, NA_IPC_METRICS_HISTOGRAMS_ENABLE);
    if (status != NA_STATUS_OK)
        return fail("enable warmup", static_cast<int>(status));
    error = histogram_benchmark_batch(client, nullptr, warmup_count, elapsed_ns);
    if (error != 0)
        return fail("enabled warmup", error);
    status = _na_protocol_endpoint_metrics_control(client_handle, NA_IPC_METRICS_HISTOGRAMS_DISABLE);
    if (status != NA_STATUS_OK)
        return fail("disable after warmup", static_cast<int>(status));
    if (!histogram_metrics_snapshot(client_handle, metrics) ||
        metrics.histogram_samples[NA_IPC_HISTOGRAM_ROUND_TRIP] != warmup_count)
        return fail("enabled warmup histogram count", EPROTO);

    std::uint64_t disabled_elapsed_total_ns = 0;
    std::uint64_t enabled_elapsed_total_ns = 0;
    std::uint32_t enabled_samples_completed = warmup_count;
    for (std::uint32_t batch = 0; batch < batch_count; ++batch)
    {
        auto run_disabled_batch = [&]() {
            std::uint64_t elapsed_ns = 0;
            const auto batch_samples = disabled_samples + batch * batch_size;
            const auto batch_error = histogram_benchmark_batch(client, batch_samples, batch_size, elapsed_ns);
            if (batch_error != 0)
                return fail("disabled measurement batch", batch_error);
            disabled_elapsed_total_ns += elapsed_ns;
            if (!histogram_metrics_snapshot(client_handle, metrics) ||
                metrics.histogram_samples[NA_IPC_HISTOGRAM_ROUND_TRIP] != enabled_samples_completed)
                return fail("disabled measurement changed histogram samples", EPROTO);
            return 0;
        };
        auto run_enabled_batch = [&]() {
            status = _na_protocol_endpoint_metrics_control(client_handle, NA_IPC_METRICS_HISTOGRAMS_ENABLE);
            if (status != NA_STATUS_OK)
                return fail("enable measurement", static_cast<int>(status));
            std::uint64_t elapsed_ns = 0;
            const auto batch_samples = enabled_samples + batch * batch_size;
            const auto batch_error = histogram_benchmark_batch(client, batch_samples, batch_size, elapsed_ns);
            if (batch_error != 0)
                return fail("enabled measurement batch", batch_error);
            enabled_elapsed_total_ns += elapsed_ns;
            enabled_samples_completed += batch_size;
            status = _na_protocol_endpoint_metrics_control(client_handle, NA_IPC_METRICS_HISTOGRAMS_DISABLE);
            if (status != NA_STATUS_OK)
                return fail("disable measurement", static_cast<int>(status));
            if (!histogram_metrics_snapshot(client_handle, metrics) ||
                metrics.histogram_samples[NA_IPC_HISTOGRAM_ROUND_TRIP] != enabled_samples_completed)
                return fail("enabled measurement histogram count", EPROTO);
            return 0;
        };

        // Alternate measurement order so a short scheduler or clock-frequency shift does not
        // systematically favor one histogram state.
        if ((batch & 1U) == 0)
        {
            error = run_disabled_batch();
            if (error != 0)
                return error;
            error = run_enabled_batch();
        }
        else
        {
            error = run_enabled_batch();
            if (error != 0)
                return error;
            error = run_disabled_batch();
        }
        if (error != 0)
            return error;
    }

    std::sort(disabled_samples, disabled_samples + total_samples);
    std::sort(enabled_samples, enabled_samples + total_samples);
    constexpr std::uint32_t p95_index = (total_samples * 95 + 99) / 100 - 1;
    const auto disabled_p95 = disabled_samples[p95_index];
    const auto enabled_p95 = enabled_samples[p95_index];
    const auto disabled_rate = total_samples * 1'000'000'000ULL / disabled_elapsed_total_ns;
    const auto enabled_rate = total_samples * 1'000'000'000ULL / enabled_elapsed_total_ns;
    const auto throughput_delta_ns =
        static_cast<std::int64_t>(enabled_elapsed_total_ns) - static_cast<std::int64_t>(disabled_elapsed_total_ns);
    const auto p95_delta_ns = static_cast<std::int64_t>(enabled_p95) - static_cast<std::int64_t>(disabled_p95);
    const auto throughput_regression_basis_points =
        throughput_delta_ns * 10'000 / static_cast<std::int64_t>(enabled_elapsed_total_ns);
    const auto p95_regression_basis_points = p95_delta_ns * 10'000 / static_cast<std::int64_t>(disabled_p95);
    const bool overhead_within_budget =
        throughput_delta_ns * 100 <= static_cast<std::int64_t>(enabled_elapsed_total_ns) * 2 &&
        p95_delta_ns * 100 <= static_cast<std::int64_t>(disabled_p95) * 5;
    if (!overhead_within_budget)
    {
        smoke_printf("system-metrics: histogram overhead exceeds budget throughput_regression_basis_points=%lld "
                     "p95_regression_basis_points=%lld disabled_ops_per_sec=%llu enabled_ops_per_sec=%llu "
                     "disabled_p95_ns=%llu enabled_p95_ns=%llu\n",
                     static_cast<long long>(throughput_regression_basis_points),
                     static_cast<long long>(p95_regression_basis_points),
                     static_cast<unsigned long long>(disabled_rate), static_cast<unsigned long long>(enabled_rate),
                     static_cast<unsigned long long>(disabled_p95), static_cast<unsigned long long>(enabled_p95));
    }

    status = _na_protocol_endpoint_metrics_control(client_handle, NA_IPC_METRICS_HISTOGRAMS_ENABLE);
    if (status != NA_STATUS_OK)
        return fail("enable transport lifecycle probe", static_cast<int>(status));
    error = histogram_transport_probe(client_handle);
    if (error != 0)
        return fail("transport lifecycle probe", error);
    status = _na_protocol_endpoint_metrics_control(client_handle, NA_IPC_METRICS_HISTOGRAMS_DISABLE);
    if (status != NA_STATUS_OK)
        return fail("disable transport lifecycle probe", static_cast<int>(status));
    if (!histogram_metrics_snapshot(client_handle, metrics) ||
        metrics.histogram_samples[NA_IPC_HISTOGRAM_ROUND_TRIP] == 0 ||
        metrics.histogram_samples[NA_IPC_HISTOGRAM_QUEUE_WAIT] == 0 ||
        metrics.histogram_samples[NA_IPC_HISTOGRAM_RECEIVER_WAKEUP] == 0 ||
        metrics.histogram_samples[NA_IPC_HISTOGRAM_MESSAGE_COPY] == 0 ||
        metrics.histogram_samples[NA_IPC_HISTOGRAM_CAPABILITY_TRANSFER] == 0)
        return fail("supported histogram lifecycle samples", EPROTO);
    smoke_printf(
        "system-metrics: histogram overhead measurement complete budget=%s "
        "throughput_regression_basis_points=%lld p95_regression_basis_points=%lld "
        "disabled_ops_per_sec=%llu enabled_ops_per_sec=%llu "
        "disabled_p95_ns=%llu enabled_p95_ns=%llu samples=%llu queue=%llu wakeup=%llu copy=%llu transfer=%llu\n",
        overhead_within_budget ? "met" : "exceeded", static_cast<long long>(throughput_regression_basis_points),
        static_cast<long long>(p95_regression_basis_points), static_cast<unsigned long long>(disabled_rate),
        static_cast<unsigned long long>(enabled_rate), static_cast<unsigned long long>(disabled_p95),
        static_cast<unsigned long long>(enabled_p95),
        static_cast<unsigned long long>(metrics.histogram_samples[NA_IPC_HISTOGRAM_ROUND_TRIP]),
        static_cast<unsigned long long>(metrics.histogram_samples[NA_IPC_HISTOGRAM_QUEUE_WAIT]),
        static_cast<unsigned long long>(metrics.histogram_samples[NA_IPC_HISTOGRAM_RECEIVER_WAKEUP]),
        static_cast<unsigned long long>(metrics.histogram_samples[NA_IPC_HISTOGRAM_MESSAGE_COPY]),
        static_cast<unsigned long long>(metrics.histogram_samples[NA_IPC_HISTOGRAM_CAPABILITY_TRANSFER]));

    cleanup();
    if (server_context.result != 0)
        return fail("responder shutdown", server_context.result);
    return 0;
}

int system_metrics_smoke()
{
    constexpr uint32_t memory_probe_count = 8;
    constexpr uint32_t channel_probe_count = 32;
    na_handle_t system = NA_HANDLE_INVALID;
    na_handle_t system_info = NA_HANDLE_INVALID;
    na_handle_t buffer = NA_HANDLE_INVALID;
    na_handle_t process = NA_HANDLE_INVALID;
    na_handle_t topology_invocation = NA_HANDLE_INVALID;
    system_metrics_futex_context blocked_context{};
    pthread_t blocked_thread{};
    bool blocked_thread_started = false;
    na_handle_t memory_probes[memory_probe_count];
    na_memory_map_frame_t memory_probe_mappings[memory_probe_count]{};
    bool memory_probe_mapped[memory_probe_count]{};
    na_handle_t channel_probes[channel_probe_count][2];
    uint64_t *cpu_accounted_before = nullptr;
    for (uint32_t index = 0; index < memory_probe_count; ++index)
        memory_probes[index] = NA_HANDLE_INVALID;
    for (uint32_t index = 0; index < channel_probe_count; ++index)
        channel_probes[index][0] = channel_probes[index][1] = NA_HANDLE_INVALID;
    std::uint8_t *wire = nullptr;
    na_memory_map_frame_t mapping{};
    bool mapped = false;
    auto unmap_memory_probe = [&](uint32_t index) {
        if (!memory_probe_mapped[index])
            return NA_STATUS_OK;
        na_memory_unmap_frame_t unmap{};
        unmap.struct_size = sizeof(unmap);
        unmap.address = memory_probe_mappings[index].address;
        unmap.length = memory_probe_mappings[index].length;
        const auto status = _na_memory_unmap(&unmap);
        if (status == NA_STATUS_OK)
            memory_probe_mapped[index] = false;
        return status;
    };
    auto cleanup = [&]() {
        if (mapped)
        {
            na_memory_unmap_frame_t unmap{};
            unmap.struct_size = sizeof(unmap);
            unmap.address = mapping.address;
            unmap.length = mapping.length;
            (void)_na_memory_unmap(&unmap);
            mapped = false;
        }
        for (uint32_t index = 0; index < memory_probe_count; ++index)
            (void)unmap_memory_probe(index);
        for (uint32_t index = 0; index < channel_probe_count; ++index)
            for (uint32_t endpoint = 0; endpoint < 2; ++endpoint)
                if (channel_probes[index][endpoint] != NA_HANDLE_INVALID)
                {
                    (void)_na_handle_close(channel_probes[index][endpoint]);
                    channel_probes[index][endpoint] = NA_HANDLE_INVALID;
                }
        for (uint32_t index = 0; index < memory_probe_count; ++index)
            if (memory_probes[index] != NA_HANDLE_INVALID)
            {
                (void)_na_handle_close(memory_probes[index]);
                memory_probes[index] = NA_HANDLE_INVALID;
            }
        if (blocked_thread_started)
        {
            __atomic_store_n(&blocked_context.value, 1, __ATOMIC_RELEASE);
            (void)_s_futex(const_cast<int *>(&blocked_context.value), 1, 1, nullptr);
            (void)pthread_join(blocked_thread, nullptr);
            blocked_thread_started = false;
        }
        if (process != NA_HANDLE_INVALID)
        {
            (void)naos_handle_close(process);
            process = NA_HANDLE_INVALID;
        }
        if (topology_invocation != NA_HANDLE_INVALID)
        {
            (void)naos_handle_close(topology_invocation);
            topology_invocation = NA_HANDLE_INVALID;
        }
        if (buffer != NA_HANDLE_INVALID)
        {
            (void)naos_handle_close(buffer);
            buffer = NA_HANDLE_INVALID;
        }
        if (system_info != NA_HANDLE_INVALID)
        {
            (void)naos_handle_close(system_info);
            system_info = NA_HANDLE_INVALID;
        }
        if (system != NA_HANDLE_INVALID)
        {
            (void)naos_handle_close(system);
            system = NA_HANDLE_INVALID;
        }
        free(wire);
        wire = nullptr;
        free(cpu_accounted_before);
        cpu_accounted_before = nullptr;
    };
    auto fail = [&](const char *operation, int error) {
        smoke_printf("system-metrics: %s failed error=%d\n", operation, error);
        cleanup();
        return 1;
    };
    auto read_status = [&](na_system_status_t &snapshot) {
        snapshot = {};
        snapshot.struct_size = sizeof(snapshot);
        snapshot.version = NA_SYSTEM_STATUS_API_VERSION;
        return naos_system_status_get(system, &snapshot);
    };

    if (const auto error = naos_system_status_open(&system); error != 0)
        return fail("open SystemStatus", error);

    na_system_status_t status{};
    status.struct_size = sizeof(status);
    status.version = NA_SYSTEM_STATUS_API_VERSION;
    if (const auto error = naos_system_status_get(system, &status); error != 0)
        return fail("get SystemStatus", error);

    na_handle_t inspect_only_source = NA_HANDLE_INVALID;
    na_handle_t inspect_only = NA_HANDLE_INVALID;
    if (const auto error = naos_system_status_open(&inspect_only_source); error != 0)
        return fail("reopen SystemStatus for permission check", error);
    na_handle_restriction_t inspect_only_restriction{};
    inspect_only_restriction.struct_size = sizeof(inspect_only_restriction);
    inspect_only_restriction.flags = NA_RESTRICTION_PROTOCOL_RIGHTS;
    inspect_only_restriction.protocol_rights = NA_PROTOCOL_RIGHT_INVOKE | NA_SYSTEM_STATUS_RIGHT_INSPECT;
    const auto restrict_status = _na_handle_restrict(inspect_only_source, &inspect_only_restriction, &inspect_only);
    if (restrict_status != NA_STATUS_OK)
    {
        (void)naos_handle_close(inspect_only_source);
        return fail("restrict SystemStatus for permission check", EIO);
    }
    na_system_process_list_t denied_process_list{};
    denied_process_list.struct_size = sizeof(denied_process_list);
    denied_process_list.version = NA_SYSTEM_PROCESS_LIST_API_VERSION;
    const int denied_list_error = naos_system_status_list_processes(inspect_only, &denied_process_list);
    naos_system_process_list_close(&denied_process_list);
    (void)naos_handle_close(inspect_only);
    if (denied_list_error != EACCES)
        return fail("SystemStatus inspect must not enumerate processes", denied_list_error);

    if (status.sample_sequence == 0 || status.sample_time_ns == 0 || status.page_size == 0 || status.cpu_count == 0 ||
        (status.flags & NA_SYSTEM_STATUS_FLAG_HAS_VM_COUNTERS) == 0 ||
        (status.flags & NA_SYSTEM_STATUS_FLAG_HAS_DMA_PINNED_PAGES) == 0 ||
        (status.flags & NA_SYSTEM_STATUS_FLAG_HAS_PHYSICAL_PAGE_CATEGORIES) == 0)
        return fail("validate SystemStatus header and validity flags", EPROTO);

    // Keep several MemoryObjects live together, seal them into shared physical
    // pages, map and read every page, then release them in an alternating order.
    // This checks both kernel object storage and page-backed allocator counters.
    const auto memory_before = status;
    const uint64_t memory_object_bytes = status.page_size * 2 + 1;
    constexpr uint64_t memory_probe_pages_per_object = 3;
    constexpr uint64_t expected_live_shared_pages = memory_probe_count * memory_probe_pages_per_object;
    const auto total_buddy_frees = [](const na_system_status_t &snapshot) {
        uint64_t total = 0;
        for (uint32_t order = 0; order < NA_SYSTEM_BUDDY_ORDER_COUNT; ++order)
        {
            if (snapshot.buddy_frees[order] > UINT64_MAX - total)
                return UINT64_MAX;
            total += snapshot.buddy_frees[order];
        }
        return total;
    };
    for (uint32_t index = 0; index < memory_probe_count; ++index)
    {
        const auto create_status =
            _na_memory_create(memory_object_bytes, NA_MEMORY_FLAG_SEALABLE, &memory_probes[index]);
        if (create_status != NA_STATUS_OK)
            return fail("allocate buddy lifecycle MemoryObject", static_cast<int>(create_status));
    }
    na_system_status_t memory_created{};
    if (const auto error = read_status(memory_created); error != 0)
        return fail("snapshot created MemoryObjects", error);
    if (memory_created.buddy_allocations[0] <= memory_before.buddy_allocations[0] ||
        memory_created.kernel_heap_pages < memory_before.kernel_heap_pages + memory_probe_count * 2)
    {
        smoke_printf("system-metrics: MemoryObject metadata before/created order0=%llu/%llu heap_pages=%llu/%llu\n",
                     static_cast<unsigned long long>(memory_before.buddy_allocations[0]),
                     static_cast<unsigned long long>(memory_created.buddy_allocations[0]),
                     static_cast<unsigned long long>(memory_before.kernel_heap_pages),
                     static_cast<unsigned long long>(memory_created.kernel_heap_pages));
        return fail("MemoryObject metadata did not reach page allocator", EPROTO);
    }

    for (uint32_t index = 0; index < memory_probe_count; ++index)
    {
        if (seal_memory_object(memory_probes[index]) != 0)
            return fail("seal allocator lifecycle MemoryObject", EIO);
        auto &probe_mapping = memory_probe_mappings[index];
        probe_mapping.struct_size = sizeof(probe_mapping);
        probe_mapping.flags = NA_MEMORY_MAP_READ | NA_MEMORY_MAP_SHARED | NA_MEMORY_MAP_IMMUTABLE;
        probe_mapping.object = memory_probes[index];
        probe_mapping.length = memory_object_bytes;
        if (_na_memory_map(&probe_mapping) != NA_STATUS_OK || probe_mapping.address == 0)
            return fail("map buddy lifecycle MemoryObject", EIO);
        memory_probe_mapped[index] = true;
        const auto *const probe_bytes = reinterpret_cast<const volatile uint8_t *>(
            static_cast<uintptr_t>(probe_mapping.address + probe_mapping.data_offset));
        for (uint64_t page = 0; page < memory_probe_pages_per_object; ++page)
            if (probe_bytes[page * status.page_size] != 0)
                return fail("sealed MemoryObject page did not preserve zero-fill", EPROTO);
    }
    na_system_status_t memory_held{};
    if (const auto error = read_status(memory_held); error != 0)
        return fail("snapshot held buddy lifecycle objects", error);
    if (memory_held.buddy_allocations[0] <= memory_before.buddy_allocations[0] ||
        (memory_held.flags & NA_SYSTEM_STATUS_FLAG_HAS_PHYSICAL_PAGE_CATEGORIES) == 0 ||
        memory_held.shared_memory_owned_pages < memory_before.shared_memory_owned_pages + expected_live_shared_pages)
    {
        smoke_printf("system-metrics: MemoryObject backing before/held shared_pages=%llu/%llu order0=%llu/%llu "
                     "flags=%llx\n",
                     static_cast<unsigned long long>(memory_before.shared_memory_owned_pages),
                     static_cast<unsigned long long>(memory_held.shared_memory_owned_pages),
                     static_cast<unsigned long long>(memory_before.buddy_allocations[0]),
                     static_cast<unsigned long long>(memory_held.buddy_allocations[0]),
                     static_cast<unsigned long long>(memory_held.flags));
        return fail("MemoryObject allocation did not reach page allocator", EPROTO);
    }

    for (uint32_t index = 0; index < memory_probe_count; index += 2)
    {
        if (unmap_memory_probe(index) != NA_STATUS_OK)
            return fail("unmap interleaved MemoryObject", EIO);
        const auto close_status = _na_handle_close(memory_probes[index]);
        memory_probes[index] = NA_HANDLE_INVALID;
        if (close_status != NA_STATUS_OK)
            return fail("close interleaved MemoryObject", static_cast<int>(close_status));
    }
    na_system_status_t memory_fragmented{};
    if (const auto error = read_status(memory_fragmented); error != 0)
        return fail("snapshot interleaved buddy frees", error);
    constexpr uint64_t remaining_shared_pages = memory_probe_count / 2 * memory_probe_pages_per_object;
    if (total_buddy_frees(memory_fragmented) <= total_buddy_frees(memory_held) ||
        (memory_fragmented.flags & NA_SYSTEM_STATUS_FLAG_HAS_PHYSICAL_PAGE_CATEGORIES) == 0 ||
        memory_fragmented.shared_memory_owned_pages <
            memory_before.shared_memory_owned_pages + remaining_shared_pages ||
        memory_held.shared_memory_owned_pages < remaining_shared_pages ||
        memory_fragmented.shared_memory_owned_pages > memory_held.shared_memory_owned_pages - remaining_shared_pages)
    {
        smoke_printf("system-metrics: MemoryObject interleaved frees=%llu/%llu shared_pages=%llu/%llu/%llu\n",
                     static_cast<unsigned long long>(total_buddy_frees(memory_held)),
                     static_cast<unsigned long long>(total_buddy_frees(memory_fragmented)),
                     static_cast<unsigned long long>(memory_before.shared_memory_owned_pages),
                     static_cast<unsigned long long>(memory_held.shared_memory_owned_pages),
                     static_cast<unsigned long long>(memory_fragmented.shared_memory_owned_pages));
        return fail("interleaved MemoryObject release did not reach buddy allocator", EPROTO);
    }
    for (uint32_t index = 1; index < memory_probe_count; index += 2)
    {
        if (unmap_memory_probe(index) != NA_STATUS_OK)
            return fail("unmap remaining MemoryObject", EIO);
        const auto close_status = _na_handle_close(memory_probes[index]);
        memory_probes[index] = NA_HANDLE_INVALID;
        if (close_status != NA_STATUS_OK)
            return fail("close remaining MemoryObject", static_cast<int>(close_status));
    }
    na_system_status_t memory_released{};
    if (const auto error = read_status(memory_released); error != 0)
        return fail("snapshot released buddy lifecycle objects", error);
    if (total_buddy_frees(memory_released) <= total_buddy_frees(memory_fragmented) ||
        memory_released.kernel_heap_pages >= memory_created.kernel_heap_pages ||
        (memory_released.flags & NA_SYSTEM_STATUS_FLAG_HAS_PHYSICAL_PAGE_CATEGORIES) == 0 ||
        memory_fragmented.shared_memory_owned_pages < remaining_shared_pages ||
        memory_released.shared_memory_owned_pages >
            memory_fragmented.shared_memory_owned_pages - remaining_shared_pages)
    {
        smoke_printf("system-metrics: MemoryObject backing before/released shared_pages=%llu/%llu "
                     "fragmented=%llu heap_pages_created/released=%llu/%llu\n",
                     static_cast<unsigned long long>(memory_before.shared_memory_owned_pages),
                     static_cast<unsigned long long>(memory_released.shared_memory_owned_pages),
                     static_cast<unsigned long long>(memory_fragmented.shared_memory_owned_pages),
                     static_cast<unsigned long long>(memory_created.kernel_heap_pages),
                     static_cast<unsigned long long>(memory_released.kernel_heap_pages));
        return fail("MemoryObject release did not return allocator pages", EPROTO);
    }

    // Repeatedly create and destroy paired channel endpoints. This drives the
    // kernel object/slab caches through both allocation and free paths without
    // retaining endpoint capabilities after the probe.
    na_system_status_t slab_before{};
    if (const auto error = read_status(slab_before); error != 0)
        return fail("snapshot slab counters before churn", error);
    for (uint32_t index = 0; index < channel_probe_count; ++index)
    {
        const auto create_status = _na_channel_create(nullptr, &channel_probes[index][0], &channel_probes[index][1]);
        if (create_status != NA_STATUS_OK)
            return fail("create channel for slab churn", static_cast<int>(create_status));
    }
    for (uint32_t index = 0; index < channel_probe_count; ++index)
        for (uint32_t endpoint = 0; endpoint < 2; ++endpoint)
        {
            const auto close_status = _na_handle_close(channel_probes[index][endpoint]);
            channel_probes[index][endpoint] = NA_HANDLE_INVALID;
            if (close_status != NA_STATUS_OK)
                return fail("close channel for slab churn", static_cast<int>(close_status));
        }
    na_system_status_t slab_after{};
    if (const auto error = read_status(slab_after); error != 0)
        return fail("snapshot slab counters after churn", error);
    uint64_t slab_allocations = 0;
    uint64_t slab_frees = 0;
    for (uint64_t index = 0; index < slab_after.slab_cache_count; ++index)
    {
        const auto &current = slab_after.slab_caches[index];
        const na_slab_cache_status_t *previous = nullptr;
        for (uint64_t old_index = 0; old_index < slab_before.slab_cache_count; ++old_index)
        {
            const auto &candidate = slab_before.slab_caches[old_index];
            if (candidate.object_size == current.object_size &&
                strncmp(candidate.name, current.name, sizeof(current.name)) == 0)
            {
                previous = &candidate;
                break;
            }
        }
        if (previous != nullptr)
        {
            if (current.allocations < previous->allocations || current.frees < previous->frees)
                return fail("slab counters moved backwards", EPROTO);
            const auto allocation_delta = current.allocations - previous->allocations;
            const auto free_delta = current.frees - previous->frees;
            if (previous->active_objects > UINT64_MAX - allocation_delta ||
                free_delta > previous->active_objects + allocation_delta ||
                current.active_objects != previous->active_objects + allocation_delta - free_delta)
                return fail("slab active-object lifecycle disagrees with alloc/free counters", EPROTO);
            slab_allocations += allocation_delta;
            slab_frees += free_delta;
        }
        else
        {
            slab_allocations += current.allocations;
            slab_frees += current.frees;
        }
    }
    if ((slab_after.flags & NA_SYSTEM_STATUS_FLAG_HAS_SLAB_STATS) == 0 || slab_allocations == 0 || slab_frees == 0)
        return fail("channel churn did not exercise slab allocation and release", EPROTO);
    status = slab_after;

    const auto cow_faults_before = status.cow_faults;
    void *cow_page = mmap(nullptr, status.page_size, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (cow_page == MAP_FAILED)
        return fail("allocate private COW witness page", errno);
    auto *cow_bytes = static_cast<volatile std::uint8_t *>(cow_page);
    cow_bytes[0] = 0x11;
    const pid_t cow_child = fork();
    if (cow_child == 0)
    {
        cow_bytes[0] = 0x22;
        _exit(cow_bytes[0] == 0x22 ? 0 : 1);
    }
    if (cow_child < 0)
    {
        (void)munmap(cow_page, status.page_size);
        return fail("fork COW witness child", errno);
    }
    int cow_child_status = 0;
    const pid_t cow_waited = waitpid(cow_child, &cow_child_status, 0);
    const bool cow_child_passed =
        cow_waited == cow_child && WIFEXITED(cow_child_status) && WEXITSTATUS(cow_child_status) == 0;
    const bool cow_parent_unchanged = cow_bytes[0] == 0x11;
    (void)munmap(cow_page, status.page_size);
    if (!cow_child_passed || !cow_parent_unchanged)
        return fail("validate COW isolation witness", EPROTO);
    status.struct_size = sizeof(status);
    status.version = NA_SYSTEM_STATUS_API_VERSION;
    if (const auto error = naos_system_status_get(system, &status); error != 0)
        return fail("refresh SystemStatus after COW witness", error);
    if (status.cow_faults <= cow_faults_before)
        return fail("COW witness did not increment the fault counter", EPROTO);

    uint64_t category_pages = 0;
    if ((status.flags & NA_SYSTEM_STATUS_FLAG_HAS_PHYSICAL_PAGE_CATEGORIES) != 0)
    {
        const uint64_t categories[] = {status.kernel_heap_pages,         status.kernel_stack_owned_pages,
                                       status.page_table_pages,          status.user_anonymous_owned_pages,
                                       status.shared_memory_owned_pages, status.kernel_other_pages};
        for (const auto pages : categories)
        {
            if (pages > UINT64_MAX - category_pages)
                return fail("sum physical page categories", EOVERFLOW);
            category_pages += pages;
        }
        if (status.usable_pages < status.free_pages || category_pages != status.usable_pages - status.free_pages)
            return fail("physical page categories do not match allocated pages", EPROTO);
    }

    constexpr uint64_t name_buffer_size = 4096;
    if (status.cpu_count > (UINT64_MAX - name_buffer_size) / sizeof(na_cpu_status_t))
        return fail("size CPU snapshot buffer", EOVERFLOW);
    const uint64_t cpu_bytes = status.cpu_count * sizeof(na_cpu_status_t);
    const uint64_t buffer_size = cpu_bytes + name_buffer_size;
    if (const auto result = _na_memory_create(buffer_size, 0, &buffer); result != NA_STATUS_OK)
        return fail("create snapshot MemoryObject", static_cast<int>(result));
    na_handle_info_t buffer_info{};
    buffer_info.struct_size = sizeof(buffer_info);
    if (_na_handle_get_info(buffer, &buffer_info) != NA_STATUS_OK || buffer_info.binding != NA_BINDING_MEMORY_OBJECT ||
        buffer_info.scope != NA_SCOPE_MEMORY_OBJECT || buffer_info.view_length < buffer_size ||
        (buffer_info.meta_rights & NA_RIGHT_TRANSFER) == 0 ||
        (buffer_info.protocol_rights & (NA_MEMORY_RIGHT_MAP | NA_MEMORY_RIGHT_WRITE)) !=
            (NA_MEMORY_RIGHT_MAP | NA_MEMORY_RIGHT_WRITE))
        return fail("validate snapshot MemoryObject capability", EPROTO);

    mapping.struct_size = sizeof(mapping);
    mapping.flags = NA_MEMORY_MAP_READ | NA_MEMORY_MAP_WRITE | NA_MEMORY_MAP_SHARED;
    mapping.length = buffer_size;
    mapping.object = buffer;
    if (_na_memory_map(&mapping) != NA_STATUS_OK || mapping.address == 0)
        return fail("map snapshot MemoryObject", EFAULT);
    mapped = true;
    auto *base = reinterpret_cast<uint8_t *>(mapping.address + mapping.data_offset);
    auto *cpu_records = reinterpret_cast<na_cpu_status_t *>(base);
    auto *name_buffer = base + cpu_bytes;

    na_system_cpu_list_t cpu_list{};
    cpu_list.struct_size = sizeof(cpu_list);
    cpu_list.version = NA_SYSTEM_CPU_LIST_API_VERSION;
    if (const auto error = naos_system_status_cpus_get(system, buffer, buffer_size, &cpu_list); error != 0)
        return fail("read per-CPU snapshot", error);
    if (cpu_list.count != status.cpu_count || cpu_list.required_bytes != cpu_bytes || cpu_list.sample_sequence == 0 ||
        cpu_list.sample_time_ns == 0)
        return fail("validate per-CPU snapshot header", EPROTO);
    for (uint64_t index = 0; index < cpu_list.count; ++index)
    {
        const auto &cpu = cpu_records[index];
        const bool cpu_time_valid = (cpu.validity & NA_CPU_STATUS_VALIDITY_HAS_CPU_TIME) != 0;
        const bool scheduler_time_valid = (cpu.validity & NA_CPU_STATUS_VALIDITY_HAS_SCHEDULER_TIME) != 0;
        const uint64_t cpu_time_buckets[] = {cpu.user_time_ns, cpu.kernel_time_ns, cpu.irq_time_ns, cpu.idle_time_ns};
        uint64_t accounted_time_ns = 0;
        for (const auto bucket_ns : cpu_time_buckets)
        {
            if (bucket_ns > UINT64_MAX - accounted_time_ns)
                return fail("sum per-CPU time buckets", EOVERFLOW);
            accounted_time_ns += bucket_ns;
        }
        if (cpu.sample_time_ns == 0 ||
            (scheduler_time_valid && (!cpu_time_valid || cpu.scheduler_time_ns > cpu.kernel_time_ns)) ||
            (cpu_time_valid && (accounted_time_ns == 0 || accounted_time_ns > cpu.sample_time_ns)) ||
            (cpu_time_valid && cpu.schedule_count != 0 && !scheduler_time_valid))
        {
            smoke_printf(
                "system-metrics: invalid CPU time cpu=%llu sample_ns=%llu accounted_ns=%llu scheduler_ns=%llu "
                "kernel_ns=%llu validity=%llx\n",
                static_cast<unsigned long long>(cpu.cpu_id), static_cast<unsigned long long>(cpu.sample_time_ns),
                static_cast<unsigned long long>(accounted_time_ns),
                static_cast<unsigned long long>(cpu.scheduler_time_ns),
                static_cast<unsigned long long>(cpu.kernel_time_ns), static_cast<unsigned long long>(cpu.validity));
            return fail("validate per-CPU time counters", EPROTO);
        }
    }

    cpu_accounted_before = static_cast<uint64_t *>(calloc(cpu_list.count, sizeof(uint64_t)));
    if (cpu_accounted_before == nullptr)
        return fail("allocate CPU accounting baseline", ENOMEM);
    for (uint64_t index = 0; index < cpu_list.count; ++index)
    {
        const auto &cpu = cpu_records[index];
        cpu_accounted_before[index] = cpu.user_time_ns + cpu.kernel_time_ns + cpu.irq_time_ns + cpu.idle_time_ns;
    }

    // Keep two CPU-bound workers runnable across several timer intervals and
    // verify that the per-CPU mutually exclusive time buckets advance under
    // load, not just that a boot-time snapshot has plausible fields.
    std::atomic<bool> stop_cpu_load{false};
    pthread_t cpu_workers[2]{};
    uint32_t cpu_workers_created = 0;
    for (; cpu_workers_created < 2; ++cpu_workers_created)
    {
        if (pthread_create(&cpu_workers[cpu_workers_created], nullptr, system_metrics_cpu_load_worker,
                           &stop_cpu_load) != 0)
        {
            stop_cpu_load.store(true, std::memory_order_relaxed);
            for (uint32_t index = 0; index < cpu_workers_created; ++index)
                (void)pthread_join(cpu_workers[index], nullptr);
            return fail("start CPU accounting load workers", EAGAIN);
        }
    }
    timespec cpu_load_duration{0, 250000000};
    while (nanosleep(&cpu_load_duration, &cpu_load_duration) != 0 && errno == EINTR)
    {
    }
    stop_cpu_load.store(true, std::memory_order_relaxed);
    for (uint32_t index = 0; index < cpu_workers_created; ++index)
        if (pthread_join(cpu_workers[index], nullptr) != 0)
            return fail("join CPU accounting load worker", EIO);

    cpu_list = {};
    cpu_list.struct_size = sizeof(cpu_list);
    cpu_list.version = NA_SYSTEM_CPU_LIST_API_VERSION;
    if (const auto error = naos_system_status_cpus_get(system, buffer, buffer_size, &cpu_list); error != 0)
        return fail("read per-CPU snapshot after load", error);
    if (cpu_list.count != status.cpu_count || cpu_list.required_bytes != cpu_bytes)
        return fail("validate per-CPU snapshot after load", EPROTO);
    uint64_t cpu_accounted_delta_ns = 0;
    for (uint64_t index = 0; index < cpu_list.count; ++index)
    {
        const auto &cpu = cpu_records[index];
        const uint64_t accounted_ns = cpu.user_time_ns + cpu.kernel_time_ns + cpu.irq_time_ns + cpu.idle_time_ns;
        if (accounted_ns < cpu_accounted_before[index] || accounted_ns > cpu.sample_time_ns ||
            cpu.scheduler_time_ns > cpu.kernel_time_ns)
            return fail("validate per-CPU accounting under load", EPROTO);
        cpu_accounted_delta_ns += accounted_ns - cpu_accounted_before[index];
    }
    if (cpu_accounted_delta_ns == 0)
        return fail("CPU load did not advance per-CPU time buckets", EPROTO);
    smoke_printf("system-metrics: cpu-load accounting PASS accounted_delta_ns=%llu\n",
                 static_cast<unsigned long long>(cpu_accounted_delta_ns));

    na_system_process_list_t process_list{};
    process_list.struct_size = sizeof(process_list);
    process_list.version = NA_SYSTEM_PROCESS_LIST_API_VERSION;
    uint64_t cursor = 0;
    bool found_self = false;
    do
    {
        process_list.after_pid = cursor;
        const auto error = naos_system_status_list_processes(system, &process_list);
        if (error != 0)
        {
            naos_system_process_list_close(&process_list);
            return fail("list processes", error);
        }
        for (uint32_t index = 0; index < process_list.count; ++index)
        {
            if (process_list.entries[index].pid == static_cast<uint64_t>(getpid()))
            {
                process = process_list.entries[index].handle;
                process_list.entries[index].handle = NA_HANDLE_INVALID;
                found_self = true;
                break;
            }
        }
        const auto next = process_list.next_after_pid;
        naos_system_process_list_close(&process_list);
        if (found_self || next == 0)
            break;
        if (next <= cursor)
            return fail("advance process list cursor", EPROTO);
        cursor = next;
    } while (true);
    if (!found_self || process == NA_HANDLE_INVALID)
        return fail("find own Process capability", ESRCH);

    na_handle_info_t process_handle_info{};
    process_handle_info.struct_size = sizeof(process_handle_info);
    if (_na_handle_get_info(process, &process_handle_info) != NA_STATUS_OK ||
        process_handle_info.scope != NA_SCOPE_PROCESS ||
        process_handle_info.meta_rights != (NA_RIGHT_TRANSFER | NA_RIGHT_INSPECT) ||
        process_handle_info.protocol_rights != (NA_PROTOCOL_RIGHT_INVOKE | NA_PROCESS_RIGHT_INSPECT))
        return fail("process list must return inspect-only Process capabilities", EACCES);

    na_process_status_t process_status{};
    process_status.struct_size = sizeof(process_status);
    process_status.version = NA_PROCESS_STATUS_API_VERSION;
    if (const auto error = naos_process_status_get(process, &process_status, buffer, name_buffer, name_buffer_size);
        error != 0)
        return fail("get own Process status", error);
    if (process_status.pid != static_cast<uint64_t>(getpid()) || process_status.live_thread_count == 0 ||
        (process_status.validity & NA_PROCESS_STATUS_VALIDITY_HAS_INSTANCE_ID) == 0 ||
        (process_status.validity & NA_PROCESS_STATUS_VALIDITY_HAS_START_TIME) == 0)
        return fail("validate own Process status", EPROTO);

    auto *thread_list = static_cast<na_process_thread_list_t *>(calloc(1, sizeof(na_process_thread_list_t)));
    if (thread_list == nullptr)
        return fail("allocate Thread status list", ENOMEM);
    thread_list->struct_size = sizeof(*thread_list);
    thread_list->version = NA_PROCESS_THREAD_LIST_API_VERSION;
    const auto thread_error = naos_process_thread_list_get(process, buffer, name_buffer, name_buffer_size, thread_list);
    if (thread_error != 0)
    {
        free(thread_list);
        return fail("get own Thread statuses", thread_error);
    }
    bool threads_valid =
        thread_list->count != 0 && thread_list->sample_sequence != 0 && thread_list->sample_time_ns != 0;
    const auto main_tid = static_cast<uint64_t>(_s_current_tid());
    na_thread_status_t main_thread_before{};
    bool found_main_thread = false;
    if (!threads_valid)
        smoke_printf("system-metrics: invalid Thread list count=%u sequence=%llu sample_ns=%llu\n", thread_list->count,
                     static_cast<unsigned long long>(thread_list->sample_sequence),
                     static_cast<unsigned long long>(thread_list->sample_time_ns));
    for (uint32_t index = 0; index < thread_list->count; ++index)
    {
        const auto &thread = thread_list->entries[index];
        const bool wait_reason_valid = (thread.validity & NA_THREAD_STATUS_VALIDITY_HAS_WAIT_REASON) != 0 &&
                                       thread.wait_reason <= NA_BLOCK_REASON_OTHER;
        if (!wait_reason_valid)
            smoke_printf("system-metrics: invalid Thread tid=%llu wait_reason=%llu validity=%llx\n",
                         static_cast<unsigned long long>(thread.tid),
                         static_cast<unsigned long long>(thread.wait_reason),
                         static_cast<unsigned long long>(thread.validity));
        threads_valid &= wait_reason_valid;
        if (thread.tid == main_tid)
        {
            main_thread_before = thread;
            found_main_thread = true;
        }
    }
    threads_valid &= found_main_thread;
    if (!threads_valid)
    {
        free(thread_list);
        return fail("validate own Thread status fields", EPROTO);
    }
    auto thread_accounted_state_ns = [](const na_thread_status_t &thread, uint64_t &accounted_ns) {
        if (thread.user_time_us > UINT64_MAX - thread.system_time_us)
            return false;
        const auto cpu_time_us = thread.user_time_us + thread.system_time_us;
        if (cpu_time_us > UINT64_MAX / 1'000)
            return false;
        const auto cpu_time_ns = cpu_time_us * 1'000;
        if (cpu_time_ns > UINT64_MAX - thread.runnable_time_ns ||
            cpu_time_ns + thread.runnable_time_ns > UINT64_MAX - thread.blocked_time_ns)
            return false;
        accounted_ns = cpu_time_ns + thread.runnable_time_ns + thread.blocked_time_ns;
        return true;
    };
    uint64_t main_thread_before_ns = 0;
    if (!thread_accounted_state_ns(main_thread_before, main_thread_before_ns))
    {
        free(thread_list);
        return fail("sum initial ThreadStatus state intervals", EOVERFLOW);
    }
    const auto thread_state_baseline_ns = thread_list->sample_time_ns;

    na_system_status_t stack_before{};
    if (const auto error = read_status(stack_before); error != 0)
        return fail("snapshot allocator before futex thread", error);
    constexpr uint64_t minimum_kernel_stack_pages = 4;
    if (stack_before.buddy_max_order < 2 || stack_before.buddy_max_order >= NA_SYSTEM_BUDDY_ORDER_COUNT)
        return fail("SystemStatus omitted high-order buddy counters", EPROTO);

    const auto process_switches_before_block = process_status.context_switches;
    if (pthread_create(&blocked_thread, nullptr, system_metrics_futex_wait_worker, &blocked_context) != 0)
    {
        free(thread_list);
        return fail("start futex wait-reason worker", EAGAIN);
    }
    blocked_thread_started = true;
    uint64_t blocked_tid = 0;
    bool observed_futex_block = false;
    uint64_t blocked_time_ns = 0;
    uint64_t blocked_thread_switches = 0;
    for (uint32_t attempt = 0; attempt < 100 && !observed_futex_block; ++attempt)
    {
        blocked_tid = blocked_context.tid.load(std::memory_order_acquire);
        if (blocked_tid == 0)
        {
            usleep(1'000);
            continue;
        }
        *thread_list = {};
        thread_list->struct_size = sizeof(*thread_list);
        thread_list->version = NA_PROCESS_THREAD_LIST_API_VERSION;
        if (const auto error =
                naos_process_thread_list_get(process, buffer, name_buffer, name_buffer_size, thread_list);
            error != 0)
        {
            free(thread_list);
            return fail("read Thread status during futex wait", error);
        }
        for (uint32_t index = 0; index < thread_list->count; ++index)
        {
            const auto &thread = thread_list->entries[index];
            if (thread.tid != blocked_tid)
                continue;
            if ((thread.validity & NA_THREAD_STATUS_VALIDITY_HAS_BLOCKED_TIME) != 0 &&
                thread.wait_reason == NA_BLOCK_REASON_FUTEX && thread.blocked_time_ns != 0)
            {
                observed_futex_block = true;
                blocked_time_ns = thread.blocked_time_ns;
                blocked_thread_switches = thread.context_switches;
            }
            break;
        }
        if (!observed_futex_block)
            usleep(1'000);
    }
    if (!observed_futex_block)
    {
        free(thread_list);
        return fail("ThreadStatus did not report the futex block reason", EPROTO);
    }

    uint32_t state_intervals_checked = 0;
    const auto futex_started_at_ns = blocked_context.started_at_ns.load(std::memory_order_acquire);
    bool main_interval_checked = false;
    bool futex_lifetime_checked = false;
    for (uint32_t index = 0; index < thread_list->count; ++index)
    {
        const auto &thread = thread_list->entries[index];
        uint64_t accounted_state_ns = 0;
        if (!thread_accounted_state_ns(thread, accounted_state_ns))
        {
            free(thread_list);
            return fail("sum ThreadStatus state intervals", EOVERFLOW);
        }
        constexpr uint64_t accounting_tolerance_ns = 1'000'000;
        if (thread.tid == main_tid)
        {
            if (thread_list->sample_time_ns < thread_state_baseline_ns || accounted_state_ns < main_thread_before_ns)
            {
                free(thread_list);
                return fail("ThreadStatus main-thread counters moved backwards", EPROTO);
            }
            const auto accounted_delta_ns = accounted_state_ns - main_thread_before_ns;
            const auto sample_interval_ns = thread_list->sample_time_ns - thread_state_baseline_ns;
            if (accounted_delta_ns > sample_interval_ns &&
                accounted_delta_ns - sample_interval_ns > accounting_tolerance_ns)
            {
                smoke_printf("system-metrics: overlapping ThreadStatus intervals tid=%llu accounted_delta_ns=%llu "
                             "sample_interval_ns=%llu\n",
                             static_cast<unsigned long long>(thread.tid),
                             static_cast<unsigned long long>(accounted_delta_ns),
                             static_cast<unsigned long long>(sample_interval_ns));
                free(thread_list);
                return fail("ThreadStatus CPU/runnable/blocked intervals overlap", EPROTO);
            }
            main_interval_checked = true;
        }
        else if (thread.tid == blocked_tid)
        {
            if (futex_started_at_ns == 0 || thread_list->sample_time_ns < futex_started_at_ns)
            {
                free(thread_list);
                return fail("validate futex ThreadStatus state interval origin", EPROTO);
            }
            const auto futex_lifetime_ns = thread_list->sample_time_ns - futex_started_at_ns;
            if (accounted_state_ns > futex_lifetime_ns &&
                accounted_state_ns - futex_lifetime_ns > accounting_tolerance_ns)
            {
                smoke_printf("system-metrics: overlapping futex ThreadStatus intervals tid=%llu accounted_ns=%llu "
                             "lifetime_ns=%llu\n",
                             static_cast<unsigned long long>(thread.tid),
                             static_cast<unsigned long long>(accounted_state_ns),
                             static_cast<unsigned long long>(futex_lifetime_ns));
                free(thread_list);
                return fail("futex ThreadStatus CPU/runnable/blocked intervals overlap", EPROTO);
            }
            futex_lifetime_checked = true;
        }
        state_intervals_checked++;
    }
    if (state_intervals_checked < 2 || !main_interval_checked || !futex_lifetime_checked)
    {
        free(thread_list);
        return fail("ThreadStatus omitted concurrent running and blocked threads", EPROTO);
    }

    na_system_status_t stack_held{};
    if (const auto error = read_status(stack_held); error != 0)
    {
        free(thread_list);
        return fail("snapshot allocator with futex thread", error);
    }
    uint64_t observed_high_order = 0;
    for (uint64_t order = 2; order <= stack_before.buddy_max_order; ++order)
        if (stack_held.buddy_allocations[order] > stack_before.buddy_allocations[order])
            observed_high_order = order;
    if (observed_high_order == 0 ||
        stack_held.kernel_stack_owned_pages < stack_before.kernel_stack_owned_pages + minimum_kernel_stack_pages)
    {
        free(thread_list);
        return fail("kernel thread stack did not reach the high-order allocator", EPROTO);
    }

    const auto wake_count = _s_futex(const_cast<int *>(&blocked_context.value), 1, 1, nullptr);
    if (wake_count != 1 || pthread_join(blocked_thread, nullptr) != 0)
    {
        free(thread_list);
        return fail("wake and join futex wait-reason worker", EIO);
    }
    blocked_thread_started = false;
    if (blocked_context.result != 0)
    {
        free(thread_list);
        return fail("futex wait-reason worker returned an error", blocked_context.result);
    }

    *thread_list = {};
    thread_list->struct_size = sizeof(*thread_list);
    thread_list->version = NA_PROCESS_THREAD_LIST_API_VERSION;
    if (const auto error = naos_process_thread_list_get(process, buffer, name_buffer, name_buffer_size, thread_list);
        error != 0)
    {
        free(thread_list);
        return fail("read Thread statuses after futex worker exit", error);
    }
    bool exited_thread_still_listed = false;
    for (uint32_t index = 0; index < thread_list->count; ++index)
        exited_thread_still_listed |= thread_list->entries[index].tid == blocked_tid;
    if (exited_thread_still_listed)
    {
        free(thread_list);
        return fail("exited futex worker remained in live Thread list", EPROTO);
    }

    process_status = {};
    process_status.struct_size = sizeof(process_status);
    process_status.version = NA_PROCESS_STATUS_API_VERSION;
    if (const auto error = naos_process_status_get(process, &process_status, buffer, name_buffer, name_buffer_size);
        error != 0)
    {
        free(thread_list);
        return fail("refresh Process status after futex worker exit", error);
    }
    free(thread_list);
    if (process_status.live_thread_count != 1 || process_status.context_switches <= process_switches_before_block ||
        blocked_thread_switches == 0 || blocked_time_ns == 0)
        return fail("validate exited Thread accounting archive", EPROTO);
    na_system_status_t stack_released{};
    if (const auto error = read_status(stack_released); error != 0)
        return fail("snapshot allocator after futex thread exit", error);
    if (stack_released.buddy_frees[observed_high_order] <= stack_held.buddy_frees[observed_high_order] ||
        stack_released.kernel_stack_owned_pages > stack_held.kernel_stack_owned_pages - minimum_kernel_stack_pages)
        return fail("kernel thread stack did not leave the high-order allocator", EPROTO);

    smoke_printf(
        "system-metrics: futex blocked lifecycle PASS blocked_ns=%llu thread_switches=%llu state_intervals=%u\n",
        static_cast<unsigned long long>(blocked_time_ns), static_cast<unsigned long long>(blocked_thread_switches),
        state_intervals_checked);
    smoke_printf(
        "system-metrics: high-order stack allocation lifecycle PASS order=%llu stack_pages_delta=%llu\n",
        static_cast<unsigned long long>(observed_high_order),
        static_cast<unsigned long long>(stack_held.kernel_stack_owned_pages - stack_before.kernel_stack_owned_pages));

    if (const auto error = naos_service_resolve(NAOS_SERVICE_SYSTEM_INFO, &system_info); error != 0)
        return fail("resolve SystemInfo", error);
    na_handle_info_t system_info_info{};
    system_info_info.struct_size = sizeof(system_info_info);
    if (_na_handle_get_info(system_info, &system_info_info) != NA_STATUS_OK ||
        system_info_info.binding != NA_BINDING_KERNEL_VIEW || system_info_info.scope != NA_SCOPE_SYSTEM_INFO ||
        (system_info_info.protocol_rights & (NA_SYSTEM_INFO_RIGHT_INSPECT | NA_PROTOCOL_RIGHT_INVOKE)) !=
            (NA_SYSTEM_INFO_RIGHT_INSPECT | NA_PROTOCOL_RIGHT_INVOKE))
        return fail("validate SystemInfo capability", EPROTO);
    wire = static_cast<std::uint8_t *>(calloc(NA_CHANNEL_MAX_MESSAGE_BYTES, 1));
    if (wire == nullptr)
        return fail("allocate SystemInfo wire buffer", ENOMEM);
    constexpr std::uint64_t wire_capacity = NA_CHANNEL_MAX_MESSAGE_BYTES;
    auto transport = make_native_transport();
    const naos::system::SystemInfo::SystemInfoClient info_client(transport.async(), system_info);
    naos::system::SystemInfo::get_request info_request{};
    naos::system::SystemInfo::get_response info_response{};
    na_result_frame_t info_result{};
    auto info_status = info_client.submit_get(info_request, nullptr, 0, &topology_invocation, wire, wire_capacity);
    if (info_status != NA_STATUS_OK)
        return fail("submit SystemInfo.get", static_cast<int>(info_status));
    if (wait_invocation(topology_invocation) != 0)
        return fail("wait SystemInfo.get", EIO);
    info_status =
        info_client.take_get(topology_invocation, info_response, wire, wire_capacity, nullptr, 0, info_result);
    (void)naos_handle_close(topology_invocation);
    topology_invocation = NA_HANDLE_INVALID;
    if (info_status != NA_STATUS_OK || info_result.execution_outcome != NA_EXECUTION_NONE ||
        info_result.protocol_error != 0)
        return fail("take SystemInfo.get", info_status == NA_STATUS_OK ? EPROTO : static_cast<int>(info_status));
    const auto &system_info_value = info_response.value;
    constexpr std::uint64_t required_system_info_validity =
        NA_SYSTEM_INFO_VALIDITY_HAS_CPU_TOPOLOGY | NA_SYSTEM_INFO_VALIDITY_HAS_PLATFORM_FIRMWARE |
        NA_SYSTEM_INFO_VALIDITY_HAS_PLATFORM_PCI_TOPOLOGY | NA_SYSTEM_INFO_VALIDITY_HAS_INTERRUPT_CONTROLLER_STATUS |
        NA_SYSTEM_INFO_VALIDITY_HAS_IOMMU_STATUS;
    if (system_info_value.cpu_count != status.cpu_count || system_info_value.processor_count < status.cpu_count ||
        (system_info_value.validity & required_system_info_validity) != required_system_info_validity)
        return fail("validate SystemInfo snapshot", EPROTO);
    if (system_info_value.platform_source != 1 || system_info_value.firmware_generation == 0 ||
        system_info_value.aml_namespace_generation == 0 || system_info_value.platform_topology_generation == 0 ||
        system_info_value.pci_fabric_generation == 0)
        return fail("validate SystemInfo platform lineage", EPROTO);
    const auto &intel_iommu = system_info_value.iommu_providers[0];
    const auto &amd_iommu = system_info_value.iommu_providers[1];
    if (intel_iommu.kind != 1 || amd_iommu.kind != 2 || intel_iommu.state_uncertain > 1 ||
        amd_iommu.state_uncertain > 1 || intel_iommu.default_deny_ready > 1 || amd_iommu.default_deny_ready > 1 ||
        intel_iommu.fault_delivery > 2 || amd_iommu.fault_delivery > 2 ||
        system_info_value.msi_routing_provider_count > 2)
        return fail("validate SystemInfo IOMMU provider reports", EPROTO);

    naos::system::SystemInfo::read_cpu_topology_request topology_request{};
    topology_request.size = name_buffer_size;
    topology_request.buffer.value = 0;
    na_resource_disposition_t topology_disposition{};
    topology_disposition.handle = buffer;
    topology_disposition.operation = NA_RESOURCE_DUPLICATE;
    topology_disposition.scope = NA_SCOPE_MEMORY_OBJECT;
    naos::system::SystemInfo::read_cpu_topology_response topology_response{};
    na_result_frame_t topology_result{};
    info_status = info_client.submit_read_cpu_topology(topology_request, &topology_disposition, 1, &topology_invocation,
                                                       wire, wire_capacity);
    if (info_status != NA_STATUS_OK)
        return fail("submit SystemInfo.read_cpu_topology", static_cast<int>(info_status));
    if (wait_invocation(topology_invocation) != 0)
        return fail("wait SystemInfo.read_cpu_topology", EIO);
    info_status = info_client.take_read_cpu_topology(topology_invocation, topology_response, wire, wire_capacity,
                                                     nullptr, 0, topology_result);
    (void)naos_handle_close(topology_invocation);
    topology_invocation = NA_HANDLE_INVALID;
    if (info_status != NA_STATUS_OK || topology_result.execution_outcome != NA_EXECUTION_NONE ||
        topology_result.protocol_error != 0)
        return fail("take SystemInfo.read_cpu_topology",
                    info_status == NA_STATUS_OK ? EPROTO : static_cast<int>(info_status));
    if (topology_response.count != info_response.value.processor_count || topology_response.count == 0 ||
        topology_response.required_bytes > name_buffer_size || topology_response.sample_sequence == 0 ||
        topology_response.sample_time_ns == 0)
        return fail("validate SystemInfo CPU topology", EPROTO);

    if (endpoint_histogram_permission_smoke() != 0)
        return fail("endpoint histogram permission and control", EPROTO);
    if (endpoint_invocation_outcome_metrics_smoke() != 0)
        return fail("endpoint invocation outcome metrics", EPROTO);
    if (endpoint_backpressure_resource_rollback_smoke() != 0)
        return fail("endpoint backpressure and resource rollback", EPROTO);
    if (endpoint_histogram_overhead_smoke() != 0)
        return fail("endpoint histogram overhead", EPROTO);

    cleanup();
    smoke_printf("system-metrics: PASS cpus=%llu threads=%llu processors=%llu allocated_pages=%llu\n",
                 static_cast<unsigned long long>(cpu_list.count),
                 static_cast<unsigned long long>(process_status.live_thread_count),
                 static_cast<unsigned long long>(topology_response.count),
                 static_cast<unsigned long long>(category_pages));
    return 0;
}

#if defined(NAOS_TEST_RAW_CHANNEL_ORPHANS)
int rawchannel_orphan_cycle_smoke()
{
    na_handle_t first_left = NA_HANDLE_INVALID;
    na_handle_t first_right = NA_HANDLE_INVALID;
    na_handle_t second_left = NA_HANDLE_INVALID;
    na_handle_t second_right = NA_HANDLE_INVALID;
    auto cleanup = [&]() {
        na_handle_t *handles[] = {&first_left, &first_right, &second_left, &second_right};
        for (auto *handle : handles)
        {
            if (*handle != NA_HANDLE_INVALID)
            {
                (void)_na_handle_close(*handle);
                *handle = NA_HANDLE_INVALID;
            }
        }
    };
    auto fail = [&](const char *operation, na_status_t status) {
        smoke_printf("rawchannel-orphan: %s failed status=%lld\n", operation, static_cast<long long>(status));
        cleanup();
        return 1;
    };

    na_channel_options_t options{};
    options.struct_size = sizeof(options);
    options.flags = NA_CHANNEL_FLAG_TEST_ORPHAN_MARKER;
    if (const auto status = _na_channel_create(&options, &first_left, &first_right); status != NA_STATUS_OK)
        return fail("first channel create", status);
    if (const auto status = _na_channel_create(&options, &second_left, &second_right); status != NA_STATUS_OK)
        return fail("second channel create", status);

    auto move_endpoint = [&](na_handle_t sender, na_handle_t &endpoint) {
        na_resource_disposition_t disposition{};
        disposition.handle = endpoint;
        disposition.operation = NA_RESOURCE_MOVE;
        na_channel_send_frame_t frame{};
        frame.struct_size = sizeof(frame);
        frame.resources = reinterpret_cast<uint64_t>(&disposition);
        frame.resource_count = 1;
        const auto status = _na_channel_send(sender, &frame);
        if (status == NA_STATUS_OK)
            endpoint = NA_HANDLE_INVALID;
        return status;
    };
    if (const auto status = move_endpoint(second_left, first_right); status != NA_STATUS_OK)
        return fail("move first opposite endpoint", status);
    if (const auto status = move_endpoint(first_left, second_right); status != NA_STATUS_OK)
        return fail("move second opposite endpoint", status);

    if (const auto status = _na_handle_close(first_left); status != NA_STATUS_OK)
        return fail("close first root", status);
    first_left = NA_HANDLE_INVALID;
    if (const auto status = _na_handle_close(second_left); status != NA_STATUS_OK)
        return fail("close second root", status);
    second_left = NA_HANDLE_INVALID;

    smoke_log("rawchannel-orphan: guest acceptance passed\n");
    return 0;
}
#endif

int run_smoke_suite()
{
    ttyd_smoke();
    malformed_message_smoke();
    tty_fuzz_smoke();
    openpty_smoke();
    framebuffer_lifetime_smoke();
    const bool wait_deadline_ok = wait_deadline_smoke();
    const bool futex_ok = futex_smoke();

    smoke_log("smoke: PTY limit stress begin\n");
    bool pty_stress_ok = true;
    for (int i = 0; i < 300; i++)
    {
        const int stress_master = open("/dev/ptmx", O_RDWR);
        if (stress_master < 0)
        {
            pty_stress_ok = false;
            break;
        }
        int stress_number = -1;
        int stress_unlock = 0;
        if (ioctl(stress_master, TIOCGPTN, &stress_number) != 0 || grantpt(stress_master) != 0 ||
            ioctl(stress_master, TIOCSPTLCK, &stress_unlock) != 0)
        {
            pty_stress_ok = false;
            close(stress_master);
            break;
        }
        close(stress_master);
    }
    smoke_log(pty_stress_ok ? "smoke: PTY limit stress ok\n" : "smoke: PTY limit stress failed\n");
    pty_shell_smoke();
    smoke_log("smoke: ttyd kill recovery is supervisor-owned; skipped in standalone runner\n");
    const int tls_status = run_mlibc_tls_smoke();
    smoke_log(tls_status == 0 ? "smoke: mlibc TLS smoke ok\n" : "smoke: mlibc TLS smoke failed\n");
    return tls_status != 0 ? tls_status : wait_deadline_ok && futex_ok ? 0 : 1;
}

} // namespace

int64_t dlopen_smoke_seal(na_handle_t handle) { return seal_memory_object(handle); }

namespace
{
uint64_t tickless_monotonic_ns()
{
    struct timespec value{};
    if (clock_gettime(CLOCK_MONOTONIC, &value) != 0)
        return 0;
    return static_cast<uint64_t>(value.tv_sec) * 1'000'000'000ULL + static_cast<uint64_t>(value.tv_nsec);
}

uint64_t tickless_realtime_us(const struct timespec &value)
{
    return static_cast<uint64_t>(value.tv_sec) * 1'000'000ULL + static_cast<uint64_t>(value.tv_nsec) / 1000ULL;
}

int tickless_clock_smoke()
{
    bool failed = false;
    constexpr uint64_t realtime_reads = 1'000'000;
    struct timespec previous{};
    if (clock_gettime(CLOCK_REALTIME, &previous) != 0)
    {
        smoke_printf("tickless: realtime initial read failed\n");
        return 1;
    }
    const uint64_t mono_start_us = tickless_monotonic_ns() / 1000ULL;
    const uint64_t offset_start_us = tickless_realtime_us(previous) - mono_start_us;
    uint64_t changes = 0;
    uint64_t min_positive_delta_ns = ~uint64_t{0};
    for (uint64_t i = 0; i < realtime_reads; ++i)
    {
        struct timespec current{};
        if (clock_gettime(CLOCK_REALTIME, &current) != 0 || current.tv_nsec < 0 || current.tv_nsec >= 1'000'000'000L ||
            current.tv_sec < previous.tv_sec ||
            (current.tv_sec == previous.tv_sec && current.tv_nsec < previous.tv_nsec))
        {
            smoke_printf("tickless: realtime monotonicity failure at read=%llu\n", static_cast<unsigned long long>(i));
            failed = true;
            break;
        }
        const int64_t delta_ns =
            (current.tv_sec - previous.tv_sec) * 1'000'000'000LL + (current.tv_nsec - previous.tv_nsec);
        if (delta_ns > 0)
        {
            ++changes;
            if (static_cast<uint64_t>(delta_ns) < min_positive_delta_ns)
                min_positive_delta_ns = static_cast<uint64_t>(delta_ns);
        }
        previous = current;
    }
    const uint64_t mono_end_us = tickless_monotonic_ns() / 1000ULL;
    const uint64_t offset_end_us = tickless_realtime_us(previous) - mono_end_us;
    const uint64_t offset_drift_us =
        offset_end_us >= offset_start_us ? offset_end_us - offset_start_us : offset_start_us - offset_end_us;
    smoke_printf("tickless: realtime reads=%llu changes=%llu min_delta_ns=%llu offset_drift_us=%llu\n",
                 static_cast<unsigned long long>(realtime_reads), static_cast<unsigned long long>(changes),
                 static_cast<unsigned long long>(min_positive_delta_ns),
                 static_cast<unsigned long long>(offset_drift_us));
    if (changes == 0 || min_positive_delta_ns >= 1'000'000ULL || offset_drift_us > 100ULL)
        failed = true;

    struct sleep_case
    {
        uint64_t ns;
        uint64_t iterations;
    };
    constexpr sleep_case cases[] = {{100'000ULL, 1000}, {1'000'000ULL, 200}, {10'000'000ULL, 50}, {100'000'000ULL, 5}};
    for (const auto &test : cases)
    {
        const struct timespec request{static_cast<time_t>(test.ns / 1'000'000'000ULL),
                                      static_cast<long>(test.ns % 1'000'000'000ULL)};
        uint64_t early = 0;
        uint64_t max_latency_ns = 0;
        for (uint64_t i = 0; i < test.iterations; ++i)
        {
            const uint64_t start = tickless_monotonic_ns();
            if (nanosleep(&request, nullptr) != 0)
            {
                smoke_printf("tickless: nanosleep failed ns=%llu\n", static_cast<unsigned long long>(test.ns));
                failed = true;
                break;
            }
            const uint64_t elapsed = tickless_monotonic_ns() - start;
            if (elapsed < test.ns)
                ++early;
            if (elapsed > test.ns && elapsed - test.ns > max_latency_ns)
                max_latency_ns = elapsed - test.ns;
        }
        smoke_printf("tickless: nanosleep ns=%llu iterations=%llu early=%llu max_latency_ns=%llu\n",
                     static_cast<unsigned long long>(test.ns), static_cast<unsigned long long>(test.iterations),
                     static_cast<unsigned long long>(early), static_cast<unsigned long long>(max_latency_ns));
        if (early != 0)
            failed = true;
    }

    for (const auto &test : cases)
    {
        const na_time_clock_t timeout{static_cast<int64_t>(test.ns / 1'000'000'000ULL),
                                      static_cast<int64_t>(test.ns % 1'000'000'000ULL)};
        uint64_t early = 0;
        uint64_t max_latency_ns = 0;
        for (uint64_t i = 0; i < test.iterations; ++i)
        {
            int word = 0;
            const uint64_t start = tickless_monotonic_ns();
            const int status = _s_futex(&word, 2, 0, &timeout);
            const uint64_t elapsed = tickless_monotonic_ns() - start;
            if (status != -ETIMEDOUT)
            {
                smoke_printf("tickless: futex timeout failed ns=%llu status=%d\n",
                             static_cast<unsigned long long>(test.ns), status);
                failed = true;
                break;
            }
            if (elapsed < test.ns)
                ++early;
            if (elapsed > test.ns && elapsed - test.ns > max_latency_ns)
                max_latency_ns = elapsed - test.ns;
        }
        smoke_printf("tickless: futex ns=%llu iterations=%llu early=%llu max_latency_ns=%llu\n",
                     static_cast<unsigned long long>(test.ns), static_cast<unsigned long long>(test.iterations),
                     static_cast<unsigned long long>(early), static_cast<unsigned long long>(max_latency_ns));
        if (early != 0)
            failed = true;
    }
    smoke_printf("tickless: %s\n", failed ? "FAIL" : "PASS");
    return failed ? 1 : 0;
}
struct spin_worker_state
{
    std::atomic<bool> stop{false};
};

void *spin_worker(void *opaque)
{
    auto &state = *static_cast<spin_worker_state *>(opaque);
    while (!state.stop.load(std::memory_order_relaxed))
        asm volatile("" ::: "memory");
    return nullptr;
}

int busy_spin_smoke()
{
    const auto fail_spin = [](const char *what, int error) {
        smoke_printf("spin: FAIL %s errno=%d\n", what, error);
        return 1;
    };
    struct timespec first_delay{16, 0};
    struct timespec second_delay{14, 0};
    spin_worker_state first;
    spin_worker_state second;
    pthread_t first_thread{};
    pthread_t second_thread{};
    smoke_printf("spin: phase1 start\n");
    if (pthread_create(&first_thread, nullptr, spin_worker, &first) != 0)
        return fail_spin("first thread create", EIO);
    if (nanosleep(&first_delay, nullptr) != 0)
        return fail_spin("first delay", errno);
    smoke_printf("spin: phase2 start\n");
    if (pthread_create(&second_thread, nullptr, spin_worker, &second) != 0)
    {
        first.stop.store(true, std::memory_order_relaxed);
        (void)pthread_join(first_thread, nullptr);
        return fail_spin("second thread create", EIO);
    }
    if (nanosleep(&second_delay, nullptr) != 0)
    {
        first.stop.store(true, std::memory_order_relaxed);
        second.stop.store(true, std::memory_order_relaxed);
        (void)pthread_join(first_thread, nullptr);
        (void)pthread_join(second_thread, nullptr);
        return fail_spin("second delay", errno);
    }
    first.stop.store(true, std::memory_order_relaxed);
    second.stop.store(true, std::memory_order_relaxed);
    const bool joined = pthread_join(first_thread, nullptr) == 0 && pthread_join(second_thread, nullptr) == 0;
    smoke_printf("spin: %s\n", joined ? "PASS" : "FAIL");
    return joined ? 0 : 1;
}
} // namespace

int inet_socket_smoke()
{
    // 1. getaddrinfo("localhost", ...) via /etc/hosts + InetConfigured
    struct addrinfo hints{};
    hints.ai_family = AF_INET;
    hints.ai_socktype = SOCK_STREAM;
    struct addrinfo *res = nullptr;
    if (getaddrinfo("localhost", "80", &hints, &res) != 0 || res == nullptr)
    {
        smoke_log("smoke: inet getaddrinfo(localhost) failed\n");
        return 1;
    }
    const auto *resolved = reinterpret_cast<const struct sockaddr_in *>(res->ai_addr);
    const bool lo_ok = resolved->sin_family == AF_INET && resolved->sin_addr.s_addr == htonl(INADDR_LOOPBACK);
    freeaddrinfo(res);
    if (!lo_ok)
    {
        smoke_log("smoke: inet getaddrinfo(localhost) wrong addr\n");
        return 1;
    }

    auto log_err = [](const char *label, int err) {
        char buf[128];
        snprintf(buf, sizeof(buf), "smoke: %s errno=%d\n", label, err);
        smoke_log(buf);
    };

    // 2. TCP listener + nonblocking connect + poll(POLLOUT/POLLIN) + send/recv/MSG_PEEK + shutdown EOF
    int lfd = socket(AF_INET, SOCK_STREAM | SOCK_NONBLOCK, 0);
    if (lfd < 0)
    {
        log_err("inet listener socket() failed", errno);
        return 1;
    }
    int one = 1;
    (void)setsockopt(lfd, SOL_SOCKET, SO_REUSEADDR, &one, sizeof(one));
    struct sockaddr_in bind_addr{};
    bind_addr.sin_family = AF_INET;
    bind_addr.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    bind_addr.sin_port = 0;
    if (bind(lfd, reinterpret_cast<const struct sockaddr *>(&bind_addr), sizeof(bind_addr)) != 0
        || listen(lfd, 8) != 0)
    {
        log_err("inet bind/listen failed", errno);
        close(lfd);
        return 1;
    }
    struct sockaddr_in bound_addr{};
    socklen_t bound_len = sizeof(bound_addr);
    if (getsockname(lfd, reinterpret_cast<struct sockaddr *>(&bound_addr), &bound_len) != 0
        || bound_addr.sin_port == 0)
    {
        log_err("inet getsockname failed", errno);
        close(lfd);
        return 1;
    }

    int cfd = socket(AF_INET, SOCK_STREAM | SOCK_NONBLOCK, 0);
    if (cfd < 0)
    {
        log_err("inet client socket() failed", errno);
        close(lfd);
        return 1;
    }
    int rc = connect(cfd, reinterpret_cast<const struct sockaddr *>(&bound_addr), sizeof(bound_addr));
    if (rc != 0 && errno != EINPROGRESS)
    {
        log_err("inet connect failed", errno);
        close(cfd);
        close(lfd);
        return 1;
    }
    struct pollfd pfds[2] = {
        {cfd, POLLOUT, 0},
        {lfd, POLLIN, 0},
    };
    if (poll(pfds, 2, 3000) <= 0)
    {
        log_err("inet poll(connect/accept) failed", errno);
        close(cfd);
        close(lfd);
        return 1;
    }
    int so_err = -1;
    socklen_t so_len = sizeof(so_err);
    if (getsockopt(cfd, SOL_SOCKET, SO_ERROR, &so_err, &so_len) != 0 || so_err != 0)
    {
        log_err("inet SO_ERROR failed", so_err != 0 ? so_err : errno);
        close(cfd);
        close(lfd);
        return 1;
    }
    struct pollfd lpfd{lfd, POLLIN, 0};
    if (poll(&lpfd, 1, 3000) <= 0 || (lpfd.revents & POLLIN) == 0)
    {
        smoke_log("smoke: inet listener poll(POLLIN) failed\n");
        close(cfd);
        close(lfd);
        return 1;
    }
    struct sockaddr_in peer{};
    socklen_t peer_len = sizeof(peer);
    int sfd = accept(lfd, reinterpret_cast<struct sockaddr *>(&peer), &peer_len);
    if (sfd < 0)
    {
        log_err("inet accept failed", errno);
        close(cfd);
        close(lfd);
        return 1;
    }
    (void)setsockopt(cfd, IPPROTO_TCP, TCP_NODELAY, &one, sizeof(one));

    const char *msg = "posix-inet-ok";
    const size_t mlen = strlen(msg);
    if (send(cfd, msg, mlen, 0) != static_cast<ssize_t>(mlen))
    {
        log_err("inet send failed", errno);
        close(sfd);
        close(cfd);
        close(lfd);
        return 1;
    }
    struct pollfd spfd{sfd, POLLIN, 0};
    if (poll(&spfd, 1, 3000) <= 0 || (spfd.revents & POLLIN) == 0)
    {
        smoke_log("smoke: inet server poll(POLLIN) failed\n");
        close(sfd);
        close(cfd);
        close(lfd);
        return 1;
    }
    char peek_buf[32] = {};
    char recv_buf[32] = {};
    if (recv(sfd, peek_buf, sizeof(peek_buf), MSG_PEEK) != static_cast<ssize_t>(mlen)
        || memcmp(peek_buf, msg, mlen) != 0
        || recv(sfd, recv_buf, sizeof(recv_buf), 0) != static_cast<ssize_t>(mlen)
        || memcmp(recv_buf, msg, mlen) != 0)
    {
        smoke_log("smoke: inet recv/MSG_PEEK mismatch\n");
        close(sfd);
        close(cfd);
        close(lfd);
        return 1;
    }
    if (shutdown(sfd, SHUT_WR) != 0)
    {
        log_err("inet shutdown(SHUT_WR) failed", errno);
        close(sfd);
        close(cfd);
        close(lfd);
        return 1;
    }
    struct pollfd cpfd{cfd, POLLIN, 0};
    if (poll(&cpfd, 1, 3000) <= 0 || recv(cfd, recv_buf, sizeof(recv_buf), 0) != 0)
    {
        smoke_log("smoke: inet EOF check failed\n");
        close(sfd);
        close(cfd);
        close(lfd);
        return 1;
    }
    close(sfd);
    close(cfd);
    close(lfd);

    // 3. UDP loopback sendto / poll / recvfrom
    int u1 = socket(AF_INET, SOCK_DGRAM, 0);
    int u2 = socket(AF_INET, SOCK_DGRAM, 0);
    if (u1 < 0 || u2 < 0)
    {
        smoke_log("smoke: inet udp socket() failed\n");
        if (u1 >= 0) close(u1);
        if (u2 >= 0) close(u2);
        return 1;
    }
    struct sockaddr_in uaddr{};
    uaddr.sin_family = AF_INET;
    uaddr.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    uaddr.sin_port = 0;
    socklen_t ulen = sizeof(uaddr);
    if (bind(u1, reinterpret_cast<const struct sockaddr *>(&uaddr), sizeof(uaddr)) != 0
        || getsockname(u1, reinterpret_cast<struct sockaddr *>(&uaddr), &ulen) != 0)
    {
        smoke_log("smoke: inet udp bind/getsockname failed\n");
        close(u1);
        close(u2);
        return 1;
    }
    const char *umsg = "posix-udp-ok";
    const size_t umlen = strlen(umsg);
    if (sendto(u2, umsg, umlen, 0, reinterpret_cast<const struct sockaddr *>(&uaddr), sizeof(uaddr))
        != static_cast<ssize_t>(umlen))
    {
        log_err("inet udp sendto failed", errno);
        close(u1);
        close(u2);
        return 1;
    }
    struct pollfd upfd{u1, POLLIN, 0};
    struct sockaddr_in from{};
    socklen_t from_len = sizeof(from);
    char ubuf[32] = {};
    if (poll(&upfd, 1, 3000) <= 0
        || recvfrom(u1, ubuf, sizeof(ubuf), 0, reinterpret_cast<struct sockaddr *>(&from), &from_len)
               != static_cast<ssize_t>(umlen)
        || memcmp(ubuf, umsg, umlen) != 0)
    {
        smoke_log("smoke: inet udp recvfrom failed\n");
        close(u1);
        close(u2);
        return 1;
    }
    close(u1);
    close(u2);

    // 4. AF_INET6 TCP loopback [::1]
    int l6 = socket(AF_INET6, SOCK_STREAM, 0);
    if (l6 < 0)
    {
        log_err("inet6 socket() failed", errno);
        return 1;
    }
    struct sockaddr_in6 a6{};
    a6.sin6_family = AF_INET6;
    a6.sin6_addr = in6addr_loopback;
    a6.sin6_port = 0;
    socklen_t a6len = sizeof(a6);
    if (bind(l6, reinterpret_cast<const struct sockaddr *>(&a6), sizeof(a6)) != 0
        || listen(l6, 4) != 0
        || getsockname(l6, reinterpret_cast<struct sockaddr *>(&a6), &a6len) != 0)
    {
        log_err("inet6 bind/listen/getsockname failed", errno);
        close(l6);
        return 1;
    }
    int c6 = socket(AF_INET6, SOCK_STREAM, 0);
    if (c6 < 0 || connect(c6, reinterpret_cast<const struct sockaddr *>(&a6), sizeof(a6)) != 0)
    {
        log_err("inet6 connect failed", errno);
        if (c6 >= 0) close(c6);
        close(l6);
        return 1;
    }
    struct sockaddr_in6 p6{};
    socklen_t p6len = sizeof(p6);
    int s6 = accept(l6, reinterpret_cast<struct sockaddr *>(&p6), &p6len);
    if (s6 < 0)
    {
        log_err("inet6 accept failed", errno);
        close(c6);
        close(l6);
        return 1;
    }
    const char *v6msg = "posix-v6-ok";
    char v6buf[32] = {};
    if (send(c6, v6msg, strlen(v6msg), 0) != static_cast<ssize_t>(strlen(v6msg))
        || recv(s6, v6buf, sizeof(v6buf), 0) != static_cast<ssize_t>(strlen(v6msg))
        || memcmp(v6buf, v6msg, strlen(v6msg)) != 0)
    {
        smoke_log("smoke: inet6 tcp send/recv failed\n");
        close(s6);
        close(c6);
        close(l6);
        return 1;
    }
    close(s6);
    close(c6);
    close(l6);

    smoke_log("smoke: inet-socket POSIX smoke ok (getaddrinfo+tcp+poll+eof+udp+ipv6)\n");
    return 0;
}

extern "C" int main(int argc, char **argv)
{
    // A smoke reports a verdict and nothing else: the /etc/init.sh that invoked
    // it owns machine teardown, so returning here never ends the boot.
    if (argc == 2 && strcmp(argv[1], "--inet-socket") == 0)
        return inet_socket_smoke();
    if (argc == 2 && strcmp(argv[1], "--images") == 0)
        return image_snapshot_smoke();
    if (argc == 2 && strcmp(argv[1], "--dlopen") == 0)
        return dlopen_smoke();
    if (argc == 2 && strcmp(argv[1], "--dlopen-child") == 0)
        return dlopen_child_smoke();
    if (argc == 2 && strcmp(argv[1], "--dlopen-after-exec") == 0)
        return dlopen_after_exec_smoke();
    if (argc == 9 && strcmp(argv[1], "--dlopen-symbols") == 0)
        return dlopen_symbols_smoke(argv + 2);
    if (argc == 2 && strcmp(argv[1], "--vfs-data") == 0)
        return vfs_data_plane_smoke();
    if (argc == 2 && strcmp(argv[1], "--service-directory-scope") == 0)
        return service_directory_scope_smoke();
    if (argc == 2 && strcmp(argv[1], "--system-metrics") == 0)
        return system_metrics_smoke();
    if (argc == 2 && strcmp(argv[1], "--tickless") == 0)
        return tickless_clock_smoke();
    if (argc == 2 && strcmp(argv[1], "--spin") == 0)
        return busy_spin_smoke();
#if defined(NAOS_TEST_RAW_CHANNEL_ORPHANS)
    if (argc == 2 && strcmp(argv[1], "--rawchannel-orphan-cycle") == 0)
        return rawchannel_orphan_cycle_smoke();
#endif
    if (argc == 2 && strcmp(argv[1], "--capability-capacity") == 0)
        return capability_capacity_smoke();
    if (argc == 3 && strcmp(argv[1], "--capability-capacity-child") == 0)
        return capability_capacity_child_smoke(strtoull(argv[2], nullptr, 10));
    if (argc == 2 && strcmp(argv[1], "--initd-fd-stdio-child") == 0)
        return initd_fd_stdio_child_smoke();
    if (argc == 3 && strcmp(argv[1], "--root-peer-exit") == 0)
        return root_peer_exit_smoke(argv[2]);
    if (argc == 3 && strcmp(argv[1], "--initd-peer-exit") == 0)
        return initd_peer_exit_smoke(argv[2]);
    if (argc == 3 && strcmp(argv[1], "--initd-shell-contract") == 0)
        return initd_shell_contract_smoke(argv[2]);
    if (argc == 2 && strcmp(argv[1], "--initd-daemon-authority") == 0)
        return initd_daemon_authority_smoke();
    if (argc == 2 && strcmp(argv[1], "--mobj-share") == 0)
        return mobj_share_smoke();
    if (argc == 2 && strcmp(argv[1], "--mobj-protect") == 0)
        return mobj_protect_smoke();
    if (argc == 2 && strcmp(argv[1], "--mlibc-tls") == 0)
    {
        const int tls_status = run_mlibc_tls_smoke();
        smoke_log(tls_status == 0 ? "smoke: mlibc TLS smoke ok\n" : "smoke: mlibc TLS smoke failed\n");
        return tls_status;
    }
    if (argc == 2 && strcmp(argv[1], "--smp-scheduler") == 0)
        return smp_scheduler_smoke();
    if (argc == 2 && strcmp(argv[1], "--futex") == 0)
        return futex_smoke() ? 0 : 1;
    if (argc == 2 && strcmp(argv[1], "--exec-multithread") == 0)
        return exec_rejects_multithread_smoke() ? 0 : 1;
    return run_smoke_suite();
}
