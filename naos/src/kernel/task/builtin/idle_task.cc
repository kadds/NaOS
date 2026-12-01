#include "kernel/task/builtin/idle_task.hpp"
#include "kernel/arch/idt.hpp"
#include "kernel/ipc/invocation.hpp"
#include "kernel/kernel.hpp"
#include "kernel/log.hpp"
#include "kernel/mm/data_plane.hpp"
#include "kernel/mm/memory.hpp"
#include "kernel/scheduler.hpp"
#include "kernel/service_directory.hpp"
#include "kernel/service_directory_policy.hpp"
#include "kernel/smp.hpp"
#include "kernel/task.hpp"
#include "kernel/task/binary_handle/elf_format.hpp"
#include "kernel/task/builtin/input_task.hpp"
#include "kernel/task/builtin/soft_irq_task.hpp"
#include "naos/generated/system/MemoryObject.hpp"
#include "naos/generated/system/ServiceDirectory.hpp"

namespace task::builtin::vfsd
{
void main(task::thread_start_info_t *info);
}

namespace task::builtin::ramdiskd
{
void main(task::thread_start_info_t *info);
}

KLOG_MODULE(task);
namespace task::builtin::idle
{
namespace
{
/// Look up a boot module by its fixed authority token; returns
/// nullptr when the module was not provided at boot.
const boot_module *find_boot_module(kernel_start_args *boot_args, const char *name)
{
    if (boot_args == nullptr)
        return nullptr;
    for (u64 i = 0; i < boot_args->boot_module_count; i++)
    {
        auto &module = boot_args->boot_modules[i];
        if (module.size != 0 && strcmp(module.name, name) == 0)
            return &module;
    }
    return nullptr;
}

bool valid_boot_loader(const boot_module &module)
{
    namespace elf = bin_handle::elf_format;
    const u64 size = module.size;
    const auto *image = memory::pa2va<const byte *>(phy_addr_t::from(module.start));
    if (image == nullptr || size < sizeof(elf::elf_header_64))
        return false;
    const auto &header = *reinterpret_cast<const elf::elf_header_64 *>(image);
    if (header.phoff > size)
        return false;
    const auto *programs = reinterpret_cast<const elf::program_64 *>(image + header.phoff);
    elf::dynamic_image_plan plan{};
    return elf::plan_et_dyn(header, programs, size, memory::page_size, memory::user_mmap_top_address, plan) ==
           elf::status::ok;
}

task::process_t *create_early_module(const boot_module &module, const char *path, task::thread_start_func entry)
{
    // kernel_start_args is packed: copy fields before binding them.
    const u64 image_addr = module.start;
    const u64 image_size = module.size;
    auto *image = memory::pa2va<byte *>(phy_addr_t::from(image_addr));
    if (image == nullptr || image_size == 0)
        KLOG_PANIC("boot module {} is invalid", path);
    KLOG_INFO("boot module {} found ({} bytes)", path, image_size);

    // Immutable zero-copy exec image over the relocated module bytes.
    auto image_object = handle_t<naos::data_plane::memory_object>::make(image, image_size);
    if (!image_object || image_object->size() != image_size)
        KLOG_PANIC("Can't create exec image for boot module {}", path);
    khandle image_backing(image_object.get_control());

    auto *process = task::create_process(std::move(image_object), std::move(image_backing), entry,
                                         task::make_boot_process_args(path), create_process_flags::deferred_start);
    if (process == nullptr)
        KLOG_PANIC("Can't load ELF of boot module {}", path);
    return process;
}

/// Publish a boot module as a one-shot, read-only MemoryObject for the
/// userland boot manager.  The kernel owns the initial module bytes, but does
/// not decide when the filesystem worker or init process is created.
void publish_boot_module(const boot_module &module, const char *uri, u64 uri_size)
{
    const u64 image_addr = module.start;
    const u64 image_size = module.size;
    auto *image = memory::pa2va<byte *>(phy_addr_t::from(image_addr));
    if (image == nullptr || image_size == 0)
        KLOG_PANIC("boot module {} is invalid", module.name);

    auto image_object = handle_t<naos::data_plane::memory_object>::make(image, image_size);
    if (!image_object || image_object->size() != image_size)
        KLOG_PANIC("Can't publish boot module {}", module.name);
    khandle service_object(image_object.get_control());

    capability::metadata metadata;
    metadata.binding = NA_BINDING_MEMORY_OBJECT;
    metadata.protocol_uuid = naos::system::MemoryObject::protocol_uuid;
    metadata.scope = NA_SCOPE_MEMORY_OBJECT;
    metadata.revision = naos::system::MemoryObject::revision;
    metadata.meta_rights = NA_RIGHT_TRANSFER | NA_RIGHT_INSPECT | NA_RIGHT_WAIT;
    metadata.protocol_rights = NA_MEMORY_RIGHT_READ | NA_MEMORY_RIGHT_MAP | NA_MEMORY_RIGHT_INFO;
    metadata.view_offset = 0;
    metadata.view_length = image_size;
    const auto status = service::register_kernel_service(uri, uri_size, std::move(service_object), metadata, true);
    if (status != 0)
        KLOG_PANIC("Unable to publish boot module {} (status {})", module.name, status);
    KLOG_INFO("boot module {} published service={}", module.name, uri);
}

u64 boot_module_token_size(const boot_module &module)
{
    u64 size = 0;
    while (size < sizeof(module.name) && module.name[size] != '\0')
        size++;
    return size;
}

bool is_pci_driver_boot_module(const boot_module &module)
{
    constexpr char prefix[] = "pdrv-";
    constexpr u64 prefix_size = sizeof(prefix) - 1;
    const u64 name_size = boot_module_token_size(module);
    if (name_size <= prefix_size || name_size == sizeof(module.name) || memcmp(module.name, prefix, prefix_size) != 0)
        return false;
    for (u64 index = prefix_size; index < name_size; index++)
    {
        const auto value = static_cast<unsigned char>(module.name[index]);
        if (!(value >= 'a' && value <= 'z') && !(value >= '0' && value <= '9') && value != '-' && value != '_')
            return false;
    }
    return true;
}

u64 make_pci_driver_boot_module_uri(const boot_module &module, char *uri, u64 capacity)
{
    constexpr char prefix[] = "naos://service/boot/module/";
    constexpr u64 prefix_size = sizeof(prefix) - 1;
    if (uri == nullptr || !is_pci_driver_boot_module(module))
        return 0;
    const u64 name_size = boot_module_token_size(module);
    const u64 total_size = prefix_size + name_size;
    if (total_size >= capacity)
        return 0;
    memcpy(uri, prefix, prefix_size);
    memcpy(uri + prefix_size, module.name, name_size);
    uri[total_size] = '\0';
    return total_size;
}

void publish_pci_driver_boot_modules(kernel_start_args *boot_args)
{
    if (boot_args == nullptr)
        return;
    for (u64 index = 0; index < boot_args->boot_module_count; index++)
    {
        const auto &module = boot_args->boot_modules[index];
        char uri[64]{};
        const u64 uri_size = make_pci_driver_boot_module_uri(module, uri, sizeof(uri));
        if (uri_size != 0)
            publish_boot_module(module, uri, uri_size);
    }
}

void start_early_module(task::process_t *process)
{
    if (process == nullptr)
        return;
    if (task::setsid(process) < 0)
        KLOG_WARN("Unable to create boot module session");
    if (!task::start_process(process))
        KLOG_PANIC("Unable to start early service process {}", process->pid);
}

/// Launch the early service from its dedicated Multiboot module
/// (USERSPACE_FILESYSTEM_ADR §5.1.1-§5.1.4). The kernel neither opens
/// /bin/init nor resolves filesystem data; any module failure stops the boot
/// instead of falling back to kernel VFS.
task::process_t *launch_vfsd(const boot_module &module)
{
    auto *vfsd_process = create_early_module(module, "/bin/sys/vfsd", builtin::vfsd::main);
    return vfsd_process;
}

void launch_platform_service(const boot_module &module, const char *path, task::thread_start_func entry)
{
    auto *process = create_early_module(module, path, entry);
    const bool is_platformd = strcmp(module.name, "platformd") == 0;
    const bool is_pcied = strcmp(module.name, "pcied") == 0;
    const char *allowed_uris[] = {service::firmware_root_uri, service::acpi_fixed_hardware_uri,
                                  service::acpi_resource_authority_uri, service::platform_pci_topology_uri};
    const char *pci_uris[max_boot_modules + 2] = {service::pci_discovery_uri, service::platform_pci_topology_uri};
    char pci_driver_uris[max_boot_modules][64]{};
    u64 pci_uri_count = 2;
    if (is_pcied && ::kernel_args != nullptr)
    {
        if (::kernel_args->boot_module_count > max_boot_modules)
            KLOG_PANIC("boot module count exceeds the kernel table capacity");
        for (u64 index = 0; index < ::kernel_args->boot_module_count; index++)
        {
            const auto &driver_module = ::kernel_args->boot_modules[index];
            const u64 uri_size =
                make_pci_driver_boot_module_uri(driver_module, pci_driver_uris[index], sizeof(pci_driver_uris[index]));
            if (uri_size != 0)
                pci_uris[pci_uri_count++] = pci_driver_uris[index];
        }
    }
    const char *const *view_uris = is_platformd ? allowed_uris : pci_uris;
    const u64 view_uri_count = is_platformd ? 4 : pci_uri_count;
    auto global_directory = service::get_global_service_directory();
    const char *platform_publish_uris[] = {service::platform_pci_topology_uri, service::platform_power_control_uri};
    const char *pci_publish_uris[] = {service::pci_block_device_catalog_uri};
    auto scoped_directory =
        is_platformd ? service::directory::make_scoped_provider_view(global_directory, view_uris, view_uri_count,
                                                                     platform_publish_uris, 2)
        : is_pcied   ? service::directory::make_scoped_provider_view(global_directory, view_uris, view_uri_count,
                                                                     pci_publish_uris, 1)
                     : service::directory::make_scoped_view(global_directory, view_uris, view_uri_count);
    if (!scoped_directory)
        KLOG_PANIC("unable to create scoped ServiceDirectory for {}", path);
    capability::metadata metadata;
    metadata.binding = NA_BINDING_KERNEL_VIEW;
    metadata.protocol_uuid = naos::system::ServiceDirectory::protocol_uuid;
    metadata.scope = NA_SCOPE_SERVICE_DIRECTORY;
    metadata.revision = naos::system::ServiceDirectory::revision;
    // pcied mints narrower views for its driver children, so its parent view
    // needs TRANSFER for that constrained delegation. platformd consumes its
    // scoped view directly and does not need TRANSFER.
    metadata.meta_rights = service::bootstrap_service_directory_meta_rights(is_pcied);
    metadata.protocol_rights = NA_PROTOCOL_RIGHT_INVOKE;
    if (!is_platformd)
        metadata.protocol_rights |= NA_SERVICE_DIRECTORY_RIGHT_CREATE_VIEW;
    if (is_platformd)
        metadata.protocol_rights |= NA_SERVICE_DIRECTORY_RIGHT_SYSTEM_MANAGER;
    if (is_pcied)
        metadata.protocol_rights |= NA_SERVICE_DIRECTORY_RIGHT_PROVIDER;
    process->early_service_directory_handle = process->resource.install_native(std::move(scoped_directory), metadata);
    if (process->early_service_directory_handle == NA_HANDLE_INVALID)
        KLOG_PANIC("unable to install scoped ServiceDirectory for {}", path);
    start_early_module(process);
}

} // namespace

std::atomic_bool is_init = false;
void main(void *arg)
{
    KLOG_DEBUG("idle task running at cpu {}", cpu::current().id());
    if (cpu::current().is_bsp())
    {
        log::start_workers();
        auto p = task::create_kernel_process(builtin::softirq::main, 0, create_thread_flags::real_time_rr);
        KLOG_DEBUG("softirqd created tid={}", p->main_thread->tid);
        kassert(p->pid == 1, "BUG check failed.");
        is_init = true;
        task::create_kernel_process(builtin::input::main, 0, create_thread_flags::real_time_rr);
        naos::ipc::init_kernel_dispatch_worker();
        naos::data_plane::init_pager_worker();

        // The early service owns the root namespace and spawns init.  Phase 4
        // deliberately has no kernel-rootfs fallback: booting without vfsd
        // is a configuration error, rather than silently selecting the old
        // global_root/native_directory path.
        auto *boot_args = ::kernel_args;
        if (boot_args == nullptr)
            KLOG_PANIC("kernel boot arguments missing; vfsd is required");
        // Unknown self-declared boot modules are ignored but logged so new
        // tokens are diagnosable at debug level. The fixed authorities are
        // the only modules that participate in the boot contract.
        if (boot_args != nullptr)
        {
            for (u64 i = 0; i < boot_args->boot_module_count; i++)
            {
                auto &module = boot_args->boot_modules[i];
                if (strcmp(module.name, "vfsd") != 0 && strcmp(module.name, "rootfsd") != 0 &&
                    strcmp(module.name, "platformd") != 0 && strcmp(module.name, "pcied") != 0 &&
                    strcmp(module.name, "ld-naos") != 0 && !is_pci_driver_boot_module(module))
                    KLOG_DEBUG("ignoring unknown boot module '{}'", module.name);
            }
        }
        u64 total_module_bytes = 0;
        u64 reserved_module_bytes = 0;
        for (u64 i = 0; i < boot_args->boot_module_count; i++)
        {
            auto &entry = boot_args->boot_modules[i];
            if (entry.size == 0)
            {
                KLOG_WARN("ignoring empty boot module token='{}'", static_cast<const char *>(entry.name));
                continue;
            }
            const u64 start = entry.start;
            const u64 size = entry.size;
            total_module_bytes += size;
            reserved_module_bytes +=
                memory::align_up(start + size, memory::page_size) - memory::align_down(start, memory::page_size);
            KLOG_INFO("mod-table[{}] name={} start={:x} size={:x}", i, static_cast<const char *>(entry.name), start,
                      size);
        }
        KLOG_INFO("boot modules count={} image_bytes={} reserved_bytes={}",
                  static_cast<u64>(boot_args->boot_module_count), total_module_bytes, reserved_module_bytes);
        const boot_module *vfsd_module = find_boot_module(boot_args, "vfsd");
        if (vfsd_module == nullptr)
            KLOG_PANIC("vfsd boot module missing; kernel VFS fallback disabled");
        const boot_module *platformd_module = find_boot_module(boot_args, "platformd");
        const boot_module *pcied_module = find_boot_module(boot_args, "pcied");
        const boot_module *rootfsd_module = find_boot_module(boot_args, "rootfsd");
        if (platformd_module == nullptr || pcied_module == nullptr || rootfsd_module == nullptr)
            KLOG_PANIC("system-root boot module missing: {}", platformd_module == nullptr ? "platformd"
                                                              : pcied_module == nullptr   ? "pcied"
                                                                                          : "rootfsd");
        if (find_boot_module(boot_args, "pdrv-vblk") == nullptr)
            KLOG_PANIC("system-root boot module missing: pdrv-vblk");
        const boot_module *loader_module = find_boot_module(boot_args, "ld-naos");
        if (loader_module == nullptr || !valid_boot_loader(*loader_module))
            KLOG_PANIC("ld-naos boot module missing or invalid");
        auto *loader_bytes = memory::pa2va<byte *>(phy_addr_t::from(loader_module->start));
        if (!task::install_boot_loader(loader_bytes, loader_module->size))
            KLOG_PANIC("ld-naos boot image backing unavailable");
        KLOG_INFO("ld-naos boot module admitted");

        publish_pci_driver_boot_modules(boot_args);
        publish_boot_module(*rootfsd_module, service::boot_module_rootfsd_uri,
                            sizeof(service::boot_module_rootfsd_uri) - 1);
        launch_platform_service(*platformd_module, "/bin/sys/platformd", builtin::vfsd::main);
        launch_platform_service(*pcied_module, "/bin/sys/pcied", builtin::vfsd::main);
        KLOG_INFO("starting vfsd early module");
        auto *vfsd_process = launch_vfsd(*vfsd_module);
        // vfsd is the trusted userland boot manager in both modes.  It owns
        // the decision to create the filesystem worker and the eventual init;
        // the kernel only treats the manager as the root process for fatal
        // lifecycle handling.
        set_init_process(vfsd_process);

        start_early_module(vfsd_process);
    }
    else
    {
        while (!is_init)
        {
            cpu_pause();
        }
        /// soft irq process
        auto t = task::create_thread(task::find_pid(1), builtin::softirq::main, nullptr, 0,
                                     create_thread_flags::real_time_rr);
        KLOG_DEBUG("softirqd created tid={}", t->tid);
    }

    task::thread_yield();
    while (1)
    {
        kassert(arch::idt::is_enable(), "Bug check failed.");
        cpu_halt();
    }
}
} // namespace task::builtin::idle
