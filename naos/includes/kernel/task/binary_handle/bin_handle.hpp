#pragma once
#include "../../types.hpp"
#include "kernel/common.hpp"
#include "kernel/handle.hpp"
#include "kernel/kobject.hpp"

namespace naos::data_plane
{
class memory_object;
} // namespace naos::data_plane

namespace memory::vm
{
class info_t;
} // namespace memory::vm

namespace bin_handle
{
struct execute_info
{
    void *entry_start_address;
    void *stack_top;
    void *stack_bottom;
    void *program_header = nullptr;
    u64 program_header_entry_size = 0;
    u64 program_header_count = 0;
    u64 base_address = 0;
    u64 hwcap = 0;
};
/// Map an ELF executable from its MemoryObject into an unpublished address space.
bool load(const byte *header, handle_t<naos::data_plane::memory_object> &object, const khandle &backing,
          memory::vm::info_t *new_mm_info, execute_info *info, bool loader_stack = false);
} // namespace bin_handle
