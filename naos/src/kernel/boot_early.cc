#include "kernel/boot_managed.hpp"

#include "kernel/arch/klib.hpp"
#include "kernel/kernel.hpp"
#include "kernel/mm/data_plane.hpp"
#include "kernel/mm/memory.hpp"
#include "kernel/service_directory_policy.hpp"
#include "kernel/ucontext.hpp"
#include "naos/generated/system/MemoryObject.hpp"

namespace boot
{
namespace
{
constexpr const char *role_tokens[] = {nullptr, "platformd", "pcied", "rootfsd"};
constexpr const char *role_paths[] = {nullptr, "/bin/sys/platformd", "/bin/sys/pcied", "/bin/sys/exfatd"};
lock::mutex_t roles_lock;
std::atomic<process_id> roles[3]{};

const boot_module *find_role_image(u8 role)
{
    if (role < 1 || role > 3 || kernel_args == nullptr || kernel_args->boot_module_count > max_boot_modules)
        return nullptr;
    const boot_module *image = nullptr;
    for (u64 i = 0; i < kernel_args->boot_module_count; ++i)
    {
        const auto &module = kernel_args->boot_modules[i];
        if (strcmp(module.name, role_tokens[role]) != 0)
            continue;
        if (image != nullptr || module.size == 0)
            return nullptr;
        image = &module;
    }
    return image;
}

} // namespace

na_status_t prepare_early_role(u8 role, task::process_t &owner, const capability::transferred_resource &arguments,
                               const bootstrap_resources &resources,
                               freelibcxx::vector<service::directory::typed_grant> &&grants, bool derive_views,
                               bool allow_process_spawn, task::process_t *&child)
{
    child = nullptr;
    const auto *module = find_role_image(role);
    if (module == nullptr)
        return NA_STATUS_ACCESS_DENIED;
    uctx::LockGuard_t guard(roles_lock);
    if (roles[role - 1].load(std::memory_order_acquire) != 0)
        return NA_STATUS_ALREADY_CONSUMED;
    auto global = service::get_global_service_directory();
    auto boot_manager = service::directory::make_boot_manager_view(global);
    bool has_observe_grant = false;
    for (const auto &grant : grants)
        has_observe_grant |= grant.operation == service::directory::grant_operation::observe;
    auto view = service::directory::make_typed_view(boot_manager, std::move(grants));
    if (!view)
        return NA_STATUS_RESOURCE_EXHAUSTED;
    task::process_args_ptr args;
    const auto decoded = decode_arguments(role_paths[role], arguments, args);
    if (decoded != NA_STATUS_OK)
        return decoded;
    auto *bytes = memory::pa2va<byte *>(phy_addr_t::from(module->start));
    const u64 size = module->size;
    auto image = handle_t<naos::data_plane::memory_object>::make(bytes, size);
    if (!image || image->size() != size)
        return NA_STATUS_RESOURCE_EXHAUSTED;
    // This role is launched directly from a Multiboot2 module before the disk
    // namespace is ready, so pair it with the loader from the boot modules.
    auto interpreter = make_boot_interpreter_image();
    if (!interpreter)
        return NA_STATUS_NOT_SUPPORTED;
    const auto flags = task::create_process_flags::deferred_start | task::create_process_flags::no_shared_root |
                       task::create_process_flags::no_shared_work_dir | task::create_process_flags::no_shared_files |
                       task::create_process_flags::no_shared_stdin | task::create_process_flags::no_shared_stdout |
                       task::create_process_flags::no_shared_stderror | task::create_process_flags::interpreter_first;
    khandle interpreter_backing(interpreter.get_control());
    auto *process = task::create_process(std::move(interpreter), std::move(interpreter_backing), std::move(args), flags,
                                         {}, &owner);
    if (process == nullptr)
        return NA_STATUS_RESOURCE_EXHAUSTED;
    capability::metadata image_meta;
    image_meta.binding = NA_BINDING_MEMORY_OBJECT;
    image_meta.protocol_uuid = naos::system::MemoryObject::protocol_uuid;
    image_meta.scope = NA_SCOPE_MEMORY_OBJECT;
    image_meta.revision = naos::system::MemoryObject::revision;
    image_meta.meta_rights = NA_RIGHT_INSPECT;
    image_meta.protocol_rights = NA_MEMORY_RIGHT_READ | NA_MEMORY_RIGHT_MAP | NA_MEMORY_RIGHT_INFO;
    image_meta.view_length = size;
    process->pending_loader_target = process->resource.install_native(khandle(image.get_control()), image_meta);
    if (process->pending_loader_target == NA_HANDLE_INVALID)
    {
        task::abort_unstarted_process(process);
        return NA_STATUS_RESOURCE_EXHAUSTED;
    }
    process->managed_main_image = khandle(image.get_control());
    process->managed_boot_role = role;
    // Early role processes are bound to the image and namespace prepared by
    // the boot manager. They cannot fork or exec into a less constrained
    // image. pcied has a narrow process_spawn exception for deferred,
    // individually granted drivers; those children are marked managed too.
    process->managed_daemon = true;
    process->managed_process_spawn = allow_process_spawn;
    roles[role - 1].store(process->pid, std::memory_order_release);
    const u64 rights = NA_PROTOCOL_RIGHT_INVOKE | (has_observe_grant ? NA_SERVICE_DIRECTORY_RIGHT_OBSERVE : 0) |
                       (derive_views ? NA_SERVICE_DIRECTORY_RIGHT_CREATE_VIEW : 0);
    const u64 meta_rights = service::bootstrap_service_directory_meta_rights(derive_views);
    const auto installed = install_managed_bootstrap(*process, std::move(view), rights, meta_rights, resources);
    if (installed != NA_STATUS_OK)
    {
        task::abort_unstarted_process(process);
        return installed;
    }
    child = process;
    return NA_STATUS_OK;
}

void release_early_role(u8 role, process_id pid)
{
    if (role >= 1 && role <= 3)
        roles[role - 1].compare_exchange_strong(pid, 0, std::memory_order_acq_rel);
}
} // namespace boot
