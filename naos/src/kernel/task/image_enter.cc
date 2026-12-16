#include "kernel/arch/klib.hpp"
#include "kernel/arch/mm.hpp"
#include "kernel/mm/data_plane.hpp"
#include "kernel/mm/vm.hpp"
#include "kernel/task.hpp"
#include "kernel/ucontext.hpp"
#include "naos/abi.h"

namespace task
{
namespace
{
bool vma_covers(memory::vm::vm_allocator::list_t &vmas, u64 start, u64 end, u64 required, u64 forbidden)
{
    const auto it = vmas.upper_find(memory::vm::vm_t(start, start, 0));
    return it != vmas.end() && it->start <= start && end <= it->end &&
           it->method != memory::vm::page_fault_method::unmapping && (it->flags & required) == required &&
           (it->flags & forbidden) == 0;
}

bool vma_covers_object(memory::vm::vm_allocator::list_t &vmas, u64 start, u64 end, u64 required,
                       const naos::data_plane::memory_object *expected_object)
{
    const auto it = vmas.upper_find(memory::vm::vm_t(start, start, 0));
    if (it == vmas.end() || it->start > start || end > it->end ||
        it->method != memory::vm::page_fault_method::memory_object || (it->flags & required) != required ||
        (it->flags & memory::vm::flags::writeable) != 0 || it->user_data == 0)
        return false;
    const auto *mapping = reinterpret_cast<const memory::vm::map_t *>(it->user_data);
    return expected_object != nullptr && mapping->memory_object == expected_object;
}
} // namespace

na_status_t image_enter(const na_image_enter_frame_t &frame)
{
    if (frame.struct_size != sizeof(frame) || frame.flags != 0 || frame.loader_generation == 0 ||
        !is_user_space_pointer(frame.entry) || frame.stack_size == 0 ||
        frame.stack_size > memory::user_stack_maximum_size ||
        ((frame.stack_base | frame.stack_size) & (memory::page_size - 1)) != 0 ||
        !is_user_space_range(frame.stack_base, frame.stack_size) || (frame.stack_pointer & 15) != 0)
    {
        return NA_STATUS_INVALID_ARGUMENT;
    }

    const u64 stack_end = frame.stack_base + frame.stack_size;
    if (frame.stack_pointer <= frame.stack_base || frame.stack_pointer >= stack_end)
    {
        return NA_STATUS_INVALID_ARGUMENT;
    }
    if (frame.thread_pointer == 0 || (frame.thread_pointer & 15) != 0 ||
        !is_user_space_range(frame.thread_pointer, sizeof(naos_tls_abi_v1_t)))
    {
        return NA_STATUS_INVALID_ARGUMENT;
    }

    auto *thread = current();
    if (thread == nullptr || thread->process == nullptr)
        return NA_STATUS_ACCESS_DENIED;
    auto *process = thread->process;

    khandle sealed_image;
    u64 loader_stack_base = 0;
    u64 loader_stack_size = 0;
    {
        uctx::RawSpinLockUninterruptibleContext threads_guard(process->thread_list_lock);
        const auto attributes = process->attributes.load(std::memory_order_acquire);
        if ((attributes & process_attributes::userspace) == 0 || (attributes & process_attributes::exiting) != 0 ||
            process->mm_info == nullptr || process->main_thread != thread ||
            process->thread_count.load(std::memory_order_acquire) != 1 ||
            process->loader_generation.load(std::memory_order_acquire) != frame.loader_generation)
            return NA_STATUS_ACCESS_DENIED;

        auto &vma = static_cast<memory::vm::info_t *>(process->mm_info)->vma();
        uctx::RawReadLockUninterruptibleContext vma_guard(vma.get_lock());
        auto &vmas = vma.get_list();
        namespace vf = memory::vm::flags;
        const bool entry_mapped =
            vma_covers(vmas, frame.entry, frame.entry + 1, vf::user_mode | vf::executeable, vf::writeable);
        const bool stack_mapped = vma_covers(vmas, frame.stack_base, stack_end,
                                             vf::user_mode | vf::readable | vf::writeable, vf::executeable);
        if (!entry_mapped || !stack_mapped)
        {
            return NA_STATUS_INVALID_ARGUMENT;
        }
        if (frame.thread_pointer != reinterpret_cast<u64>(thread->tcb) ||
            !vma_covers(vmas, frame.thread_pointer, frame.thread_pointer + sizeof(naos_tls_abi_v1_t),
                        vf::user_mode | vf::readable | vf::writeable, vf::executeable))
        {
            return NA_STATUS_INVALID_ARGUMENT;
        }
        if (process->managed_main_image)
        {
            auto expected_image_handle = process->managed_main_image.as<naos::data_plane::memory_object>();
            auto *expected_image = expected_image_handle ? &*expected_image_handle : nullptr;
            if (!vma_covers_object(vmas, frame.entry, frame.entry + 1, vf::user_mode | vf::executeable, expected_image))
                return NA_STATUS_ACCESS_DENIED;
        }

        // Commit only after all validation succeeds. Failed calls leave the
        // generation armed and preserve the loader's stack and TLS.
        u64 generation = frame.loader_generation;
        if (!process->loader_generation.compare_exchange_strong(generation, 0, std::memory_order_acq_rel))
            return NA_STATUS_ACCESS_DENIED;
        sealed_image = std::move(process->managed_main_image);
        loader_stack_base = reinterpret_cast<u64>(thread->user_stack_bottom);
        loader_stack_size = reinterpret_cast<u64>(thread->user_stack_top) - loader_stack_base;
        thread->user_stack_bottom = reinterpret_cast<void *>(frame.stack_base);
        thread->user_stack_top = reinterpret_cast<void *>(stack_end);
    }
    sealed_image = {};
    if (loader_stack_size != 0)
        static_cast<memory::vm::info_t *>(process->mm_info)->unmap(loader_stack_base, loader_stack_size);

    // The arch entry preserves the installed FS base and does not return to the
    // syscall frame, so all guards must have left their scopes.
    task::enter_userland(thread, stack_end - frame.stack_pointer, reinterpret_cast<void *>(frame.entry),
                         frame.stack_pointer, nullptr);
    __builtin_unreachable();
}
} // namespace task
