#include "kernel/arch/mm.hpp"
#include "kernel/arch/paging.hpp"
#include "kernel/common.hpp"
#include "kernel/early_memory.hpp"
#include "kernel/kernel.hpp"
#include "kernel/log.hpp"
#include "kernel/mm/kasan.hpp"
#include "kernel/mm/memory.hpp"
#include "kernel/mm/new.hpp"
#include "kernel/mm/slab.hpp"
#include "kernel/mm/vm.hpp"
#include "kernel/mm/zone.hpp"
#include "memory_internal.hpp"

KLOG_MODULE(mm);

namespace memory
{

void activate_kasan()
{
#if defined(NAOS_KASAN_SHADOW)
    kasan::activate();
    KLOG_INFO(
        "KASAN access checks active; instrumentation=full-kernel stack-redzones=on use_after_scope=on globals=on");
#endif
}

u64 PhyBootAllocator::current_ptr;
bool PhyBootAllocator::available;

u64 get_max_maped_memory() { return max_memory_maped; }

PhyBootAllocator::PhyBootAllocator() = default;
VirtBootAllocator::VirtBootAllocator() = default;
KernelCommonAllocator::KernelCommonAllocator() = default;

zones::zones(int count, int high_memory_index)
    : high_memory_index_(high_memory_index)
    , count_(count)
{
}

namespace vm
{
vm_allocator::vm_allocator(u64 top, u64 bottom, arch::paging::bootstrap_tag_t)
    : list(memory::VirtBootAllocatorV)
    , range_top(top)
    , range_bottom(bottom)
{
}

info_t::info_t(arch::paging::bootstrap_tag_t)
    : vma_(memory::kernel_mmap_top_address, memory::kernel_mmap_bottom_address, arch::paging::bootstrap_tag)
    , paging_(arch::paging::bootstrap_tag)
    , heap_vm_(nullptr)
    , heap_top_(0)
{
}
} // namespace vm

void PhyBootAllocator::init(u64 base_address)
{
    current_ptr = base_address;
    available = true;
}

void PhyBootAllocator::discard() { available = false; }

void *PhyBootAllocator::allocate(u64 size, u64 align) noexcept
{
    if (unlikely(!available))
        return nullptr;
    const u64 start = (current_ptr + align - 1) & ~(align - 1);
    current_ptr = start + size;
    return reinterpret_cast<void *>(start);
}

void PhyBootAllocator::deallocate(void *) noexcept {}

void *PhyBootAllocator::current_ptr_address() { return reinterpret_cast<void *>(current_ptr); }

void *VirtBootAllocator::allocate(u64 size, u64 align) noexcept
{
    void *const physical = PhyBootAllocator::allocate(size, align);
    if (physical == nullptr)
        return nullptr;
    return reinterpret_cast<void *>(reinterpret_cast<u64>(physical) + linear_addr_offset);
}

void VirtBootAllocator::deallocate(void *) noexcept {}

void *VirtBootAllocator::current_ptr_address()
{
    return reinterpret_cast<void *>(reinterpret_cast<u64>(PhyBootAllocator::current_ptr_address()) +
                                    linear_addr_offset);
}

namespace
{
struct memory_range
{
    phy_addr_t beg;
    phy_addr_t end;

