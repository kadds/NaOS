#include <naos/service_directory.hpp>
#include <naos/syscall.h>
#include <naos/system_status.h>

#include <cerrno>
#include <cstdint>
#include <cstdio>
#include <cstring>

namespace
{
struct mapped_buffer
{
    na_handle_t handle = NA_HANDLE_INVALID;
    void *address = nullptr;
    uint64_t map_address = 0;
    uint64_t map_length = 0;
    uint64_t size = 0;
};

void close_buffer(mapped_buffer &buffer)
{
    if (buffer.address != nullptr)
    {
        na_memory_unmap_frame_t frame = {
            .struct_size = sizeof(frame),
            .address = buffer.map_address,
            .length = buffer.map_length,
        };
        (void)_na_memory_unmap(&frame);
    }
    if (buffer.handle != NA_HANDLE_INVALID)
        (void)naos_handle_close(buffer.handle);
    buffer = {};
}

int resize_buffer(mapped_buffer &buffer, uint64_t required, uint64_t page_size)
{
    if (required == 0 || page_size == 0 || required > UINT64_MAX - (page_size - 1))
        return EOVERFLOW;
    const uint64_t size = (required + page_size - 1) / page_size * page_size;
    na_handle_t handle = NA_HANDLE_INVALID;
    if (_na_memory_create(size, 0, &handle) != NA_STATUS_OK)
        return ENOMEM;

    na_memory_map_frame_t frame = {
        .struct_size = sizeof(frame),
        .flags = NA_MEMORY_MAP_READ | NA_MEMORY_MAP_WRITE | NA_MEMORY_MAP_SHARED,
        .object = handle,
        .length = size,
    };
    if (_na_memory_map(&frame) != NA_STATUS_OK || frame.address == 0)
    {
        (void)naos_handle_close(handle);
        return ENOMEM;
    }

    close_buffer(buffer);
    buffer.handle = handle;
    buffer.address = reinterpret_cast<void *>(static_cast<uintptr_t>(frame.address + frame.data_offset));
    buffer.map_address = frame.address;
    buffer.map_length = size;
    buffer.size = size;
    return 0;
}

uint64_t pages_to_kib(uint64_t pages, uint64_t page_size)
{
    if (page_size % 1024 == 0)
    {
        const uint64_t kib_per_page = page_size / 1024;
        if (kib_per_page != 0 && pages > UINT64_MAX / kib_per_page)
            return UINT64_MAX;
        return pages * kib_per_page;
    }
    if (page_size != 0 && pages > UINT64_MAX / page_size)
        return UINT64_MAX;
    return pages * page_size / 1024;
}

char thread_state(uint64_t state)
{
    switch (state)
    {
        case 0:
        case 1:
            return 'R';
        case 2:
            return 'S';
        case 3:
            return 'Z';
        default:
            return '?';
    }
}

int fail(const char *operation, int error)
{
    std::fprintf(stderr, "ps: %s failed (error %d)\n", operation, error);
    return 1;
}

const char *process_command(na_handle_t process, mapped_buffer &command_buffer, uint64_t page_size,
                            const na_process_status_t &status)
{
    uint64_t actual_bytes = 0;
    uint64_t required_bytes = 0;
    int error = naos_process_command_line_get(process, command_buffer.handle, command_buffer.size, &actual_bytes,
                                              &required_bytes);
    if (error == EOVERFLOW && required_bytes > command_buffer.size)
    {
        error = resize_buffer(command_buffer, required_bytes, page_size);
        if (error == 0)
            error = naos_process_command_line_get(process, command_buffer.handle, command_buffer.size, &actual_bytes,
                                                  &required_bytes);
    }
    if (error == 0 && actual_bytes != 0)
        return static_cast<const char *>(command_buffer.address);
    return status.name_bytes != 0 && status.name != nullptr ? status.name : "?";
}

int print_threads(na_handle_t process, const na_process_status_t &status, const char *command,
                  mapped_buffer &thread_buffer, uint64_t page_size)
{
    uint64_t after_tid = 0;
    for (;;)
    {
        na_process_thread_list_t threads = {
            .struct_size = sizeof(threads),
            .version = NA_PROCESS_THREAD_LIST_API_VERSION,
            .after_tid = after_tid,
        };
        int error = naos_process_thread_list_get(process, thread_buffer.handle, thread_buffer.address,
                                                 thread_buffer.size, &threads);
        if (error == EOVERFLOW && threads.name_required_bytes > thread_buffer.size)
        {
            error = resize_buffer(thread_buffer, threads.name_required_bytes, page_size);
            if (error == 0)
                error = naos_process_thread_list_get(process, thread_buffer.handle, thread_buffer.address,
                                                     thread_buffer.size, &threads);
        }
        if (error != 0)
            return error;

        for (uint32_t i = 0; i < threads.count; ++i)
        {
            const char *name = threads.entries[i].name_bytes != 0 && threads.entries[i].name != nullptr
                                   ? threads.entries[i].name
                                   : command;
            std::printf("%5llu %5llu %5llu %8llu %8llu %4llu %4c %s\n", static_cast<unsigned long long>(status.pid),
                        static_cast<unsigned long long>(threads.entries[i].tid),
                        static_cast<unsigned long long>(status.parent_pid),
                        static_cast<unsigned long long>(pages_to_kib(status.virtual_pages, status.page_size)),
                        static_cast<unsigned long long>(pages_to_kib(status.rss_pages, status.page_size)),
                        static_cast<unsigned long long>(status.thread_count), thread_state(threads.entries[i].state),
                        name);
        }

        const uint64_t next_tid = threads.next_after_tid;
        if (next_tid == 0)
            return 0;
        if (next_tid <= after_tid)
            return EIO;
        after_tid = next_tid;
    }
}
} // namespace

