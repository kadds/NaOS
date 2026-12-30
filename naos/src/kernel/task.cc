#include "kernel/task.hpp"
#include "kernel/accounting.hpp"
#include "kernel/acpi/fixed_hardware.hpp"
#include "kernel/acpi/resource_authority.hpp"
#include "kernel/arch/acpi/acpi.hpp"
#include "kernel/arch/klib.hpp"
#include "kernel/arch/mm.hpp"
#include "kernel/arch/paging.hpp"
#include "kernel/arch/task.hpp"
#include "kernel/arch/tss.hpp"
#include "kernel/boot_launch_control.hpp"
#include "kernel/boot_managed.hpp"
#include "kernel/errno.hpp"
#include "kernel/firmware_root.hpp"
#include "kernel/pci/discovery_fabric.hpp"
#include "kernel/pci/platform.hpp"
#include "kernel/signal_frame.hpp"
#include "kernel/task/process_start_lifecycle.hpp"
#include "kernel/task/process_start_resources.hpp"

#include "kernel/handle.hpp"
#include "kernel/ipc/channel.hpp"
#include "kernel/kobject.hpp"
#include "kernel/mm/data_plane.hpp"
#include "kernel/mm/kasan.hpp"
#include "kernel/mm/memory.hpp"
#include "kernel/mm/memory_intrinsic.hpp"
#include "kernel/mm/new.hpp"
#include "kernel/mm/reclaim.hpp"
#include "kernel/mm/slab.hpp"
#include "kernel/system_info.hpp"
#include "kernel/system_status.hpp"

#include "freelibcxx/hash_map.hpp"
#include "freelibcxx/string.hpp"
#include "freelibcxx/vector.hpp"
#include "kernel/log.hpp"
#include "kernel/terminal.hpp"
#include "kernel/terminal_identity.hpp"
#include "kernel/terminal_views.hpp"
#include "kernel/time.hpp"
#include "kernel/types.hpp"
#include "kernel/usercopy.hpp"
#include "kernel/util/id_generator.hpp"
#include "naos/generated/system/AcpiFixedHardware.hpp"
#include "naos/generated/system/AcpiResourceAuthority.hpp"
#include "naos/generated/system/FirmwareRoot.hpp"
#include "naos/generated/system/Framebuffer.hpp"
#include "naos/generated/system/InputDevice.hpp"
#include "naos/generated/system/KernelLog.hpp"
#include "naos/generated/system/PciDiscoveryFabric.hpp"
#include "naos/generated/system/SystemInfo.hpp"
#include "naos/generated/system/SystemStatus.hpp"
#include "naos/generated/system/TerminalDriverFactory.hpp"
#include "naos/generated/system_uapi.h"

#include "kernel/input_event_source.hpp"
#include "kernel/service_directory.hpp"

#include "kernel/scheduler.hpp"

#include "kernel/timer.hpp"
#include "kernel/ucontext.hpp"
#include <limits>

#include "kernel/cpu.hpp"
#include "kernel/errno.hpp"
#include "kernel/smp.hpp"
#include "kernel/task/binary_handle/bin_handle.hpp"
#include "kernel/task/builtin/idle_task.hpp"
#include "kernel/task/builtin/soft_irq_task.hpp"
#include "kernel/task/io_lease_lifecycle.hpp"
#include "kernel/wait.hpp"
#include "naos/generated/system/Stream.hpp"
#include <utility>

#include "kernel/dev/framebuffer.hpp"

KLOG_MODULE(kernel);
using mm_info_t = memory::vm::info_t;
namespace task
{
const thread_id max_thread_id = 0x10000;

const process_id max_process_id = 0x100000;

const group_id max_group_id = 0x10000;

const session_id max_session_id = 0x10000;

using thread_list_t = freelibcxx::linked_list<thread_t *>;

using process_id_generator_t = util::seq_generator;
process_id_generator_t *process_id_generator;

using thread_id_generator_t = util::seq_generator;
// Process.list_threads uses after_tid == 0 to request the first page.
constexpr thread_id first_thread_id = 1;

memory::slab_cache *thread_t_allocator;
memory::slab_cache *process_t_allocator;
memory::slab_cache *mm_info_t_allocator;

namespace
{
void complete_process_exit_if_threads_gone(process_t *process);
void reap_exited_process_threads(process_t *process);
} // namespace

struct process_hash
{
    u64 operator()(process_id pid) { return pid; }
};

struct thread_hash
{
    u64 operator()(thread_id tid) { return tid; }
};

using process_map_t = freelibcxx::hash_map<process_id, process_t *, process_hash>;
using thread_map_t = freelibcxx::hash_map<process_id, process_t *, process_hash>;

struct session_hash
{
    u64 operator()(::session_id id) { return id; }
};

struct process_group_hash
{
    u64 operator()(group_id id) { return id; }
};

/// A session owns its membership index and the controlling-terminal state.
/// Process pointers in this index are non-owning; global_process_map remains
/// the owner of process lifetime.
struct session_t
{
    ::session_id id;
    process_map_t members;
    dev::tty::terminal_identity *controlling_terminal = nullptr;
    handle_t<dev::tty::terminal_identity> controlling_terminal_ref;
    group_id foreground_process_group = 0;

    explicit session_t(::session_id id)
        : id(id)
        , members(memory::KernelAllocatorV)
    {
    }
};

/// Process-group membership is indexed independently so group-directed signal
/// delivery does not need to scan every process in the system.
struct process_group_t
{
    ::session_id session;
    group_id id;
    process_map_t members;

