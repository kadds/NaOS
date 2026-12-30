#include "kernel/boot_managed.hpp"

#include "kernel/arch/klib.hpp"
#include "kernel/errno.hpp"
#include "kernel/kernel.hpp"
#include "kernel/mm/data_plane.hpp"
#include "kernel/mm/memory.hpp"
#include "kernel/mm/memory_intrinsic.hpp"
#include "kernel/mm/new.hpp"
#include "kernel/terminal_views.hpp"
#include "naos/generated/system/Directory.hpp"
#include "naos/generated/system/ServiceDirectory.hpp"
#include "naos/generated/system/Stream.hpp"
#include "naos/generated/system/TerminalSlave.hpp"

namespace boot
{
namespace
{
const boot_module *find_boot_interpreter_module()
{
    if (kernel_args == nullptr || kernel_args->boot_module_count > max_boot_modules)
        return nullptr;
    const boot_module *found = nullptr;
    for (u64 index = 0; index < kernel_args->boot_module_count; ++index)
    {
        const auto &module = kernel_args->boot_modules[index];
        if (strcmp(module.name, "ld-naos") != 0)
            continue;
        if (found != nullptr || module.size == 0)
            return nullptr;
        found = &module;
    }
    return found;
}

bool valid_utf8(const byte *data, u64 size)
{
    for (u64 i = 0; i < size;)
    {
        const u8 first = static_cast<u8>(data[i]);
        if (first == 0)
            return false;
        const u64 width = first < 0x80                     ? 1
                          : first >= 0xc2 && first <= 0xdf ? 2
                          : first >= 0xe0 && first <= 0xef ? 3
                          : first >= 0xf0 && first <= 0xf4 ? 4
                                                           : 0;
        if (width == 0 || width > size - i)
            return false;
        for (u64 j = 1; j < width; ++j)
        {
            if ((static_cast<u8>(data[i + j]) & 0xc0) != 0x80)
                return false;
        }
        if (width >= 3)
        {
            const u8 second = static_cast<u8>(data[i + 1]);
            if ((first == 0xe0 && second < 0xa0) || (first == 0xed && second >= 0xa0) ||
                (first == 0xf0 && second < 0x90) || (first == 0xf4 && second >= 0x90))
                return false;
        }
        i += width;
    }
    return true;
}

struct argument_reader
{
    const byte *data;
    u64 size;
    u64 cursor = 0;

    bool read_count(u32 &result)
    {
        if (size - cursor < sizeof(result))
            return false;
        result = 0;
        for (u64 i = 0; i < sizeof(result); ++i)
            result |= static_cast<u32>(static_cast<u8>(data[cursor++])) << (i * 8);
        return true;
    }

