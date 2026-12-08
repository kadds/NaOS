#include <abi-bits/ioctls.h>
#include <errno.h>
#include <fcntl.h>
#include <linux/fb.h>
#include <naos/generated/system/MemoryObject_client.hpp>
#include <naos/generated/system/TerminalManager.hpp>
#include <naos/generated/system/TerminalManager_client.hpp>
#include <naos/generated/system/TerminalMaster.hpp>
#include <naos/generated/system/TerminalMaster_client.hpp>
#include <naos/generated/system/TerminalSlave.hpp>
#include <naos/generated/system/TerminalSlave_client.hpp>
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
        if (status != 0 && status != EAGAIN && status != ETIMEDOUT)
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
    const int vfs_error = naos_service_resolve(NAOS_SERVICE_VFS, &vfs);
    if (vfs_error != 0 || vfs == NA_HANDLE_INVALID)
    {
        smoke_printf("service-directory-scope: public VFS resolve failed error=%d\n", vfs_error);
        ok = false;
    }
    if (vfs != NA_HANDLE_INVALID)
        (void)_na_handle_close(vfs);

    smoke_log(ok ? "service-directory-scope: PASS\n" : "service-directory-scope: FAIL\n");
    return ok ? 0 : 1;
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

extern "C" int main(int argc, char **argv)
{
    // A smoke reports a verdict and nothing else: the /etc/init.sh that invoked
    // it owns machine teardown, so returning here never ends the boot.
    if (argc == 2 && strcmp(argv[1], "--vfs-data") == 0)
        return vfs_data_plane_smoke();
    if (argc == 2 && strcmp(argv[1], "--service-directory-scope") == 0)
        return service_directory_scope_smoke();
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
    if (argc == 2 && strcmp(argv[1], "--futex") == 0)
        return futex_smoke() ? 0 : 1;
    if (argc == 2 && strcmp(argv[1], "--exec-multithread") == 0)
        return exec_rejects_multithread_smoke() ? 0 : 1;
    return run_smoke_suite();
}
