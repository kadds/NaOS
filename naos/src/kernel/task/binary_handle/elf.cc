#include "freelibcxx/vector.hpp"
#include "kernel/arch/mm.hpp"
#include "kernel/arch/paging.hpp"
#include "kernel/arch/task.hpp"
#include "kernel/cpu.hpp"
#include "kernel/log.hpp"
#include "kernel/mm/data_plane.hpp"
#include "kernel/mm/memory.hpp"
#include "kernel/mm/new.hpp"
#include "kernel/mm/vm.hpp"
#include "kernel/task.hpp"
#include "kernel/task/binary_handle/bin_handle.hpp"
#include "kernel/task/binary_handle/elf_format.hpp"
#include <cstdint>
#include <utility>

KLOG_MODULE(task);
namespace bin_handle
{
namespace
{

using elf_format::elf_header_64;
using elf_format::program_64;

flag_t paging_flags_of(u32 p_flags)
{
    using namespace memory::vm;
    flag_t flag = flags::user_mode;
    if (p_flags & 1)
        flag |= flags::executeable;
    if (p_flags & 2)
        flag |= flags::writeable;
    if (p_flags & 4)
        flag |= flags::readable;
    return flag;
}

const char *admission_status_name(elf_format::status status)
{
    switch (status)
    {
        case elf_format::status::ok:
            break;
        case elf_format::status::bad_ident:
            return "invalid ident";
        case elf_format::status::bad_entry_sizes:
            return "invalid shentsize/phentsize";
        case elf_format::status::bad_program_table:
            return "invalid program header extent";
        case elf_format::status::bad_segment_offset:
            return "segment offset misaligned";
        case elf_format::status::segment_out_of_range:
            return "segment outside user range";
        case elf_format::status::bad_segment_order:
            return "overlapping segments cannot merge";
        case elf_format::status::unsupported_type:
            return "unsupported ELF type";
        case elf_format::status::unsupported_machine:
            return "unsupported ELF machine";
        case elf_format::status::bad_elf_version:
            return "unsupported ELF version";
        case elf_format::status::bad_segment_alignment:
            return "invalid segment alignment";
        case elf_format::status::bad_segment_size:
            return "invalid segment sizes";
        case elf_format::status::writable_executable_segment:
            return "writable executable segment";
        case elf_format::status::no_load_segments:
            return "no loadable segments";
        case elf_format::status::entry_not_executable:
            return "entry is not executable";
        case elf_format::status::load_bias_out_of_range:
            return "load bias is out of range";
    }
    return "unknown";
}

} // namespace

bool load(const byte *header, handle_t<naos::data_plane::memory_object> &object, const khandle &backing,
          memory::vm::info_t *new_mm_info, execute_info *info, bool loader_stack)
{
    auto &vma = new_mm_info->vma();
    const auto *elf = reinterpret_cast<const elf_header_64 *>(header);

    constexpr u16 et_dyn = 3;
    constexpr u16 em_x86_64 = 62;

    auto admission = elf_format::status::ok;
    if (!elf_format::is_valid(*elf))
        admission = elf_format::status::bad_ident;
    else if (!elf_format::valid_entry_sizes(*elf) || elf->phnum == 0 || elf->phnum > 128)
        admission = elf_format::status::bad_entry_sizes;
    else if (elf->type != et_dyn)
        admission = elf_format::status::unsupported_type;
    else if (elf->machine != em_x86_64)
        admission = elf_format::status::unsupported_machine;
    else if (elf->version != 1)
        admission = elf_format::status::bad_elf_version;
    if (admission != elf_format::status::ok)
    {
        KLOG_WARN("invalid ELF {}: {:x} {:x} {:x} {:x}", admission_status_name(admission), elf->ident[0], elf->ident[1],
                  elf->ident[2], elf->ident[3]);
        return false;
    }

    const u64 program_table_bytes = static_cast<u64>(elf->phentsize) * elf->phnum;
    auto *programs =
        static_cast<program_64 *>(memory::MemoryAllocatorV->allocate(program_table_bytes, alignof(program_64)));
    if (programs == nullptr)
        return false;
    u64 actual = 0;
    if (object->read(elf->phoff, reinterpret_cast<byte *>(programs), program_table_bytes, actual, backing) !=
            NA_STATUS_OK ||
        actual != program_table_bytes)
    {
        memory::MemoryAllocatorV->deallocate(programs);
        return false;
    }

    elf_format::range_vector_t ranges(memory::KernelCommonAllocatorV);
    ranges.ensure(8);
    u64 loaded_max_address = 0;
    u64 program_header_vaddr = 0;
    bool program_header_found = false;
    auto mapping_header = *elf;
    memory::vm::vm_allocator::span_reservation_t reservation;
    bool has_reservation = false;

    if (elf->type == et_dyn)
    {
        elf_format::dynamic_image_plan plan{};
        auto range_status = elf_format::plan_et_dyn(*elf, programs, object->size(), memory::page_size,
                                                    memory::user_mmap_top_address, plan);
        constexpr u64 minimum_et_dyn_bias = 0x40000000;
        u64 load_bias = 0;
        if (range_status == elf_format::status::ok)
            range_status =
                elf_format::choose_load_bias(plan, minimum_et_dyn_bias, memory::user_mmap_top_address, load_bias);
        if (range_status != elf_format::status::ok)
        {
            KLOG_WARN("ET_DYN image rejected: {}", admission_status_name(range_status));
            memory::MemoryAllocatorV->deallocate(programs);
            return false;
        }
        const u64 image_start = load_bias + plan.image_start;
        const u64 image_end = load_bias + plan.image_end;
        if (!vma.reserve_span(image_start, image_end, reservation))
        {
            KLOG_WARN("ET_DYN image span {}-{} is unavailable", log::hex(image_start), log::hex(image_end));
            memory::MemoryAllocatorV->deallocate(programs);
            return false;
        }
        has_reservation = true;

        // This is the unpublished address space for a new process/exec. It has
        // no user mappings yet; every exact PT_LOAD placement is completed
        // before the address space is installed on a runnable process. A failed
        // load discards this entire mm_info in the caller.
        for (uint16_t index = 0; index < elf->phnum; ++index)
        {
            if (programs[index].type != elf_format::program_type::load)
                continue;
            programs[index].vaddr += load_bias;
        }
        mapping_header.entry += load_bias;
    }

    const auto range_status =
        elf_format::build_load_ranges(mapping_header, programs, ranges, loaded_max_address, &program_header_vaddr,
                                      &program_header_found, memory::page_size, memory::user_mmap_top_address);
    if (range_status != elf_format::status::ok)
    {
        KLOG_WARN("ELF program headers rejected: {}", admission_status_name(range_status));
        memory::MemoryAllocatorV->deallocate(programs);
        return false;
    }
    if (elf->type == et_dyn && !program_header_found)
    {
        KLOG_WARN("ET_DYN program header table is not mapped");
        memory::MemoryAllocatorV->deallocate(programs);
        return false;
    }

    info->program_header = program_header_found ? reinterpret_cast<void *>(program_header_vaddr) : nullptr;
    info->program_header_entry_size = elf->phentsize;
    info->program_header_count = elf->phnum;
    // This image is the initial executable, not a separate PT_INTERP image;
    // AT_BASE therefore remains zero even when the ET_DYN main image is biased.
    info->base_address = 0;
    info->hwcap = 0;

    bool mapped_all = true;
    for (const auto &item : ranges)
    {
        if (!mapped_all)
            break;
        // Each mapping retains its own backing reference. Writable segments
        // use private pages, while eligible read-only ranges can share frames.
        auto flags = paging_flags_of(item.p_flags);
        if ((flags & memory::vm::flags::executeable) && object->immutable())
            flags |= memory::vm::flags::image_source;
        if ((flags & memory::vm::flags::writeable) == 0)
            flags |= memory::vm::flags::shared;
        const bool mapped =
            has_reservation
                ? new_mm_info->map_memory_object_reserved(item.start, backing, &*object, item.object_offset, 0,
                                                          item.data_length, item.map_length(), flags, reservation)
                : new_mm_info->map_memory_object(item.start, backing, &*object, item.object_offset, 0, item.data_length,
                                                 item.map_length(), flags) != nullptr;
        if (!mapped)
        {
            KLOG_WARN("map {}-{} fail", log::hex(item.start), log::hex(item.end));
            mapped_all = false;
        }
    }
    if (has_reservation && !vma.finish_reservation(reservation))
    {
        KLOG_WARN("ET_DYN image span reservation could not be finalized");
        mapped_all = false;
    }
    memory::MemoryAllocatorV->deallocate(programs);
    if (!mapped_all)
        return false;

    if (loaded_max_address == 0)
    {
        KLOG_WARN("loaded max address is zero");
        return false;
    }
    u64 brk_beg = ((loaded_max_address + memory::page_size - 1) & ~(memory::page_size - 1));

    if (!new_mm_info->init_brk(brk_beg))
    {
        KLOG_WARN("alloc brk fail");
        return false;
    }

    namespace vm = memory::vm;
    constexpr u64 stack_flags =
        vm::flags::readable | vm::flags::writeable | vm::flags::expand | vm::flags::user_mode | vm::flags::user_stack;
    // The loader starts before the main program reserves its linked address.
    // Keep its temporary stack clear of the ordinary executable range.
    constexpr u64 loader_stack_top = memory::user_mmap_top_address - memory::page_size;
    const auto *stack_vm =
        loader_stack ? vma.add_map(loader_stack_top - memory::user_stack_size, loader_stack_top, stack_flags,
                                   vm::page_fault_method::common, 0)
                     : vma.allocate_map(memory::user_stack_maximum_size, stack_flags, vm::page_fault_method::common, 0);

    if (stack_vm == nullptr)
    {
        KLOG_WARN("empty start_vm");
        return false;
    }

    info->stack_top = (void *)stack_vm->end;
    info->stack_bottom = (void *)stack_vm->start;
    info->entry_start_address = (void *)mapping_header.entry;

    return true;
}

} // namespace bin_handle