    bool read_string(const byte *&text, u32 &length)
    {
        if (!read_count(length) || length > size - cursor)
            return false;
        text = data + cursor;
        cursor += length;
        return valid_utf8(text, length);
    }
};

bool append(freelibcxx::vector<byte> &target, const byte *data, u64 length)
{
    const u64 offset = target.size();
    if (length > NA_PROCESS_START_MAX_PAYLOAD_BYTES - offset)
        return false;
    target.resize(offset + length, byte{});
    if (target.size() != offset + length)
        return false;
    if (length != 0)
        memcpy(target.data() + offset, data, length);
    return true;
}

bool binding_is(const capability::transferred_resource *ref, u32 binding, u64 scope, const na_uuid_t &uuid)
{
    return ref != nullptr && ref->object() && ref->meta().binding == binding && ref->meta().scope == scope &&
           memory::intrinsic::equal(ref->meta().protocol_uuid.bytes, uuid.bytes, sizeof(uuid.bytes));
}

bool valid_stdio(const capability::transferred_resource *ref)
{
    return binding_is(ref, NA_BINDING_KERNEL_VIEW, NA_SCOPE_STREAM, naos::system::Stream::protocol_uuid) ||
           binding_is(ref, NA_BINDING_CLIENT_END, NA_SCOPE_STREAM, naos::system::Stream::protocol_uuid) ||
           binding_is(ref, NA_BINDING_CLIENT_END, NA_SCOPE_TERMINAL_SLAVE, naos::system::TerminalSlave::protocol_uuid);
}
} // namespace

handle_t<naos::data_plane::memory_object> make_boot_interpreter_image()
{
    const auto *module = find_boot_interpreter_module();
    if (module == nullptr)
        return {};
    auto *image = memory::pa2va<byte *>(phy_addr_t::from(module->start));
    if (image == nullptr || module->size == 0)
        return {};
    auto object = handle_t<naos::data_plane::memory_object>::make(image, module->size);
    if (!object || object->size() != module->size)
        return {};
    return object;
}

i64 decode_dependencies(const u8 *data, u64 bytes, u32 count, freelibcxx::vector<expected_dependency> &expected,
                        bool stage)
{
    if (count > 128 || bytes > 33920)
        return E2BIG;
    if ((bytes != 0 && data == nullptr) || !expected.empty())
        return EINVAL;
    if (!expected.ensure(count))
        return ENOMEM;
    u64 cursor = 0;
    for (u32 index = 0; index < count; ++index)
    {
        if (bytes - cursor < 10)
            return EINVAL;
        const u64 length = static_cast<u64>(data[cursor]) | (static_cast<u64>(data[cursor + 1]) << 8);
        cursor += 2;
        u64 id = 0;
        for (u32 i = 0; i < 8; ++i)
            id |= static_cast<u64>(data[cursor++]) << (8 * i);
        const auto *uri = reinterpret_cast<const char *>(data + cursor);
        if (length > bytes - cursor || !service::directory::is_canonical_uri(uri, length) || (stage ? id > 1 : id == 0))
            return EINVAL;
        for (const auto &existing : expected)
        {
            if (existing.uri.size() == length && memcmp(existing.uri.data(), uri, length) == 0)
                return EINVAL;
        }
        freelibcxx::string stored(memory::KernelAllocatorV, uri, static_cast<int>(length));
        if (stored.size() != length)
            return ENOMEM;
        expected.push_back(std::move(stored), id);
        cursor += length;
    }
    return cursor == bytes ? 0 : EINVAL;
}

i64 bind_dependencies(task::process_t &process, freelibcxx::vector<expected_dependency> &&expected)
{
    if (expected.empty())
        return 0;
    auto directory = service::get_global_service_directory();
    if (!directory)
        return EIO;
    auto stored = handle_t<expected_dependencies>::make(std::move(expected));
    if (!stored)
        return ENOMEM;
    const auto result = directory->with_expected_publications(stored->items, []() -> i64 { return 0; });
    if (result == 0)
        process.managed_dependencies = std::move(stored);
    return result;
}

u64 expected_publication(const task::process_t *process, const char *uri, u64 uri_size)
{
    if (process == nullptr || !process->managed_dependencies)
        return 0;
    const auto &expected = process->managed_dependencies->items;
    for (const auto &entry : expected)
        if (entry.uri.size() == uri_size && memcmp(entry.uri.data(), uri, uri_size) == 0)
            return entry.publication_id;
    return 0;
}

na_status_t choose_stdio(u8 stdin_source, u8 stdout_source, u8 stderr_source, const bootstrap_resources &inherited,
                         fixed_stdio &owned, bootstrap_resources &result)
{
    if (stdin_source < 1 || stdin_source > 2 || stdout_source < 1 || stdout_source > 2 || stderr_source < 1 ||
        stderr_source > 2)
        return NA_STATUS_INVALID_ARGUMENT;
    capability::metadata metadata;
    metadata.binding = NA_BINDING_KERNEL_VIEW;
    metadata.protocol_uuid = naos::system::Stream::protocol_uuid;
    metadata.scope = NA_SCOPE_STREAM;
    metadata.revision = naos::system::Stream::revision;
    metadata.protocol_rights = NA_PROTOCOL_RIGHT_INVOKE;
    metadata.meta_rights = NA_RIGHT_DUPLICATE | NA_RIGHT_TRANSFER | NA_RIGHT_WAIT | NA_RIGHT_INSPECT;
    result = inherited;
    if (stdin_source == 1)
    {
        auto object = handle_t<dev::tty::console_stream>::make(dev::tty::console_stream::eof_index);
        if (!object)
            return NA_STATUS_RESOURCE_EXHAUSTED;
        owned.eof = capability::transferred_resource(khandle(object.get_control()), metadata);
        result.stdin_stream = &owned.eof;
    }
    if (stdout_source == 1 || stderr_source == 1)
    {
        auto object = handle_t<dev::tty::klog_stream>::make();
        if (!object)
            return NA_STATUS_RESOURCE_EXHAUSTED;
        owned.klog = capability::transferred_resource(khandle(object.get_control()), metadata);
        if (stdout_source == 1)
            result.stdout_stream = &owned.klog;
        if (stderr_source == 1)
            result.stderr_stream = &owned.klog;
    }
    return valid_stdio(result.stdin_stream) && valid_stdio(result.stdout_stream) && valid_stdio(result.stderr_stream)
               ? NA_STATUS_OK
               : NA_STATUS_WRONG_BINDING;
}

na_status_t decode_arguments(const char *path, const capability::transferred_resource &encoded,
                             task::process_args_ptr &result)
{
    auto *object = encoded.object() ? encoded.object()->get<naos::data_plane::memory_object>() : nullptr;
    const auto &meta = encoded.meta();
    constexpr u64 access = NA_MEMORY_RIGHT_READ | NA_MEMORY_RIGHT_MAP;
    if (object == nullptr || meta.binding != NA_BINDING_MEMORY_OBJECT || meta.scope != NA_SCOPE_MEMORY_OBJECT ||
        !object->immutable() || (meta.protocol_rights & access) != access || meta.view_length > 65536 ||
        meta.view_offset != 0 || meta.view_length != object->size())
        return NA_STATUS_INVALID_ARGUMENT;
    freelibcxx::vector<byte> wire(memory::KernelAllocatorV);
    wire.resize(meta.view_length, byte{});
    if (wire.size() != meta.view_length)
        return NA_STATUS_RESOURCE_EXHAUSTED;
    u64 read = 0;
    if (object->read(0, wire.data(), wire.size(), read, encoded.object()) != NA_STATUS_OK || read != wire.size())
        return NA_STATUS_IO_ERROR;
    argument_reader reader{wire.data(), wire.size()};
    u32 argc = 0;
    u32 envc = 0;
    if (!reader.read_count(argc) || !reader.read_count(envc) || argc == 0 || argc > NA_PROCESS_START_MAX_ARGC ||
        envc > NA_PROCESS_START_MAX_ENVC)
        return NA_STATUS_INVALID_ARGUMENT;
    auto *allocator = memory::KernelAllocatorV;
    auto *storage = allocator->allocate(sizeof(task::process_args_t), alignof(task::process_args_t));
    if (storage == nullptr)
        return NA_STATUS_RESOURCE_EXHAUSTED;
    task::process_args_ptr args(new (storage) task::process_args_t(allocator, memory::KernelAllocatorV));
    const byte nul{};
    const byte equals = static_cast<byte>('=');
    if (path == nullptr || path[0] != '/' ||
        !append(args->data, reinterpret_cast<const byte *>(path), strlen(path) + 1) || !args->argv.ensure(argc) ||
        !args->env.ensure(envc))
        return NA_STATUS_INVALID_ARGUMENT;
    for (u32 i = 0; i < argc; ++i)
    {
        const byte *value = nullptr;
        u32 length = 0;
        const u64 offset = args->data.size();
        if (!reader.read_string(value, length))
            return NA_STATUS_INVALID_ARGUMENT;
        if (i == 0)
        {
            // The early-role module token is boot metadata, not argv[0]. Match
            // ordinary image launches by exposing the actual executable path.
            args->argv.push_back(static_cast<u32>(strlen(path) + 1), 0);
            continue;
        }
        if (!append(args->data, value, length) || !append(args->data, &nul, 1))
            return NA_STATUS_RESOURCE_EXHAUSTED;
        args->argv.push_back(length + 1, offset);
    }
    for (u32 i = 0; i < envc; ++i)
    {
        const byte *key = nullptr;
        const byte *value = nullptr;
        u32 key_length = 0;
        u32 value_length = 0;
        const u64 offset = args->data.size();
        if (!reader.read_string(key, key_length) || key_length == 0 || !reader.read_string(value, value_length))
            return NA_STATUS_INVALID_ARGUMENT;
        for (u32 index = 0; index < key_length; ++index)
        {
            if (key[index] == equals)
                return NA_STATUS_INVALID_ARGUMENT;
        }
        if (!append(args->data, key, key_length) || !append(args->data, &equals, 1) ||
            !append(args->data, value, value_length) || !append(args->data, &nul, 1))
            return NA_STATUS_RESOURCE_EXHAUSTED;
        args->env.push_back(args->data.size() - offset, offset);
    }
    if (reader.cursor != reader.size)
        return NA_STATUS_INVALID_ARGUMENT;
    result = std::move(args);
    return NA_STATUS_OK;
}

na_status_t install_managed_bootstrap(task::process_t &process, handle_t<service::directory> view,
                                      u64 directory_protocol_rights, u64 directory_meta_rights,
                                      const bootstrap_resources &resources)
{
    const bool rooted = resources.root != nullptr;
    if (!view || rooted != (resources.cwd != nullptr) || !valid_stdio(resources.stdin_stream) ||
        !valid_stdio(resources.stdout_stream) || !valid_stdio(resources.stderr_stream) ||
        (rooted && (!binding_is(resources.root, NA_BINDING_CLIENT_END, NA_SCOPE_DIRECTORY,
                                naos::system::Directory::protocol_uuid) ||
                    !binding_is(resources.cwd, NA_BINDING_CLIENT_END, NA_SCOPE_DIRECTORY,
                                naos::system::Directory::protocol_uuid) ||
                    resources.root->object().get_control() == resources.cwd->object().get_control())))
        return NA_STATUS_WRONG_BINDING;

    capability::metadata meta;
    meta.binding = NA_BINDING_KERNEL_VIEW;
    meta.protocol_uuid = naos::system::ServiceDirectory::protocol_uuid;
    meta.scope = NA_SCOPE_SERVICE_DIRECTORY;
    meta.revision = naos::system::ServiceDirectory::revision;
    meta.meta_rights = directory_meta_rights;
    meta.protocol_rights = directory_protocol_rights;
    auto &table = process.resource;
    const na_handle_t directory = table.install_native(khandle(view.get_control()), meta);
    const auto install = [&](const capability::transferred_resource *entry) {
        return entry == nullptr ? NA_HANDLE_INVALID : table.install_native(khandle(entry->object()), entry->meta());
    };
    const na_handle_t root = install(resources.root);
    const na_handle_t cwd = install(resources.cwd);
    const na_handle_t in = install(resources.stdin_stream);
    const na_handle_t out = resources.stdout_stream == resources.stdin_stream ? in : install(resources.stdout_stream);
    const na_handle_t err = resources.stderr_stream == resources.stdin_stream    ? in
                            : resources.stderr_stream == resources.stdout_stream ? out
                                                                                 : install(resources.stderr_stream);
    if (directory == NA_HANDLE_INVALID || in == NA_HANDLE_INVALID || out == NA_HANDLE_INVALID ||
        err == NA_HANDLE_INVALID || (rooted && (root == NA_HANDLE_INVALID || cwd == NA_HANDLE_INVALID)))
    {
        for (const auto handle : {directory, root, cwd, in, out, err})
        {
            if (handle != NA_HANDLE_INVALID)
                table.close_native(handle);
        }
        return NA_STATUS_RESOURCE_EXHAUSTED;
    }
    process.exec_root_directory = root;
    process.exec_current_directory = cwd;
    process.exec_service_directory = directory;
    process.console_in_handle = in;
    process.console_out_handle = out;
    process.console_err_handle = err;
    process.managed_bootstrap_pending.store(true, std::memory_order_release);
    return NA_STATUS_OK;
}

} // namespace boot
