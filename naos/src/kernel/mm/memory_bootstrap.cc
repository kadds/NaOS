#include "kernel/arch/mm.hpp"
#include "kernel/arch/paging.hpp"
#include "kernel/common.hpp"
#include "kernel/early_memory.hpp"
#include "kernel/kernel.hpp"
#include "kernel/log.hpp"
#include "kernel/mm/kasan.hpp"
#include "kernel/mm/memblock.hpp"
#include "kernel/mm/memory.hpp"
#include "kernel/mm/new.hpp"
#include "kernel/mm/slab.hpp"
#include "kernel/mm/vm.hpp"
#include "kernel/mm/vmemmap.hpp"
#include "kernel/mm/zone.hpp"
#include "memory_internal.hpp"

KLOG_MODULE(mm);

namespace memory
{

namespace
{
alignas(alignof(zones)) byte global_zones_storage[sizeof(zones)];

class memblock_boot_allocator final : public freelibcxx::Allocator
{
  public:
    void *allocate(u64 size, u64 align) noexcept override
    {
        return memblock_alloc_virt(size, align < page_size ? page_size : align, memblock_dma32_limit);
    }
    void deallocate(void *) noexcept override {}
};

alignas(alignof(memblock_boot_allocator)) byte bootstrap_vma_allocator_storage[sizeof(memblock_boot_allocator)];
memblock_boot_allocator *bootstrap_vma_allocator = nullptr;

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

void init_bootstrap_page_table_metadata(arch::paging::page_table_t &paging) noexcept
{
    constexpr u64 addr_mask = 0xF'FFFF'FFFF'F000ULL;
    auto *const pml4 = paging.get_page_addr();
    auto init_pt_page = [](void *table_va, u16 entries) {
        page *const p = va_to_page(table_va);
        if (p == nullptr)
            return;
        pt_page_view(p).init(entries);
        p->set_category(physical_page_category::page_tables);
        p->init_ref(1);
    };

    u16 pml4_entries = 0;
    for (int i = 0; i < 512; ++i)
    {
        auto &pml4e = (*pml4)[i];
        if (!pml4e.is_present())
            continue;
        ++pml4_entries;

        auto *const pdpt = pa2va<arch::paging::pdpt *>(phy_addr_t::from(pml4e.data & addr_mask));
        u16 pdpt_entries = 0;
        for (int j = 0; j < 512; ++j)
        {
            auto &pdpe = (*pdpt)[j];
            if (!pdpe.is_present())
                continue;
            ++pdpt_entries;
            if (pdpe.is_big_page())
                continue;

            auto *const pdt = pa2va<arch::paging::pdt *>(phy_addr_t::from(pdpe.data & addr_mask));
            u16 pdt_entries = 0;
            for (int k = 0; k < 512; ++k)
            {
                auto &pde = (*pdt)[k];
                if (!pde.is_present())
                    continue;
                ++pdt_entries;
                if (pde.is_big_page())
                    continue;

                auto *const pt = pa2va<arch::paging::pt *>(phy_addr_t::from(pde.data & addr_mask));
                u16 pt_entries = 0;
                for (int l = 0; l < 512; ++l)
                {
                    if ((*pt)[l].is_present())
                        ++pt_entries;
                }
                init_pt_page(pt, pt_entries);
            }
            init_pt_page(pdt, pdt_entries);
        }
        init_pt_page(pdpt, pdpt_entries);
    }
    init_pt_page(pml4, pml4_entries);
}
} // namespace

void activate_kasan()
{
#if defined(NAOS_KASAN_SHADOW)
    kasan::activate();
    KLOG_INFO(
        "KASAN access checks active; instrumentation=full-kernel stack-redzones=on use_after_scope=on globals=on");
#endif
}

u64 get_max_maped_memory() { return max_memory_maped; }

namespace vm
{
vm_allocator::vm_allocator(u64 top, u64 bottom, arch::paging::bootstrap_tag_t)
    : list(bootstrap_vma_allocator)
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

void init(kernel_start_args *args, u64 fix_memory_limit)
{
    (void)fix_memory_limit;
    if (args->mmap_count == 0)
        KLOG_PANIC("memory map shouldn't empty");

    memblock_init();
    memblock_add_reserved(0, 0x100000); // Low 1 MiB

    const auto *mm_item = pa2va<const kernel_memory_map_item *>(phy_addr_t::from(args->mmap));
    max_memory_available = 0;
    max_memory_maped = 0;

    for (u32 i = 0; i < args->mmap_count; ++i, ++mm_item)
    {
        KLOG_INFO("Memory map {} type:{} from:{}-{} size:{}bytes -> {}Kib -> {}Mib", i, get_type_str(mm_item->map_type),
                  log::hex(mm_item->addr), log::hex(mm_item->addr + mm_item->len), mm_item->len, mm_item->len >> 10,
                  mm_item->len >> 20);
        if (mm_item->map_type == map_type_t::available)
        {
            if (!memblock_add_memory(mm_item->addr, mm_item->len))
                KLOG_WARN("memblock memory table full, skipping range {}-{}", log::hex(mm_item->addr),
                          log::hex(mm_item->addr + mm_item->len));
        }
        if (mm_item->addr + mm_item->len > max_memory_maped)
            max_memory_maped = mm_item->addr + mm_item->len;
    }

    max_memory_available = memblock_total_memory_bytes();
    KLOG_INFO("Memory available {}bytes -> {}Kib -> {}Mib -> {}Gib", max_memory_available, max_memory_available >> 10,
              max_memory_available >> 20, max_memory_available >> 30);
    if (max_memory_available < 0x1000000)
        KLOG_PANIC("Too few memory to boot");

    // Reserve kernel image, boot data, and all boot modules.
    memblock_add_reserved(args->kernel_base, args->kernel_size);
    memblock_add_reserved(args->data_base, args->data_size);
    for (u64 index = 0; index < args->boot_module_count; ++index)
    {
        const auto &module = args->boot_modules[index];
        if (module.size == 0)
            continue;
        memblock_add_reserved(module.start, module.size);
    }

    // Copy cmdline and bootloader name into reserved low-4GiB RAM.
    const char *cmdline = reinterpret_cast<const char *>(args->command_line);
    const u64 cmdline_length = bootstrap::length(cmdline) + 1;
    auto *cmdline_copy = static_cast<byte *>(memblock_alloc_virt(cmdline_length, page_size, memblock_dma32_limit));
    if (cmdline_copy == nullptr)
        KLOG_PANIC("memblock allocation failed for command_line");
    bootstrap::copy(cmdline_copy, cmdline, cmdline_length);
    args->command_line = reinterpret_cast<u64>(va2pa(cmdline_copy).get());

    const char *bootloader = reinterpret_cast<const char *>(args->boot_loader_name);
    const u64 bootloader_length = bootstrap::length(bootloader) + 1;
    auto *bootloader_copy =
        static_cast<byte *>(memblock_alloc_virt(bootloader_length, page_size, memblock_dma32_limit));
    if (bootloader_copy == nullptr)
        KLOG_PANIC("memblock allocation failed for boot_loader_name");
    bootstrap::copy(bootloader_copy, bootloader, bootloader_length);
    args->boot_loader_name = reinterpret_cast<u64>(va2pa(bootloader_copy).get());

    // Allocate bootstrap kernel_vm_info (paging_ allocates PML4 via memblock).
    bootstrap_vma_allocator = new (bootstrap_vma_allocator_storage) memblock_boot_allocator();
    void *const vm_storage = memblock_alloc_virt(sizeof(vm::info_t), page_size, memblock_dma32_limit);
    if (vm_storage == nullptr)
        KLOG_PANIC("memblock allocation failed for kernel_vm_info");
    kernel_vm_info = new (vm_storage) vm::info_t(arch::paging::bootstrap_tag);

    void *const alloc_storage = memblock_alloc_virt(sizeof(KernelAllocator), page_size, memblock_dma32_limit);
    if (alloc_storage == nullptr)
        KLOG_PANIC("memblock allocation failed for KernelAllocator");
    KernelAllocatorV = new (alloc_storage) KernelAllocator();
}

void init2()
{
    global_zones = new (global_zones_storage) zones();
    global_zones->build_from_memblock();

#if defined(NAOS_KASAN_SHADOW)
    kasan::initialize_shadow();
#endif

    global_zones->initialize_runtime_allocators();
    init_bootstrap_page_table_metadata(kernel_vm_info->paging());
    memblock_freeze();

    for (u32 index = 0; index < kmalloc_fixed_slab_count; ++index)
    {
        auto &entry = kmalloc_fixed_slab_size[index];
        const u64 nat_align = entry.size & (~entry.size + 1);
        entry.cache = create_slab_cache(entry.name, entry.size, nat_align < 8 ? 8 : nat_align, 0);
    }
    kernel_vm_info->initialize_runtime_vma();
#if defined(NAOS_KASAN_SHADOW)
    static_init();
    kasan::finalize_global_initialization();
    for (auto &entry : kmalloc_fixed_slab_size)
        entry.cache->initialize_shadow_tracking();
#endif
}

} // namespace memory