    void set(phy_addr_t begin, phy_addr_t finish)
    {
        beg = begin;
        end = finish;
    }
};

struct detected_zone_counts
{
    int count;
    int high_memory_index;
};

const char *get_type_str(map_type_t type)
{
    switch (type)
    {
        case map_type_t::available:
            return "available";
        case map_type_t::reserved:
            return "reserved";
        case map_type_t::acpi:
            return "acpi";
        case map_type_t::nvs:
            return "nvs";
        case map_type_t::badram:
            return "badram";
        default:
            return "unknown";
    }
}

detected_zone_counts detect_zones(const kernel_start_args *args, memory_range *zones_range, int max_zones_range_count)
{
    kernel_memory_map_item *mm_item = pa2va<kernel_memory_map_item *>(phy_addr_t::from(args->mmap));
    max_memory_available = 0;
    max_memory_maped = 0;
    int zone_count = 0;
    int high_memory_index = -1;

    for (u32 i = 0; i < args->mmap_count; i++, mm_item++)
    {
        KLOG_INFO("Memory map {} type:{} from:{}-{} size:{}bytes -> {}Kib -> {}Mib", i, get_type_str(mm_item->map_type),
                  log::hex(mm_item->addr), log::hex((char *)mm_item->addr + mm_item->len), mm_item->len,
                  mm_item->len >> 10, mm_item->len >> 20);
        if (mm_item->map_type == map_type_t::available)
        {
            phy_addr_t start = align_up(phy_addr_t::from(mm_item->addr), page_size);
            phy_addr_t end = align_down(phy_addr_t::from(mm_item->addr + mm_item->len), page_size);
            if (likely(start >= end))
                continue;

            // Keep the low 1 MiB and firmware-owned memory out of the allocator.
            if (start <= phy_addr_t::from(100000))
                continue;

            start = align_up(start, large_page_size);
            if (zone_count + 1 > max_zones_range_count)
                break;
            const auto trim_for_modules = [&](phy_addr_t begin, phy_addr_t finish) {
                while (begin < finish)
                {
                    const u64 span = finish - begin;
                    const u64 pages = span / (page_size + sizeof(page));
                    if (pages <= 1)
                        return begin;
                    const phy_addr_t array_begin = finish - (pages - 1) * sizeof(page);
                    bool overlap = false;
                    phy_addr_t trim_to = finish;
                    const auto consider_reserved = [&](phy_addr_t reserved_begin, phy_addr_t reserved_end) {
                        if (reserved_begin < finish && reserved_end > array_begin)
                        {
                            overlap = true;
                            if (reserved_begin > begin && reserved_begin < trim_to)
                                trim_to = reserved_begin;
                        }
                    };
                    consider_reserved(align_down(phy_addr_t::from(args->kernel_base), page_size),
                                      align_up(phy_addr_t::from(args->kernel_base + args->kernel_size), page_size));
                    consider_reserved(align_down(phy_addr_t::from(args->data_base), page_size),
                                      align_up(phy_addr_t::from(args->data_base + args->data_size), page_size));
                    for (u64 module_index = 0; module_index < args->boot_module_count; ++module_index)
                    {
                        const auto &module = args->boot_modules[module_index];
                        if (module.size == 0)
                            continue;
                        consider_reserved(align_down(phy_addr_t::from(module.start), page_size),
                                          align_up(phy_addr_t::from(module.start + module.size), page_size));
                    }
                    if (!overlap)
                        return finish;
                    if (trim_to <= begin || trim_to >= finish)
                        return begin;
                    finish = trim_to;
                }
                return finish;
            };
            end = trim_for_modules(start, end);
            const i64 length = end - start;
            if (length <= static_cast<i64>(memory::page_size) * 2)
                continue;
            if (start > phy_addr_t::from(0xFFFF'FFFF))
                high_memory_index = zone_count;

            max_memory_available += length;
            zones_range[zone_count].set(start, end);
            ++zone_count;
        }
        if (mm_item->addr + mm_item->len > max_memory_maped)
            max_memory_maped = mm_item->addr + mm_item->len;
    }

    KLOG_INFO("Memory available {}bytes -> {}Kib -> {}Mib -> {}Gib", max_memory_available, max_memory_available >> 10,
              max_memory_available >> 20, max_memory_available >> 30);
    if (max_memory_available < 0x1000000)
        KLOG_PANIC("Too few memory to boot");
    if (high_memory_index == -1)
        high_memory_index = zone_count;
    return {zone_count, high_memory_index};
}

memory_range result_range[max_memory_range_support];
} // namespace

void init(kernel_start_args *args, u64 fix_memory_limit)
{
    if (args->mmap_count == 0)
        KLOG_PANIC("memory map shouldn't empty");

    PhyBootAllocator::init(args->data_base + args->data_size);
    VirtBootAllocator boot_allocator;
    VirtBootAllocatorV = BootstrapNew<VirtBootAllocator>(&boot_allocator);
    PhyBootAllocatorV = BootstrapNew<PhyBootAllocator>(&boot_allocator);

    phy_addr_t start_data = align_down(phy_addr_t::from(args->data_base), page_size);
    phy_addr_t end_data = phy_addr_t::from(PhyBootAllocator::current_ptr_address());

    const char *cmdline = reinterpret_cast<const char *>(args->command_line);
    const u64 cmdline_length = bootstrap::length(cmdline) + 1;
    auto *cmdline_copy = reinterpret_cast<byte *>(boot_allocator.allocate(cmdline_length, 1));
    bootstrap::copy(cmdline_copy, cmdline, cmdline_length);
    args->command_line = reinterpret_cast<u64>(va2pa(cmdline_copy).get());

    const char *bootloader = reinterpret_cast<const char *>(args->boot_loader_name);
    const u64 bootloader_length = bootstrap::length(bootloader) + 1;
    auto *bootloader_copy = reinterpret_cast<byte *>(boot_allocator.allocate(bootloader_length, 1));
    bootstrap::copy(bootloader_copy, bootloader, bootloader_length);
    args->boot_loader_name = reinterpret_cast<u64>(va2pa(bootloader_copy).get());

    const phy_addr_t start_kernel = align_down(phy_addr_t::from(args->kernel_base), page_size);
    const phy_addr_t end_kernel = align_up(phy_addr_t::from(args->kernel_base) + args->kernel_size, page_size);
    if (start_data < end_kernel)
    {
        start_data = end_kernel;
        KLOG_WARN("Data space is in kernel code space");
        if (end_data < start_data)
            end_data = start_data;
    }

    const auto detected = detect_zones(args, result_range, max_memory_range_support);
    const int zone_count = detected.count;
    const int high_memory_index = detected.high_memory_index;

    global_zones = static_cast<zones *>(boot_allocator.allocate(sizeof(zones) + zone_count * sizeof(zone), 8));
    global_zones = new (global_zones) zones(zone_count, high_memory_index);

    auto end_used_memory_address = reinterpret_cast<char *>(boot_allocator.current_ptr_address()) + page_size * 4;
    end_used_memory_address = align_up(end_used_memory_address, page_size);

    for (int zone_id = 0; zone_id < high_memory_index; ++zone_id)
    {
        const auto range = result_range[zone_id];
        auto *current_zone = new (global_zones->at(zone_id)) zone(range.beg, range.end, nullptr, nullptr);
        KLOG_DEBUG("Memory zone index {}, {}-{} num of page {}", zone_id, log::hex(range.beg.get()),
                   log::hex(range.end.get()), current_zone->total_pages());
    }

    global_zones->tag_alloc(phy_addr_t::from(0x100000), va2pa(end_used_memory_address));
    for (u64 index = 0; index < args->boot_module_count; ++index)
    {
        const auto &module = args->boot_modules[index];
        if (module.size == 0)
            continue;
        const auto module_start = align_down(phy_addr_t::from(module.start), page_size);
        const auto module_end = align_up(phy_addr_t::from(module.start + module.size), page_size);
        global_zones->tag_alloc(module_start, module_end);
    }

    KernelCommonAllocatorV = BootstrapNew<KernelCommonAllocator>(VirtBootAllocatorV);
    KernelBuddyAllocatorV = global_zones;
    kernel_vm_info = BootstrapNew<vm::info_t>(VirtBootAllocatorV, arch::paging::bootstrap_tag);

    PhyBootAllocatorV->discard();
    kassert(VirtBootAllocatorV->current_ptr_address() <= end_used_memory_address, "BootAllocator is Out of memory");
}

void init2()
{
    for (int zone_id = global_zones->high_memory_index(); zone_id < global_zones->zone_count(); ++zone_id)
    {
        const auto range = result_range[zone_id];
        auto *current_zone = new (global_zones->at(zone_id)) zone(range.beg, range.end, nullptr, nullptr);
        KLOG_DEBUG("Memory zone index {}, {}-{} num of page {}", zone_id, log::hex(range.beg.get()),
                   log::hex(range.end.get()), current_zone->total_pages());
    }
    global_zones->set_high_memory_init();
#if defined(NAOS_KASAN_SHADOW)
    kasan::initialize_shadow();
#endif
    global_zones->initialize_runtime_allocators();
    for (u32 index = 0; index < kmalloc_fixed_slab_count; ++index)
    {
        auto &cache = kmalloc_fixed_slab_size[index];
        cache.group = New<slab_group>(KernelBuddyAllocatorV, cache.size, cache.name, 8, 0, true, index);
    }
    kernel_vm_info->initialize_runtime_vma();
    KernelVirtualAllocatorV = New<KernelVirtualAllocator>(KernelBuddyAllocatorV);
    MemoryAllocatorV = New<MemoryAllocator>(KernelBuddyAllocatorV);
    global_kmalloc_slab_domain = New<slab_cache_pool>(KernelCommonAllocatorV);
    global_dma_slab_domain = New<slab_cache_pool>(KernelCommonAllocatorV);
    global_object_slab_domain = New<slab_cache_pool>(KernelCommonAllocatorV);
    global_acpi_slab_domain = New<slab_cache_pool>(KernelCommonAllocatorV);
#if defined(NAOS_KASAN_SHADOW)
    static_init();
    kasan::finalize_global_initialization();
    for (auto &cache : kmalloc_fixed_slab_size)
        cache.group->initialize_shadow_tracking();
#endif
}

} // namespace memory
