#include "kernel/mm/memory.hpp"
#include "kernel/arch/cpu.hpp"
#include "kernel/arch/exception.hpp"
#include "kernel/arch/klib.hpp"
#include "kernel/arch/mm.hpp"
#include "kernel/arch/paging.hpp"
#include "kernel/common.hpp"
#include "kernel/irq.hpp"
#include "kernel/kernel.hpp"
#include "kernel/lock.hpp"
#include "kernel/log.hpp"
#include "kernel/mm/dma_metrics.hpp"
#include "kernel/mm/io_mapping_allocator.hpp"
#include "kernel/mm/kasan.hpp"
#include "kernel/mm/msg_queue.hpp"
#include "kernel/mm/new.hpp"
#include "kernel/mm/reclaim.hpp"
#include "kernel/mm/slab.hpp"
#include "kernel/mm/vm.hpp"
#include "kernel/mm/vmemmap.hpp"
#include "kernel/mm/zone.hpp"
#include "kernel/task.hpp"
#include "kernel/ucontext.hpp"
#include "memory_internal.hpp"
#include <atomic>

KLOG_MODULE(mm);

namespace memory
{

KernelAllocator *KernelAllocatorV;

lock::spinlock_t kernel_vmalloc_paging_lock;

u64 max_memory_available;
u64 max_memory_maped;
u64 limit;
zones *global_zones;

vm::info_t *kernel_vm_info;

// 25 compact fixed slab classes (8 B .. 4096 B). >4 KiB..128 KiB routes to Buddy Tier 2.
constinit kmalloc_t kmalloc_fixed_slab_size[kmalloc_fixed_slab_count] = {
    {8, "kmalloc-8", nullptr},       {16, "kmalloc-16", nullptr},     {24, "kmalloc-24", nullptr},
    {32, "kmalloc-32", nullptr},     {40, "kmalloc-40", nullptr},     {48, "kmalloc-48", nullptr},
    {56, "kmalloc-56", nullptr},     {64, "kmalloc-64", nullptr},     {80, "kmalloc-80", nullptr},
    {96, "kmalloc-96", nullptr},     {112, "kmalloc-112", nullptr},   {128, "kmalloc-128", nullptr},
    {160, "kmalloc-160", nullptr},   {192, "kmalloc-192", nullptr},   {256, "kmalloc-256", nullptr},
    {384, "kmalloc-384", nullptr},   {448, "kmalloc-448", nullptr},   {512, "kmalloc-512", nullptr},
    {768, "kmalloc-768", nullptr},   {960, "kmalloc-960", nullptr},   {1024, "kmalloc-1024", nullptr},
    {1536, "kmalloc-1536", nullptr}, {2048, "kmalloc-2048", nullptr}, {3072, "kmalloc-3072", nullptr},
    {4096, "kmalloc-4096", nullptr},
};

namespace
{
constexpr u64 kmalloc_slab_max = 4096;
constexpr u64 kmalloc_buddy_max = memory_size_kb(128); // order 5

// O(1) lookup table for effective_size in [0, 256] indexed by (effective_size + 7) >> 3.
constexpr u8 small_class_lut[33] = {
    0,  // 0
    0,  // 1..8 -> 8
    1,  // 9..16 -> 16
    2,  // 17..24 -> 24
    3,  // 25..32 -> 32
    4,  // 33..40 -> 40
    5,  // 41..48 -> 48
    6,  // 49..56 -> 56
    7,  // 57..64 -> 64
    8,  // 65..72 -> 80
    8,  // 73..80 -> 80
    9,  // 81..88 -> 96
    9,  // 89..96 -> 96
    10, // 97..104 -> 112
    10, // 105..112 -> 112
    11, // 113..120 -> 128
    11, // 121..128 -> 128
    12, // 129..136 -> 160
    12, // 137..144 -> 160
    12, // 145..152 -> 160
    12, // 153..160 -> 160
    13, // 161..168 -> 192
    13, // 169..176 -> 192
    13, // 177..184 -> 192
    13, // 185..192 -> 192
    14, // 193..200 -> 256
    14, // 201..208 -> 256
    14, // 209..216 -> 256
    14, // 217..224 -> 256
    14, // 225..232 -> 256
    14, // 233..240 -> 256
    14, // 241..248 -> 256
    14, // 249..256 -> 256
};

NAOS_ALWAYS_INLINE u32 kmalloc_size_to_class(u64 effective_size) noexcept
{
    if (likely(effective_size <= 256))
        return small_class_lut[(effective_size + 7) >> 3];
    const u32 bit = 63 - static_cast<u32>(__builtin_clzll(effective_size - 1));
    switch (bit)
    {
        case 8: // 257..512
            return effective_size <= 384 ? 15 : (effective_size <= 448 ? 16 : 17);
        case 9: // 513..1024
            return effective_size <= 768 ? 18 : (effective_size <= 960 ? 19 : 20);
        case 10: // 1025..2048
            return effective_size <= 1536 ? 21 : 22;
        default: // 2049..4096
            return effective_size <= 3072 ? 23 : 24;
    }
}

NAOS_ALWAYS_INLINE u64 kmalloc_class_natural_align(u64 class_size) noexcept { return class_size & (~class_size + 1); }

constinit std::atomic_uint64_t cow_fault_count{0};
constinit std::atomic_uint64_t tlb_shootdown_count{0};
constinit std::atomic_uint64_t tlb_shootdown_cpu_count{0};
constinit memory::dma_mapping_metrics dma_metrics;

constinit std::atomic_uint64_t kmalloc_tier1_hits{0};
constinit std::atomic_uint64_t kmalloc_tier2_hits{0};
constinit std::atomic_uint64_t kmalloc_tier2_fallbacks{0};
constinit std::atomic_uint64_t kmalloc_tier3_hits{0};
} // namespace

void listen_page_fault() { vm::listen_page_fault(); }

u64 get_max_available_memory() { return max_memory_available; }

allocator_status_t allocator_status()
{
    allocator_status_t result{};
    if (global_zones == nullptr)
        return result;

    result.physical_pages = (max_memory_maped + page_size - 1) / page_size;
    result.reserved_pages = global_zones->reserved_pages();
    const u64 managed_pages = global_zones->total_pages();
    result.usable_pages = managed_pages > result.reserved_pages ? managed_pages - result.reserved_pages : 0;
    result.free_pages = global_zones->free_pages();
    result.available_pages = result.free_pages;
    result.vmemmap_pages = vmemmap::backing_pages();
    result.dma32_free_pages = global_zones->free_pages_by_type(zone_type::dma32);
    result.normal_free_pages = global_zones->free_pages_by_type(zone_type::normal);
    result.kmalloc_tier1_hits = kmalloc_tier1_hits.load(std::memory_order_relaxed);
    result.kmalloc_tier2_hits = kmalloc_tier2_hits.load(std::memory_order_relaxed);
    result.kmalloc_tier2_fallbacks = kmalloc_tier2_fallbacks.load(std::memory_order_relaxed);
    result.kmalloc_tier3_hits = kmalloc_tier3_hits.load(std::memory_order_relaxed);
    const auto rstats = reclaim::stats();
    result.reclaimd_wakeups = rstats.reclaimd_wakeups;
    result.direct_reclaim_runs = rstats.direct_reclaim_runs;
    result.reclaimed_pages = rstats.reclaimed_pages;
    result.oom_kills = rstats.oom_kills;
    result.pressure_level = rstats.pressure_level;

    global_zones->copy_allocation_counters(result.allocation_requests, result.allocation_failures,
                                           result.requested_pages, result.buddy_allocations, result.buddy_frees,
                                           result.allocation_failures_by_order);
    for (u32 order = 0; order < allocator_status_t::buddy_order_count; ++order)
        result.buddy_free_blocks[order] = global_zones->free_blocks(static_cast<int>(order));
    const bool category_shards_valid = global_zones->copy_physical_category_pages(result.physical_category_pages);

    u64 category_pages = 0;
    bool category_total_overflowed = false;
    for (const auto pages : result.physical_category_pages)
    {
        if (category_pages > ~u64{0} - pages)
        {
            category_total_overflowed = true;
            break;
        }
        category_pages += pages;
    }
    const u64 allocated_pages = result.usable_pages > result.free_pages ? result.usable_pages - result.free_pages : 0;
    result.physical_categories_valid = category_shards_valid && !category_total_overflowed &&
                                       result.free_pages <= result.usable_pages && category_pages == allocated_pages;
    return result;
}

u32 visit_slab_cache_status(void (*callback)(const slab_cache_status_t &, void *), void *context, u32 capacity)
{
    return slab_registry::visit_status(callback, context, capacity);
}

void record_cow_fault() { cow_fault_count.fetch_add(1, std::memory_order_relaxed); }

void record_tlb_shootdown(u64 remote_cpus)
{
    tlb_shootdown_count.fetch_add(1, std::memory_order_relaxed);
    tlb_shootdown_cpu_count.fetch_add(remote_cpus, std::memory_order_relaxed);
}

void record_dma_mapping(u64 physical_address)
{
    if ((physical_address & (page_size - 1)) != 0 || global_zones == nullptr)
        KLOG_PANIC("DMA pin refers to an invalid physical page address={}", log::hex(physical_address));

    auto *metadata = pa_to_page(phy_addr_t::from(physical_address));
    if (metadata == nullptr)
        KLOG_PANIC("DMA pin page is outside managed memory address={}", log::hex(physical_address));
    if (metadata->ref_count() == 0 ||
        (metadata->type() != page_type::allocated_buddy && metadata->type() != page_type::user_page))
        KLOG_PANIC("DMA pin page is not an allocated buddy/user page address={} type={}", log::hex(physical_address),
                   static_cast<u32>(metadata->type()));
    bool first_pin = false;
    if (!dma_page_view(metadata).pin(first_pin))
        KLOG_PANIC("DMA pin reference count overflow address={}", log::hex(physical_address));

    dma_metrics.record_mapping(first_pin);
}

void release_dma_mapping(u64 physical_address)
{
    if ((physical_address & (page_size - 1)) != 0 || global_zones == nullptr)
        KLOG_PANIC("DMA unpin refers to an invalid physical page address={}", log::hex(physical_address));

    auto *metadata = pa_to_page(phy_addr_t::from(physical_address));
    if (metadata == nullptr)
        KLOG_PANIC("DMA unpin page is outside managed memory address={}", log::hex(physical_address));
    if (metadata->ref_count() == 0 ||
        (metadata->type() != page_type::allocated_buddy && metadata->type() != page_type::user_page))
        KLOG_PANIC("DMA unpin page is not an allocated buddy/user page address={} type={}", log::hex(physical_address),
                   static_cast<u32>(metadata->type()));
    bool last_pin = false;
    if (!dma_page_view(metadata).unpin(last_pin))
        KLOG_PANIC("DMA pin reference count underflow address={}", log::hex(physical_address));
    if (!dma_metrics.release_mapping(last_pin))
        KLOG_PANIC("DMA mapping metrics counter underflow");
}

vm_metrics_t vm_metrics()
{
    return {cow_fault_count.load(std::memory_order_relaxed), tlb_shootdown_count.load(std::memory_order_relaxed),
            tlb_shootdown_cpu_count.load(std::memory_order_relaxed), dma_metrics.mapped_pages(),
            dma_metrics.unique_pinned_pages()};
}

// --- Unified 3-tier kmalloc / try_kmalloc / kfree ---

void *try_kmalloc(u64 size, u64 align) noexcept
{
#if defined(NAOS_KASAN_SHADOW)
    static constexpr char nmi_message[] = "KASAN: kmalloc from NMI context is unsupported";
    kasan::reject_nmi_allocator_use(nmi_message, sizeof(nmi_message) - 1);
#endif
    if (unlikely(size == 0))
        return nullptr;

    if (align == 0)
        align = 8;
    if (unlikely((align & (align - 1)) != 0))
        return nullptr;
    if (align < 8)
        align = 8;

    if (unlikely(size > ~u64{0} - (align - 1)))
        return nullptr;

    const u64 effective_size = align_up(size, align);

    // Tier 1: Slab fast path (<= 4 KiB)
    if (effective_size <= kmalloc_slab_max)
    {
        u32 cls = kmalloc_size_to_class(effective_size);
        while (cls < kmalloc_fixed_slab_count && kmalloc_class_natural_align(kmalloc_fixed_slab_size[cls].size) < align)
            ++cls;

        if (cls < kmalloc_fixed_slab_count)
        {
            void *const ptr = kmalloc_fixed_slab_size[cls].cache->try_alloc(size);
            if (likely(ptr != nullptr))
            {
                kmalloc_tier1_hits.fetch_add(1, std::memory_order_relaxed);
                kassert((reinterpret_cast<u64>(ptr) & (align - 1)) == 0, "kmalloc Tier 1 alignment check failed");
                return ptr;
            }
            return nullptr;
        }
    }

    // Tier 2: Buddy contiguous pages fast path (4 KiB < effective_size <= 128 KiB)
    if (effective_size <= kmalloc_buddy_max)
    {
        const u64 pages = align_up(effective_size, page_size) / page_size;
        const u32 order = pages_to_order(pages);
        if (align <= (page_size << order))
        {
            void *const ptr =
                try_alloc_pages_sized(order, size, alloc_flags::none, physical_page_category::kernel_heap);
            if (likely(ptr != nullptr))
            {
                page *const p = va_to_page(ptr);
                p->add_flags(page::flag_kmalloc_buddy);
                kmalloc_tier2_hits.fetch_add(1, std::memory_order_relaxed);
                kassert((reinterpret_cast<u64>(ptr) & (align - 1)) == 0, "kmalloc Tier 2 alignment check failed");
                return ptr;
            }
            // Buddy fragmentation fallback to Tier 3 (vmalloc)
            kmalloc_tier2_fallbacks.fetch_add(1, std::memory_order_relaxed);
        }
    }

    // Tier 3: vmalloc virtual contiguous path (> 128 KiB or Tier 2 fallback)
    kmalloc_tier3_hits.fetch_add(1, std::memory_order_relaxed);
    return try_vmalloc(size, align);
}

void *kmalloc(u64 size, u64 align) noexcept
{
    if (unlikely(size == 0))
        return nullptr;
    void *const ptr = try_kmalloc(size, align);
    if (unlikely(ptr == nullptr))
        KLOG_PANIC("kmalloc OOM size={} align={}", size, align);
    return ptr;
}

void kfree(void *ptr) noexcept
{
    if (unlikely(ptr == nullptr))
        return;

#if defined(NAOS_KASAN_SHADOW)
    static constexpr char nmi_message[] = "KASAN: kfree from NMI context is unsupported";
    kasan::reject_nmi_allocator_use(nmi_message, sizeof(nmi_message) - 1);
#endif

    const u64 addr = reinterpret_cast<u64>(ptr);
    if (unlikely(addr >= kernel_mmap_bottom_address && addr < kernel_mmap_top_address))
    {
        vfree(ptr);
        return;
    }

    page *const p = va_to_page(ptr);
    if (unlikely(p == nullptr))
        KLOG_PANIC("kfree: invalid kernel pointer {}", log::hex(ptr));

    switch (p->type())
    {
        case page_type::slab:
            slab_page_view(p).owner()->free(ptr, p);
            return;
        case page_type::allocated_buddy:
            kassert(p->has_flag(page::flag_kmalloc_buddy), "kfree on non-kmalloc buddy page ptr={}", log::hex(ptr));
            free_pages(ptr);
            return;
        default:
            KLOG_PANIC("kfree: unexpected page_type={} ptr={}", static_cast<u32>(p->type()), log::hex(ptr));
    }
}

// --- Tier 3 backend: vmalloc / try_vmalloc / vfree ---

void *try_vmalloc(u64 size, u64 align) noexcept
{
    if (size == 0)
        return nullptr;
#if defined(NAOS_KASAN_SHADOW)
    static constexpr char nmi_message[] = "KASAN: vmalloc from NMI context is unsupported";
    kasan::reject_nmi_allocator_use(nmi_message, sizeof(nmi_message) - 1);
#endif

    u64 alignment = align < page_size ? page_size : align;
    if ((alignment & (alignment - 1)) != 0)
        return nullptr;
#if defined(NAOS_KASAN_SHADOW)
    constexpr u64 shadow_page_coverage = page_size << kasan::shadow_scale;
    alignment = alignment < shadow_page_coverage ? shadow_page_coverage : alignment;
    if (size > ~u64{0} - (shadow_page_coverage - 1))
        return nullptr;
    const u64 mapped_size = align_up(size, shadow_page_coverage);
#else
    const u64 mapped_size = size;
#endif

    u64 vm_start = 0;
    {
        uctx::RawSpinLockUninterruptibleContext icu(kernel_vmalloc_paging_lock);
        auto *vm = kernel_vm_info->vma().allocate_map(mapped_size, 0, vm::page_fault_method::none, 0, alignment);
        if (vm == nullptr)
            return nullptr;
        vm_start = vm->start;

#if defined(NAOS_KASAN_SHADOW)
        if (!kasan::is_ready())
        {
            kernel_vm_info->vma().deallocate_map(vm);
            return nullptr;
        }
        if (!kasan::prepare_vmalloc_shadow(reinterpret_cast<void *>(vm_start), vm->end - vm_start, size))
        {
            kernel_vm_info->vma().deallocate_map(vm);
            return nullptr;
        }
#endif

        kernel_vm_info->paging().map(reinterpret_cast<void *>(vm_start), (vm->end - vm_start) / page_size,
                                     arch::paging::flags::writable, 0, physical_page_category::kernel_heap);
        task::sync_current_kernel_space();
        arch::paging::page_table_t::reload();
    }
    arch::paging::page_table_t::flush_pending_tlb();
    return reinterpret_cast<void *>(vm_start);
}

void *vmalloc(u64 size, u64 align) noexcept
{
    if (size == 0)
        return nullptr;
    void *const ptr = try_vmalloc(size, align);
    if (unlikely(ptr == nullptr))
        KLOG_PANIC("vmalloc exhausted size={} align={}", size, align);
    return ptr;
}

void vfree(void *addr) noexcept
{
    if (unlikely(addr == nullptr))
        return;
#if defined(NAOS_KASAN_SHADOW)
    static constexpr char nmi_message[] = "KASAN: vfree from NMI context is unsupported";
    kasan::reject_nmi_allocator_use(nmi_message, sizeof(nmi_message) - 1);
#endif
    u64 start = 0;
    u64 end = 0;
    u64 pages = 0;
    {
        uctx::RawSpinLockUninterruptibleContext icu(kernel_vmalloc_paging_lock);
        auto *vm = kernel_vm_info->vma().get_vm_area(reinterpret_cast<u64>(addr));
        if (vm == nullptr || vm->method == vm::page_fault_method::unmapping)
            return;
        start = vm->start;
        end = vm->end;
        pages = (end - start) / page_size;
        vm->method = vm::page_fault_method::unmapping;
#if defined(NAOS_KASAN_SHADOW)
        if (!kasan::is_ready())
        {
            KLOG_PANIC("vfree used before KASAN shadow is ready address={}", log::hex(start));
            return;
        }
        if (!kasan::release_vmalloc_shadow(reinterpret_cast<void *>(start), end - start))
        {
            KLOG_PANIC("KASAN vmalloc release shadow failure address={} size={}", log::hex(start), end - start);
            return;
        }
#endif
        kernel_vm_info->paging().unmap_deferred_reclaim(reinterpret_cast<void *>(start), pages);
        task::sync_current_kernel_space();
    }

    arch::paging::page_table_t::flush_tlb();

    {
        uctx::RawSpinLockUninterruptibleContext icu(kernel_vmalloc_paging_lock);
        auto *vm = kernel_vm_info->vma().get_vm_area(start);
        if (vm == nullptr || vm->start != start || vm->end != end || vm->method != vm::page_fault_method::unmapping)
            KLOG_PANIC("vmalloc deferred unmap lost its VMA reservation address={} end={}", log::hex(start),
                       log::hex(end));
        kernel_vm_info->paging().reclaim_unmapped(reinterpret_cast<void *>(start), pages, true);
        kernel_vm_info->vma().deallocate_map(vm);
    }
}

void *KernelAllocator::allocate(u64 size, u64 align) noexcept { return kmalloc(size, align); }

void KernelAllocator::deallocate(void *p) noexcept { kfree(p); }

std::atomic_uint64_t io_map_bottom_ptr = io_map_bottom_address;
u64 alloc_io_mmap_address(u64 bytes, u64 align)
{
    return detail::reserve_io_mapping_address(io_map_bottom_ptr, bytes, align);
}

} // namespace memory
