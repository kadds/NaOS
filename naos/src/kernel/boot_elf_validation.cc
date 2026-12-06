#include "kernel/boot_elf_validation.hpp"

#include "kernel/errno.hpp"
#include "kernel/mm/data_plane.hpp"
#include "kernel/mm/memory.hpp"
#include "kernel/mm/new.hpp"
#include "kernel/mm/vm.hpp"
#include "kernel/task/binary_handle/elf_format.hpp"
#include "naos/abi.h"
#include "naos/generated/system_uapi.h"

namespace boot
{
namespace
{
using bin_handle::elf_format::elf_header_64;
using bin_handle::elf_format::program_64;

na_status_t validate_program_table(naos::data_plane::memory_object &object, const khandle &backing,
                                   const elf_header_64 &header, bool &loader_first)
{
    constexpr u16 et_exec = 2;
    constexpr u16 et_dyn = 3;
    constexpr u16 em_x86_64 = 62;
    using namespace bin_handle::elf_format;

    if (!is_valid(header) || !valid_entry_sizes(header) || header.phnum == 0 || header.phnum > 128 ||
        (header.type != et_exec && header.type != et_dyn) || header.machine != em_x86_64 || header.version != 1)
        return NA_STATUS_INVALID_ARGUMENT;
    if (header.phoff < sizeof(elf_header_64) || header.phoff > object.size())
        return NA_STATUS_INVALID_ARGUMENT;
    const u64 table_bytes = static_cast<u64>(header.phentsize) * header.phnum;
    if (table_bytes > object.size() - header.phoff)
        return NA_STATUS_INVALID_ARGUMENT;
    if (header.shnum != 0)
    {
        if (header.shoff > object.size())
            return NA_STATUS_INVALID_ARGUMENT;
        const u64 section_bytes = static_cast<u64>(header.shentsize) * header.shnum;
        if (section_bytes > object.size() - header.shoff)
            return NA_STATUS_INVALID_ARGUMENT;
    }

    auto *programs =
        static_cast<program_64 *>(memory::KernelCommonAllocatorV->allocate(table_bytes, alignof(program_64)));
    if (programs == nullptr)
        return NA_STATUS_RESOURCE_EXHAUSTED;
    u64 actual = 0;
    if (object.read(header.phoff, reinterpret_cast<byte *>(programs), table_bytes, actual, backing) != NA_STATUS_OK ||
        actual != table_bytes)
    {
        memory::KernelCommonAllocatorV->deallocate(programs);
        return NA_STATUS_IO_ERROR;
    }

    bool has_dynamic = false;
    bool entry_executable = false;
    for (u16 index = 0; index < header.phnum; ++index)
    {
        const auto &program = programs[index];
        if (program.type == program_type::interp ||
            (header.type == et_dyn && (program.type == program_type::tls || program.type == program_type::gnu_relro)))
        {
            memory::KernelCommonAllocatorV->deallocate(programs);
            return NA_STATUS_NOT_SUPPORTED;
        }
        if (program.offset > object.size() || program.file_size > object.size() - program.offset)
        {
            memory::KernelCommonAllocatorV->deallocate(programs);
            return NA_STATUS_INVALID_ARGUMENT;
        }
        if (program.type == program_type::dynamic)
            has_dynamic = true;
        if (program.type != program_type::load)
            continue;
        if ((program.flags & ~7u) != 0 || program.file_size > program.mm_size ||
            (program.align > 1 && ((program.align & (program.align - 1)) != 0 ||
                                   (program.vaddr & (program.align - 1)) != (program.offset & (program.align - 1)))))
        {
            memory::KernelCommonAllocatorV->deallocate(programs);
            return NA_STATUS_INVALID_ARGUMENT;
        }
        const u64 memory_end = program.vaddr + program.mm_size;
        if (memory_end < program.vaddr)
        {
            memory::KernelCommonAllocatorV->deallocate(programs);
            return NA_STATUS_INVALID_ARGUMENT;
        }
        if ((program.flags & 1) != 0 && header.entry >= program.vaddr && header.entry < memory_end)
            entry_executable = true;
    }
    if (!entry_executable || (header.type == et_dyn && !has_dynamic))
    {
        memory::KernelCommonAllocatorV->deallocate(programs);
        return NA_STATUS_INVALID_ARGUMENT;
    }
    if (header.type == et_exec && has_dynamic)
    {
        memory::KernelCommonAllocatorV->deallocate(programs);
        return NA_STATUS_NOT_SUPPORTED;
    }

    loader_first = header.type == et_dyn;
    auto mapping_header = header;
    if (header.type == et_dyn)
    {
        dynamic_image_plan plan{};
        auto range_status =
            plan_et_dyn(header, programs, object.size(), memory::page_size, memory::user_mmap_top_address, plan);
        constexpr u64 minimum_et_dyn_bias = 0x40000000;
        u64 load_bias = 0;
        if (range_status == status::ok)
            range_status = choose_load_bias(plan, minimum_et_dyn_bias, memory::user_mmap_top_address, load_bias);
        if (range_status != status::ok || mapping_header.entry > ~u64(0) - load_bias)
        {
            memory::KernelCommonAllocatorV->deallocate(programs);
            return NA_STATUS_INVALID_ARGUMENT;
        }
        mapping_header.entry += load_bias;
        for (u16 index = 0; index < header.phnum; ++index)
            if (programs[index].type == program_type::load)
            {
                if (programs[index].vaddr > ~u64(0) - load_bias)
                {
                    memory::KernelCommonAllocatorV->deallocate(programs);
                    return NA_STATUS_INVALID_ARGUMENT;
                }
                programs[index].vaddr += load_bias;
            }
    }

    range_vector_t ranges(memory::KernelCommonAllocatorV);
    if (!ranges.ensure(header.phnum))
    {
        memory::KernelCommonAllocatorV->deallocate(programs);
        return NA_STATUS_RESOURCE_EXHAUSTED;
    }
    u64 loaded_max_address = 0;
    const auto range_status = build_load_ranges(mapping_header, programs, ranges, loaded_max_address, nullptr, nullptr,
                                                memory::page_size, memory::user_mmap_top_address);
    memory::KernelCommonAllocatorV->deallocate(programs);
    if (range_status != status::ok || ranges.empty() || loaded_max_address == 0)
        return NA_STATUS_INVALID_ARGUMENT;
    return NA_STATUS_OK;
}
} // namespace

na_status_t validate_sealed_elf(const capability::transferred_resource &image, bool &loader_first)
{
    loader_first = false;
    auto object_handle = image.object().as<naos::data_plane::memory_object>();
    auto *object = object_handle ? &*object_handle : nullptr;
    const auto &meta = image.meta();
    if (object == nullptr || meta.binding != NA_BINDING_MEMORY_OBJECT || meta.scope != NA_SCOPE_MEMORY_OBJECT ||
        !object->immutable() ||
        (meta.protocol_rights & (NA_MEMORY_RIGHT_READ | NA_MEMORY_RIGHT_MAP)) !=
            (NA_MEMORY_RIGHT_READ | NA_MEMORY_RIGHT_MAP) ||
        meta.view_offset != 0 || (meta.view_length != 0 && meta.view_length != object->size()) ||
        object->size() < 128 || object->size() > 64 * 1024 * 1024)
        return NA_STATUS_INVALID_ARGUMENT;

    byte header_bytes[128]{};
    u64 actual = 0;
    if (object->read(0, header_bytes, sizeof(header_bytes), actual, image.object()) != NA_STATUS_OK ||
        actual != sizeof(header_bytes))
        return NA_STATUS_IO_ERROR;
    const auto &header = *reinterpret_cast<const elf_header_64 *>(header_bytes);
    return validate_program_table(*object, image.object(), header, loader_first);
}
} // namespace boot
