#include "kernel/task/builtin/idle_task.hpp"
#include "kernel/arch/idt.hpp"
#include "kernel/boot_launch_control.hpp"
#include "kernel/boot_managed.hpp"
#include "kernel/cpu_idle.hpp"
#include "kernel/ipc/channel.hpp"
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
#include "kernel/timer.hpp"
#include "naos/generated/system/BootLaunchControl.hpp"
#include "naos/generated/system/MemoryObject.hpp"
#include "naos/generated/system/ServiceDirectory.hpp"

KLOG_MODULE(task);
namespace task::builtin::idle
{
namespace
{
const boot_module *find_unique_boot_module(kernel_start_args *boot_args, const char *name)
{
    if (boot_args == nullptr)
        return nullptr;
    const boot_module *found = nullptr;
    for (u64 i = 0; i < boot_args->boot_module_count; i++)
    {
        const auto &module = boot_args->boot_modules[i];
        if (strcmp(module.name, name) != 0)
            continue;
        if (found != nullptr)
            KLOG_PANIC("duplicate boot module '{}'", name);
        found = &module;
    }
    return found;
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

task::process_t *create_early_module(const boot_module &module, const boot_module &interpreter_module, const char *path)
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
    auto *interpreter_bytes = memory::pa2va<byte *>(phy_addr_t::from(interpreter_module.start));
    auto interpreter_object =
        handle_t<naos::data_plane::memory_object>::make(interpreter_bytes, interpreter_module.size);
    if (interpreter_bytes == nullptr || !interpreter_object || interpreter_object->size() != interpreter_module.size)
        KLOG_PANIC("Can't create interpreter image for boot module {}", path);
    khandle interpreter_backing(interpreter_object.get_control());

    const auto flags = create_process_flags::deferred_start | create_process_flags::no_shared_files |
                       create_process_flags::no_shared_stdin | create_process_flags::no_shared_stdout |
                       create_process_flags::no_shared_stderror | create_process_flags::interpreter_first;
    auto *process = task::create_process(std::move(interpreter_object), std::move(interpreter_backing),
                                         task::make_boot_process_args(path), flags);
    if (process == nullptr)
        KLOG_PANIC("Can't load interpreter for boot module {}", path);
    capability::metadata metadata;
    metadata.binding = NA_BINDING_MEMORY_OBJECT;
    metadata.protocol_uuid = naos::system::MemoryObject::protocol_uuid;
    metadata.scope = NA_SCOPE_MEMORY_OBJECT;
    metadata.revision = naos::system::MemoryObject::revision;
    metadata.protocol_rights = NA_MEMORY_RIGHT_READ | NA_MEMORY_RIGHT_MAP | NA_MEMORY_RIGHT_INFO;
    metadata.meta_rights = NA_RIGHT_INSPECT;
    metadata.view_length = image_size;
    process->pending_loader_target = process->resource.install_native(khandle(image_object.get_control()), metadata);
    if (process->pending_loader_target == NA_HANDLE_INVALID)
    {
        task::abort_unstarted_process(process);
        KLOG_PANIC("Can't install target image for boot module {}", path);
    }
    process->managed_main_image = khandle(image_object.get_control());
    return process;
}

/// Publish a read-only MemoryObject for a boot module. Consumers get access
/// only through the URI grants in the boot manifest.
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
    // A scoped loader grant may need a second local handle while parsing ELF
    // metadata. Consumers still receive DUPLICATE only when their typed
    // ServiceDirectory grant explicitly allows it.
    metadata.meta_rights = NA_RIGHT_TRANSFER | NA_RIGHT_DUPLICATE | NA_RIGHT_INSPECT | NA_RIGHT_WAIT;
    metadata.protocol_rights = NA_MEMORY_RIGHT_READ | NA_MEMORY_RIGHT_MAP | NA_MEMORY_RIGHT_INFO;
    metadata.view_offset = 0;
    metadata.view_length = image_size;
    const auto status = service::register_kernel_service(uri, uri_size, std::move(service_object), metadata, false);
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

u64 make_boot_module_uri(const boot_module &module, char *uri, u64 capacity)
{
    constexpr char prefix[] = "naos://service/boot/module/";
    constexpr u64 prefix_size = sizeof(prefix) - 1;
    if (uri == nullptr)
        return 0;
    const u64 name_size = boot_module_token_size(module);
    if (name_size == 0 || name_size == sizeof(module.name))
        return 0;
    for (u64 index = 0; index < name_size; index++)
    {
        const auto value = static_cast<unsigned char>(module.name[index]);
        if (!(value >= 'a' && value <= 'z') && !(value >= '0' && value <= '9') && value != '-' && value != '_')
            return 0;
    }
    const u64 total_size = prefix_size + name_size;
    if (total_size >= capacity)
        return 0;
    memcpy(uri, prefix, prefix_size);
    memcpy(uri + prefix_size, module.name, name_size);
    uri[total_size] = '\0';
    return total_size;
}

void publish_boot_modules(kernel_start_args *boot_args)
{
    if (boot_args == nullptr)
        return;
    for (u64 index = 0; index < boot_args->boot_module_count; index++)
    {
        const auto &module = boot_args->boot_modules[index];
        if (module.size == 0)
            continue;
        char uri[64]{};
        const u64 uri_size = make_boot_module_uri(module, uri, sizeof(uri));
        if (uri_size == 0)
            KLOG_PANIC("boot module token cannot form a service URI");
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
/// disk system executables nor resolves filesystem data; any module failure stops the boot
/// instead of falling back to kernel VFS.
task::process_t *launch_vfsd(const boot_module &module, const boot_module &interpreter_module)
{
    auto *vfsd_process = create_early_module(module, interpreter_module, "/bin/sys/vfsd");
    auto parent = service::directory::make_boot_manager_view(service::get_global_service_directory());
    freelibcxx::vector<service::directory::typed_grant> grants(memory::MemoryAllocatorV);
    if (!parent || !grants.ensure(2) || grants.capacity() < 2)
        KLOG_PANIC("unable to allocate vfsd bootstrap ServiceDirectory grants");
    freelibcxx::string configset_uri(memory::KernelCommonAllocatorV, service::boot_configset_uri,
                                     sizeof(service::boot_configset_uri) - 1);
    freelibcxx::string launch_uri(memory::KernelCommonAllocatorV, service::boot_launch_control_uri,
                                  sizeof(service::boot_launch_control_uri) - 1);
    if (configset_uri.size() != sizeof(service::boot_configset_uri) - 1 ||
        launch_uri.size() != sizeof(service::boot_launch_control_uri) - 1)
        KLOG_PANIC("unable to allocate vfsd bootstrap URI grants");
    grants.push_back(std::move(configset_uri), service::directory::grant_operation::resolve, NA_BINDING_MEMORY_OBJECT,
                     naos::system::MemoryObject::protocol_uuid, naos::system::MemoryObject::revision,
                     naos::system::MemoryObject::revision, naos::system::MemoryObject::features,
                     NA_MEMORY_RIGHT_READ | NA_MEMORY_RIGHT_MAP | NA_MEMORY_RIGHT_INFO, NA_RIGHT_INSPECT);
    grants.push_back(std::move(launch_uri), service::directory::grant_operation::resolve, NA_BINDING_KERNEL_VIEW,
                     naos::system::BootLaunchControl::protocol_uuid, naos::system::BootLaunchControl::revision,
                     naos::system::BootLaunchControl::revision, naos::system::BootLaunchControl::features,
                     NA_PROTOCOL_RIGHT_INVOKE, NA_RIGHT_INSPECT);
    if (grants.size() != 2)
        KLOG_PANIC("unable to populate vfsd bootstrap ServiceDirectory grants");
    auto scoped_directory = service::directory::make_typed_view(parent, std::move(grants));
    if (!scoped_directory)
        KLOG_PANIC("unable to create vfsd bootstrap ServiceDirectory view");
    boot::fixed_stdio owned_stdio;
    boot::bootstrap_resources stdio;
    if (boot::choose_stdio(1, 1, 1, {}, owned_stdio, stdio) != NA_STATUS_OK ||
        boot::install_managed_bootstrap(*vfsd_process, std::move(scoped_directory),
                                        service::bootstrap_service_directory_rights(0),
                                        service::bootstrap_service_directory_meta_rights(false), stdio) != NA_STATUS_OK)
        KLOG_PANIC("unable to install vfsd boot resources");
    return vfsd_process;
}

} // namespace

std::atomic_bool is_init = false;
void main(void *arg)
{
    KLOG_DEBUG("idle task running at cpu {}", cpu::current().id());
    if (cpu::current().is_bsp())
    {
        log::start_workers();
        auto p =
            task::create_kernel_process("softirqd", builtin::softirq::main, 0,
                                        create_process_flags::real_time_rr | create_process_flags::pin_current_cpu);
        KLOG_DEBUG("softirqd created tid={}", p->main_thread->tid);
        kassert(p->pid == 1, "BUG check failed.");
        is_init = true;
        task::create_kernel_process("inputd", builtin::input::main, 0, create_process_flags::real_time_rr);
        naos::ipc::init_kernel_dispatch_worker();
        naos::data_plane::init_pager_worker();

        // The early service owns the root namespace and spawns init.  Phase 4
        // deliberately has no kernel-rootfs fallback: booting without vfsd
        // is a configuration error, rather than silently selecting the old
        // global_root/native_directory path.
        auto *boot_args = ::kernel_args;
        if (boot_args == nullptr)
            KLOG_PANIC("kernel boot arguments missing; vfsd is required");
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
        const boot_module *vfsd_module = find_unique_boot_module(boot_args, "vfsd");
        if (vfsd_module == nullptr)
            KLOG_PANIC("vfsd boot module missing; kernel VFS fallback disabled");
        const boot_module *loader_module = find_unique_boot_module(boot_args, "ld-naos");
        if (loader_module == nullptr || !valid_boot_loader(*loader_module))
            KLOG_PANIC("ld-naos boot module missing or invalid");
        KLOG_INFO("ld-naos boot module admitted");

        publish_boot_modules(boot_args);
        KLOG_INFO("starting vfsd early module");
        auto *vfsd_process = launch_vfsd(*vfsd_module, *loader_module);
        if (!boot::publish_launch_control(vfsd_process))
            KLOG_PANIC("unable to publish BootLaunchControl for vfsd");
        // vfsd is the trusted userland boot manager in both modes.  It owns
        // the decision to create the filesystem worker and the eventual init;
        // the kernel only treats the manager as the root process for fatal
        // lifecycle handling.
        set_init_process(vfsd_process);

        start_early_module(vfsd_process);
        KLOG_INFO("vfsd early module started pid={}", vfsd_process->pid);
        naos::ipc::init_orphaned_channel_collector();
    }
    else
    {
        while (!is_init)
        {
            cpu_pause();
        }
        /// soft irq process
        auto t = task::create_thread(task::find_pid(1), builtin::softirq::main, nullptr, 0,
                                     create_thread_flags::real_time_rr | create_thread_flags::pin_current_cpu);
        KLOG_DEBUG("softirqd created tid={}", t->tid);
    }

    task::thread_yield();
    for (;;)
    {
        kassert(arch::idt::is_enable(), "Bug check failed.");
        // BSP retries failed orphan-channel collector creation only after the
        // one-shot backoff timer requested it; there is no periodic wakeup.
        if (cpu::current().is_bsp())
            naos::ipc::retry_orphaned_channel_collector();
        auto &owner = cpu::current();
        auto *current_thread = task::current();
        if ((current_thread->attributes & thread_attributes::need_schedule) || owner.affinity_pending)
        {
            task::thread_yield();
            continue;
        }
        u64 expected_idle_ns = ~u64{0};
        const auto deadline_ns = timer::next_deadline_ns();
        if (deadline_ns != ~u64{0})
        {
            const auto now_ns = timer::get_high_resolution_time_ns();
            expected_idle_ns = deadline_ns > now_ns ? deadline_ns - now_ns : 0;
        }
        cpu_idle::idle_enter(expected_idle_ns);
        cpu_idle::idle_exit();
    }
}
} // namespace task::builtin::idle