int ps_command(int argc, char **argv)
{
    bool show_threads = false;
    for (int i = 1; i < argc; ++i)
        if (std::strcmp(argv[i], "-T") == 0 || std::strcmp(argv[i], "T") == 0)
            show_threads = true;

    na_handle_t system_status = NA_HANDLE_INVALID;
    int error = naos_system_status_open(&system_status);
    if (error != 0)
        return fail("open system status", error);

    na_system_status_t system = {
        .struct_size = sizeof(system),
        .version = NA_SYSTEM_STATUS_API_VERSION,
    };
    error = naos_system_status_get(system_status, &system);
    if (error != 0 || system.page_size == 0)
    {
        (void)naos_handle_close(system_status);
        return fail("read system status", error != 0 ? error : EINVAL);
    }

    if (show_threads)
        std::printf("%5s %5s %5s %8s %8s %4s %4s %s\n", "PID", "TID", "PPID", "VSZ", "RSS", "THR", "STAT", "COMMAND");
    else
        std::printf("%5s %5s %8s %8s %4s %s\n", "PID", "PPID", "VSZ", "RSS", "THR", "COMMAND");

    mapped_buffer name_buffer;
    mapped_buffer command_buffer;
    mapped_buffer thread_buffer;
    error = resize_buffer(name_buffer, 256, system.page_size);
    if (error == 0)
        error = resize_buffer(command_buffer, 256, system.page_size);
    if (error == 0)
        error = resize_buffer(thread_buffer, 256, system.page_size);
    if (error != 0)
    {
        close_buffer(name_buffer);
        close_buffer(command_buffer);
        close_buffer(thread_buffer);
        (void)naos_handle_close(system_status);
        return fail("allocate process buffers", error);
    }

    uint64_t after_pid = 0;
    for (;;)
    {
        na_system_process_list_t list = {
            .struct_size = sizeof(list),
            .version = NA_SYSTEM_PROCESS_LIST_API_VERSION,
            .after_pid = after_pid,
        };
        error = naos_system_status_list_processes(system_status, &list);
        if (error != 0)
        {
            naos_system_process_list_close(&list);
            close_buffer(name_buffer);
            close_buffer(command_buffer);
            close_buffer(thread_buffer);
            (void)naos_handle_close(system_status);
            return fail("list processes", error);
        }

        for (uint32_t i = 0; i < list.count; ++i)
        {
            const na_handle_t process = list.entries[i].handle;
            na_process_status_t status = {
                .struct_size = sizeof(status),
                .version = NA_PROCESS_STATUS_API_VERSION,
            };
            int status_error =
                naos_process_status_get(process, &status, name_buffer.handle, name_buffer.address, name_buffer.size);
            if (status_error == EOVERFLOW && status.name_required_bytes > name_buffer.size)
            {
                status_error = resize_buffer(name_buffer, status.name_required_bytes, system.page_size);
                if (status_error == 0)
                    status_error = naos_process_status_get(process, &status, name_buffer.handle, name_buffer.address,
                                                           name_buffer.size);
            }
            if (status_error == 0)
            {
                const char *command = process_command(process, command_buffer, system.page_size, status);
                if (show_threads)
                {
                    const int thread_error = print_threads(process, status, command, thread_buffer, system.page_size);
                    if (thread_error != 0)
                        std::fprintf(stderr, "ps: process thread list failed (error %d)\n", thread_error);
                }
                else
                {
                    std::printf("%5llu %5llu %8llu %8llu %4llu %s\n", static_cast<unsigned long long>(status.pid),
                                static_cast<unsigned long long>(status.parent_pid),
                                static_cast<unsigned long long>(pages_to_kib(status.virtual_pages, status.page_size)),
                                static_cast<unsigned long long>(pages_to_kib(status.rss_pages, status.page_size)),
                                static_cast<unsigned long long>(status.thread_count), command);
                }
            }
            (void)naos_handle_close(process);
            list.entries[i].handle = NA_HANDLE_INVALID;
        }

        const uint64_t next_pid = list.next_after_pid;
        naos_system_process_list_close(&list);
        if (next_pid == 0)
            break;
        if (next_pid <= after_pid)
        {
            close_buffer(name_buffer);
            close_buffer(command_buffer);
            close_buffer(thread_buffer);
            (void)naos_handle_close(system_status);
            return fail("process list cursor", EIO);
        }
        after_pid = next_pid;
    }

    close_buffer(name_buffer);
    close_buffer(command_buffer);
    close_buffer(thread_buffer);
    (void)naos_handle_close(system_status);
    return 0;
}