    process_group_t(::session_id session, group_id id)
        : session(session)
        , id(id)
        , members(memory::KernelAllocatorV)
    {
    }
};

using session_map_t = freelibcxx::hash_map<::session_id, session_t *, session_hash>;
using process_group_map_t = freelibcxx::hash_map<group_id, process_group_t *, process_group_hash>;

process_map_t *global_process_map;
session_map_t *global_session_map;
process_group_map_t *global_process_group_map;
// process_list_t *global_process_list;
lock::spinlock_t process_list_lock;
std::atomic_uint64_t dynamic_kernel_stack_pages{0};

inline void *new_kernel_stack()
{
    void *stack = memory::alloc_pages(memory::pages_to_order(memory::kernel_stack_page_count),
                                      memory::alloc_flags::no_fail, memory::physical_page_category::kernel_stack);
    if (stack != nullptr)
        dynamic_kernel_stack_pages.fetch_add(memory::kernel_stack_page_count, std::memory_order_relaxed);
    return stack;
}

inline void delete_kernel_stack(void *p)
{
    if (p == nullptr)
        return;
    const auto previous =
        dynamic_kernel_stack_pages.fetch_sub(memory::kernel_stack_page_count, std::memory_order_relaxed);
    if (previous < memory::kernel_stack_page_count)
        KLOG_PANIC("dynamic kernel stack page counter underflow");
    memory::free_pages(p);
}

u64 kernel_stack_page_count()
{
    const u64 per_cpu_stack_pages = memory::kernel_stack_page_count + memory::exception_stack_page_count +
                                    memory::interrupt_stack_page_count + memory::exception_nmi_stack_page_count;
    return dynamic_kernel_stack_pages.load(std::memory_order_relaxed) + cpu::count() * per_cpu_stack_pages;
}

namespace
{
constexpr u64 process_name_capacity = 31;

void set_process_name(process_t &process, const char *path)
{
    const char *name = path;
    if (name != nullptr)
    {
        for (const char *cursor = path; *cursor != '\0'; cursor++)
        {
            if (*cursor == '/')
                name = cursor + 1;
        }
    }
    if (name == nullptr || *name == '\0')
        name = "process";

    const u64 length = strlen(name) < process_name_capacity ? strlen(name) : process_name_capacity;
    memcpy(process.name, name, length);
    process.name[length] = '\0';
}

bool build_process_command_line(const process_args_t &args, freelibcxx::vector<byte> &command_line)
{
    const auto argv = args.argv.cspan();
    u64 required = 1; // trailing NUL
    for (u64 index = 0; index < argv.size(); index++)
    {
        const auto item = argv[index];
        const u64 argument_bytes = item.size == 0 ? 0 : static_cast<u64>(item.size - 1);
        if (required > ~u64(0) - argument_bytes)
            return false;
        required += argument_bytes;
        if (index + 1 < argv.size())
        {
            if (required == ~u64(0))
                return false;
            required++;
        }
    }

    command_line.ensure(required);
    if (command_line.capacity() < required)
        return false;

    command_line.clear();
    for (u64 index = 0; index < argv.size(); index++)
    {
        const auto item = argv[index];
        if (index != 0)
            command_line.push_back(byte(' '));
        for (u32 offset = 0; offset + 1 < item.size; offset++)
            command_line.push_back(args.data[item.offset + offset]);
    }
    command_line.push_back(byte(0));
    return command_line.size() == required;
}

capability::metadata stream_capability_metadata()
{
    capability::metadata metadata;
    metadata.binding = NA_BINDING_KERNEL_VIEW;
    metadata.protocol_uuid = naos::system::Stream::protocol_uuid;
    metadata.scope = NA_SCOPE_STREAM;
    metadata.revision = naos::system::Stream::revision;
    metadata.meta_rights = NA_RIGHT_DUPLICATE | NA_RIGHT_TRANSFER | NA_RIGHT_WAIT | NA_RIGHT_INSPECT;
    metadata.protocol_rights = NA_PROTOCOL_RIGHT_INVOKE;
    return metadata;
}

constexpr u64 aux_at_null = 0;
constexpr u64 aux_at_phdr = 3;
constexpr u64 aux_at_phent = 4;
constexpr u64 aux_at_phnum = 5;
constexpr u64 aux_at_base = 7;
constexpr u64 aux_at_pagesz = 6;
constexpr u64 aux_at_entry = 9;
constexpr u64 aux_at_uid = 11;
constexpr u64 aux_at_euid = 12;
constexpr u64 aux_at_gid = 13;
constexpr u64 aux_at_egid = 14;
constexpr u64 aux_at_platform = 15;
constexpr u64 aux_at_hwcap = 16;
constexpr u64 aux_at_clktck = 17;
constexpr u64 aux_at_secure = 23;
constexpr u64 aux_at_random = 25;
constexpr u64 aux_at_execfn = 31;

constexpr char aux_platform[] = "x86_64";
constexpr u64 aux_random_size = 16;
constexpr u64 aux_random_offset = (sizeof(aux_platform) + sizeof(u64) - 1) & ~(sizeof(u64) - 1);
constexpr u64 aux_data_size = aux_random_offset + aux_random_size;
constexpr u64 aux_vector_entries = 18;

void fill_auxiliary_vector(byte **&tail, const process_args_t &args, void *entry, const char *platform,
                           const byte *random, const char *execfn)
{
    auto push = [&tail](u64 type, u64 value) {
        *(reinterpret_cast<u64 *>(tail)) = type;
        tail++;
        *(reinterpret_cast<u64 *>(tail)) = value;
        tail++;
    };

    push(aux_at_phdr, reinterpret_cast<u64>(args.program_header));
    push(aux_at_phent, args.program_header_entry_size);
    push(aux_at_phnum, args.program_header_count);
    push(aux_at_base, args.base_address);
    push(aux_at_pagesz, memory::page_size);
    push(aux_at_entry, reinterpret_cast<u64>(entry));
    push(aux_at_platform, reinterpret_cast<u64>(platform));
    push(aux_at_hwcap, args.hwcap);
    push(aux_at_random, reinterpret_cast<u64>(random));
    push(aux_at_execfn, reinterpret_cast<u64>(execfn));
    push(aux_at_uid, 0);
    push(aux_at_euid, 0);
    push(aux_at_gid, 0);
    push(aux_at_egid, 0);
    push(aux_at_clktck, 100);
    push(aux_at_secure, 0);
    push(AT_NAOS_EXEC_GENERATION, current_process()->exec_generation.load(std::memory_order_acquire));
    push(aux_at_null, 0);
}
} // namespace

namespace
{
session_t *find_session_unlocked(::session_id id)
{
    if (global_session_map == nullptr)
        return nullptr;
    return global_session_map->get(id).value_or(nullptr);
}

process_group_t *find_process_group_unlocked(group_id id)
{
    if (global_process_group_map == nullptr)
        return nullptr;
    return global_process_group_map->get(id).value_or(nullptr);
}

session_t *get_or_create_session_unlocked(::session_id id)
{
    auto *session = find_session_unlocked(id);
    if (session != nullptr)
        return session;

    session = memory::New<session_t>(memory::KernelAllocatorV, id);
    global_session_map->insert(id, session);
    return session;
}

process_group_t *get_or_create_process_group_unlocked(::session_id session_id, group_id id)
{
    auto *process_group = find_process_group_unlocked(id);
    if (process_group != nullptr)
    {
        kassert(process_group->session == session_id, "process group belongs to another session");
        return process_group;
    }

    process_group = memory::New<process_group_t>(memory::KernelAllocatorV, session_id, id);
    global_process_group_map->insert(id, process_group);
    return process_group;
}

void remove_process_group_if_empty_unlocked(process_group_t *process_group)
{
    if (process_group == nullptr || process_group->members.size() != 0)
        return;

    global_process_group_map->remove(process_group->id);
    memory::Delete<>(memory::KernelAllocatorV, process_group);
}

void remove_session_if_empty_unlocked(session_t *session)
{
    if (session == nullptr || session->members.size() != 0 || session->controlling_terminal != nullptr)
        return;

    global_session_map->remove(session->id);
    memory::Delete<>(memory::KernelAllocatorV, session);
}

void register_process_job_control_unlocked(process_t *process)
{
    auto *session = get_or_create_session_unlocked(process->session_id);
    auto *process_group = get_or_create_process_group_unlocked(process->session_id, process->process_group_id);
    session->members.insert(process->pid, process);
    process_group->members.insert(process->pid, process);
    process->session = session;
    process->process_group = process_group;
    process->controlling_terminal_ref = session->controlling_terminal_ref;
    process->controlling_terminal = session->controlling_terminal;
    process->foreground_process_group = session->foreground_process_group;
}

void unregister_process_job_control_unlocked(process_t *process)
{
    if (process == nullptr)
        return;

    auto *session = process->session;
    auto *process_group = process->process_group;
    if (process_group != nullptr)
    {
        process_group->members.remove(process->pid);
        remove_process_group_if_empty_unlocked(process_group);
    }
    if (session != nullptr)
    {
        session->members.remove(process->pid);
        remove_session_if_empty_unlocked(session);
    }
    process->session = nullptr;
    process->process_group = nullptr;
}

void move_process_session_unlocked(process_t *process, ::session_id session_id, group_id process_group_id)
{
    if (process->session_id == session_id && process->process_group_id == process_group_id &&
        process->session != nullptr && process->process_group != nullptr)
        return;

    unregister_process_job_control_unlocked(process);
    process->session_id = session_id;
    process->process_group_id = process_group_id;
    register_process_job_control_unlocked(process);
}

void move_process_group_unlocked(process_t *process, group_id process_group_id)
{
    if (process->process_group_id == process_group_id && process->process_group != nullptr)
        return;

    auto *session = process->session;
    auto *old_process_group = process->process_group;
    const auto old_process_group_id = process->process_group_id;
    bool old_process_group_empty = false;
    if (old_process_group != nullptr)
    {
        old_process_group->members.remove(process->pid);
        old_process_group_empty = old_process_group->members.size() == 0;
        remove_process_group_if_empty_unlocked(old_process_group);
    }

    process->process_group_id = process_group_id;
    auto *new_process_group = get_or_create_process_group_unlocked(process->session_id, process_group_id);
    new_process_group->members.insert(process->pid, process);
    process->process_group = new_process_group;

    if (session != nullptr && session->foreground_process_group == old_process_group_id && old_process_group_empty)
    {
        session->foreground_process_group = 0;
        if (session->controlling_terminal != nullptr)
            session->controlling_terminal->set_foreground_process_group(0);
    }
}
} // namespace

inline process_t *new_kernel_process(const char *name)
{
    uctx::RawSpinLockUninterruptibleContext icu(process_list_lock);
    auto id = process_id_generator->next();
    if (id == util::null_id)
        return nullptr;
    process_t *process = memory::New<process_t>(process_t_allocator);
    process->attributes.store(0);
    process->oom_score_adj.store(-1000, std::memory_order_relaxed);
    process->pid = id;
    set_process_name(*process, name);
    process->session_id = id;
    process->process_group_id = id;
    process->thread_list = memory::New<thread_list_t>(memory::KernelAllocatorV, memory::KernelAllocatorV);
    process->mm_info = memory::kernel_vm_info;
    process->thread_id_gen = memory::New<thread_id_generator_t>(memory::KernelAllocatorV, first_thread_id, 1);
    global_process_map->insert(id, process);
    register_process_job_control_unlocked(process);
    return process;
}

inline process_t *new_process()
{
    uctx::RawSpinLockUninterruptibleContext icu(process_list_lock);
    auto id = process_id_generator->next();
    if (id == util::null_id)
        return nullptr;
    process_t *process = memory::New<process_t>(process_t_allocator);
    process->attributes = process_attributes::userspace;
    process->pid = id;
    set_process_name(*process, "process");
    process->session_id = id;
    process->process_group_id = id;
    process->thread_list = memory::New<thread_list_t>(memory::KernelAllocatorV, memory::KernelAllocatorV);
    process->mm_info = memory::New<mm_info_t>(mm_info_t_allocator);
    process->thread_id_gen = memory::New<thread_id_generator_t>(memory::KernelAllocatorV, first_thread_id, 1);
    global_process_map->insert(id, process);
    register_process_job_control_unlocked(process);

    return process;
}

inline process_t *copy_process(process_t *p, bool &retry)
{
    process_t *process = nullptr;
    thread_list_t *thread_list = nullptr;
    thread_id_generator_t *thread_id_gen = nullptr;
    mm_info_t *info = nullptr;
    bool failed = false;
    {
        uctx::RawSpinLockUninterruptibleContext icu(process_list_lock);
        const auto id = process_id_generator->next();
        if (id == util::null_id)
            return nullptr;
        process = memory::New<process_t>(process_t_allocator);
        if (process == nullptr)
            return nullptr;
        process->attributes.store(p->attributes.load() & ~process_attributes::job_control_cleanup_done);
        process->pid = id;
        memcpy(process->name, p->name, sizeof(process->name));
        {
            uctx::RawSpinLockUninterruptibleContext command_line_guard(p->command_line_lock);
            process->command_line = p->command_line;
        }
        process->parent_pid = p->pid;
        inherit_process_credentials(process, p);
        process->session_id = p->session_id;
        process->process_group_id = p->process_group_id;
        process->signal_pack.inherit_fork_from(p->signal_pack);
        process->foreground_process_group = 0;
        thread_list = memory::New<thread_list_t>(memory::KernelAllocatorV, memory::KernelAllocatorV);
        thread_id_gen = memory::New<thread_id_generator_t>(memory::KernelAllocatorV, first_thread_id, 1);
        info = memory::New<mm_info_t>(mm_info_t_allocator);
        process->thread_list = thread_list;
        process->thread_id_gen = thread_id_gen;
        failed = thread_list == nullptr || thread_id_gen == nullptr || info == nullptr ||
                 !reinterpret_cast<mm_info_t *>(p->mm_info)->share_to(p->pid, id, info, retry);
        if (!failed)
        {
            process->mm_info = info;
            global_process_map->insert(id, process);
            register_process_job_control_unlocked(process);
            return process;
        }
    }

    // Address-space teardown performs synchronous TLB work. Keep it outside
    // process_list_lock so a remote CPU can always service the shootdown IPI.
    if (info != nullptr)
        memory::Delete(mm_info_t_allocator, info);
    memory::Delete<thread_list_t>(memory::KernelAllocatorV, thread_list);
    if (thread_id_gen != nullptr)
        memory::KernelAllocatorV->Delete(thread_id_gen);
    memory::Delete<>(process_t_allocator, process);
    return nullptr;
}

void revoke_process_physical_mappings(process_t *p)
{
    stop_process_debug_session(*p, debug_state::target_exited, 0);
    stop_process_profile_session(*p, NA_PERF_STATE_STOPPED, NA_PERF_STOP_EXIT, false);
    if (p->mm_info != nullptr && p->mm_info != memory::kernel_vm_info)
        reinterpret_cast<mm_info_t *>(p->mm_info)->revoke_physical_mappings();

    // Remove the remaining process-owned leases only after address-space
    // teardown has removed every direct physical MemoryObject VMA and
    // completed its TLB shootdown. Do this at last-thread exit, not final
    // object destruction: process handles may keep zombie metadata alive.
    (void)arch::ACPI::revoke_owner_resources(p->pid);
}

void finalize_process(process_t *p)
{
    if (p->mm_info != nullptr)
    {
        memory::Delete(mm_info_t_allocator, (mm_info_t *)p->mm_info);
        p->mm_info = nullptr;
    }
    (void)arch::ACPI::revoke_owner_resources(p->pid);

    memory::KernelAllocatorV->Delete(reinterpret_cast<thread_id_generator_t *>(p->thread_id_gen));

    memory::Delete<thread_list_t>(memory::KernelAllocatorV, (thread_list_t *)p->thread_list);
    memory::Delete<>(process_t_allocator, p);
}

void maybe_finalize_process(process_t *p)
{
    if (p == nullptr || !p->reaped())
        return;
    if (p->internal_refs.load(std::memory_order_acquire) != 0)
        return;
    const auto capability_refs = p->capability_refs.load();
    if (capability_refs != 0)
        return;

    bool expected = false;
    if (p->storage_released.compare_exchange_strong(expected, true))
        finalize_process(p);
}

void retain_process_internal(process_t *process) { process->internal_refs.fetch_add(1, std::memory_order_acq_rel); }

void release_process_internal(process_t *process)
{
    if (process->internal_refs.fetch_sub(1, std::memory_order_acq_rel) == 1)
        maybe_finalize_process(process);
}

inline void delete_process(process_t *p)
{
    if (p == nullptr)
        return;

    // Publishing the reaped state permits the last capability to finalize
    // storage. Keep the object alive until its table/session unlink is done.
    retain_process_internal(p);
    {
        uctx::RawSpinLockUninterruptibleContext icu(process_list_lock);
        const auto previous = p->attributes.fetch_or(process_attributes::destroy, std::memory_order_acq_rel);
        if (!(previous & process_attributes::destroy))
        {
            unregister_process_job_control_unlocked(p);
            global_process_map->remove(p->pid);
            // process_id_generator->collect(p->pid);
        }
    }
    release_process_internal(p);
}

inline thread_t *new_thread(process_t *p)
{
    using arch::task::register_info_t;
    uctx::RawSpinLockUninterruptibleContext icu(p->thread_list_lock);

    const auto process_flags = p->attributes.load(std::memory_order_acquire);
    if (process_flags & (process_attributes::destroy | process_attributes::no_thread | process_attributes::exiting |
                         process_attributes::exec_in_progress))
        return nullptr;

    auto id = ((thread_id_generator_t *)p->thread_id_gen)->next();
    if (unlikely(id == util::null_id))
    {
        return nullptr;
    }

    thread_t *thd = memory::New<thread_t>(thread_t_allocator);
    thd->process = p;
    thd->cpuid = cpu::current().id();
    thd->state_since_ns.store(timer::get_high_resolution_time_ns(), std::memory_order_relaxed);
    memcpy(thd->name, p->name, sizeof(thd->name));
    ((thread_list_t *)p->thread_list)->push_back(thd);
    thd->register_info = arch::task::new_register(p->attributes & process_attributes::userspace);
    thd->tid = id;
    thd->attributes = 0;
    thd->cpumask.mask = p->default_cpumask.load(std::memory_order_acquire);
    thd->dynamic_priority = p->default_nice.load(std::memory_order_acquire);
    thd->cfs_scheduler_data.vtime_delta = scheduler::cfs_vtime_delta_for_nice(thd->dynamic_priority);
    p->thread_count.fetch_add(1, std::memory_order_release);

    void *stack = new_kernel_stack();
    void *stack_top = (char *)stack + memory::kernel_stack_size;
    thd->kernel_stack_top = stack_top;

    return thd;
}

bool claim_thread_deletion_locked(process_t *process, thread_t *thread)
{
    auto &threads = *(thread_list_t *)process->thread_list;
    if (threads.find(thread) == threads.end())
        return false;

    if (!thread->exit_lifecycle.try_begin_reap())
        return false;
    retain_process_internal(process);
    return true;
}

void delete_thread_claimed(thread_t *thd)
{
    kassert(thd->state == thread_state::destroy, "thread state check failed.");
    kassert(thd->schedule_data == nullptr, "thread deleted before scheduler metadata was released");
    auto *process = thd->process;
    arch::ACPI::on_thread_exit(thd->process->pid, thd->tid);
    revoke_direct_io_lease(thd);
    if (thd->sleep_watcher != timer::invalid_watcher_id)
    {
        const auto watcher = thd->sleep_watcher;
        thd->sleep_watcher = timer::invalid_watcher_id;
        (void)timer::cancel(watcher);
    }
    if (thd->wait_timeout_watcher != timer::invalid_watcher_id)
    {
        const auto watcher = thd->wait_timeout_watcher;
        thd->wait_timeout_watcher = timer::invalid_watcher_id;
        (void)timer::cancel(watcher);
    }
    if (auto *queue = thd->do_wait_queue_now.load(std::memory_order_acquire))
        queue->remove(thd);
    while (thd->wait_queue_wake_refs.load(std::memory_order_acquire) != 0)
        cpu_pause();

    {
        uctx::RawSpinLockUninterruptibleContext icu(process->thread_list_lock);

        process->statistics.user_time += accounting::thread_user_time_us(thd);
        process->statistics.sys_time += accounting::thread_sys_time_us(thd);
        process->statistics.iowait_time += thd->statistics.iowait_time;
        process->statistics.intr_time += thd->statistics.intr_time;
        process->statistics.soft_intr_time += thd->statistics.soft_intr_time;
        process->statistics.voluntary_context_switches += thd->statistics.voluntary_context_switches;
        process->statistics.involuntary_context_switches += thd->statistics.involuntary_context_switches;
        process->ipc_calls += thd->ipc_calls.load(std::memory_order_relaxed);

        auto &threads = *(thread_list_t *)process->thread_list;
        auto node = threads.find(thd);
        kassert(node != threads.end(), "thread missing from process list during deletion");
        threads.remove(node);
    }

    if (likely((u64)thd->kernel_stack_top != 0))
        delete_kernel_stack((void *)((u64)thd->kernel_stack_top - memory::kernel_stack_size));

    // ((thread_id_generator_t *)thd->process->thread_id_gen)->collect(thd->tid);
    arch::task::delete_register(thd->register_info);
    process_args_deleter{}(thd->pending_start_arguments);
    memory::Delete<>(thread_t_allocator, thd);

    {
        uctx::RawSpinLockUninterruptibleContext icu(process->thread_list_lock);
        const auto previous_thread_count = process->thread_count.fetch_sub(1, std::memory_order_acq_rel);
        if (previous_thread_count == 0)
            KLOG_PANIC("process thread count underflow");
    }

    if (process->attributes.load(std::memory_order_acquire) & process_attributes::exiting)
        complete_process_exit_if_threads_gone(process);
    release_process_internal(process);
}

void delete_thread(thread_t *thd)
{
    auto *process = thd->process;
    bool claimed = false;
    {
        uctx::RawSpinLockUninterruptibleContext guard(process->thread_list_lock);
        claimed = claim_thread_deletion_locked(process, thd);
    }
    if (claimed)
        delete_thread_claimed(thd);
}

process_t::process_t()
    : command_line(memory::KernelAllocatorV)
    , exec_inherited_fds(memory::KernelAllocatorV)
    , wait_counter(0)
    , wait_claimed(false)
    , child_wait_generation(0)
    , capability_refs(0)
    , storage_released(false)
    , thread_count(0)
    , exit_cleanup_started(false)
    , main_thread(nullptr)
    , ret_val(0)
    , thread_list(nullptr)
    , schedule_data(nullptr)
{
    start_time_ns = timer::get_high_resolution_time_ns();
}

na_status_t read_process_command_line(process_t *process, naos::data_plane::memory_object &buffer, u64 size,
                                      u64 &actual_bytes, u64 &required_bytes)
{
    actual_bytes = 0;
    required_bytes = 0;
    if (process == nullptr || size == 0)
        return NA_STATUS_INVALID_ARGUMENT;

    uctx::RawSpinLockUninterruptibleContext command_line_guard(process->command_line_lock);
    required_bytes = process->command_line.size();
    if (size < required_bytes)
        return NA_STATUS_BUFFER_TOO_SMALL;

    u64 written = 0;
    const auto status = buffer.write(0, process->command_line.data(), required_bytes, written);
    if (status != NA_STATUS_OK)
        return status;
    if (written != required_bytes)
        return NA_STATUS_IO_ERROR;
    actual_bytes = written;
    return NA_STATUS_OK;
}

namespace
{
na_status_t write_external_text(naos::data_plane::memory_object &buffer, const char *text, u64 size, u64 &actual_bytes,
                                u64 &required_bytes)
{
    actual_bytes = 0;
    required_bytes = text == nullptr ? 1 : strlen(text) + 1;
    if (size == 0)
        return NA_STATUS_INVALID_ARGUMENT;
    if (size < required_bytes)
        return NA_STATUS_BUFFER_TOO_SMALL;

    u64 written = 0;
    const auto status = buffer.write(0, reinterpret_cast<const byte *>(text), required_bytes, written);
    if (status != NA_STATUS_OK)
        return status;
    if (written != required_bytes)
        return NA_STATUS_IO_ERROR;
    actual_bytes = written;
    return NA_STATUS_OK;
}
} // namespace

na_status_t read_process_name(process_t *process, naos::data_plane::memory_object &buffer, u64 size, u64 &actual_bytes,
                              u64 &required_bytes)
{
    if (process == nullptr)
        return NA_STATUS_INVALID_ARGUMENT;
    return write_external_text(buffer, process->name, size, actual_bytes, required_bytes);
}

process_object::process_object(process_t *process)
    : kobject(type_e::process)
    , process_(process)
{
    if (process_ != nullptr)
        process_->capability_refs.fetch_add(1);
}

process_object::~process_object()
{
    if (process_ == nullptr)
        return;

    // The capability reference stops protecting storage as soon as it is
    // decremented. Retain an internal reference while choosing the action.
    retain_process_internal(process_);
    const auto previous_capability_refs = process_->capability_refs.fetch_sub(1);
    switch (process_capability_release_action_for(previous_capability_refs, process_->start_state.load(),
                                                  process_->reaped()))
    {
        case process_capability_release_action::none:
            break;
        case process_capability_release_action::abort_unstarted:
            abort_unstarted_process(process_);
            break;
        case process_capability_release_action::finalize_reaped:
            break;
    }
    release_process_internal(process_);
}

na_signal_t process_object::capability_signals() const
{
    if (process_ == nullptr)
        return NA_SIGNAL_OBJECT_REVOKED;
    return (process_->attributes.load() & process_attributes::no_thread) != 0 ? NA_SIGNAL_COMPLETED : 0;
}

u64 process_object::capability_state() const { return process_ == nullptr ? 0 : static_cast<u64>(process_->ret_val); }

const kobject &process_object::readiness_source() const noexcept
{
    return process_ == nullptr ? static_cast<const kobject &>(*this) : process_->completion_readiness;
}

thread_t::thread_t()
    : state(thread_state::destroy)
    , attributes(0)
    , tid(0)
    , process(nullptr)
    , scheduler(nullptr)
    , schedule_data(nullptr)
    , register_info(nullptr)
    , kernel_stack_top(nullptr)
    , user_stack_top(nullptr)
    , user_stack_bottom(nullptr)
    , cpuid(0)
    , wait_counter(0)
    , epoll_wait_events(memory::KernelAllocatorV)
    , do_wait_queue_now(nullptr)
{
    state_since_ns.store(timer::get_high_resolution_time_ns(), std::memory_order_relaxed);
    if (cpu::current_is_initialized())
        cpuid = cpu::current().id();
}

std::atomic_bool is_init = false, init_ok = false;
bool has_init() { return is_init; }

void sync_current_kernel_space()
{
    // vmalloc can run during ACPI snapshot setup, before cpu::init() installs
    // the per-CPU task data used by task::current_process().  There are no
    // user address spaces to refresh at that point.
    if (!cpu::current_is_initialized())
        return;

    auto *process = current_process();
    if (process == nullptr || process->mm_info == memory::kernel_vm_info)
        return;
    reinterpret_cast<mm_info_t *>(process->mm_info)->paging().map_kernel_space();
}

void init()
{
    process_t *process;
    if (cpu::current().is_bsp())
    {
        uctx::UninterruptibleContext icu;
        global_process_map = memory::New<process_map_t>(memory::KernelAllocatorV, memory::KernelAllocatorV);
        global_session_map = memory::New<session_map_t>(memory::KernelAllocatorV, memory::KernelAllocatorV);
        global_process_group_map = memory::New<process_group_map_t>(memory::KernelAllocatorV, memory::KernelAllocatorV);

        thread_t_allocator = memory::create_slab_cache("thread_t", sizeof(thread_t), alignof(thread_t));
        process_t_allocator = memory::create_slab_cache("process_t", sizeof(process_t), alignof(process_t));
        mm_info_t_allocator = memory::create_slab_cache("mm_info_t", sizeof(mm_info_t), alignof(mm_info_t));

        process_id_generator = memory::New<process_id_generator_t>(memory::KernelAllocatorV, 0, 1);
        // init for kernel process
        process = new_kernel_process("idle");
        process->parent_pid = 0;
    }
    else
    {
        while (!is_init)
        {
            cpu_pause();
        }
        process = find_pid(0);
    }

    thread_t *thd = new_thread(process);
    transition_thread_state(thd, thread_state::running);
    thd->static_priority = 125;
    thd->dynamic_priority = 0;
    thd->cpumask = current_cpu_mask();
    thd->cpuid = cpu::current().id();
    process->main_thread = thd;
    process->start_state.store(process_start_state::started, std::memory_order_release);
    thd->attributes |= thread_attributes::main;

    arch::task::init(thd, thd->register_info);
    cpu::current().set_task(thd);
    cpu::current().set_idle_task(thd);
    KLOG_DEBUG("Idle process (pid={}) thread (tid={}) init", process->pid, thd->tid);

    if (cpu::current().is_bsp())
    {
        auto global_directory = handle_t<service::directory>::make();
        service::set_global_service_directory(global_directory);
        auto input_handle = dev::input::init_ps2_input_device();
        auto factory_handle = handle_t<dev::tty::terminal_driver_factory>::make();
        auto tty0read = handle_t<dev::tty::console_stream>::make(term::terminal_manager::kernel_console_index);
        auto tty0write = handle_t<dev::tty::console_stream>::make(term::terminal_manager::kernel_console_index);
        auto tty0err = handle_t<dev::tty::console_stream>::make(term::terminal_manager::kernel_console_index);
        kassert(tty0read && tty0write && tty0err, "unable to create bootstrap console streams");
        auto *init_process = current_process();
        capability::metadata input_meta;
        input_meta.binding = NA_BINDING_KERNEL_VIEW;
        input_meta.protocol_uuid = naos::system::InputDevice::protocol_uuid;
        input_meta.scope = NA_SCOPE_INPUT_DEVICE;
        input_meta.revision = naos::system::InputDevice::revision;
        input_meta.features = naos::system::InputDevice::features;
        input_meta.meta_rights = NA_RIGHT_DUPLICATE | NA_RIGHT_TRANSFER | NA_RIGHT_WAIT | NA_RIGHT_INSPECT;
        input_meta.protocol_rights =
            NA_RIGHT_DUPLICATE | NA_RIGHT_TRANSFER | NA_RIGHT_WAIT | NA_RIGHT_INSPECT | NA_PROTOCOL_RIGHT_INVOKE;
        if (service::register_kernel_service(service::input_ps2_uri, sizeof(service::input_ps2_uri) - 1,
                                             handle_t<kobject>(input_handle.get_control()), input_meta) != 0)
            KLOG_PANIC("unable to publish kernel ps2 input device service");
        const auto input_event_source_handle =
            init_process->resource.install_native(std::move(input_handle), input_meta);
        kassert(input_event_source_handle != NA_HANDLE_INVALID, "unable to install ps2 input device capability");

        capability::metadata factory_meta;
        factory_meta.binding = NA_BINDING_KERNEL_VIEW;
        factory_meta.protocol_uuid = naos::system::TerminalDriverFactory::protocol_uuid;
        factory_meta.scope = NA_SCOPE_TERMINAL_DRIVER_FACTORY;
        factory_meta.revision = naos::system::TerminalDriverFactory::revision;
        factory_meta.meta_rights = NA_RIGHT_TRANSFER | NA_RIGHT_WAIT | NA_RIGHT_INSPECT;
        factory_meta.protocol_rights = NA_RIGHT_TRANSFER | NA_RIGHT_WAIT | NA_RIGHT_INSPECT | NA_PROTOCOL_RIGHT_INVOKE;
        if (service::register_kernel_service(service::terminal_driver_factory_uri,
                                             sizeof(service::terminal_driver_factory_uri) - 1,
                                             handle_t<kobject>(factory_handle.get_control()), factory_meta) != 0)
            KLOG_PANIC("unable to publish terminal driver factory service");

        auto klog_read_handle = handle_t<dev::tty::klog_stream>::make();
        kassert(klog_read_handle, "unable to create kernel log stream service");
        capability::metadata klog_meta;
        klog_meta.binding = NA_BINDING_KERNEL_VIEW;
        klog_meta.protocol_uuid = naos::system::Stream::protocol_uuid;
        klog_meta.scope = NA_SCOPE_STREAM;
        klog_meta.revision = naos::system::Stream::revision;
        klog_meta.meta_rights = NA_RIGHT_DUPLICATE | NA_RIGHT_TRANSFER | NA_RIGHT_WAIT | NA_RIGHT_INSPECT;
        klog_meta.protocol_rights =
            NA_RIGHT_DUPLICATE | NA_RIGHT_TRANSFER | NA_RIGHT_WAIT | NA_RIGHT_INSPECT | NA_PROTOCOL_RIGHT_INVOKE;
        if (service::register_kernel_service(service::kernel_log_stream_uri, sizeof(service::kernel_log_stream_uri) - 1,
                                             handle_t<kobject>(klog_read_handle.get_control()), klog_meta) != 0)
            KLOG_PANIC("unable to publish kernel log stream service");

        auto kernel_log_handle = handle_t<dev::tty::kernel_log_view>::make();
        kassert(kernel_log_handle, "unable to create kernel log service");
        capability::metadata kernel_log_meta;
        kernel_log_meta.binding = NA_BINDING_KERNEL_VIEW;
        kernel_log_meta.protocol_uuid = naos::system::KernelLog::protocol_uuid;
        kernel_log_meta.scope = NA_SCOPE_KERNEL_LOG;
        kernel_log_meta.revision = naos::system::KernelLog::revision;
        kernel_log_meta.meta_rights = NA_RIGHT_DUPLICATE | NA_RIGHT_TRANSFER | NA_RIGHT_WAIT | NA_RIGHT_INSPECT;
        kernel_log_meta.protocol_rights =
            NA_RIGHT_DUPLICATE | NA_RIGHT_TRANSFER | NA_RIGHT_WAIT | NA_RIGHT_INSPECT | NA_PROTOCOL_RIGHT_INVOKE;
        if (service::register_kernel_service(service::kernel_log_uri, sizeof(service::kernel_log_uri) - 1,
                                             handle_t<kobject>(kernel_log_handle.get_control()), kernel_log_meta) != 0)
            KLOG_PANIC("unable to publish kernel log service");

        auto pressure_handle = handle_t<memory::memory_pressure_stream>::make();
        kassert(pressure_handle, "unable to create memory pressure stream service");
        auto pressure_meta = klog_meta;
        if (service::register_kernel_service(service::memory_pressure_uri, sizeof(service::memory_pressure_uri) - 1,
                                             handle_t<kobject>(pressure_handle.get_control()), pressure_meta) != 0)
            KLOG_PANIC("unable to publish memory pressure stream service");
        auto null_stream = handle_t<dev::tty::console_stream>::make(dev::tty::console_stream::null_index);
        kassert(null_stream, "unable to create null stream");
        auto null_meta = klog_meta;
        null_meta.protocol_rights = NA_PROTOCOL_RIGHT_INVOKE;
        if (service::register_kernel_service(NAOS_SERVICE_NULL_STREAM, sizeof(NAOS_SERVICE_NULL_STREAM) - 1,
                                             handle_t<kobject>(null_stream.get_control()), null_meta) != 0)
            KLOG_PANIC("unable to publish null stream");
        const auto terminal_driver_factory_handle =
            init_process->resource.install_native(std::move(factory_handle), factory_meta);
        kassert(terminal_driver_factory_handle != NA_HANDLE_INVALID,
                "unable to install terminal driver factory capability");

        auto *framebuffer_backend = term::get_framebuffer_backend();
        if (framebuffer_backend != nullptr)
        {
            const auto &framebuffer = framebuffer_backend->fb();
            const u64 page_mask = memory::page_size - 1;
            const u64 physical_offset = reinterpret_cast<uintptr_t>(framebuffer.physical_addr()) & page_mask;
            const auto physical_base =
                phy_addr_t::from(memory::align_down(framebuffer.physical_addr(), memory::page_size));
            auto *kernel_view = memory::align_down(static_cast<byte *>(framebuffer.ptr), memory::page_size);
            const u64 framebuffer_bytes =
                memory::align_up(framebuffer_backend->frame_bytes() + physical_offset, memory::page_size);
            auto framebuffer_handle = handle_t<dev::framebuffer::framebuffer_service>::make(
                physical_base, kernel_view, framebuffer_bytes, framebuffer.width, framebuffer.height, framebuffer.pitch,
                framebuffer.bbp, framebuffer.bbp == 32 ? 0 : 1);
            kassert(framebuffer_handle, "unable to create framebuffer service");
            dev::framebuffer::set_global_framebuffer_service(framebuffer_handle.operator&());
            capability::metadata framebuffer_meta;
            framebuffer_meta.binding = NA_BINDING_KERNEL_VIEW;
            framebuffer_meta.protocol_uuid = naos::system::Framebuffer::protocol_uuid;
            framebuffer_meta.scope = NA_SCOPE_FRAMEBUFFER;
            framebuffer_meta.revision = naos::system::Framebuffer::revision;
            framebuffer_meta.features = naos::system::Framebuffer::features;
            framebuffer_meta.meta_rights = NA_RIGHT_DUPLICATE | NA_RIGHT_TRANSFER | NA_RIGHT_WAIT | NA_RIGHT_INSPECT;
            framebuffer_meta.protocol_rights = NA_DISPLAY_RIGHT_WRITER | NA_PROTOCOL_RIGHT_INVOKE;
            const auto framebuffer_register_status =
                service::register_kernel_service(service::framebuffer_uri, sizeof(service::framebuffer_uri) - 1,
                                                 handle_t<kobject>(framebuffer_handle.get_control()), framebuffer_meta);
            KLOG_INFO("framebuffer service registration status {}", framebuffer_register_status);
            if (framebuffer_register_status != 0)
                KLOG_PANIC("unable to publish framebuffer service");
            const auto framebuffer_capability =
                init_process->resource.install_native(std::move(framebuffer_handle), framebuffer_meta);
            kassert(framebuffer_capability != NA_HANDLE_INVALID, "unable to install framebuffer capability");
        }
        else
        {
            KLOG_INFO("framebuffer unavailable; omitting framebuffer service");
        }

        publish_process_observation();
        auto system_status_handle = handle_t<system_status_service::object>::make();
        kassert(system_status_handle, "unable to create system status service");
        capability::metadata system_status_meta;
        system_status_meta.binding = NA_BINDING_KERNEL_VIEW;
        system_status_meta.protocol_uuid = naos::system::SystemStatus::protocol_uuid;
        system_status_meta.scope = NA_SCOPE_SYSTEM_STATUS;
        system_status_meta.revision = naos::system::SystemStatus::revision;
        system_status_meta.features = naos::system::SystemStatus::features;
        system_status_meta.meta_rights = NA_RIGHT_DUPLICATE | NA_RIGHT_TRANSFER | NA_RIGHT_WAIT | NA_RIGHT_INSPECT;
        system_status_meta.protocol_rights = NA_SYSTEM_STATUS_RIGHT_INSPECT | NA_SYSTEM_STATUS_RIGHT_PROCESS_LIST |
                                             NA_SYSTEM_STATUS_RIGHT_PROCESS_CONTROL | NA_PROTOCOL_RIGHT_INVOKE;
        if (service::register_kernel_service(service::system_status_uri, sizeof(service::system_status_uri) - 1,
                                             handle_t<kobject>(system_status_handle.get_control()),
                                             system_status_meta) != 0)
            KLOG_PANIC("unable to publish system status service");
        const auto system_status_capability =
            init_process->resource.install_native(std::move(system_status_handle), system_status_meta);
        kassert(system_status_capability != NA_HANDLE_INVALID, "unable to install system status capability");

        auto system_info_handle = handle_t<system_info_service::object>::make();
        kassert(system_info_handle, "unable to create system info service");
        capability::metadata system_info_meta;
        system_info_meta.binding = NA_BINDING_KERNEL_VIEW;
        system_info_meta.protocol_uuid = naos::system::SystemInfo::protocol_uuid;
        system_info_meta.scope = NA_SCOPE_SYSTEM_INFO;
        system_info_meta.revision = naos::system::SystemInfo::revision;
        system_info_meta.features = naos::system::SystemInfo::features;
        system_info_meta.meta_rights = NA_RIGHT_DUPLICATE | NA_RIGHT_TRANSFER | NA_RIGHT_WAIT | NA_RIGHT_INSPECT;
        system_info_meta.protocol_rights =
            NA_SYSTEM_INFO_RIGHT_INSPECT | NA_SYSTEM_INFO_RIGHT_PUBLISH | NA_PROTOCOL_RIGHT_INVOKE;
        if (service::register_kernel_service(service::system_info_uri, sizeof(service::system_info_uri) - 1,
                                             handle_t<kobject>(system_info_handle.get_control()),
                                             system_info_meta) != 0)
            KLOG_PANIC("unable to publish system info service");
        const auto system_info_capability =
            init_process->resource.install_native(std::move(system_info_handle), system_info_meta);
        kassert(system_info_capability != NA_HANDLE_INVALID, "unable to install system info capability");

        // FirmwareRoot is published through the kernel service directory. It
        // is intentionally not installed into init's bootstrap table; a
        // service-specific directory view will be the authority for
        // platformd once the platform services are started.
        auto firmware_root_handle = arch::ACPI::firmware_root();
        if (firmware_root_handle)
        {
            capability::metadata firmware_root_meta;
            firmware_root_meta.binding = NA_BINDING_KERNEL_VIEW;
            firmware_root_meta.protocol_uuid = naos::system::FirmwareRoot::protocol_uuid;
            firmware_root_meta.scope = NA_SCOPE_FIRMWARE_ROOT;
            firmware_root_meta.revision = naos::system::FirmwareRoot::revision;
            firmware_root_meta.features = naos::system::FirmwareRoot::features;
            firmware_root_meta.meta_rights = NA_RIGHT_WAIT | NA_RIGHT_INSPECT;
            firmware_root_meta.protocol_rights = NA_PROTOCOL_RIGHT_INVOKE;
            if (service::register_kernel_service(service::firmware_root_uri, sizeof(service::firmware_root_uri) - 1,
                                                 handle_t<kobject>(firmware_root_handle.get_control()),
                                                 firmware_root_meta) != 0)
                KLOG_PANIC("unable to publish FirmwareRoot service");
            KLOG_INFO("FirmwareRoot service published");
        }
        else
        {
            KLOG_WARN("FirmwareRoot service unavailable; ACPI snapshot was not built");
        }

        auto pci_discovery_handle = pci::get_discovery_fabric();
        if (pci_discovery_handle)
        {
            capability::metadata pci_meta;
            pci_meta.binding = NA_BINDING_KERNEL_VIEW;
            pci_meta.protocol_uuid = naos::system::PciDiscoveryFabric::protocol_uuid;
            pci_meta.scope = NA_SCOPE_PCI_DISCOVERY_FABRIC;
            pci_meta.revision = naos::system::PciDiscoveryFabric::revision;
            pci_meta.features = naos::system::PciDiscoveryFabric::features;
            pci_meta.meta_rights = NA_RIGHT_WAIT | NA_RIGHT_INSPECT;
            pci_meta.protocol_rights = NA_PROTOCOL_RIGHT_INVOKE;
            if (service::register_kernel_service(service::pci_discovery_uri, sizeof(service::pci_discovery_uri) - 1,
                                                 handle_t<kobject>(pci_discovery_handle.get_control()), pci_meta) != 0)
                KLOG_PANIC("unable to publish PciDiscoveryFabric service");
            KLOG_INFO("PciDiscoveryFabric service published");
        }
        auto acpi_fixed_handle = arch::ACPI::fixed_hardware();
        if (acpi_fixed_handle)
        {
            capability::metadata fixed_meta;
            fixed_meta.binding = NA_BINDING_KERNEL_VIEW;
            fixed_meta.protocol_uuid = naos::system::AcpiFixedHardware::protocol_uuid;
            fixed_meta.scope = NA_SCOPE_ACPI_FIXED_HARDWARE;
            fixed_meta.revision = naos::system::AcpiFixedHardware::revision;
            fixed_meta.features = naos::system::AcpiFixedHardware::features;
            fixed_meta.meta_rights = NA_RIGHT_WAIT | NA_RIGHT_INSPECT;
            fixed_meta.protocol_rights = NA_PROTOCOL_RIGHT_INVOKE;
            if (service::register_kernel_service(service::acpi_fixed_hardware_uri,
                                                 sizeof(service::acpi_fixed_hardware_uri) - 1,
                                                 handle_t<kobject>(acpi_fixed_handle.get_control()), fixed_meta) != 0)
                KLOG_PANIC("unable to publish AcpiFixedHardware service");
            KLOG_INFO("AcpiFixedHardware service published");
        }
        auto resource_authority_handle = arch::ACPI::resource_authority();
        if (resource_authority_handle)
        {
            capability::metadata authority_meta;
            authority_meta.binding = NA_BINDING_KERNEL_VIEW;
            authority_meta.protocol_uuid = naos::system::AcpiResourceAuthority::protocol_uuid;
            authority_meta.scope = NA_SCOPE_ACPI_RESOURCE_AUTHORITY;
            authority_meta.revision = naos::system::AcpiResourceAuthority::revision;
            authority_meta.features = naos::system::AcpiResourceAuthority::features;
            authority_meta.meta_rights = NA_RIGHT_WAIT | NA_RIGHT_INSPECT;
            authority_meta.protocol_rights = NA_PROTOCOL_RIGHT_INVOKE;
            if (service::register_kernel_service(
                    service::acpi_resource_authority_uri, sizeof(service::acpi_resource_authority_uri) - 1,
                    handle_t<kobject>(resource_authority_handle.get_control()), authority_meta) != 0)
                KLOG_PANIC("unable to publish AcpiResourceAuthority service");
            KLOG_INFO("AcpiResourceAuthority service published");
        }
        const auto metadata = stream_capability_metadata();
        init_process->console_in_handle =
            init_process->resource.install_native(khandle(tty0read.get_control()), metadata);
        init_process->console_out_handle =
            init_process->resource.install_native(khandle(tty0write.get_control()), metadata);
        init_process->console_err_handle =
            init_process->resource.install_native(khandle(tty0err.get_control()), metadata);
        kassert(init_process->console_in_handle != NA_HANDLE_INVALID &&
                    init_process->console_out_handle != NA_HANDLE_INVALID &&
                    init_process->console_err_handle != NA_HANDLE_INVALID,
                "unable to install bootstrap console capabilities");
        (void)input_event_source_handle;
        (void)terminal_driver_factory_handle;
        is_init = true;
        if (auto *terminals = term::get_terms(); terminals != nullptr)
            terminals->switch_term(term::terminal_manager::user_terminal_index);

        init_ok = true;
    }
    while (!init_ok)
        cpu_pause();
}

thread_t *create_thread(process_t *process, thread_start_func start_func, void *entry, void *arg, flag_t flags,
                        void *tcb, thread_id *created_tid)
{
    if (process == nullptr || start_func == nullptr)
        return nullptr;
    thread_t *thd = new_thread(process);
    if (thd == nullptr)
        return nullptr;
    if (auto *parent_thread = current(); parent_thread != nullptr && parent_thread->process == process)
        thd->signal_block_mask.store(parent_thread->signal_block_mask.load(std::memory_order_acquire),
                                     std::memory_order_release);
    transition_thread_state(thd, thread_state::ready);

    auto &vma = ((mm_info_t *)process->mm_info)->vma();

    if (process->mm_info != memory::kernel_vm_info)
    {
        auto stack_vm =
            vma.allocate_map(memory::user_stack_maximum_size,
                             memory::vm::flags::readable | memory::vm::flags::writeable | memory::vm::flags::expand |
                                 memory::vm::flags::user_mode | memory::vm::flags::user_stack,
                             memory::vm::page_fault_method::common, 0);

        static_cast<mm_info_t *>(process->mm_info)->invalidate_status_cache();

        if (stack_vm == nullptr)
        {
            transition_thread_state(thd, thread_state::destroy);
            if (!thd->exit_lifecycle.discard_unstarted())
                KLOG_PANIC("invalid unpublished thread discard");
            retain_process_internal(process);
            delete_thread(thd);
            if (process->attributes.load(std::memory_order_acquire) & process_attributes::exiting)
                complete_process_exit_if_threads_gone(process);
            release_process_internal(process);
            return nullptr;
        }

        thd->user_stack_top = (void *)stack_vm->end;
        thd->user_stack_bottom = (void *)stack_vm->start;
    }

    if (flags & create_thread_flags::pin_current_cpu)
        thd->cpumask = current_cpu_mask();

    thread_start_info_t *info = memory::New<thread_start_info_t>(memory::KernelAllocatorV);
    if (info == nullptr)
    {
        if (process->mm_info != memory::kernel_vm_info && thd->user_stack_bottom != nullptr &&
            thd->user_stack_top != nullptr && thd->user_stack_top > thd->user_stack_bottom)
        {
            auto *mm_info = reinterpret_cast<mm_info_t *>(process->mm_info);
            (void)mm_info->unmap(reinterpret_cast<u64>(thd->user_stack_bottom),
                                 reinterpret_cast<u64>(thd->user_stack_top) -
                                     reinterpret_cast<u64>(thd->user_stack_bottom));
        }
        transition_thread_state(thd, thread_state::destroy);
        if (!thd->exit_lifecycle.discard_unstarted())
            KLOG_PANIC("invalid unpublished thread discard");
        retain_process_internal(process);
        delete_thread(thd);
        if (process->attributes.load(std::memory_order_acquire) & process_attributes::exiting)
            complete_process_exit_if_threads_gone(process);
        release_process_internal(process);
        return nullptr;
    }
    info->args = arg;
    info->userland_entry = entry;
    // create_thread enters a normal user function directly (there is no
    // synthetic return address on the stack).  Reserve one word so the
    // function observes the SysV x86-64 ABI entry alignment that it would
    // have after a call.  The ELF process entry path below deliberately uses
    // a different initial-stack layout and must remain 16-byte aligned.
    info->userland_stack_offset = sizeof(void *);
    info->tcb = tcb;

    arch::task::create_thread(thd, (void *)start_func, reinterpret_cast<u64>(info), 0, 0, 0);

    if (flags & create_thread_flags::detached)
        thd->attributes |= thread_attributes::detached;
    if (created_tid)
        *created_tid = thd->tid;
    if (flags & create_thread_flags::real_time_rr)
        scheduler::add(thd, scheduler::scheduler_class::round_robin);
    else
        scheduler::add(thd, scheduler::scheduler_class::cfs);

    return thd;
}

NoReturn void enter_userland(thread_t *thread, u64 stack_offset, void *entry, u64 args, void *tcb)
{
    if (thread == nullptr || entry == nullptr)
        KLOG_PANIC("invalid userland entry state");
    if (tcb != nullptr)
        set_tcb(thread, tcb);
    arch::task::enter_userland(thread, stack_offset, entry, args, 0);
    __builtin_unreachable();
}

NoReturn void enter_userland_start(thread_start_info_t *info)
{
    if (info == nullptr)
        KLOG_PANIC("missing userland thread start info");
    const thread_start_info_t start = *info;
    memory::Delete(memory::KernelAllocatorV, info);
    enter_userland(current(), start.userland_stack_offset, start.userland_entry, reinterpret_cast<u64>(start.args),
                   start.tcb);
}

void before_run_process(process_args_t *initial_args, void *entry)
{
    thread_t *thd = current();
    process_args_ptr args(initial_args);
    thd->pending_start_arguments = nullptr;
    byte *base = reinterpret_cast<byte *>(thd->user_stack_top);
    u64 argument_size = args->data.size();
    u64 stack_data_size = argument_size + aux_data_size;
    byte *base_array = base - stack_data_size;
    memcpy(base_array, args->data.data(), argument_size);

    byte *aux_data = base_array + argument_size;
    memcpy(aux_data, aux_platform, sizeof(aux_platform));
    byte *random = aux_data + aux_random_offset;
    u64 random_value0 = _rdtsc() ^ reinterpret_cast<u64>(base) ^ current()->process->pid;
    u64 random_value1 = _rdtsc() ^ random_value0 ^ (random_value0 << 17);
    memory::intrinsic::copy(random, &random_value0, sizeof(random_value0));
    memory::intrinsic::copy(random + sizeof(random_value0), &random_value1, sizeof(random_value1));
    const char *execfn = reinterpret_cast<const char *>(base_array);

    // bytes
    // env[0], env[1], nullptr
    // argv[0], argv[1], nullptr
    // AT_NULL, 0
    // argv_pointer
    // argc
    // Keep the initial stack in the usual ELF form. mlibc parses the
    // auxiliary vector after envp, even for statically linked binaries.
    u64 base_bytes = sizeof(void *) * (args->argv.size() + args->env.size() + 1 + 1 + 1 + aux_vector_entries * 2);
    u64 size = stack_data_size;
    // crt1 calls into mlibc immediately, so the stack pointer at the ELF
    // entry point must be 16-byte aligned to satisfy the x86-64 call ABI.
    base_bytes += (-((size + base_bytes) & 0xF)) & 0xF;

    byte **tail = reinterpret_cast<byte **>(base_array - base_bytes);
    // argc
    *(reinterpret_cast<u64 *>(tail)) = args->argv.size();
    tail++;
    // argv_pointer
    for (auto item : args->argv)
    {
        char *ptr = reinterpret_cast<char *>(base_array + item.offset);
        *(reinterpret_cast<char **>(tail)) = ptr;
        tail++;
    }
    // nullptr
    *(reinterpret_cast<byte **>(tail)) = nullptr;
    tail++;
    // envp
    for (auto item : args->env)
    {
        char *ptr = reinterpret_cast<char *>(base_array + item.offset);
        *(reinterpret_cast<char **>(tail)) = ptr;
        tail++;
    }
    // nullptr
    *(reinterpret_cast<byte **>(tail)) = nullptr;
    tail++;

    fill_auxiliary_vector(tail, *args, entry, reinterpret_cast<const char *>(aux_data), random, execfn);

    args.reset();

    // An exec replaces the address space and must let the new runtime build a
    // fresh TLS/TCB. Do not carry an old TCB into this image.
    enter_userland(thd, size + base_bytes, entry, 0, nullptr);
}

void process_args_deleter::operator()(process_args_t *args) const
{
    if (args != nullptr)
        memory::Delete(memory::KernelAllocatorV, args);
}

namespace
{
process_args_ptr allocate_process_args()
{
    auto *allocator = memory::KernelAllocatorV;
    auto *storage = allocator->allocate(sizeof(process_args_t), alignof(process_args_t));
    if (storage == nullptr)
        return {};
    return process_args_ptr(new (storage) process_args_t(allocator, memory::KernelAllocatorV));
}

na_status_t append_user_start_string(freelibcxx::vector<byte> &data, u64 source)
{
    if (!is_user_space_pointer(source))
        return NA_STATUS_FAULT;
    while (data.size() < NA_PROCESS_START_MAX_PAYLOAD_BYTES)
    {
        const u64 offset = data.size();
        // A string ending on the current page does not require access to the next page.
        const u64 page_bytes = memory::page_size - (source & (memory::page_size - 1));
        const u64 remaining = NA_PROCESS_START_MAX_PAYLOAD_BYTES - offset;
        const u64 bytes = page_bytes < remaining ? page_bytes : remaining;
        data.resize(offset + bytes, byte{});
        if (data.size() != offset + bytes)
            return NA_STATUS_RESOURCE_EXHAUSTED;
        const auto status = naos::usercopy::copy_from(data.data() + offset, source, bytes);
        if (status != NA_STATUS_OK)
            return status;
        for (u64 i = 0; i < bytes; ++i)
        {
            if (data[offset + i] == byte{})
            {
                data.truncate(offset + i + 1);
                return NA_STATUS_OK;
            }
        }
        source += bytes;
    }
    return NA_STATUS_INVALID_ARGUMENT;
}

na_status_t capture_user_start_list(freelibcxx::vector<args_array_item_t> &items, freelibcxx::vector<byte> &data,
                                    u64 source, u64 limit)
{
    if (source == 0)
        return NA_STATUS_OK;
    if (!is_user_space_pointer(source))
        return NA_STATUS_FAULT;
    for (u64 i = 0; i <= limit; ++i)
    {
        u64 entry = 0;
        const auto status = naos::usercopy::copy_from(&entry, source + i * sizeof(entry), sizeof(entry));
        if (status != NA_STATUS_OK || entry == 0)
            return status;
        if (i == limit)
            return NA_STATUS_INVALID_ARGUMENT;
        const u64 begin = data.size();
        const auto string_status = append_user_start_string(data, entry);
        if (string_status != NA_STATUS_OK)
            return string_status;
        if (!items.ensure(items.size() + 1))
            return NA_STATUS_RESOURCE_EXHAUSTED;
        items.push_back(data.size() - begin, begin);
    }
    return NA_STATUS_INVALID_ARGUMENT;
}
} // namespace

na_status_t capture_process_args(u64 path, u64 argv, u64 envp, process_args_ptr &result)
{
    auto args = allocate_process_args();
    if (!args)
        return NA_STATUS_RESOURCE_EXHAUSTED;

    auto status = append_user_start_string(args->data, path);
    if (status != NA_STATUS_OK)
        return status;
    const u64 path_bytes = args->data.size();
    status = capture_user_start_list(args->argv, args->data, argv, NA_PROCESS_START_MAX_ARGC);
    if (status != NA_STATUS_OK)
        return status;
    if (args->argv.empty())
    {
        if (!args->argv.ensure(1))
            return NA_STATUS_RESOURCE_EXHAUSTED;
        args->argv.push_back(path_bytes, 0);
    }
    status = capture_user_start_list(args->env, args->data, envp, NA_PROCESS_START_MAX_ENVC);
    if (status == NA_STATUS_OK)
        result = std::move(args);
    return status;
}

process_args_ptr make_boot_process_args(const char *path)
{
    const u64 bytes = strlen(path) + 1;
    auto args = allocate_process_args();
    if (!args || bytes > NA_PROCESS_START_MAX_PAYLOAD_BYTES || !args->argv.ensure(1))
        return {};
    args->data.resize(bytes, byte{});
    if (args->data.size() != bytes)
        return {};
    memcpy(args->data.data(), path, bytes);
    args->argv.push_back(bytes, 0);
    return args;
}

namespace
{
void describe_start_strings(const freelibcxx::vector<args_array_item_t> &strings, u64 &offset, u64 &bytes, u64 &count)
{
    if (strings.empty())
        return;
    const auto first = strings.front();
    const auto last = strings.back();
    offset = sizeof(na_process_start_v1_t) + first.offset;
    bytes = last.offset + last.size - first.offset;
    count = strings.size();
}

na_status_t map_process_start(process_t &process, const process_args_t &args, const na_bootstrap_frame_t &resources,
                              u64 generation, u32 flags, u64 &address)
{
    na_process_start_v1_t start{};
    start.struct_size = sizeof(start);
    start.version = NA_PROCESS_START_V1_VERSION;
    start.flags = flags;
    start.total_size = sizeof(start) + args.data.size();
    start.loader_generation = generation;
    start.target_image = process.pending_loader_target;
    describe_start_strings(args.argv, start.argv_offset, start.argv_bytes, start.argc);
    describe_start_strings(args.env, start.env_offset, start.env_bytes, start.envc);
    start.root_directory = resources.root_directory;
    start.current_directory = resources.current_directory;
    start.service_directory = resources.service_directory;
    start.stdin_stream = resources.stdin_stream;
    start.stdout_stream = resources.stdout_stream;
    start.stderr_stream = resources.stderr_stream;

    auto snapshot = handle_t<naos::data_plane::memory_object>::make(start.total_size, 0);
    if (!snapshot || snapshot->size() != start.total_size)
        return NA_STATUS_RESOURCE_EXHAUSTED;

    u64 written = 0;
    auto status = snapshot->write(0, reinterpret_cast<const byte *>(&start), sizeof(start), written);
    if (status != NA_STATUS_OK || written != sizeof(start))
        return NA_STATUS_IO_ERROR;
    status = snapshot->write(sizeof(start), args.data.data(), args.data.size(), written);
    if (status != NA_STATUS_OK || written != args.data.size())
        return NA_STATUS_IO_ERROR;

    // Neither the loader nor its caller owns a handle to this object.
    // The sole VMA is created read-only and its permissions can only shrink.
    auto *mm = static_cast<mm_info_t *>(process.mm_info);
    khandle backing(snapshot.get_control());
    const auto *mapping = mm->map_memory_object(0, std::move(backing), &*snapshot, 0, 0, start.total_size,
                                                start.total_size, memory::vm::flags::readable);
    if (!mapping)
        return NA_STATUS_RESOURCE_EXHAUSTED;
    address = mapping->start;
    return NA_STATUS_OK;
}

void before_run_loader(void *entry)
{
    auto *thread = current();
    auto &process = *thread->process;

    // This is the first image generation in a new child. No user thread
    // executes until the startup handles have been installed in its table.
    const auto generation = process.exec_generation.load(std::memory_order_acquire);
    na_bootstrap_frame_t resources{};
    na_status_t status = NA_STATUS_NOT_SUPPORTED;
    if (process.bootstrap_channel_handle != NA_HANDLE_INVALID)
    {
        status = naos::syscall::take_process_start_resources(process, resources);
    }
    else if (process.managed_bootstrap_pending.load(std::memory_order_acquire) ||
             process.exec_bootstrap_pending.load(std::memory_order_acquire))
    {
        // Early services already own a kernel-installed bootstrap contract;
        // serialize its current handles into ProcessStart without consuming
        // the contract before the target runtime starts.
        resources.struct_size = sizeof(resources);
        resources.root_directory = process.exec_root_directory;
        resources.current_directory = process.exec_current_directory;
        resources.service_directory = process.exec_service_directory;
        resources.stdin_stream = process.console_in_handle;
        resources.stdout_stream = process.console_out_handle;
        resources.stderr_stream = process.console_err_handle;
        status = NA_STATUS_OK;
    }
    process_args_ptr args(std::exchange(thread->pending_start_arguments, nullptr));
    u64 start_address = 0;
    if (status == NA_STATUS_OK)
    {
        if (process.pending_loader_target == NA_HANDLE_INVALID)
            status = NA_STATUS_INVALID_HANDLE;
        else
        {
            u32 start_flags =
                process.exec_bootstrap_pending.load(std::memory_order_acquire) ? NA_PROCESS_START_FLAG_EXEC : 0;
            if ((resources.flags & NA_BOOTSTRAP_FLAG_EARLY_SERVICE) != 0)
                start_flags |= NA_PROCESS_START_FLAG_EARLY_SERVICE;
            if (process.managed_bootstrap_pending.load(std::memory_order_acquire) &&
                resources.root_directory == NA_HANDLE_INVALID && resources.current_directory == NA_HANDLE_INVALID)
                start_flags |= NA_PROCESS_START_FLAG_EARLY_SERVICE;
            status = map_process_start(process, *args, resources, generation, start_flags, start_address);
        }
    }
    args.reset();
    if (status != NA_STATUS_OK)
    {
        KLOG_WARN("ProcessStart setup failed for {} status={}", static_cast<const char *>(process.name), status);
        do_exit(126);
    }
    process.pending_loader_target = NA_HANDLE_INVALID;
    process.loader_generation.store(generation, std::memory_order_release);
    enter_userland(thread, 0, entry, start_address, nullptr);
}
} // namespace

void copy_fd(process_t *new_proc, process_t *old_proc, flag_t flags)
{
    kassert(new_proc != old_proc, "2 parameter processes assert failed");

    auto copy_console = [](resource_table_t &source, resource_table_t &destination, na_handle_t source_handle,
                           na_handle_t &destination_handle) {
        destination_handle = NA_HANDLE_INVALID;
        if (source_handle == NA_HANDLE_INVALID)
            return;
        capability::entry entry;
        if (!source.lookup_native(source_handle, entry) || !entry.object)
            return;
        destination_handle = destination.install_native(entry.object, entry.meta);
    };

    const bool share_all = (flags & create_process_flags::no_shared_files) == 0;
    if (share_all || (flags & create_process_flags::no_shared_stdin) == 0)
        copy_console(old_proc->resource, new_proc->resource, old_proc->console_in_handle, new_proc->console_in_handle);
    if (share_all || (flags & create_process_flags::no_shared_stdout) == 0)
        copy_console(old_proc->resource, new_proc->resource, old_proc->console_out_handle,
                     new_proc->console_out_handle);
    if (share_all || (flags & create_process_flags::no_shared_stderror) == 0)
        copy_console(old_proc->resource, new_proc->resource, old_proc->console_err_handle,
                     new_proc->console_err_handle);
}

process_t *create_process(handle_t<naos::data_plane::memory_object> object, khandle backing,
                          process_args_ptr process_args, flag_t flags, khandle pager, process_t *parent_override)
{
    if (!process_args)
        return nullptr;
    const bool interpreter_first = (flags & create_process_flags::interpreter_first) != 0;
    const char *path = process_args->path();
    auto process = new_process();
    if (!process)
        return nullptr;

    auto *parent = parent_override == nullptr ? current_process() : parent_override;
    inherit_process_credentials(process, parent);
    {
        uctx::RawSpinLockUninterruptibleContext icu(process_list_lock);
        process->parent_pid = parent->pid;
        process->signal_pack.inherit_mask_from(parent->signal_pack);
        move_process_session_unlocked(process, parent->session_id, parent->process_group_id);
    }
    set_process_name(*process, path);

    copy_fd(process, current_process(), flags);

    auto mm_info = (mm_info_t *)process->mm_info;
    auto &paging = mm_info->paging();
    if (pager && object->attach_pager(std::move(pager)) != NA_STATUS_OK)
    {
        abort_unstarted_process(process);
        return nullptr;
    }
    // The caller supplies the kernel-selected loader image for an ET_DYN
    // target. The target remains a separate immutable ProcessStart resource.
    byte *header = (byte *)memory::KernelAllocatorV->allocate(128, 8);
    if (header == nullptr)
    {
        abort_unstarted_process(process);
        return nullptr;
    }
    bin_handle::execute_info exec_info;
    bool loaded = false;
    u64 header_read = 0;
    const auto header_status = object->read(0, header, 128, header_read, backing);
    if (header_status != NA_STATUS_OK || header_read != 128)
    {
        KLOG_WARN("read ELF header for {} failed status={} bytes={} object size={}", path, header_status, header_read,
                  object->size());
        memory::KernelAllocatorV->deallocate(header);
        abort_unstarted_process(process);
        return nullptr;
    }
    loaded = bin_handle::load(header, object, backing, mm_info, &exec_info, interpreter_first);
    if (!loaded)
    {
        memory::KernelAllocatorV->deallocate(header);
        KLOG_WARN("Can't load execute file for {}.", path);
        abort_unstarted_process(process);
        return nullptr;
    }
    memory::KernelAllocatorV->deallocate(header);

    /// create thread
    if (parent != nullptr && (parent->attributes.load(std::memory_order_acquire) & process_attributes::userspace) != 0)
    {
        auto *source_thread = parent == current_process() ? current() : parent->main_thread;
        process->default_cpumask.store(source_thread != nullptr
                                           ? source_thread->cpumask.mask.load(std::memory_order_acquire)
                                           : parent->default_cpumask.load(std::memory_order_acquire),
                                       std::memory_order_release);
        process->default_nice.store(source_thread != nullptr ? source_thread->dynamic_priority
                                                             : parent->default_nice.load(std::memory_order_acquire),
                                    std::memory_order_release);
    }

    thread_t *thd = new_thread(process);
    if (!thd)
    {
        KLOG_WARN("Can't allocate main thread for {}.", path);
        abort_unstarted_process(process);
        return nullptr;
    }
    process->main_thread = thd;
    thd->attributes |= thread_attributes::main;
    transition_thread_state(thd, thread_state::ready);
    auto *inherited_signal_thread = parent == current_process() ? current() : parent->main_thread;
    if (inherited_signal_thread != nullptr)
        thd->signal_block_mask.store(inherited_signal_thread->signal_block_mask.load(std::memory_order_acquire),
                                     std::memory_order_release);

    freelibcxx::vector<byte> command_line(memory::KernelAllocatorV);
    if (!build_process_command_line(*process_args, command_line))
    {
        KLOG_WARN("Can't retain process arguments for {}.", path);
        abort_unstarted_process(process);
        return nullptr;
    }
    {
        uctx::RawSpinLockUninterruptibleContext command_line_guard(process->command_line_lock);
        process->command_line = std::move(command_line);
    }
    process_args->program_header = exec_info.program_header;
    process_args->program_header_entry_size = exec_info.program_header_entry_size;
    process_args->program_header_count = exec_info.program_header_count;
    process_args->base_address = exec_info.base_address;
    process_args->hwcap = exec_info.hwcap;

    thd->pending_start_arguments = process_args.release();
    if (interpreter_first)
        arch::task::create_thread(thd, reinterpret_cast<void *>(before_run_loader),
                                  reinterpret_cast<u64>(exec_info.entry_start_address), 0, 0, 0);
    else
        arch::task::create_thread(thd, reinterpret_cast<void *>(before_run_process),
                                  reinterpret_cast<u64>(thd->pending_start_arguments),
                                  reinterpret_cast<u64>(exec_info.entry_start_address), 0, 0);

    thd->user_stack_top = exec_info.stack_top;
    thd->user_stack_bottom = exec_info.stack_bottom;
    paging.map_kernel_space();

    if (flags & create_process_flags::real_time_rr)
        thd->attributes |= thread_attributes::real_time;
    if ((flags & create_process_flags::deferred_start) == 0 && !start_process(process))
        return nullptr;

    return process;
}

bool start_process(process_t *process, i64 *start_error)
{
    if (start_error != nullptr)
        *start_error = 0;
    if (process == nullptr || process->main_thread == nullptr)
        return false;

    bool abort_unstarted = false;
    bool process_exiting = false;
    auto commit_start = [&]() -> i64 {
        uctx::RawSpinLockUninterruptibleContext guard(process->thread_list_lock);
        if (process->attributes.load(std::memory_order_acquire) & process_attributes::exiting)
        {
            process_exiting = true;
            abort_unstarted = process->start_state.load(std::memory_order_acquire) == process_start_state::unstarted;
            return EBUSY;
        }
        if (!claim_process_start(process->start_state))
            return EBUSY;

        auto *thread = process->main_thread;
        if (thread->attributes & thread_attributes::real_time)
            scheduler::add(thread, scheduler::scheduler_class::round_robin);
        else
            scheduler::add(thread, scheduler::scheduler_class::cfs);
        return 0;
    };

    const bool has_dependencies = static_cast<bool>(process->managed_dependencies);
    i64 result = 0;
    if (has_dependencies)
    {
        auto directory = service::get_global_service_directory();
        result =
            directory ? directory->with_expected_publications(process->managed_dependencies->items, commit_start) : EIO;
    }
    else
    {
        result = commit_start();
    }
    if (result == 0)
        return true;
    if (!process_exiting)
    {
        uctx::RawSpinLockUninterruptibleContext guard(process->thread_list_lock);
        if (process->attributes.load(std::memory_order_acquire) & process_attributes::exiting)
        {
            process_exiting = true;
            abort_unstarted = process->start_state.load(std::memory_order_acquire) == process_start_state::unstarted;
        }
    }
    if (has_dependencies && start_error != nullptr && !process_exiting)
        *start_error = result;
    if (abort_unstarted)
        abort_unstarted_process(process);
    return false;
}

static void release_managed_slot(process_t *process, bool started)
{
    const auto callback = std::exchange(process->managed_slot_release, nullptr);
    if (callback != nullptr)
        callback(process->managed_slot_context, process->managed_policy_id, process->pid, started);
}

void abort_unstarted_process(process_t *process)
{
    if (process == nullptr)
        return;

    bool abort_claimed = false;
    {
        uctx::RawSpinLockUninterruptibleContext guard(process->thread_list_lock);
        if (process->start_state.load(std::memory_order_acquire) != process_start_state::unstarted)
            return;

        auto *main_thread = process->main_thread;
        if (main_thread != nullptr && (main_thread->scheduler != nullptr || main_thread->schedule_data != nullptr))
        {
            // A scheduled thread proves that the one-shot start transition
            // was already committed. Preserve the running process instead
            // of treating it as an unstarted object whose stack can be freed.
            process->start_state.store(process_start_state::started, std::memory_order_release);
            return;
        }

        abort_claimed = claim_unstarted_process_abort(process->start_state);
    }
    if (!abort_claimed)
        return;

    boot::release_early_role(process->managed_boot_role, process->pid);
    release_managed_slot(process, false);
    retain_process_internal(process);
    process->resource.clear();
    if (process->main_thread != nullptr)
    {
        transition_thread_state(process->main_thread, thread_state::destroy);
        if (!process->main_thread->exit_lifecycle.discard_unstarted())
            KLOG_PANIC("invalid unstarted process discard");
        delete_thread(process->main_thread);
        process->main_thread = nullptr;
    }
    process->attributes |= process_attributes::no_thread;
    process->completion_readiness.notify_readiness();
    process->wait_queue.do_wake_up();
    delete_process(process);
    release_process_internal(process);
}

exec_admission_t::exec_admission_t(process_t *process)
{
    auto *thread = current();
    if (process == nullptr || thread == nullptr || thread->process != process || process->thread_list == nullptr)
        return;

    uctx::RawSpinLockUninterruptibleContext guard(process->thread_list_lock);
    const auto process_flags = process->attributes.load(std::memory_order_acquire);
    if (process_flags &
        (process_attributes::destroy | process_attributes::exiting | process_attributes::exec_in_progress))
        return;
    for (auto *candidate : *(thread_list_t *)process->thread_list)
    {
        if (candidate != thread && candidate->state != thread_state::destroy && !candidate->managed_lease)
            return;
    }
    process->attributes.fetch_or(process_attributes::exec_in_progress, std::memory_order_release);
    process_ = process;
}

exec_admission_t::~exec_admission_t() { release(); }

void exec_admission_t::release()
{
    if (process_ == nullptr)
        return;
    process_->attributes.fetch_and(~static_cast<u64>(process_attributes::exec_in_progress), std::memory_order_release);
    process_ = nullptr;
}

process_t *create_kernel_process(const char *name, thread_start_func start_func, void *arg, flag_t flags)
{
    auto process = new_kernel_process(name);
    if (!process)
        return nullptr;

    auto *parent = current_process();
    inherit_process_credentials(process, parent);
    {
        uctx::RawSpinLockUninterruptibleContext icu(process_list_lock);
        process->parent_pid = parent->pid;
        process->signal_pack.inherit_mask_from(parent->signal_pack);
        move_process_session_unlocked(process, parent->session_id, parent->process_group_id);
    }
    copy_fd(process, current_process(), flags);

    /// create thread
    thread_t *thd = new_thread(process);
    if (!thd)
        return nullptr;
    process->main_thread = thd;
    thd->attributes |= thread_attributes::main;
    transition_thread_state(thd, thread_state::ready);

    arch::task::create_thread(thd, (void *)start_func, reinterpret_cast<u64>(arg), 0, 0, 0);

    thd->user_stack_top = 0;
    thd->user_stack_bottom = 0;

    if (!claim_process_start(process->start_state))
        KLOG_PANIC("kernel process start state is invalid");
    if (flags & create_process_flags::pin_current_cpu)
        thd->cpumask = current_cpu_mask();
    if ((flags & create_process_flags::real_time_rr) || (flags & create_thread_flags::real_time_rr))
    {
        thd->attributes |= thread_attributes::real_time;
        scheduler::add(thd, scheduler::scheduler_class::round_robin);
    }
    else
        scheduler::add(thd, scheduler::scheduler_class::cfs);

    return process;
}

void fork_start_func(regs_t *regs)
{
    regs_t r = *regs;
    memory::Delete(memory::KernelAllocatorV, regs);
    arch::task::enter_userland(current(), r);
}

int fork()
{
    auto current_thread = current();
    auto *parent = current_process();
    if (parent->loader_generation.load(std::memory_order_acquire) != 0)
        return EPERM;
    process_t *process = nullptr;
    bool retry = false;
    do
    {
        retry = false;
        process = copy_process(parent, retry);
        if (retry)
            thread_yield();
    } while (retry && !(parent->attributes.load(std::memory_order_acquire) & process_attributes::exiting));
    // Complete permission changes only after process_list_lock is released.
    static_cast<mm_info_t *>(parent->mm_info)->flush_tlb();
    if (!process)
    {
        KLOG_WARN("fork address-space clone failed pid={}", parent->pid);
        return retry ? EAGAIN : EIO;
    }

    const auto cloned = process->resource.clone_fork_bindings(parent->resource);
    if (cloned != NA_STATUS_OK)
    {
        KLOG_WARN("fork resource clone failed pid={} status={}", parent->pid, cloned);
        delete_process(process);
        return EIO;
    }
    process->console_in_handle = parent->console_in_handle;
    process->console_out_handle = parent->console_out_handle;
    process->console_err_handle = parent->console_err_handle;
    // A forked instance starts its own image history at generation one.
    process->exec_generation.store(1, std::memory_order_release);

    auto mm_info = (mm_info_t *)process->mm_info;
    auto &paging = mm_info->paging();

    /// create thread
    process->default_cpumask.store(current_thread->cpumask.mask.load(std::memory_order_acquire),
                                   std::memory_order_release);
    process->default_nice.store(current_thread->dynamic_priority, std::memory_order_release);
    thread_t *thd = new_thread(process);
    if (!thd)
        return -1;
    process->main_thread = thd;
    thd->attributes |= thread_attributes::main;
    transition_thread_state(thd, thread_state::ready);

    thd->user_stack_top = current_thread->user_stack_top;
    thd->user_stack_bottom = current_thread->user_stack_bottom;
    thd->tcb = current_thread->tcb;
    thd->signal_block_mask.store(current_thread->signal_block_mask.load(std::memory_order_acquire),
                                 std::memory_order_release);
    thd->signal_depth = current_thread->signal_depth;
    memcpy(thd->signal_restore, current_thread->signal_restore, sizeof(thd->signal_restore));

    regs_t *regs = memory::New<regs_t>(memory::KernelAllocatorV);
    arch::task::get_syscall_regs(*regs);
    regs->rax = 0;

    arch::task::create_thread(thd, (void *)fork_start_func, reinterpret_cast<u64>(regs), 0, 0, 0);

    paging.map_kernel_space();

    if (current()->attributes & thread_attributes::real_time)
    {
        thd->attributes |= thread_attributes::real_time;
        if (!claim_process_start(process->start_state))
            KLOG_PANIC("forked process start state is invalid");
        scheduler::add(thd, scheduler::scheduler_class::round_robin);
    }
    else
    {
        if (!claim_process_start(process->start_state))
            KLOG_PANIC("forked process start state is invalid");
        scheduler::add(thd, scheduler::scheduler_class::cfs);
    }

    return process->pid;
}

int execve(handle_t<naos::data_plane::memory_object> interpreter, khandle interpreter_backing,
           na_handle_t target_handle, process_args_ptr process_args, exec_admission_t &admission,
           na_handle_t root_directory, na_handle_t current_directory, na_handle_t service_directory,
           freelibcxx::vector<na_process_fd_entry_t> &&inherited_fds,
           freelibcxx::vector<na_handle_t> &&close_on_exec_handles)
{
    auto thd = current();
    auto process = thd->process;
    if (!process_args || !admission.owns(process))
        return EINVAL;
    const auto generation = process->exec_generation.load(std::memory_order_acquire);
    if (generation == std::numeric_limits<u64>::max())
        return EOVERFLOW;
    freelibcxx::vector<byte> command_line(memory::KernelAllocatorV);
    if (!build_process_command_line(*process_args, command_line))
        return ENOMEM;

    auto *old_mm_info = (mm_info_t *)process->mm_info;
    auto new_mm_info = memory::New<mm_info_t>(mm_info_t_allocator);
    if (new_mm_info == nullptr)
        return ENOMEM;
    new_mm_info->paging().map_kernel_space();
    // Map the kernel-selected boot loader first. The main executable stays in
    // the process handle table and is passed to ld-naos in ProcessStart.
    byte *header = (byte *)memory::KernelAllocatorV->allocate(128, 8);
    if (header == nullptr)
    {
        memory::Delete(mm_info_t_allocator, new_mm_info);
        return ENOMEM;
    }
    bin_handle::execute_info exec_info;
    u64 header_read = 0;
    const auto header_status = interpreter->read(0, header, 128, header_read, interpreter_backing);
    if (header_status != NA_STATUS_OK || header_read != 128 ||
        !bin_handle::load(header, interpreter, interpreter_backing, new_mm_info, &exec_info, true))
    {
        memory::KernelAllocatorV->deallocate(header);
        KLOG_INFO("Can't load execute file.");
        memory::Delete(mm_info_t_allocator, new_mm_info);
        return ENOEXEC;
    }
    memory::KernelAllocatorV->deallocate(header);

    // Stop any active observation/debug session and wait boundedly for managed
    // auxiliary threads to leave the old address space before committing exec.
    {
        handle_t<image_lease> obs;
        {
            uctx::RawSpinLockUninterruptibleContext guard(process->thread_list_lock);
            obs = process->observation;
        }
        if (obs)
            obs->revoked.store(true, std::memory_order_release);
        stop_process_debug_session(*process, debug_state::revoked, 0);
        stop_process_profile_session(*process, NA_PERF_STATE_STOPPED, NA_PERF_STOP_EXEC, false);

        const u64 deadline = timer::get_high_resolution_time_ns() + 500'000'000ULL;
        for (;;)
        {
            bool has_managed = false;
            {
                uctx::RawSpinLockUninterruptibleContext guard(process->thread_list_lock);
                for (auto *candidate : *(thread_list_t *)process->thread_list)
                {
                    if (candidate != thd && candidate->managed_lease && candidate->state != thread_state::destroy)
                    {
                        has_managed = true;
                        break;
                    }
                }
            }
            if (!has_managed)
                break;
            if (timer::get_high_resolution_time_ns() >= deadline)
            {
                memory::Delete(mm_info_t_allocator, new_mm_info);
                return EBUSY;
            }
            scheduler::schedule();
        }
    }

    const bool has_exec_namespace = root_directory != NA_HANDLE_INVALID || current_directory != NA_HANDLE_INVALID ||
                                    service_directory != NA_HANDLE_INVALID;
    if (has_exec_namespace || !inherited_fds.empty())
    {
        process->exec_bootstrap_lock.lock();
        if (process->exec_bootstrap_pending.load(std::memory_order_acquire))
        {
            process->exec_bootstrap_lock.unlock();
            memory::Delete(mm_info_t_allocator, new_mm_info);
            return EBUSY;
        }
        process->exec_root_directory = root_directory;
        process->exec_current_directory = current_directory;
        process->exec_service_directory = service_directory;
        process->exec_inherited_fds = std::move(inherited_fds);
        process->exec_bootstrap_pending.store(true, std::memory_order_release);
        process->exec_bootstrap_lock.unlock();
    }

    {
        uctx::RawSpinLockUninterruptibleContext command_line_guard(process->command_line_lock);
        process->command_line = std::move(command_line);
    }
    set_process_name(*process, process_args->path());
    memcpy(thd->name, process->name, sizeof(thd->name));
    process_args->program_header = exec_info.program_header;
    process_args->program_header_entry_size = exec_info.program_header_entry_size;
    process_args->program_header_count = exec_info.program_header_count;
    process_args->base_address = exec_info.base_address;
    process_args->hwcap = exec_info.hwcap;
    // CLOEXEC descriptors are kept intact on every failed exec path.  This
    // point is after image validation and snapshot preparation, so the new
    // image is committed and the spawn error channel can safely observe EOF.
    for (const auto handle : close_on_exec_handles)
        (void)process->resource.close_native(handle);
    process->signal_pack.reset_for_exec();
    thd->tcb = nullptr;
    thd->signal_depth = 0;
    // A successful exec replaces the code running on this execution thread.
    // Revoke its thread-bound port authority and advance the generation before
    // switching address spaces so queued authorization from the old image
    // cannot reinstall the bitmap.
    revoke_direct_io_lease(thd);
    {
        uctx::RawSpinLockUninterruptibleContext threads_guard(process->thread_list_lock);
        process->loader_generation.store(generation + 1, std::memory_order_release);
        process->mm_info = new_mm_info;
        new_mm_info->load();
        process->exec_generation.store(generation + 1, std::memory_order_release);
    }
    process->pending_loader_target = target_handle;
    memory::Delete(mm_info_t_allocator, old_mm_info);
    // PT_LOAD mappings retain their backing; the target remains available
    // through its ProcessStart handle until image_enter commits.
    interpreter.reset();
    interpreter_backing.reset();
    thd->user_stack_top = exec_info.stack_top;
    thd->user_stack_bottom = exec_info.stack_bottom;
    thd->pending_start_arguments = process_args.release();

    admission.release();

    before_run_loader(reinterpret_cast<void *>(exec_info.entry_start_address));
    return 0;
}

void thread_t::wake_from_sleep(timeclock::microsecond_t) noexcept
{
    sleep_watcher = timer::invalid_watcher_id;
    scheduler::update_state(this, thread_state::ready);
}

bool do_sleep(timeclock::microsecond_t duration)
{
    uctx::UninterruptibleContext icu;
    auto *thd = current();

    if (duration != 0)
    {
        const auto watcher =
            timer::schedule_after(duration, timer::timer_handler::bind<&thread_t::wake_from_sleep>(*thd));
        if (watcher == timer::invalid_watcher_id)
            return false;
        thd->sleep_watcher = watcher;
        thd->wait_reason.store(block_reason::sleep, std::memory_order_relaxed);
        thd->attributes |= thread_attributes::voluntary_context_switch;
        scheduler::update_state(thd, thread_state::stop);
    }
    else
    {
        thd->attributes |= task::thread_attributes::need_schedule;
    }
    return true;
}

bool claim_thread_exit(thread_t *thd) { return thd->exit_lifecycle.try_begin_exit(); }

namespace
{
void cleanup_process_job_control(process_t *process);
void notify_parent_of_child_state_change(process_t *process);
void complete_process_exit_if_threads_gone(process_t *process)
{
    if (process == nullptr || process->thread_list == nullptr)
        return;

    bool expected = false;
    {
        uctx::RawSpinLockUninterruptibleContext guard(process->thread_list_lock);
        if (process->thread_count.load(std::memory_order_acquire) != 0)
            return;

        if (!((thread_list_t *)process->thread_list)->empty())
            KLOG_PANIC("process thread count/list mismatch at exit");
        if (!process->exit_cleanup_started.compare_exchange_strong(expected, true, std::memory_order_acq_rel))
            return;
    }

    auto services = service::get_global_service_directory();
    if (services)
        services->cleanup_owner(process->pid);
    boot::close_launch_owner(process->pid);
    // Drop user capability entries and revoke process-owned mappings only
    // after every thread has left its syscall stack and scheduler state.
    process->resource.clear();
    revoke_process_physical_mappings(process);
    naos::ipc::request_orphaned_channel_collection();
    if (process == get_init_process())
        KLOG_PANIC("init process startup fail name={} pid={} status={}", static_cast<const char *>(process->name),
                   process->pid, process->ret_val);

    // The last child-wait wake can let a parent reap this process immediately.
    // Hold an internal reference until all exit notifications finish using
    // the process object and its embedded wait queues.
    retain_process_internal(process);
    process->attributes.fetch_or(process_attributes::no_thread, std::memory_order_release);
    process->completion_readiness.notify_readiness();
    notify_parent_of_child_state_change(process);
    process->wait_queue.do_wake_up();
    process->wait_queue.notify_subscribers();
    release_process_internal(process);
}

void reap_exited_process_threads(process_t *process)
{
    if (process == nullptr || process->thread_list == nullptr)
        return;

    for (;;)
    {
        thread_t *zombie = nullptr;
        {
            uctx::RawSpinLockUninterruptibleContext guard(process->thread_list_lock);
            auto &threads = *(thread_list_t *)process->thread_list;
            for (auto *candidate : threads)
            {
                if (candidate->state == thread_state::destroy && candidate->schedule_data == nullptr &&
                    candidate->exit_lifecycle.can_reap() &&
                    candidate->wait_counter.load(std::memory_order_acquire) == 0)
                {
                    if (claim_thread_deletion_locked(process, candidate))
                    {
                        zombie = candidate;
                        break;
                    }
                }
            }
        }
        if (zombie == nullptr)
            break;
        delete_thread_claimed(zombie);
    }

    complete_process_exit_if_threads_gone(process);
}

void request_process_thread_exit(process_t *process)
{
    if (process == nullptr || process->thread_list == nullptr)
        return;

    {
        uctx::RawSpinLockUninterruptibleContext guard(process->thread_list_lock);
        auto &threads = *(thread_list_t *)process->thread_list;
        for (auto *candidate : threads)
        {
            const auto attributes = candidate->attributes.load(std::memory_order_acquire);
            const bool blocked =
                candidate->state == thread_state::stop ||
                (candidate->state == thread_state::running && (attributes & thread_attributes::block_to_stop));
            if (blocked && !candidate->exit_lifecycle.started())
                candidate->attributes |= thread_attributes::exit_wakeup_pending;
        }
    }

    for (;;)
    {
        thread_t *wake = nullptr;
        bool found_pending = false;
        {
            uctx::RawSpinLockUninterruptibleContext guard(process->thread_list_lock);
            auto &threads = *(thread_list_t *)process->thread_list;
            for (auto *candidate : threads)
            {
                const auto attributes = candidate->attributes.load(std::memory_order_acquire);
                if (!(attributes & thread_attributes::exit_wakeup_pending))
                    continue;

                found_pending = true;
                const auto previous =
                    candidate->attributes.fetch_and(~thread_attributes::exit_wakeup_pending, std::memory_order_acq_rel);
                const bool blocked =
                    candidate->state == thread_state::stop ||
                    (candidate->state == thread_state::running && (previous & thread_attributes::block_to_stop));
                if (blocked && !candidate->exit_lifecycle.started())
                {
                    candidate->attributes.fetch_and(~thread_attributes::job_control_stopped, std::memory_order_acq_rel);
                    candidate->wait_queue_wake_refs.fetch_add(1, std::memory_order_relaxed);
                    wake = candidate;
                }
                break;
            }
        }

        if (!found_pending)
            break;
        if (wake != nullptr)
            scheduler::update_state_async(wake, thread_state::ready, &wake->wait_queue_wake_refs);
    }
}

void exit_process_thread(process_t *process)
{
    if (process == nullptr)
        return;
    retain_process_internal(process);
    reap_exited_process_threads(process);
    release_process_internal(process);
}
} // namespace

void exit_process(process_t *process, i64 ret, flag_t flags, signal_num_t exit_signal)
{
    if (process == nullptr)
        return;
    const auto previous = process->attributes.fetch_or(process_attributes::exiting, std::memory_order_acq_rel);
    if (previous & (process_attributes::exiting | process_attributes::no_thread))
        return;

    // Revoke firmware and fixed-hardware state before further task cleanup.
    // An SCI owner that exits is sticky-degraded; a restarted platformd must
    // not silently inherit the old interpreter's event state.
    arch::ACPI::on_process_exit(process->pid);

    // TODO: write core_dump from flags
    if (ret != 0)
    {
        KLOG_DEBUG("process {} exit with code {}", process->pid, ret);
    }
    process->ret_val = ret;
    process->exit_signal = exit_signal;
    cleanup_process_job_control(process);
    request_process_thread_exit(process);
    exit_process_thread(process);
}

NoReturn void do_exit(i64 ret)
{
    process_t *process = current_process();
    exit_process(process, ret, 0);
    do_exit_thread(ret);
}

process_t *init_process = nullptr;
process_t *get_init_process() { return init_process; }

void set_init_process(process_t *proc) { init_process = proc; }

void start_task_idle()
{
    disable_preempt();
    {
        uctx::UninterruptibleContext icu;
        scheduler::init();
        static_cast<mm_info_t *>(current_process()->mm_info)->load();
        scheduler::init_cpu();
    }
    enable_preempt();
    task::builtin::idle::main(0);
}

namespace
{
struct child_wait_context
{
    process_t *parent;
    u64 generation;
};

bool child_wait_generation_changed(const child_wait_context *context)
{
    return context == nullptr || context->parent == nullptr ||
           context->parent->child_wait_generation.load() != context->generation;
}

struct child_selection
{
    process_t *process = nullptr;
    process_t *stopped_process = nullptr;
    bool has_child = false;
};

bool matches_wait_pid(const process_t *parent, const process_t *child, i64 requested_pid)
{
    if (requested_pid == -1)
        return true;
    if (requested_pid > 0)
        return child->pid == static_cast<process_id>(requested_pid);
    if (requested_pid == 0)
        return child->process_group_id == parent->process_group_id;
    if (requested_pid == std::numeric_limits<i64>::min())
        return false;
    return child->process_group_id == static_cast<group_id>(-requested_pid);
}

child_selection select_child(process_t *parent, i64 requested_pid, bool want_stop)
{
    child_selection selection;
    uctx::RawSpinLockUninterruptibleContext icu(process_list_lock);
    for (auto item : *global_process_map)
    {
        auto *child = item.value;
        if (child == nullptr || child->parent_pid != parent->pid ||
            (child->attributes.load() & process_attributes::destroy) || !matches_wait_pid(parent, child, requested_pid))
            continue;

        selection.has_child = true;
        if ((child->attributes.load() & process_attributes::no_thread) && !child->wait_claimed.load() &&
            selection.process == nullptr)
            selection.process = child;
        if (want_stop && (child->attributes.load() & process_attributes::job_control_stopped) != 0 &&
            !child->wait_stop_reported.load() && !child->wait_claimed.load() && selection.stopped_process == nullptr)
            selection.stopped_process = child;
    }
    return selection;
}

process_t *reserve_child(process_t *parent, i64 requested_pid, bool exited_only, bool stopped_only = false)
{
    uctx::RawSpinLockUninterruptibleContext icu(process_list_lock);
    for (auto item : *global_process_map)
    {
        auto *child = item.value;
        if (child == nullptr || child->parent_pid != parent->pid ||
            (child->attributes.load() & process_attributes::destroy) ||
            !matches_wait_pid(parent, child, requested_pid) || child->wait_claimed.load() ||
            (exited_only && !(child->attributes.load() & process_attributes::no_thread)) ||
            (stopped_only && ((child->attributes.load() & process_attributes::job_control_stopped) == 0 ||
                              child->wait_stop_reported.load())))
            continue;
        child->wait_claimed.store(true);
        child->wait_counter++;
        return child;
    }
    return nullptr;
}

bool make_waited_process_capability(process_t *process, khandle *output)
{
    if (output == nullptr)
        return true;
    auto capability = handle_t<process_object>::make(process);
    if (!capability)
        return false;
    *output = capability.as<kobject>();
    return true;
}

bool report_stopped_child(process_t *process, i64 &ret, process_id &waited_pid)
{
    if (process == nullptr || (process->attributes.load() & process_attributes::job_control_stopped) == 0 ||
        process->wait_stop_reported.load())
        return false;

    bool expected = false;
    if (!process->wait_stop_reported.compare_exchange_strong(expected, true))
        return false;
    process->wait_claimed.store(false);
    --process->wait_counter;
    ret = (process->last_stop_signal << 8) | 0x7f;
    waited_pid = process->pid;
    return true;
}

void notify_parent_of_child_state_change(process_t *process)
{
    process_t *parent = nullptr;
    {
        uctx::RawSpinLockUninterruptibleContext icu(process_list_lock);
        if (global_process_map != nullptr)
            parent = global_process_map->get(process->parent_pid).value_or(nullptr);
        if (parent != nullptr)
            parent->child_wait_generation.fetch_add(1);
    }
    if (parent != nullptr)
    {
        parent->child_wait_queue.do_wake_up();
        parent->child_wait_queue.notify_subscribers();
    }
}

u64 reap_waited_child(process_t *process, i64 &ret, process_id &waited_pid, statistics_t &statistics)
{
    ret = process->exit_signal == 0 ? static_cast<i64>(na_process_wait_status_exit(static_cast<i64>(process->ret_val)))
                                    : static_cast<i64>(process->exit_signal & 0x7f);
    waited_pid = process->pid;
    statistics = process->statistics;
    if (process->mm_info != nullptr)
    {
        const auto vm_status = reinterpret_cast<mm_info_t *>(process->mm_info)->status();
        statistics.page_faults = vm_status.page_faults;
        statistics.peak_rss_pages = vm_status.peak_rss_pages;
        statistics.user_stack_pages = vm_status.user_stack_pages;
        statistics.text_pages = vm_status.text_pages;
        statistics.resident_pages = vm_status.rss_pages;
    }
    statistics.signals_delivered = process->signals_delivered.load(std::memory_order_relaxed);
    release_managed_slot(process, true);
    if (--process->wait_counter == 0)
    {
        notify_parent_of_child_state_change(process);
        delete_process(process);
    }
    return 0;
}

wait_result wait_for_process_state(wait_queue_t &queue, freelibcxx::function_ref<bool()> condition,
                                   freelibcxx::function_ref<bool()> interrupted,
                                   freelibcxx::function_ref<void(wait_queue_t *)> register_wait_queue,
                                   freelibcxx::function_ref<void()> exit_cleanup = nullptr)
{
    if (register_wait_queue)
        register_wait_queue(&queue);
    const auto result =
        queue.do_wait_result(condition, nullptr, nullptr, nullptr, false, interrupted, block_reason::notification);
    if (register_wait_queue)
        register_wait_queue(nullptr);
    if (result == wait_result::process_exit)
    {
        if (exit_cleanup)
            exit_cleanup();
        do_exit_thread(0);
    }
    return result;
}

} // namespace

i64 wait_process_handle(process_t *parent, process_t *target, flag_t flags, i64 &ret, process_id &waited_pid,
                        statistics_t &statistics)
{
    return wait_process_handle(parent, target, flags, ret, waited_pid, statistics, nullptr, nullptr);
}

i64 wait_process_handle(process_t *parent, process_t *target, flag_t flags, i64 &ret, process_id &waited_pid,
                        statistics_t &statistics, freelibcxx::function_ref<bool()> interrupt,
                        freelibcxx::function_ref<void(wait_queue_t *)> register_wait_queue)
{
    statistics = {};
    if (parent == nullptr || target == nullptr || target->parent_pid != parent->pid || target->reaped())
        return ECHILD;

    uctx::UninterruptibleContext icu;
    const bool want_stop = (flags & NA_PROCESS_WAIT_FLAG_UNTRACED) != 0;
    const auto interrupted = [&]() { return interrupt != nullptr && interrupt(); };
    if (interrupted())
        return EINTR;
    auto stopped_unreported = [&]() {
        return want_stop && (target->attributes.load() & process_attributes::job_control_stopped) != 0 &&
               !target->wait_stop_reported.load();
    };
    if (target->attributes.load() & process_attributes::no_thread)
    {
        auto *reserved = reserve_child(parent, target->pid, true);
        return reserved == target ? static_cast<i64>(reap_waited_child(reserved, ret, waited_pid, statistics)) : ECHILD;
    }
    if (stopped_unreported())
    {
        bool expected = false;
        if (target->wait_stop_reported.compare_exchange_strong(expected, true))
        {
            ret = (target->last_stop_signal << 8) | 0x7f;
            waited_pid = target->pid;
            return 0;
        }
    }
    if (flags & NA_PROCESS_WAIT_FLAG_NOHANG) // WNOHANG
    {
        waited_pid = 0;
        return 0;
    }

    auto *reserved = reserve_child(parent, target->pid, false);
    if (reserved == nullptr)
        return ECHILD;
    auto release_reservation = [&] {
        reserved->wait_claimed.store(false);
        reserved->wait_counter.fetch_sub(1, std::memory_order_acq_rel);
    };
    const auto result = wait_for_process_state(
        reserved->wait_queue,
        [reserved, stopped_unreported] {
            return (reserved->attributes.load() & process_attributes::no_thread) != 0 || stopped_unreported();
        },
        interrupted, register_wait_queue, release_reservation);
    if (result == wait_result::interrupted || interrupted())
    {
        release_reservation();
        return EINTR;
    }
    if (reserved->attributes.load() & process_attributes::no_thread)
        return static_cast<i64>(reap_waited_child(reserved, ret, waited_pid, statistics));
    if (stopped_unreported())
    {
        bool expected = false;
        if (reserved->wait_stop_reported.compare_exchange_strong(expected, true))
        {
            reserved->wait_claimed.store(false);
            if (--reserved->wait_counter == 0)
            {
                // No exit reap is pending; keep the process object alive.
            }
            ret = (reserved->last_stop_signal << 8) | 0x7f;
            waited_pid = reserved->pid;
            return 0;
        }
    }
    return static_cast<i64>(reap_waited_child(reserved, ret, waited_pid, statistics));
}

bool process_has_business_thread_locked(const process_t &process, thread_id tid)
{
    auto *tlist = static_cast<thread_list_t *>(process.thread_list);
    if (tlist == nullptr)
        return false;
    for (auto *thd : *tlist)
    {
        if (thd != nullptr && thd->tid == tid && !thd->managed_lease && thd->state != thread_state::destroy)
            return true;
    }
    return false;
}

thread_id create_managed_thread(process_t *target, handle_t<image_lease> lease, handle_t<managed_thread_state> state,
                                void *entry, void *stack_top, void *tcb, u64 start_arg)
{
    if (target == nullptr || !lease || !state || entry == nullptr || stack_top == nullptr || tcb == nullptr)
        return 0;
    thread_t *thd = new_thread(target);
    if (thd == nullptr)
        return 0;
    thd->attributes |= thread_attributes::detached;
    thd->managed_lease = std::move(lease);
    thd->managed_state = std::move(state);
    thd->user_stack_top = stack_top;
    thd->user_stack_bottom = nullptr;
    transition_thread_state(thd, thread_state::ready);

    auto *info = memory::New<thread_start_info_t>(memory::KernelAllocatorV);
    if (info == nullptr)
    {
        transition_thread_state(thd, thread_state::destroy);
        if (!thd->exit_lifecycle.discard_unstarted())
            KLOG_PANIC("invalid unpublished managed thread discard");
        retain_process_internal(target);
        delete_thread(thd);
        release_process_internal(target);
        return 0;
    }
    info->args = reinterpret_cast<void *>(start_arg);
    info->userland_entry = entry;
    info->userland_stack_offset = sizeof(void *);
    info->tcb = tcb;
    arch::task::create_thread(thd, reinterpret_cast<void *>(enter_userland_start), reinterpret_cast<u64>(info), 0, 0,
                              0);
    if (target->debug_session)
        target->debug_session->excluded_tid.store(thd->tid, std::memory_order_release);
    const auto tid = thd->tid;
    thd->managed_state->tid.store(tid, std::memory_order_release);
    thd->managed_state->state.store(managed_thread_status::running, std::memory_order_release);
    scheduler::add(thd, scheduler::scheduler_class::cfs);
    return tid;
}

handle_t<process_object> pin_observation_process(u64 instance, const process_t *grantor)
{
    if (instance == 0 || instance > max_process_id || global_process_map == nullptr)
        return {};
    process_t *target = nullptr;
    {
        uctx::RawSpinLockUninterruptibleContext guard(process_list_lock);
        target = global_process_map->get(static_cast<process_id>(instance)).value_or(nullptr);
        if (!target || target->reaped() || !(target->attributes.load() & process_attributes::userspace))
            return {};
        // A launcher can bind its own deferred child before Process.start.
        // No unstarted third-party process may be pinned or claimed.
        const auto start = target->start_state.load();
        if (start != process_start_state::started &&
            !(start == process_start_state::unstarted && grantor && target->parent_pid == grantor->pid))
            return {};
        retain_process_internal(target);
    }
    auto pin = handle_t<process_object>::make(target);
    release_process_internal(target);
    return pin;
}

i64 open_process_handle(process_t *caller, i64 requested_pid, khandle &object)
{
    object.reset();
    if (caller == nullptr || global_process_map == nullptr || requested_pid < 0 ||
        static_cast<u64>(requested_pid) > max_process_id)
        return ECHILD;

    uctx::RawSpinLockUninterruptibleContext icu(process_list_lock);
    auto *target =
        requested_pid == 0 ? caller : global_process_map->get(static_cast<process_id>(requested_pid)).value_or(nullptr);
    if (target == nullptr || target->reaped() || (target != caller && target->parent_pid != caller->pid))
        return ECHILD;
    object = handle_t<process_object>::make(target);
    return object ? 0 : EFAILED;
}

i64 wait_process_children(process_t *parent, i64 requested_pid, flag_t flags, i64 &ret, process_id &waited_pid,
                          statistics_t &statistics, khandle *waited_process)
{
    return wait_process_children(parent, requested_pid, flags, ret, waited_pid, statistics, nullptr, nullptr,
                                 waited_process);
}

i64 wait_process_children(process_t *parent, i64 requested_pid, flag_t flags, i64 &ret, process_id &waited_pid,
                          statistics_t &statistics, freelibcxx::function_ref<bool()> interrupt,
                          freelibcxx::function_ref<void(wait_queue_t *)> register_wait_queue, khandle *waited_process)
{
    statistics = {};
    if (parent == nullptr || global_process_map == nullptr)
        return ECHILD;

    uctx::UninterruptibleContext icu;

    const bool wait_any = requested_pid <= 0;
    const bool want_stop = (flags & NA_PROCESS_WAIT_FLAG_UNTRACED) != 0;
    const auto interrupted = [&]() { return interrupt != nullptr && interrupt(); };
    for (;;)
    {
        if (interrupted())
            return EINTR;
        child_wait_context context{parent, parent->child_wait_generation.load()};
        auto selection = select_child(parent, requested_pid, want_stop);
        if (selection.process != nullptr)
        {
            auto target = reserve_child(parent, requested_pid, true);
            if (target != nullptr)
            {
                if (!make_waited_process_capability(target, waited_process))
                {
                    target->wait_claimed.store(false);
                    target->wait_counter.fetch_sub(1, std::memory_order_acq_rel);
                    return ENOMEM;
                }
                return reap_waited_child(target, ret, waited_pid, statistics);
            }
            continue;
        }
        if (selection.stopped_process != nullptr)
        {
            auto target = reserve_child(parent, requested_pid, false, true);
            if (target != nullptr)
            {
                if (!make_waited_process_capability(target, waited_process))
                {
                    target->wait_claimed.store(false);
                    target->wait_counter.fetch_sub(1, std::memory_order_acq_rel);
                    return ENOMEM;
                }
                if (report_stopped_child(target, ret, waited_pid))
                    return 0;
                if (waited_process != nullptr)
                    waited_process->reset();
                target->wait_claimed.store(false);
                --target->wait_counter;
            }
            continue;
        }
        if (!selection.has_child)
            return ECHILD;
        if (flags & NA_PROCESS_WAIT_FLAG_NOHANG) // WNOHANG
        {
            waited_pid = 0;
            return 0;
        }

        if (wait_any)
        {
            const auto result = wait_for_process_state(
                parent->child_wait_queue, [&context] { return child_wait_generation_changed(&context); }, interrupted,
                register_wait_queue);
            if (result == wait_result::interrupted || interrupted())
                return EINTR;
        }
        else
        {
            auto target = reserve_child(parent, requested_pid, false);
            if (target == nullptr)
                return ECHILD;
            auto release_reservation = [&] {
                target->wait_claimed.store(false);
                target->wait_counter.fetch_sub(1, std::memory_order_acq_rel);
            };
            const auto result = wait_for_process_state(
                target->wait_queue,
                [target, want_stop] {
                    return (target->attributes.load() & process_attributes::no_thread) != 0 ||
                           (want_stop && (target->attributes.load() & process_attributes::job_control_stopped) != 0 &&
                            !target->wait_stop_reported.load());
                },
                interrupted, register_wait_queue, release_reservation);
            if (result == wait_result::interrupted || interrupted())
            {
                release_reservation();
                return EINTR;
            }
            if (target->attributes.load() & process_attributes::no_thread)
            {
                if (!make_waited_process_capability(target, waited_process))
                {
                    target->wait_claimed.store(false);
                    target->wait_counter.fetch_sub(1, std::memory_order_acq_rel);
                    return ENOMEM;
                }
                return reap_waited_child(target, ret, waited_pid, statistics);
            }
            if (!make_waited_process_capability(target, waited_process))
            {
                target->wait_claimed.store(false);
                target->wait_counter.fetch_sub(1, std::memory_order_acq_rel);
                return ENOMEM;
            }
            if (report_stopped_child(target, ret, waited_pid))
                return 0;
            if (waited_process != nullptr)
                waited_process->reset();
            target->wait_claimed.store(false);
            --target->wait_counter;
        }
    }
}

void exit_thread(thread_t *thd, i64 ret)
{
    KLOG_DEBUG("exit thread {} pid {} code {}", thd->tid, thd->process->pid, ret);
    uctx::UninterruptibleContext interrupts;
    if (!claim_thread_exit(thd))
        return;
    struct data_t
    {
        thread_t *thd;
        i64 ret;
    };
    data_t *data = memory::New<data_t>(memory::KernelAllocatorV);
    if (data == nullptr)
    {
        if (!thd->exit_lifecycle.cancel_exit())
            KLOG_PANIC("invalid thread exit rollback");
        KLOG_WARN("unable to allocate thread-exit cleanup for pid {} tid {}", thd->process->pid, thd->tid);
        return;
    }
    data->thd = thd;
    data->ret = ret;
    scheduler::remove(
        thd,
        [](u64 data) {
            auto *dt = reinterpret_cast<data_t *>(data);
            auto *process = dt->thd->process;
#if defined(NAOS_KASAN_SHADOW)
            memory::kasan::release_thread_fake_stack(dt->thd->kernel_stack_top);
#endif
            retain_process_internal(process);
            if (!(dt->thd->attributes & thread_attributes::main) && process->mm_info != memory::kernel_vm_info &&
                dt->thd->user_stack_bottom != nullptr && dt->thd->user_stack_top != nullptr &&
                dt->thd->user_stack_top > dt->thd->user_stack_bottom)
            {
                auto *mm_info = reinterpret_cast<mm_info_t *>(process->mm_info);
                (void)mm_info->unmap(reinterpret_cast<u64>(dt->thd->user_stack_bottom),
                                     reinterpret_cast<u64>(dt->thd->user_stack_top) -
                                         reinterpret_cast<u64>(dt->thd->user_stack_bottom));
            }
            dt->thd->user_stack_top = (void *)dt->ret;
            transition_thread_state(dt->thd, thread_state::destroy);
            if (dt->thd->managed_state)
                dt->thd->managed_state->notify_exit(dt->ret);
            const bool process_exiting =
                (process->attributes.load(std::memory_order_acquire) & process_attributes::exiting) != 0;
            const bool detached = (dt->thd->attributes & thread_attributes::detached) != 0;
            if (process_exiting || !detached)
                dt->thd->wait_queue.do_wake_up();

            bool deletion_claimed = false;
            {
                uctx::RawSpinLockUninterruptibleContext guard(process->thread_list_lock);
                if (!dt->thd->exit_lifecycle.complete_exit())
                    KLOG_PANIC("invalid thread exit completion");
                const auto waiters = dt->thd->wait_counter.load(std::memory_order_acquire);
                const bool should_delete =
                    detached || (process_exiting && waiters == 0) ||
                    (!process_exiting && dt->thd->join_requested.load(std::memory_order_acquire) && waiters == 0);
                if (should_delete)
                    deletion_claimed = claim_thread_deletion_locked(process, dt->thd);
            }

            if (deletion_claimed)
                delete_thread_claimed(dt->thd);
            memory::Delete<>(memory::KernelAllocatorV, dt);
            if (process->attributes.load(std::memory_order_acquire) & process_attributes::exiting)
                exit_process_thread(process);
            release_process_internal(process);
        },
        reinterpret_cast<u64>(data));
}

NoReturn void do_exit_thread(i64 ret)
{
    // Exit can be requested from userland_return or a wait path whose caller
    // disabled interrupts. The thread will never resume, so restore delivery
    // before scheduling it away and running post-switch cleanup.
    arch::idt::enable();
    auto thd = current();
    for (;;)
    {
        if (thd != nullptr && !thd->exit_lifecycle.started())
            exit_thread(thd, ret);
        scheduler::schedule();
        cpu_pause();
    }
}

u64 detach_thread(thread_t *thd)
{
    if (thd == nullptr)
        return 1;
    if (thd == current())
        return 3;

    uctx::RawSpinLockUninterruptibleContext guard(thd->process->thread_list_lock);
    if (thd->exit_lifecycle.is_reaping())
        return 1;
    if (thd->attributes & thread_attributes::detached)
        return 2;
    if (thd->attributes & thread_attributes::main)
        return 4;

    thd->attributes |= thread_attributes::detached;
    return 0;
}

namespace
{
void release_thread_join_wait(thread_t *thread);
}

u64 join_thread(thread_t *thd, i64 &ret)
{
    if (thd == nullptr)
        return 1;
    if (thd == current())
        return 3;

    auto *process = thd->process;
    {
        uctx::RawSpinLockUninterruptibleContext guard(process->thread_list_lock);
        if (thd->exit_lifecycle.is_reaping())
            return 1;
        if (thd->attributes & thread_attributes::detached)
            return 2;
        if (thd->attributes & thread_attributes::main)
            return 4;
        thd->join_requested.store(true, std::memory_order_release);
        thd->wait_counter.fetch_add(1, std::memory_order_acq_rel);
    }

    uctx::UninterruptibleContext icu;
    const auto wait_result =
        thd->wait_queue.do_wait_result([thd] { return thd->state == thread_state::destroy; }, nullptr, nullptr, nullptr,
                                       false, nullptr, block_reason::notification);
    if (wait_result == task::wait_result::process_exit)
    {
        release_thread_join_wait(thd);
        do_exit_thread(0);
    }
    if (wait_result == task::wait_result::interrupted)
    {
        release_thread_join_wait(thd);
        return 1;
    }

    ret = (i64)thd->user_stack_top;
    release_thread_join_wait(thd);
    return 0;
}

namespace
{
void release_thread_join_wait(thread_t *thread)
{
    if (thread == nullptr)
        return;

    auto *process = thread->process;
    retain_process_internal(process);
    bool deletion_claimed = false;
    {
        uctx::RawSpinLockUninterruptibleContext guard(process->thread_list_lock);
        auto waiters = thread->wait_counter.load(std::memory_order_acquire);
        while (waiters != 0 &&
               !thread->wait_counter.compare_exchange_weak(waiters, waiters - 1, std::memory_order_acq_rel))
        {
        }
        if (waiters == 1 && thread->state == thread_state::destroy && thread->exit_lifecycle.can_reap())
            deletion_claimed = claim_thread_deletion_locked(process, thread);
    }

    if (deletion_claimed)
        delete_thread_claimed(thread);
    if (process->attributes.load(std::memory_order_acquire) & process_attributes::exiting)
        exit_process_thread(process);
    release_process_internal(process);
}
} // namespace

thread_t *find_kernel_stack_thread(void *stack_ptr)
{
    u64 s = reinterpret_cast<u64>(stack_ptr);
    uctx::RawSpinLockUninterruptibleContext icu(process_list_lock);
    for (auto p : *global_process_map)
    {
        auto process = p.value;
        uctx::RawSpinLockUninterruptibleContext icu(process->thread_list_lock);
        auto &list = *(thread_list_t *)process->thread_list;
        for (auto thd : list)
        {
            if (reinterpret_cast<u64>(thd->kernel_stack_top) > s &&
                reinterpret_cast<u64>(thd->kernel_stack_top) - memory::kernel_stack_size < s)
            {
                return thd;
            }
        }
    }
    return nullptr;
}

void stop_thread(thread_t *thread, flag_t flags)
{
    (void)flags;
    if (thread == nullptr || thread->state == thread_state::destroy)
        return;
    thread->attributes |= thread_attributes::job_control_stopped;
    if (thread->state == thread_state::ready || thread->state == thread_state::running)
        scheduler::update_state(thread, thread_state::stop);
}

void continue_thread(thread_t *thread, flag_t flags)
{
    (void)flags;
    if (thread == nullptr || thread->state == thread_state::destroy)
        return;
    thread->attributes &= ~(thread_attributes::job_control_stopped);
    if (thread->state == thread_state::stop || thread->state == thread_state::running)
        scheduler::update_state(thread, thread_state::ready);
}

void stop_process(process_t *process, flag_t flags)
{
    (void)flags;
    if (process == nullptr || (process->attributes.load() & process_attributes::no_thread))
        return;

    const auto previous = process->attributes.fetch_or(process_attributes::job_control_stopped);
    {
        uctx::RawSpinLockUninterruptibleContext icu(process->thread_list_lock);
        auto &list = *(thread_list_t *)process->thread_list;
        for (auto *thread : list)
            stop_thread(thread, 0);
    }
    process->wait_queue.do_wake_up();
    process->wait_queue.notify_subscribers();
    if ((previous & process_attributes::job_control_stopped) == 0)
    {
        notify_parent_of_child_state_change(process);
    }
}

void continue_process(process_t *process, flag_t flags)
{
    (void)flags;
    if (process == nullptr)
        return;

    process->attributes &= ~(process_attributes::job_control_stopped);
    uctx::RawSpinLockUninterruptibleContext icu(process->thread_list_lock);
    auto &list = *(thread_list_t *)process->thread_list;
    for (auto *thread : list)
        continue_thread(thread, 0);
}

void notify_signal_waiters(process_t *process, signal_num_t signal_number)
{
    if (process == nullptr || signal_number == 0 || signal_number >= max_signal_count)
        return;
    const u64 bit = 1ULL << signal_number;
    uctx::RawSpinLockUninterruptibleContext guard(process->thread_list_lock);
    auto &threads = *(thread_list_t *)process->thread_list;
    for (auto *thread : threads)
    {
        if (thread->state == thread_state::destroy || thread->exit_lifecycle.started() ||
            (thread->signal_block_mask.load(std::memory_order_acquire) & bit) != 0)
            continue;
        thread->signal_wakeup_sequence.fetch_add(1, std::memory_order_release);
        auto *queue = thread->do_wait_queue_now.load(std::memory_order_acquire);
        if (queue != nullptr)
            queue->interrupt(thread);
    }
}

namespace
{
bool process_is_live(const process_t *process)
{
    return process != nullptr && !(process->attributes.load() & process_attributes::no_thread);
}

bool process_group_exists_unlocked(::session_id session_id, group_id process_group, const process_t *exclude = nullptr)
{
    auto *group = find_process_group_unlocked(process_group);
    if (group == nullptr || group->session != session_id)
        return false;
    if (exclude == nullptr)
        return group->members.size() != 0;
    if (!group->members.has(exclude->pid))
        return group->members.size() != 0;
    return group->members.size() > 1;
}

process_t *find_session_leader_unlocked(::session_id session_id)
{
    auto *session = find_session_unlocked(session_id);
    auto leader = session == nullptr ? nullptr : session->members.get(session_id).value_or(nullptr);
    if (process_is_live(leader) && leader->pid == leader->session_id)
        return leader;
    return nullptr;
}

void detach_session_terminal_unlocked(::session_id session_id, dev::tty::terminal_identity *terminal)
{
    auto *session = find_session_unlocked(session_id);
    if (session == nullptr)
        return;

    if (session->controlling_terminal == terminal)
    {
        session->controlling_terminal_ref.reset();
        session->controlling_terminal = nullptr;
        session->foreground_process_group = 0;
        terminal->set_foreground_process_group(0);
        terminal->set_session_id(0);

        for (auto item : session->members)
        {
            auto *process = item.value;
            process->controlling_terminal_ref.reset();
            process->controlling_terminal = nullptr;
            process->foreground_process_group = 0;
        }
    }
}

void cleanup_process_job_control(process_t *process)
{
    if (process == nullptr)
        return;

    auto old_attributes = process->attributes.fetch_or(process_attributes::job_control_cleanup_done);
    if (old_attributes & process_attributes::job_control_cleanup_done)
        return;

    uctx::RawSpinLockUninterruptibleContext icu(process_list_lock);

    auto *session = find_session_unlocked(process->session_id);
    auto *terminal = session == nullptr ? nullptr : session->controlling_terminal;
    if (terminal != nullptr && process->pid == process->session_id)
    {
        detach_session_terminal_unlocked(process->session_id, terminal);
    }
    else if (terminal != nullptr)
    {
        process->controlling_terminal_ref.reset();
        process->controlling_terminal = nullptr;
    }

    if (session != nullptr && session->foreground_process_group == process->process_group_id &&
        !process_group_exists_unlocked(process->session_id, process->process_group_id, process))
    {
        session->foreground_process_group = 0;
        auto *leader = find_session_leader_unlocked(process->session_id);
        if (leader != nullptr)
            leader->foreground_process_group = 0;
        if (session->controlling_terminal != nullptr)
            session->controlling_terminal->set_foreground_process_group(0);
    }

    unregister_process_job_control_unlocked(process);
}
} // namespace

int setpgid(process_t *caller, process_id pid, group_id pgid)
{
    if (caller == nullptr || global_process_map == nullptr)
        return EPARAM;

    uctx::RawSpinLockUninterruptibleContext icu(process_list_lock);

    auto *target = pid == 0 ? caller : global_process_map->get(pid).value_or(nullptr);
    if (!process_is_live(target))
        return ENOEXIST;
    if (target != caller && target->parent_pid != caller->pid)
        return EPERMISSION;
    if (target->session_id != caller->session_id)
        return EPERMISSION;
    if (target->pid == target->session_id)
        return EPERMISSION;

    if (pgid == 0)
        pgid = target->pid;

    if (!process_group_exists_unlocked(target->session_id, pgid) && pgid != target->pid)
        return ENOEXIST;

    move_process_group_unlocked(target, pgid);
    auto *session = find_session_unlocked(target->session_id);
    if (session != nullptr)
    {
        auto *leader = find_session_leader_unlocked(target->session_id);
        if (leader != nullptr)
            leader->foreground_process_group = session->foreground_process_group;
    }

    return OK;
}

bool get_job_control_info(const process_t *process, job_control_info &info)
{
    if (process == nullptr || global_process_map == nullptr)
        return false;

    uctx::RawSpinLockUninterruptibleContext icu(process_list_lock);
    info.session = process->session_id;
    info.process_group = process->process_group_id;
    info.foreground_process_group = process->session == nullptr ? 0 : process->session->foreground_process_group;
    info.has_controlling_tty = process->session != nullptr && process->session->controlling_terminal != nullptr;
    return true;
}

bool get_controlling_terminal_locator(const process_t *process, na_terminal_locator_t &locator)
{
    locator = {};
    if (process == nullptr || global_process_map == nullptr)
        return false;

    uctx::RawSpinLockUninterruptibleContext icu(process_list_lock);
    auto *session = find_session_unlocked(process->session_id);
    auto *terminal = session == nullptr ? nullptr : session->controlling_terminal;
    if (terminal == nullptr || !terminal->live())
        return false;
    locator.terminal_id = terminal->id();
    locator.generation = terminal->generation();
    for (u64 i = 0; i < sizeof(locator.token); i++)
        locator.token[i] = terminal->token()[i];
    return true;
}

i64 setsid(process_t *process)
{
    if (process == nullptr || global_process_map == nullptr)
        return EPARAM;

    uctx::RawSpinLockUninterruptibleContext icu(process_list_lock);
    if (!process_is_live(process))
        return ENOEXIST;
    if (process->process_group_id == process->pid)
        return EPERMISSION;

    process->controlling_terminal_ref.reset();
    process->controlling_terminal = nullptr;
    process->foreground_process_group = 0;
    move_process_session_unlocked(process, process->pid, process->pid);
    return process->session_id;
}

int attach_controlling_terminal(process_t *process, handle_t<dev::tty::terminal_identity> terminal_ref, bool force)
{
    auto *terminal = terminal_ref.operator&();
    if (process == nullptr || terminal == nullptr || global_process_map == nullptr)
        return EPARAM;

    uctx::RawSpinLockUninterruptibleContext icu(process_list_lock);
    if (!process_is_live(process))
        return ENOEXIST;
    if (process->pid != process->session_id)
        return EPERMISSION;
    auto *session = find_session_unlocked(process->session_id);
    if (session == nullptr)
        return ENOEXIST;
    if (session->controlling_terminal != nullptr && session->controlling_terminal != terminal && !force)
        return ERESOURCE_NOT_NULL;

    ::session_id foreign_session = terminal->session_id();
    auto *foreign = find_session_unlocked(foreign_session);
    if (foreign == nullptr || foreign->controlling_terminal != terminal || foreign_session == process->session_id)
        foreign_session = 0;

    if (foreign_session != 0 && !force)
        return EPERMISSION;
    if (foreign_session != 0)
        detach_session_terminal_unlocked(foreign_session, terminal);

    if (session->controlling_terminal != nullptr && session->controlling_terminal != terminal)
        detach_session_terminal_unlocked(process->session_id, session->controlling_terminal);

    session->controlling_terminal_ref = terminal_ref;
    session->controlling_terminal = terminal;
    session->foreground_process_group = process->process_group_id;
    for (auto item : session->members)
    {
        auto *member = item.value;
        member->controlling_terminal_ref = session->controlling_terminal_ref;
        member->controlling_terminal = session->controlling_terminal;
        member->foreground_process_group = session->foreground_process_group;
    }
    terminal->set_session_id(process->session_id);
    terminal->set_foreground_process_group(process->process_group_id);
    return OK;
}

void detach_controlling_terminal(process_t *process)
{
    if (process == nullptr || global_process_map == nullptr)
        return;

    uctx::RawSpinLockUninterruptibleContext icu(process_list_lock);
    auto *session = find_session_unlocked(process->session_id);
    auto *terminal = session == nullptr ? nullptr : session->controlling_terminal;
    if (terminal == nullptr)
        return;

    if (process->pid == process->session_id)
        detach_session_terminal_unlocked(process->session_id, terminal);
    else
    {
        process->controlling_terminal_ref.reset();
        process->controlling_terminal = nullptr;
    }
}

void detach_session_terminal(dev::tty::terminal_identity *terminal)
{
    if (terminal == nullptr || global_process_map == nullptr)
        return;

    uctx::RawSpinLockUninterruptibleContext icu(process_list_lock);
    const auto session_id = terminal->session_id();
    if (session_id != 0)
        detach_session_terminal_unlocked(session_id, terminal);
}

i64 get_foreground_process_group(dev::tty::terminal_identity *terminal)
{
    if (terminal == nullptr || global_process_map == nullptr)
        return EPARAM;

    uctx::RawSpinLockUninterruptibleContext icu(process_list_lock);
    auto *session = find_session_unlocked(terminal->session_id());
    if (session != nullptr && session->controlling_terminal == terminal)
        return session->foreground_process_group;
    return ENOEXIST;
}

int set_foreground_process_group(process_t *process, dev::tty::terminal_identity *terminal, group_id pgid)
{
    if (process == nullptr || terminal == nullptr || pgid == 0 || global_process_map == nullptr)
        return EPARAM;

    const auto job_control = check_terminal_job_control(process, terminal, false, true, false);
    if (job_control != 0)
        return static_cast<int>(job_control);

    uctx::RawSpinLockUninterruptibleContext icu(process_list_lock);
    if (!process_is_live(process) || process->session == nullptr || process->session->controlling_terminal != terminal)
        return EPERMISSION;

    auto *session = find_session_unlocked(process->session_id);
    if (session == nullptr || session->controlling_terminal != terminal)
        return ENOEXIST;
    auto *leader = find_session_leader_unlocked(process->session_id);
    if (leader == nullptr)
        return ENOEXIST;
    if (!process_group_exists_unlocked(process->session_id, pgid))
        return ENOEXIST;
    if (!terminal->try_set_foreground_process_group(pgid))
        return EAGAIN;

    session->foreground_process_group = pgid;
    leader->foreground_process_group = pgid;
    return OK;
}

i64 check_terminal_job_control(process_t *process, dev::tty::terminal_identity *terminal, bool input, bool tostop,
                               bool acquire_io_lease)
{
    if (process == nullptr || terminal == nullptr)
        return EPARAM;
    if (process->session == nullptr || process->session->controlling_terminal != terminal ||
        process->session_id != terminal->session_id())
        return OK;

    const auto foreground_group = terminal->foreground_process_group();
    const bool foreground = foreground_group == 0 || foreground_group == process->process_group_id;
    if (foreground)
    {
        if (!acquire_io_lease)
            return OK;
        return terminal->try_acquire_io_lease(process->process_group_id) ? OK : EAGAIN;
    }
    if (!input && !tostop)
    {
        if (!acquire_io_lease)
            return OK;
        return terminal->try_acquire_unrestricted_io_lease() ? OK : EAGAIN;
    }

    const auto signal_number = input ? signal::sigttin : signal::sigttou;
    const auto *thread = current();
    const bool signal_suppressed = process->signal_pack.is_ignored(signal_number) ||
                                   (thread != nullptr && (thread->signal_block_mask.load(std::memory_order_acquire) &
                                                          (1ULL << signal_number)) != 0);
    if (input && signal_suppressed)
        return EIO;
    if (!input && signal_suppressed)
    {
        if (!acquire_io_lease)
            return OK;
        return terminal->try_acquire_unrestricted_io_lease() ? OK : EAGAIN;
    }

    const auto result = send_signal_to_process_group(process->process_group_id, signal_number);
    return result < 0 ? result : EINTR;
}

dev::tty::terminal_identity *get_controlling_terminal(process_t *process)
{
    return process == nullptr || process->session == nullptr ? nullptr : process->session->controlling_terminal;
}

i64 send_signal_to_process_group(group_id process_group, signal_num_t num, i64 error, i64 code, i64 status)
{
    if (global_process_group_map == nullptr || process_group == 0 || num >= max_signal_count)
        return EPARAM;

    {
        freelibcxx::vector<process_t *> recipients(memory::KernelAllocatorV);
        {
            uctx::RawSpinLockUninterruptibleContext icu(process_list_lock);
            auto *group = find_process_group_unlocked(process_group);
            if (group == nullptr)
                return ENOEXIST;
            for (auto item : group->members)
            {
                auto *process = item.value;
                if (process_is_live(process))
                    recipients.push_back(process);
            }
        }

        i64 count = 0;
        for (auto *process : recipients)
        {
            if (!process_is_live(process))
                continue;
            if (num != 0)
                process->signal_pack.send(process, num, error, code, status);
            count++;
        }

        return count == 0 ? ENOEXIST : count;
    }
}

process_t *find_pid(process_id pid)
{
    uctx::RawSpinLockUninterruptibleContext icu(process_list_lock);
    return global_process_map->get(pid).value_or(nullptr);
}

bool set_process_oom_score_adj(process_id pid, i16 score_adj) noexcept
{
    if (score_adj < -1000 || score_adj > 1000 || global_process_map == nullptr)
        return false;
    uctx::RawSpinLockUninterruptibleContext icu(process_list_lock);
    auto *const process = global_process_map->get(pid).value_or(nullptr);
    if (process == nullptr || !process_is_live(process))
        return false;
    process->oom_score_adj.store(score_adj, std::memory_order_release);
    return true;
}

i16 get_process_oom_score_adj(process_id pid) noexcept
{
    if (global_process_map == nullptr)
        return 0;
    uctx::RawSpinLockUninterruptibleContext icu(process_list_lock);
    auto *const process = global_process_map->get(pid).value_or(nullptr);
    if (process == nullptr)
        return 0;
    return process->oom_score_adj.load(std::memory_order_acquire);
}

bool kill_oom_victim(u64 total_usable_pages) noexcept
{
    if (global_process_map == nullptr)
        return false;

    process_t *victim = nullptr;
    i64 best_score = 0;
    u64 victim_rss = 0;
    i16 victim_adj = 0;
    process_id victim_pid = 0;

    {
        uctx::RawSpinLockUninterruptibleContext icu(process_list_lock);
        for (auto item : *global_process_map)
        {
            process_t *const proc = item.value;
            if (proc == nullptr || !process_is_live(proc))
                continue;
            const u64 attrs = proc->attributes.load(std::memory_order_acquire);
            if ((attrs & process_attributes::userspace) == 0)
                continue;
            if (proc->pid <= 1 || proc->exit_cleanup_started.load(std::memory_order_acquire) ||
                proc->oom_killed.load(std::memory_order_acquire))
                continue;

            const i16 adj = proc->oom_score_adj.load(std::memory_order_acquire);
            if (adj <= -1000)
                continue;

            u64 rss_pages = 0;
            if (auto *const mm = static_cast<mm_info_t *>(proc->mm_info); mm != nullptr)
            {
                const auto snap = mm->status();
                rss_pages = snap.rss_pages;
            }

            i64 score =
                static_cast<i64>(rss_pages) + (static_cast<i64>(total_usable_pages) * static_cast<i64>(adj)) / 1000;
            if (score < 1)
                score = 1;

            if (victim == nullptr || score > best_score)
            {
                victim = proc;
                best_score = score;
                victim_rss = rss_pages;
                victim_adj = adj;
                victim_pid = proc->pid;
            }
        }
        if (victim != nullptr)
            retain_process_internal(victim);
    }

    if (victim == nullptr)
        return false;

    victim->oom_killed.store(true, std::memory_order_release);
    KLOG_WARN("OOM killer: terminating pid={} name={} rss_pages={} oom_score_adj={} score={}", victim_pid, victim->name,
              victim_rss, victim_adj, best_score);
    victim->signal_pack.send(victim, signal::sigkill, 0, 0, 0);
    release_process_internal(victim);
    return true;
}

i64 open_process_snapshot(process_id after_pid, u64 limit, freelibcxx::vector<process_snapshot_entry> &entries,
                          process_id &next_pid)
{
    entries.clear();
    next_pid = 0;
    if (global_process_map == nullptr || limit == 0 || limit > NA_CHANNEL_MAX_RESOURCES)
        return EINVAL;

    entries.ensure(limit);
    if (entries.capacity() < limit)
        return ENOMEM;

    struct candidate_entry
    {
        process_id pid = 0;
        process_t *process = nullptr;
    };
    candidate_entry selected[NA_CHANNEL_MAX_RESOURCES]{};
    u64 selected_count = 0;
    u64 eligible_count = 0;

    {
        uctx::RawSpinLockUninterruptibleContext icu(process_list_lock);
        // Keep the lowest `limit` eligible PIDs in a bounded max-heap. Only
        // process-table selection and pinning happen under the lock; capability
        // allocation and handle construction happen after releasing it.
        auto sift_down = [&selected](u64 root, u64 count) {
            while (root < count / 2)
            {
                const u64 left = root * 2 + 1;
                const u64 right = left + 1;
                u64 largest = root;
                if (selected[left].pid > selected[largest].pid)
                    largest = left;
                if (right < count && selected[right].pid > selected[largest].pid)
                    largest = right;
                if (largest == root)
                    break;
                std::swap(selected[root], selected[largest]);
                root = largest;
            }
        };

        for (auto item : *global_process_map)
        {
            auto *candidate = item.value;
            if (candidate == nullptr || candidate->reaped() || candidate->pid <= after_pid)
                continue;

            eligible_count++;
            if (selected_count < limit)
            {
                u64 child = selected_count++;
                selected[child] = candidate_entry{candidate->pid, candidate};
                while (child > 0)
                {
                    const u64 parent = (child - 1) / 2;
                    if (selected[parent].pid >= selected[child].pid)
                        break;
                    std::swap(selected[parent], selected[child]);
                    child = parent;
                }
            }
            else if (candidate->pid < selected[0].pid)
            {
                selected[0] = candidate_entry{candidate->pid, candidate};
                sift_down(0, selected_count);
            }
        }

        // Pin the selected process storage while map membership and the reaped
        // transition are serialized by this lock. These internal references
        // make the pointers safe to use after releasing process_list_lock.
        for (u64 i = 0; i < selected_count; ++i)
            retain_process_internal(selected[i].process);
    }

    // Sort the bounded pinned batch after dropping process_list_lock. The map
    // iteration order is unspecified, but pages are always returned by PID.
    for (u64 i = 1; i < selected_count; ++i)
    {
        const auto value = selected[i];
        u64 position = i;
        while (position > 0 && selected[position - 1].pid > value.pid)
        {
            selected[position] = selected[position - 1];
            --position;
        }
        selected[position] = value;
    }

    for (u64 i = 0; i < selected_count; ++i)
    {
        auto object = handle_t<process_object>::make(selected[i].process);
        if (!object)
        {
            for (u64 release_index = i; release_index < selected_count; ++release_index)
                release_process_internal(selected[release_index].process);
            entries.clear();
            return ENOMEM;
        }
        const auto previous_size = entries.size();
        entries.push_back(process_snapshot_entry{selected[i].pid, std::move(object)});
        if (entries.size() != previous_size + 1)
        {
            for (u64 release_index = i; release_index < selected_count; ++release_index)
                release_process_internal(selected[release_index].process);
            entries.clear();
            return ENOMEM;
        }
        release_process_internal(selected[i].process);
    }

    if (eligible_count > selected_count && selected_count != 0)
        next_pid = entries.back().pid;
    return 0;
}

i64 open_process_control_handle(process_id pid, khandle &out)
{
    if (global_process_map == nullptr || pid == 0)
        return ENOENT;

    process_t *selected = nullptr;
    {
        uctx::RawSpinLockUninterruptibleContext icu(process_list_lock);
        auto candidate = global_process_map->get(pid).value_or(nullptr);
        if (candidate == nullptr || candidate->reaped())
            return ENOENT;
        selected = candidate;
        retain_process_internal(selected);
    }
    auto object = handle_t<process_object>::make(selected);
    release_process_internal(selected);
    if (!object)
        return ENOMEM;
    out = std::move(object);
    return 0;
}

i64 snapshot_all_processes(freelibcxx::vector<process_snapshot_entry> &entries)
{
    entries.clear();
    if (global_process_map == nullptr)
        return 0;

    freelibcxx::vector<process_t *> pinned(memory::KernelAllocatorV);
    {
        uctx::RawSpinLockUninterruptibleContext icu(process_list_lock);
        const u64 count = global_process_map->size();
        if (count == 0)
            return 0;
        pinned.ensure(count);
        if (pinned.capacity() < count)
            return ENOMEM;
        for (auto item : *global_process_map)
        {
            auto *candidate = item.value;
            if (candidate == nullptr || candidate->reaped())
                continue;
            retain_process_internal(candidate);
            pinned.push_back(candidate);
        }
    }

    // Insertion-sort by PID for deterministic snapshot order.
    for (u64 i = 1; i < pinned.size(); ++i)
    {
        auto *val = pinned[i];
        u64 pos = i;
        while (pos > 0 && pinned[pos - 1]->pid > val->pid)
        {
            pinned[pos] = pinned[pos - 1];
            --pos;
        }
        pinned[pos] = val;
    }

    entries.ensure(pinned.size());
    if (entries.capacity() < pinned.size())
    {
        for (auto *p : pinned)
            release_process_internal(p);
        return ENOMEM;
    }

    for (u64 i = 0; i < pinned.size(); ++i)
    {
        auto object = handle_t<process_object>::make(pinned[i]);
        if (!object)
        {
            for (u64 j = i; j < pinned.size(); ++j)
                release_process_internal(pinned[j]);
            entries.clear();
            return ENOMEM;
        }
        entries.push_back(process_snapshot_entry{pinned[i]->pid, std::move(object)});
        release_process_internal(pinned[i]);
    }
    return 0;
}

i64 set_process_cpu_affinity(process_t *target, thread_id tid, u64 cpu_mask, u64 &effective_mask)
{
    effective_mask = 0;
    if (target == nullptr)
        return ENOENT;
    const u64 online = scheduler::online_cpu_mask();
    const u64 masked = cpu_mask & online;
    if (masked == 0)
        return EINVAL;

    const auto attrs = target->attributes.load(std::memory_order_acquire);
    if ((attrs & (process_attributes::destroy | process_attributes::no_thread)) != 0 || target->thread_list == nullptr)
        return ENOENT;

    freelibcxx::vector<thread_t *> matched(memory::KernelAllocatorV);
    {
        uctx::RawSpinLockUninterruptibleContext guard(target->thread_list_lock);
        const auto &threads = *(thread_list_t *)target->thread_list;
        if (tid == 0)
        {
            target->default_cpumask.store(masked, std::memory_order_release);
            for (auto *thread : threads)
            {
                if (thread != nullptr && thread->state != thread_state::destroy)
                    matched.push_back(thread);
            }
        }
        else
        {
            for (auto *thread : threads)
            {
                if (thread != nullptr && thread->tid == tid && thread->state != thread_state::destroy)
                {
                    matched.push_back(thread);
                    break;
                }
            }
            if (matched.empty())
                return ENOENT;
        }
        for (auto *thread : matched)
            scheduler::set_cpu_mask(thread, cpu_mask_t{masked});
    }
    effective_mask = masked;
    return 0;
}

i64 get_process_cpu_affinity(process_t *target, thread_id tid, u64 &cpu_mask, u64 &online_mask)
{
    online_mask = scheduler::online_cpu_mask();
    cpu_mask = 0;
    if (target == nullptr)
        return ENOENT;

    const auto attrs = target->attributes.load(std::memory_order_acquire);
    if ((attrs & (process_attributes::destroy | process_attributes::no_thread)) != 0 || target->thread_list == nullptr)
    {
        if (tid == 0)
        {
            cpu_mask = target->default_cpumask.load(std::memory_order_acquire) & online_mask;
            return 0;
        }
        return ENOENT;
    }

    uctx::RawSpinLockUninterruptibleContext guard(target->thread_list_lock);
    const auto &threads = *(thread_list_t *)target->thread_list;
    if (tid == 0)
    {
        if (target->main_thread != nullptr && target->main_thread->state != thread_state::destroy)
        {
            cpu_mask = target->main_thread->cpumask.mask.load(std::memory_order_acquire) & online_mask;
            return 0;
        }
        for (auto *thread : threads)
        {
            if (thread != nullptr && thread->state != thread_state::destroy)
            {
                cpu_mask = thread->cpumask.mask.load(std::memory_order_acquire) & online_mask;
                return 0;
            }
        }
        cpu_mask = target->default_cpumask.load(std::memory_order_acquire) & online_mask;
        return 0;
    }
    for (auto *thread : threads)
    {
        if (thread != nullptr && thread->tid == tid && thread->state != thread_state::destroy)
        {
            cpu_mask = thread->cpumask.mask.load(std::memory_order_acquire) & online_mask;
            return 0;
        }
    }
    return ENOENT;
}

i64 set_process_nice(process_t *target, thread_id tid, i32 nice, bool allow_elevate, i32 &effective_nice)
{
    effective_nice = 0;
    if (target == nullptr)
        return ENOENT;
    if (nice < -20 || nice > 19)
        return EINVAL;
    const i8 new_nice = static_cast<i8>(nice);

    const auto attrs = target->attributes.load(std::memory_order_acquire);
    if ((attrs & (process_attributes::destroy | process_attributes::no_thread)) != 0 || target->thread_list == nullptr)
        return ENOENT;

    uctx::RawSpinLockUninterruptibleContext guard(target->thread_list_lock);
    const auto &threads = *(thread_list_t *)target->thread_list;
    if (tid == 0)
    {
        if (!allow_elevate)
        {
            if (new_nice < target->default_nice.load(std::memory_order_acquire))
                return EACCES;
            for (auto *thread : threads)
            {
                if (thread != nullptr && thread->state != thread_state::destroy &&
                    (thread->attributes.load(std::memory_order_acquire) & thread_attributes::real_time) == 0 &&
                    new_nice < thread->dynamic_priority)
                    return EACCES;
            }
        }
        target->default_nice.store(new_nice, std::memory_order_release);
        bool updated_any = false;
        bool saw_live = false;
        for (auto *thread : threads)
        {
            if (thread == nullptr || thread->state == thread_state::destroy)
                continue;
            saw_live = true;
            if (scheduler::set_nice(thread, new_nice) == 0)
                updated_any = true;
        }
        if (saw_live && !updated_any)
            return ENOTSUP;
        effective_nice = new_nice;
        return 0;
    }

    for (auto *thread : threads)
    {
        if (thread != nullptr && thread->tid == tid && thread->state != thread_state::destroy)
        {
            if (!allow_elevate && new_nice < thread->dynamic_priority)
                return EACCES;
            const auto err = scheduler::set_nice(thread, new_nice);
            if (err != 0)
                return err;
            effective_nice = new_nice;
            return 0;
        }
    }
    return ENOENT;
}

void inherit_process_credentials(process_t *child, process_t *parent)
{
    if (child == nullptr || parent == nullptr)
        return;
    process_credentials_t snapshot{};
    {
        uctx::RawSpinLockUninterruptibleContext guard(parent->credentials_lock);
        snapshot = parent->credentials;
    }
    snapshot.cred_generation = 1;
    {
        uctx::RawSpinLockUninterruptibleContext guard(child->credentials_lock);
        child->credentials = snapshot;
    }
}

int get_process_credentials(process_t *target, process_credentials_t &out)
{
    if (target == nullptr)
        return EINVAL;
    uctx::RawSpinLockUninterruptibleContext guard(target->credentials_lock);
    out = target->credentials;
    return 0;
}

int set_process_credentials(process_t *caller, process_t *target, const process_credentials_update_t &update,
                            u64 &new_generation)
{
    if (caller == nullptr || target == nullptr)
        return EINVAL;
    constexpr u32 kValidMask = NA_PROCESS_CRED_MASK_RUID | NA_PROCESS_CRED_MASK_EUID | NA_PROCESS_CRED_MASK_SUID |
                               NA_PROCESS_CRED_MASK_RGID | NA_PROCESS_CRED_MASK_EGID | NA_PROCESS_CRED_MASK_SGID |
                               NA_PROCESS_CRED_MASK_GROUPS | NA_PROCESS_CRED_MASK_FLAGS;
    if ((update.mask & ~kValidMask) != 0)
        return EINVAL;
    if ((update.mask & NA_PROCESS_CRED_MASK_GROUPS) != 0 && update.group_count > NA_PROCESS_MAX_GROUPS)
        return EINVAL;
    if ((update.mask & NA_PROCESS_CRED_MASK_FLAGS) != 0 && (update.flags & ~NA_PROCESS_CRED_FLAG_NO_NEW_PRIVS) != 0)
        return EINVAL;

    if (caller != target)
    {
        // Cross-process credential assignment is only permitted for an euid==0
        // parent configuring a deferred (unstarted) child before Process.start.
        process_credentials_t caller_cred{};
        get_process_credentials(caller, caller_cred);
        if (caller_cred.euid != 0)
            return EPERM;
        if (target->parent_pid != caller->pid ||
            target->start_state.load(std::memory_order_acquire) != process_start_state::unstarted)
            return EACCES;

        uctx::RawSpinLockUninterruptibleContext guard(target->credentials_lock);
        auto &cred = target->credentials;
        if ((update.mask & NA_PROCESS_CRED_MASK_RUID) != 0)
            cred.ruid = update.ruid;
        if ((update.mask & NA_PROCESS_CRED_MASK_EUID) != 0)
            cred.euid = update.euid;
        if ((update.mask & NA_PROCESS_CRED_MASK_SUID) != 0)
            cred.suid = update.suid;
        if ((update.mask & NA_PROCESS_CRED_MASK_RGID) != 0)
            cred.rgid = update.rgid;
        if ((update.mask & NA_PROCESS_CRED_MASK_EGID) != 0)
            cred.egid = update.egid;
        if ((update.mask & NA_PROCESS_CRED_MASK_SGID) != 0)
            cred.sgid = update.sgid;
        if ((update.mask & NA_PROCESS_CRED_MASK_GROUPS) != 0)
        {
            cred.group_count = update.group_count;
            for (u32 i = 0; i < update.group_count; ++i)
                cred.groups[i] = update.groups[i];
        }
        if ((update.mask & NA_PROCESS_CRED_MASK_FLAGS) != 0)
            cred.flags |= update.flags;
        cred.cred_generation += 1;
        new_generation = cred.cred_generation;
        return 0;
    }

    uctx::RawSpinLockUninterruptibleContext guard(target->credentials_lock);
    auto &cred = target->credentials;
    const bool is_root = (cred.euid == 0);
    auto uid_in_set = [&](u32 v) { return v == cred.ruid || v == cred.euid || v == cred.suid; };
    auto gid_in_set = [&](u32 v) { return v == cred.rgid || v == cred.egid || v == cred.sgid; };

    if (!is_root)
    {
        if ((update.mask & NA_PROCESS_CRED_MASK_GROUPS) != 0)
            return EPERM;
        if ((update.mask & NA_PROCESS_CRED_MASK_RUID) != 0 && !uid_in_set(update.ruid))
            return EPERM;
        if ((update.mask & NA_PROCESS_CRED_MASK_EUID) != 0 && !uid_in_set(update.euid))
            return EPERM;
        if ((update.mask & NA_PROCESS_CRED_MASK_SUID) != 0 && !uid_in_set(update.suid))
            return EPERM;
        if ((update.mask & NA_PROCESS_CRED_MASK_RGID) != 0 && !gid_in_set(update.rgid))
            return EPERM;
        if ((update.mask & NA_PROCESS_CRED_MASK_EGID) != 0 && !gid_in_set(update.egid))
            return EPERM;
        if ((update.mask & NA_PROCESS_CRED_MASK_SGID) != 0 && !gid_in_set(update.sgid))
            return EPERM;
    }

    if ((update.mask & NA_PROCESS_CRED_MASK_RUID) != 0)
        cred.ruid = update.ruid;
    if ((update.mask & NA_PROCESS_CRED_MASK_EUID) != 0)
        cred.euid = update.euid;
    if ((update.mask & NA_PROCESS_CRED_MASK_SUID) != 0)
        cred.suid = update.suid;
    if ((update.mask & NA_PROCESS_CRED_MASK_RGID) != 0)
        cred.rgid = update.rgid;
    if ((update.mask & NA_PROCESS_CRED_MASK_EGID) != 0)
        cred.egid = update.egid;
    if ((update.mask & NA_PROCESS_CRED_MASK_SGID) != 0)
        cred.sgid = update.sgid;
    if ((update.mask & NA_PROCESS_CRED_MASK_GROUPS) != 0)
    {
        cred.group_count = update.group_count;
        for (u32 i = 0; i < update.group_count; ++i)
            cred.groups[i] = update.groups[i];
    }
    if ((update.mask & NA_PROCESS_CRED_MASK_FLAGS) != 0)
        cred.flags |= update.flags;
    cred.cred_generation += 1;
    new_generation = cred.cred_generation;
    return 0;
}

thread_t *find_tid(process_t *process, thread_id tid)
{
    if (process == nullptr || process->thread_list == nullptr)
        return nullptr;
    uctx::RawSpinLockUninterruptibleContext icu(process->thread_list_lock);
    auto &list = *(thread_list_t *)process->thread_list;
    for (auto thread : list)
    {
        if (thread->tid == tid)
            return thread;
    }
    return nullptr;
}

i64 open_thread_snapshot(process_t *process, thread_id after_tid, u64 limit,
                         freelibcxx::vector<thread_snapshot_entry> &entries, thread_id &next_tid)
{
    entries.clear();
    next_tid = 0;
    if (process == nullptr || limit == 0 || limit > NA_CHANNEL_MAX_RESOURCES || process->thread_list == nullptr)
        return EINVAL;
    entries.ensure(limit);
    if (entries.capacity() < limit)
        return ENOMEM;

    u64 sample_time_ns = 0;
    u64 clock_domain = 0;
    auto make_snapshot = [&](thread_t *selected) {
        thread_snapshot_entry snapshot;
        snapshot.sample_time_ns = sample_time_ns;
        snapshot.clock_domain = clock_domain;
        snapshot.tid = selected->tid;
        snapshot.state = selected->state;
        snapshot.attributes = selected->status_attributes();
        snapshot.cpu_id = selected->cpuid;
        snapshot.static_priority = selected->static_priority;
        snapshot.dynamic_priority = selected->dynamic_priority;
        snapshot.user_time_us = accounting::thread_user_time_us(selected);
        snapshot.system_time_us = accounting::thread_sys_time_us(selected);
        snapshot.cpu_affinity_mask = selected->cpumask.mask;
        snapshot.runnable_time_ns = selected->runnable_time_ns.load(std::memory_order_relaxed);
        snapshot.blocked_time_ns = selected->blocked_time_ns.load(std::memory_order_relaxed);
        const auto state_since_ns = selected->state_since_ns.load(std::memory_order_relaxed);
        const bool sample_clock_matches_thread =
            timer::high_resolution_time_is_cross_cpu_monotonic() ||
            (cpu::current_is_initialized() && cpu::current().id() == selected->cpuid);
        if (sample_clock_matches_thread && sample_time_ns >= state_since_ns)
        {
            if (selected->state == thread_state::ready)
                snapshot.runnable_time_ns += sample_time_ns - state_since_ns;
            else if (selected->state == thread_state::stop)
                snapshot.blocked_time_ns += sample_time_ns - state_since_ns;
        }
        snapshot.context_switches = selected->context_switches.load(std::memory_order_relaxed);
        snapshot.voluntary_context_switches = selected->voluntary_switches.load(std::memory_order_relaxed);
        snapshot.involuntary_context_switches = selected->involuntary_switches.load(std::memory_order_relaxed);
        snapshot.wait_reason = static_cast<u64>(selected->wait_reason.load(std::memory_order_relaxed));
        snapshot.validity = NA_THREAD_STATUS_VALIDITY_HAS_CPU_AFFINITY |
                            NA_THREAD_STATUS_VALIDITY_HAS_CONTEXT_SWITCHES | NA_THREAD_STATUS_VALIDITY_HAS_WAIT_REASON |
                            NA_THREAD_STATUS_VALIDITY_HAS_WAKEUPS | NA_THREAD_STATUS_VALIDITY_HAS_PREEMPTIONS |
                            NA_THREAD_STATUS_VALIDITY_HAS_MIGRATIONS;
        snapshot.wakeups = selected->wakeups.load(std::memory_order_relaxed);
        snapshot.page_faults = selected->page_faults.load(std::memory_order_relaxed);
        snapshot.syscalls = selected->syscalls.load(std::memory_order_relaxed);
        snapshot.ipc_calls = selected->ipc_calls.load(std::memory_order_relaxed);
        snapshot.preemptions = selected->preemptions.load(std::memory_order_relaxed);
        snapshot.migrations_in = selected->migrations_in.load(std::memory_order_relaxed);
        snapshot.migrations_out = selected->migrations_out.load(std::memory_order_relaxed);
        snapshot.validity |= NA_THREAD_STATUS_VALIDITY_HAS_PAGE_FAULTS | NA_THREAD_STATUS_VALIDITY_HAS_SYSCALLS |
                             NA_THREAD_STATUS_VALIDITY_HAS_IPC_CALLS;
        if (selected->state_metrics_valid.load(std::memory_order_relaxed) && sample_clock_matches_thread)
            snapshot.validity |=
                NA_THREAD_STATUS_VALIDITY_HAS_RUNNABLE_TIME | NA_THREAD_STATUS_VALIDITY_HAS_BLOCKED_TIME;
        memcpy(snapshot.name, selected->name, sizeof(snapshot.name));
        return snapshot;
    };

    u64 eligible_count = 0;
    thread_id last_selected_tid = 0;
    {
        uctx::RawSpinLockUninterruptibleContext guard(process->thread_list_lock);
        sample_time_ns = timer::get_high_resolution_time_ns();
        clock_domain = timer::high_resolution_time_is_cross_cpu_monotonic()
                           ? 1
                           : 2 + (cpu::current_is_initialized() ? cpu::current().id() : 0);
        auto &list = *(thread_list_t *)process->thread_list;
        auto sift_down = [&entries](u64 root, u64 count) {
            while (root < count / 2)
            {
                const u64 left = root * 2 + 1;
                const u64 right = left + 1;
                u64 largest = root;
                if (entries[left].tid > entries[largest].tid)
                    largest = left;
                if (right < count && entries[right].tid > entries[largest].tid)
                    largest = right;
                if (largest == root)
                    break;
                std::swap(entries[root], entries[largest]);
                root = largest;
            }
        };

        for (auto *candidate : list)
        {
            if (candidate == nullptr || candidate->tid <= after_tid)
                continue;
            eligible_count++;
            auto snapshot = make_snapshot(candidate);
            if (entries.size() < limit)
            {
                u64 child = entries.size();
                entries.push_back(snapshot);
                while (child > 0)
                {
                    const u64 parent = (child - 1) / 2;
                    if (entries[parent].tid >= entries[child].tid)
                        break;
                    std::swap(entries[parent], entries[child]);
                    child = parent;
                }
            }
            else if (snapshot.tid < entries[0].tid)
            {
                entries[0] = snapshot;
                sift_down(0, entries.size());
            }
        }
        if (eligible_count > entries.size() && !entries.empty())
            last_selected_tid = entries[0].tid;
    }

    for (u64 index = 1; index < entries.size(); ++index)
    {
        const auto value = entries[index];
        u64 position = index;
        while (position > 0 && entries[position - 1].tid > value.tid)
        {
            entries[position] = entries[position - 1];
            --position;
        }
        entries[position] = value;
    }

    next_tid = last_selected_tid;
    return 0;
}

u64 process_ipc_calls(process_t *process)
{
    if (process == nullptr || process->thread_list == nullptr)
        return 0;

    uctx::RawSpinLockUninterruptibleContext guard(process->thread_list_lock);
    u64 calls = process->ipc_calls;
    for (auto *thread : *(thread_list_t *)process->thread_list)
    {
        if (thread == nullptr)
            continue;
        const auto thread_calls = thread->ipc_calls.load(std::memory_order_relaxed);
        calls = calls > ~u64{0} - thread_calls ? ~u64{0} : calls + thread_calls;
    }
    return calls;
}

void get_process_memory_accounting(const process_t *process, memory_accounting_t &accounting)
{
    accounting = {};
    if (process == nullptr)
        return;

    accounting.process_count = 1;
    if (process->mm_info != nullptr)
    {
        const auto vm_status = reinterpret_cast<mm_info_t *>(process->mm_info)->status();
        accounting.vma_count = vm_status.vma_count;
        accounting.virtual_pages = vm_status.virtual_pages;
        accounting.mapped_pages = vm_status.mapped_pages;
        accounting.rss_pages = vm_status.rss_pages;
        accounting.private_pages = vm_status.private_pages;
        accounting.shared_pages = vm_status.shared_pages;
        accounting.committed_pages = vm_status.committed_pages;
        accounting.anonymous_pages = vm_status.anonymous_pages;
        accounting.file_cache_pages = vm_status.file_cache_pages;
        accounting.user_stack_pages = vm_status.user_stack_pages;
        accounting.page_faults = vm_status.page_faults;
        accounting.peak_rss_pages = vm_status.peak_rss_pages;
    }

    // A destroyed or last-thread-exited process may already have released its
    // thread list; a retained process capability can still observe it.
    const auto attributes = process->attributes.load(std::memory_order_acquire);
    if ((attributes & (process_attributes::destroy | process_attributes::no_thread)) == 0 &&
        process->thread_list != nullptr)
    {
        auto *mutable_process = const_cast<process_t *>(process);
        uctx::RawSpinLockUninterruptibleContext guard(mutable_process->thread_list_lock);
        accounting.user_time_us = process->statistics.user_time;
        accounting.system_time_us = process->statistics.sys_time;
        accounting.voluntary_context_switches = process->statistics.voluntary_context_switches;
        accounting.involuntary_context_switches = process->statistics.involuntary_context_switches;
        const auto &threads = *(thread_list_t *)process->thread_list;
        bool have_primary = false;
        for (auto *thread : threads)
        {
            accounting.thread_count++;
            if (thread->kernel_stack_top != nullptr)
                accounting.kernel_stack_pages += memory::kernel_stack_page_count;
            const auto st = thread->state.load(std::memory_order_acquire);
            if (st != thread_state::destroy)
                accounting.live_thread_count++;
            if (st == thread_state::running || st == thread_state::ready)
                accounting.running_threads++;
            else if (st == thread_state::stop)
                accounting.sleeping_threads++;
            else if (st == thread_state::destroy)
                accounting.zombie_threads++;
            if (!have_primary || thread == process->main_thread)
            {
                have_primary = true;
                accounting.primary_cpu_affinity_mask = thread->cpumask.mask.load(std::memory_order_relaxed);
                accounting.primary_nice = thread->dynamic_priority;
                accounting.primary_wait_reason = static_cast<u64>(thread->wait_reason.load(std::memory_order_relaxed));
                accounting.primary_cpu_id = thread->cpuid.load(std::memory_order_relaxed);
                accounting.primary_static_priority = thread->static_priority;
            }
            // A thread in DESTROY remains in the list until its reaper owns
            // the exit transition. The reaper merges its totals and removes
            // it under this same lock, so include it here until that atomic
            // handoff to avoid a snapshot gap for exited-but-unjoined threads.
            accounting.user_time_us += accounting::thread_user_time_us(thread);
            accounting.system_time_us += accounting::thread_sys_time_us(thread);
            accounting.voluntary_context_switches += thread->voluntary_switches.load(std::memory_order_relaxed);
            accounting.involuntary_context_switches += thread->involuntary_switches.load(std::memory_order_relaxed);
        }
    }
    else
    {
        accounting.user_time_us = process->statistics.user_time;
        accounting.system_time_us = process->statistics.sys_time;
        accounting.voluntary_context_switches = process->statistics.voluntary_context_switches;
        accounting.involuntary_context_switches = process->statistics.involuntary_context_switches;
    }
    accounting.context_switches = accounting.voluntary_context_switches + accounting.involuntary_context_switches;
}

bool get_system_memory_accounting(memory_accounting_t &accounting)
{
    accounting = {};
    accounting.kernel_stack_pages = kernel_stack_page_count();
    if (global_process_map == nullptr)
        return true;

    freelibcxx::vector<process_t *> processes(memory::KernelAllocatorV);
    for (;;)
    {
        size_t process_capacity = 0;
        {
            uctx::RawSpinLockUninterruptibleContext guard(process_list_lock);
            if (global_process_map == nullptr)
                return true;
            process_capacity = global_process_map->size();
        }
        if (!processes.ensure(process_capacity))
            return false;
        processes.clear();

        bool retry = false;
        {
            uctx::RawSpinLockUninterruptibleContext guard(process_list_lock);
            if (global_process_map == nullptr)
                return true;
            if (global_process_map->size() > processes.capacity())
            {
                retry = true;
            }
            else
            {
                for (auto item : *global_process_map)
                {
                    if (item.value == nullptr)
                        continue;
                    retain_process_internal(item.value);
                    processes.push_back(item.value);
                }
            }
        }
        if (!retry)
            break;
    }

    for (auto *process : processes)
    {
        memory_accounting_t process_accounting;
        get_process_memory_accounting(process, process_accounting);
        accounting.process_count += process_accounting.process_count;
        accounting.thread_count += process_accounting.thread_count;
        accounting.live_thread_count += process_accounting.live_thread_count;
        accounting.kernel_stack_pages += process_accounting.kernel_stack_pages;
        if ((process->attributes.load(std::memory_order_acquire) & process_attributes::userspace) == 0)
        {
            release_process_internal(process);
            continue;
        }
        accounting.vma_count += process_accounting.vma_count;
        accounting.virtual_pages += process_accounting.virtual_pages;
        accounting.mapped_pages += process_accounting.mapped_pages;
        accounting.rss_pages += process_accounting.rss_pages;
        accounting.private_pages += process_accounting.private_pages;
        accounting.shared_pages += process_accounting.shared_pages;
        accounting.committed_pages += process_accounting.committed_pages;
        accounting.anonymous_pages += process_accounting.anonymous_pages;
        accounting.file_cache_pages += process_accounting.file_cache_pages;
        accounting.user_stack_pages += process_accounting.user_stack_pages;
        accounting.page_faults += process_accounting.page_faults;
        accounting.peak_rss_pages += process_accounting.peak_rss_pages;
        accounting.user_time_us += process_accounting.user_time_us;
        accounting.system_time_us += process_accounting.system_time_us;
        accounting.context_switches += process_accounting.context_switches;
        accounting.voluntary_context_switches += process_accounting.voluntary_context_switches;
        accounting.involuntary_context_switches += process_accounting.involuntary_context_switches;
        release_process_internal(process);
    }
    accounting.kernel_stack_pages = kernel_stack_page_count();
    return true;
}

namespace
{
bool install_thread_io_leases(thread_t *thread)
{
    if (thread == nullptr || cpu::current().get_task() != thread)
        return false;

    arch::tss::io_range ranges[thread_t::direct_io_lease_capacity]{};
    uctx::RawSpinLockUninterruptibleContext guard(thread->direct_io_lease_lock);
    for (u32 index = 0; index < thread->direct_io_lease_count; index++)
    {
        ranges[index].first_port = thread->direct_io_leases[index].first_port;
        ranges[index].port_count = thread->direct_io_leases[index].port_count;
    }
    return arch::tss::install_io_leases(cpu::current().id(), ranges, thread->direct_io_lease_count);
}

struct io_lease_sync_request
{
    thread_t *thread;
    std::atomic_uint32_t remaining;
};

void install_io_leases_on_cpu(u64 context) noexcept
{
    auto &request = *reinterpret_cast<io_lease_sync_request *>(context);
    if (cpu::current().get_task() == request.thread)
    {
        if (!install_thread_io_leases(request.thread))
            KLOG_PANIC("invalid direct I/O lease during remote synchronization");
    }
    request.remaining.fetch_sub(1, std::memory_order_release);
}

void synchronize_thread_io_leases(thread_t *thread)
{
    const u32 cpu_count = static_cast<u32>(cpu::count());
    if (cpu_count == 0)
        return;

    const u32 current_cpu = cpu::current().id();
    for (u32 cpu_id = 0; cpu_id < cpu_count; cpu_id++)
    {
        if (cpu::get(cpu_id).get_task() != thread)
            continue;
        if (cpu_id == current_cpu)
        {
            if (!install_thread_io_leases(thread))
                KLOG_PANIC("invalid direct I/O lease during local synchronization");
            return;
        }

        io_lease_sync_request request{thread, 1};
        SMP::call_cpu(cpu_id, &install_io_leases_on_cpu, reinterpret_cast<u64>(&request));
        while (request.remaining.load(std::memory_order_acquire) != 0)
            cpu_pause();
        return;
    }
    // No CPU currently executes this thread. switch_thread() installs the
    // latest lease set before the thread can return to user mode.
}
} // namespace

void switch_thread(thread_t *old, thread_t *new_task)
{
    kassert(!arch::idt::is_enable(), "expect failed");

    if (old != nullptr && old != new_task)
    {
        auto &metrics = cpu::current().edit_metrics();
        metrics.context_switches.fetch_add(1, std::memory_order_relaxed);
        old->context_switches.fetch_add(1, std::memory_order_relaxed);
        auto *idle = cpu::current().get_idle_task();
        if (old == idle && new_task != idle)
            metrics.idle_exits.fetch_add(1, std::memory_order_relaxed);
        else if (old != idle && new_task == idle)
            metrics.idle_entries.fetch_add(1, std::memory_order_relaxed);

        if (old->attributes & thread_attributes::voluntary_context_switch)
        {
            metrics.voluntary_switches.fetch_add(1, std::memory_order_relaxed);
            old->voluntary_switches.fetch_add(1, std::memory_order_relaxed);
            if (old->process != nullptr)
                old->statistics.voluntary_context_switches++;
        }
        else
        {
            metrics.involuntary_switches.fetch_add(1, std::memory_order_relaxed);
            old->involuntary_switches.fetch_add(1, std::memory_order_relaxed);
            if (old != idle)
            {
                metrics.preemptions.fetch_add(1, std::memory_order_relaxed);
                old->preemptions.fetch_add(1, std::memory_order_relaxed);
            }
            if (old->process != nullptr)
                old->statistics.involuntary_context_switches++;
        }
        old->attributes &= ~thread_attributes::voluntary_context_switch;
    }

#if defined(NAOS_KASAN_SHADOW)
    memory::kasan::set_thread_switch_stack_top(old->kernel_stack_top);
#endif
    accounting::thread_switch_hook(new_task);
    cpu::current().set_task(new_task);

    // A thread of an exiting process can be scheduled after its address space
    // has been released (mm_info == nullptr); do not reload page tables for it.
    if (new_task->process != nullptr && new_task->process->mm_info != nullptr &&
        cpu::current().active_mm != new_task->process->mm_info)
        static_cast<mm_info_t *>(new_task->process->mm_info)->load();

    arch::task::update_fs(new_task);
    _switch_task(old->register_info, new_task->register_info);
    scheduler::finish_switch();
}

void complete_switch_arch()
{
    auto *thread = current();
    if (!install_thread_io_leases(thread))
        KLOG_PANIC("invalid direct I/O lease during context switch");
    sync_debug_registers_for_thread(thread);
}

void transition_thread_state(thread_t *thread, thread_state state)
{
    if (thread == nullptr)
        return;
    const auto previous = thread->state.load(std::memory_order_relaxed);
    if (previous == state)
        return;

    const auto now = timer::get_high_resolution_time_ns();
    const bool local_clock = timer::high_resolution_time_is_cross_cpu_monotonic() ||
                             (cpu::current_is_initialized() && cpu::current().id() == thread->cpuid);
    const bool queued_metrics = thread->schedule_data != nullptr && thread != cpu::get(thread->cpuid).get_idle_task();
    if (previous == thread_state::ready && queued_metrics && thread->cpuid < cpu::count())
        cpu::get(thread->cpuid).edit_metrics().runqueue_length.fetch_sub(1, std::memory_order_relaxed);
    if (local_clock)
    {
        const auto since = thread->state_since_ns.load(std::memory_order_relaxed);
        if (now >= since)
        {
            const auto elapsed = now - since;
            if (previous == thread_state::ready)
            {
                thread->runnable_time_ns.fetch_add(elapsed, std::memory_order_relaxed);
                if (state == thread_state::running && thread->cpuid < cpu::count())
                    cpu::get(thread->cpuid)
                        .edit_metrics()
                        .runqueue_wait_time_ns.fetch_add(elapsed, std::memory_order_relaxed);
            }
            else if (previous == thread_state::stop)
                thread->blocked_time_ns.fetch_add(elapsed, std::memory_order_relaxed);
        }
        else
            thread->state_metrics_valid.store(false, std::memory_order_relaxed);
        thread->state_since_ns.store(now, std::memory_order_relaxed);
    }
    else
        thread->state_metrics_valid.store(false, std::memory_order_relaxed);

    thread->state = state;
    if (state == thread_state::ready)
    {
        if (queued_metrics && thread->cpuid < cpu::count())
            cpu::get(thread->cpuid).edit_metrics().runqueue_length.fetch_add(1, std::memory_order_relaxed);
        if (previous == thread_state::stop)
        {
            thread->wakeups.fetch_add(1, std::memory_order_relaxed);
            auto source_cpu = thread->wake_source_cpu.exchange(~u32{0}, std::memory_order_relaxed);
            if (source_cpu == ~u32{0})
                source_cpu = thread->cpuid;
            if (auto *owner = cpu::get_if_initialized(thread->cpuid))
            {
                auto &metrics = owner->edit_metrics();
                if (source_cpu == owner->id())
                    metrics.wakeup_local.fetch_add(1, std::memory_order_relaxed);
                else
                    metrics.wakeup_remote.fetch_add(1, std::memory_order_relaxed);
            }
        }
        else
            thread->wake_source_cpu.store(~u32{0}, std::memory_order_relaxed);
        thread->wait_reason.store(block_reason::none, std::memory_order_relaxed);
    }
    else if (state == thread_state::stop && thread->wait_reason.load(std::memory_order_relaxed) == block_reason::none)
        thread->wait_reason.store(block_reason::other, std::memory_order_relaxed);
    else if (state != thread_state::stop)
        thread->wait_reason.store(block_reason::none, std::memory_order_relaxed);
}

u64 direct_io_lease_generation(const thread_t *thread)
{
    return thread == nullptr ? 0 : thread->direct_io_lease_generation.load(std::memory_order_acquire);
}

bool direct_io_lease_generation_is_current(const thread_t *thread, u64 generation)
{
    return thread != nullptr && detail::io_lease_generation_is_current(
                                    thread->direct_io_lease_generation.load(std::memory_order_acquire), generation);
}

bool set_direct_io_lease(thread_t *thread, u64 generation, u16 first_port, u32 port_count)
{
    if (thread == nullptr || generation == 0 || port_count == 0 ||
        port_count > 0x1'0000u - static_cast<u32>(first_port))
        return false;
    {
        uctx::LockGuard_t<lock::mutex_t> update_guard(thread->direct_io_lease_update_lock);
        {
            uctx::RawSpinLockUninterruptibleContext guard(thread->direct_io_lease_lock);
            if (!detail::io_lease_generation_is_current(
                    thread->direct_io_lease_generation.load(std::memory_order_relaxed), generation))
                return false;
            for (u32 index = 0; index < thread->direct_io_lease_count; index++)
            {
                if (thread->direct_io_leases[index].first_port == first_port &&
                    thread->direct_io_leases[index].port_count == port_count)
                    return true;
            }
            if (thread->direct_io_lease_count >= thread_t::direct_io_lease_capacity)
                return false;
            thread->direct_io_leases[thread->direct_io_lease_count++] = {first_port, port_count};
        }
        synchronize_thread_io_leases(thread);
    }
    return true;
}

bool release_direct_io_lease(thread_t *thread, u64 generation, u16 first_port, u32 port_count)
{
    if (thread == nullptr || generation == 0)
        return false;
    {
        uctx::LockGuard_t<lock::mutex_t> update_guard(thread->direct_io_lease_update_lock);
        bool found = false;
        {
            uctx::RawSpinLockUninterruptibleContext guard(thread->direct_io_lease_lock);
            if (!detail::io_lease_generation_is_current(
                    thread->direct_io_lease_generation.load(std::memory_order_relaxed), generation))
                return false;
            for (u32 index = 0; index < thread->direct_io_lease_count; index++)
            {
                if (thread->direct_io_leases[index].first_port != first_port ||
                    thread->direct_io_leases[index].port_count != port_count)
                    continue;
                for (u32 move = index + 1; move < thread->direct_io_lease_count; move++)
                    thread->direct_io_leases[move - 1] = thread->direct_io_leases[move];
                thread->direct_io_leases[--thread->direct_io_lease_count] = {};
                found = true;
                break;
            }
            if (!found)
                return false;
        }
        synchronize_thread_io_leases(thread);
    }
    return true;
}

void revoke_direct_io_lease(thread_t *thread)
{
    if (thread == nullptr)
        return;
    bool had_leases = false;
    {
        uctx::LockGuard_t<lock::mutex_t> update_guard(thread->direct_io_lease_update_lock);
        {
            uctx::RawSpinLockUninterruptibleContext guard(thread->direct_io_lease_lock);
            had_leases = thread->direct_io_lease_count != 0;
            const auto next_generation = detail::revoke_direct_io_lease_state(
                thread->direct_io_leases, thread->direct_io_lease_count,
                thread->direct_io_lease_generation.load(std::memory_order_relaxed), [&] {
                    if (cpu::current().get_task() == thread)
                        arch::tss::revoke_io_lease(cpu::current().id());
                });
            thread->direct_io_lease_generation.store(next_generation, std::memory_order_release);
        }
        if (had_leases)
            synchronize_thread_io_leases(thread);
    }
    if (thread->process != nullptr)
        (void)arch::ACPI::revoke_thread_resources(thread->process->pid, thread->tid);
}

void set_cpu_mask(thread_t *thd, cpu_mask_t mask) { scheduler::set_cpu_mask(thd, mask); }

void thread_yield()
{
    current()->attributes |= thread_attributes::voluntary_context_switch;
    current()->attributes |= thread_attributes::need_schedule;
    yield_preempt();
}

ExportC void kernel_return() { yield_preempt(); }

ExportC void naos_record_syscall()
{
    if (auto *thread = current(); thread != nullptr)
    {
        thread->in_syscall.store(true, std::memory_order_release);
        thread->syscalls.fetch_add(1, std::memory_order_relaxed);
    }
    if (cpu::current_is_initialized())
        cpu::current().edit_metrics().syscalls.fetch_add(1, std::memory_order_relaxed);
}

namespace
{
bool prepare_signal_return(task::thread_t *thread, regs_t *regs)
{
    if (thread == nullptr || regs == nullptr || thread->process == nullptr || regs->vector == 257)
        return true;
    const bool syscall_origin = regs->vector == 256;
    if (!syscall_origin && (regs->cs & 3) != 3)
        return true;

    for (u32 attempts = 0; attempts < task::max_signal_count; ++attempts)
    {
        task::signal_info_t info{};
        task::signal_action_t action{};
        if (!thread->process->signal_pack.take_pending(thread->signal_block_mask.load(std::memory_order_acquire), info,
                                                       action))
            return true;
        if (info.number <= 0 || info.number >= static_cast<i64>(task::max_signal_count))
            continue;
        if (action.handler == 1)
            continue;
        if (action.handler == 0)
        {
            task::default_signal_handler_for(static_cast<task::signal_num_t>(info.number))(thread->process, &info);
            if (thread->process->attributes.load(std::memory_order_acquire) & task::process_attributes::exiting)
                return false;
            continue;
        }

        if (thread->signal_depth >= task::thread_t::signal_frame_capacity)
        {
            task::signal_info_t fault(task::signal::sigsegv, 0, 0, thread->process->pid, thread->tid, 0);
            task::default_signal_handler_for(task::signal::sigsegv)(thread->process, &fault);
            return false;
        }

        const u64 stack_bottom = reinterpret_cast<u64>(thread->user_stack_bottom);
        const u64 stack_top = reinterpret_cast<u64>(thread->user_stack_top);
        if (regs->rsp < stack_bottom + 128 + sizeof(task::signal_frame::frame_t))
        {
            task::signal_info_t fault(task::signal::sigsegv, 0, 0, thread->process->pid, thread->tid, 0);
            task::default_signal_handler_for(task::signal::sigsegv)(thread->process, &fault);
            return false;
        }

        u64 frame_address = (regs->rsp - 128 - sizeof(task::signal_frame::frame_t)) & ~0xFULL;
        if ((frame_address & 0xFULL) != 8)
            frame_address -= 8;
        if (frame_address < stack_bottom || frame_address + sizeof(task::signal_frame::frame_t) > stack_top)
        {
            task::signal_info_t fault(task::signal::sigsegv, 0, 0, thread->process->pid, thread->tid, 0);
            task::default_signal_handler_for(task::signal::sigsegv)(thread->process, &fault);
            return false;
        }

        task::signal_frame::frame_t frame{};
        frame.restorer = action.restorer;
        frame.info.signo = static_cast<i32>(info.number);
        frame.info.error = static_cast<i32>(info.error);
        frame.info.code = static_cast<i32>(info.code);
        const u64 current_signal_mask = thread->signal_block_mask.load(std::memory_order_acquire);
        task::signal_frame::capture(frame.context, *regs, syscall_origin, current_signal_mask, stack_bottom, stack_top);
        auto &saved = thread->signal_restore[thread->signal_depth];
        saved.regs = *regs;
        saved.user_frame = frame_address;
        saved.signal_mask = current_signal_mask;
        saved.syscall_origin = syscall_origin;
        if (thread->register_info != nullptr && thread->register_info->sse_context != nullptr)
        {
            frame.context.machine.fpregs = frame_address + offsetof(task::signal_frame::frame_t, fpstate);
            memcpy(saved.sse_state, thread->register_info->sse_context, sizeof(saved.sse_state));
            memcpy(frame.fpstate, thread->register_info->sse_context, sizeof(frame.fpstate));
        }
        memcpy(frame.info.payload, &info.pid, sizeof(info.pid));
        memcpy(frame.info.payload + sizeof(info.pid), &info.tid, sizeof(info.tid));
        if (naos::usercopy::copy_to(frame_address, &frame, sizeof(frame)) != NA_STATUS_OK)
        {
            task::signal_info_t fault(task::signal::sigsegv, 0, 0, thread->process->pid, thread->tid, 0);
            task::default_signal_handler_for(task::signal::sigsegv)(thread->process, &fault);
            return false;
        }

        ++thread->signal_depth;
        const u64 signal_bit = 1ULL << info.number;
        thread->signal_block_mask.fetch_or(action.mask, std::memory_order_acq_rel);
        if ((action.flags & 0x40000000U) == 0)
            thread->signal_block_mask.fetch_or(signal_bit, std::memory_order_acq_rel);
        thread->signal_block_mask.fetch_and(~((1ULL << task::signal::sigkill) | (1ULL << task::signal::sigstop)),
                                            std::memory_order_acq_rel);

        if ((action.flags & 0x80000000U) != 0)
            thread->process->signal_pack.reset_action_and_disposition(static_cast<task::signal_num_t>(info.number));

        if (syscall_origin)
            regs->rcx = action.handler;
        else
            regs->rip = action.handler;
        regs->rdi = static_cast<u64>(info.number);
        regs->rsi = 0;
        regs->rdx = 0;
        if ((action.flags & 0x4U) != 0)
        {
            regs->rsi = frame_address + offsetof(task::signal_frame::frame_t, info);
            regs->rdx = frame_address + offsetof(task::signal_frame::frame_t, context);
        }
        regs->rsp = frame_address;
        regs->rax = 0;
        return true;
    }
    return true;
}
} // namespace

ExportC void userland_return(regs_t *regs)
{
    // Keep the scheduler decision and the final return-path state check
    // atomic with respect to local interrupts.  Otherwise another interrupt
    // could mark this thread stopped after the check but before sysret.
    arch::idt::disable();
    for (;;)
    {
        scheduler::schedule();
        auto *thd = current();
        if (thd == nullptr || thd->process == nullptr)
            continue;
        const auto attributes = thd->process->attributes.load(std::memory_order_acquire);
        if (attributes & process_attributes::exiting)
            task::do_exit_thread(0);
        const bool userspace = (attributes & process_attributes::userspace) != 0;
        if (thd->state != thread_state::running || (thd->attributes & thread_attributes::block_to_stop) ||
            (userspace && thd->process->mm_info == nullptr))
            continue;

        // A default signal action can initiate exit or stop the current
        // thread. Complete exit here and recheck stopped threads on resume.
        const bool ready = prepare_signal_return(thd, regs);
        if (thd->process->attributes.load(std::memory_order_acquire) & process_attributes::exiting)
            task::do_exit_thread(0);
        if (!ready || thd->state != thread_state::running || (thd->attributes & thread_attributes::block_to_stop))
            continue;
#if defined(NAOS_KASAN_SHADOW)
        if (userspace && !memory::kasan::reset_kernel_stack_shadow(thd->kernel_stack_top))
            KLOG_PANIC("KASAN could not reset the user kernel stack shadow");
#endif
        if (regs != nullptr && regs->vector == 256)
            thd->in_syscall.store(false, std::memory_order_release);
        return;
    }
}

void set_tcb(thread_t *t, void *p)
{
    t->tcb = p;
    // KLOG_INFO("process {} thread {} set tcb {}", t->process->pid, t->tid, log::hex(p));
    arch::task::update_fs(t);
}

void write_main_stack(thread_t *thread, main_stack_data_t stack)
{
    memory::intrinsic::copy(thread->user_stack_top, &stack, sizeof(stack));
}

} // namespace task
