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
#include "kernel/mm/slab.hpp"
#include "kernel/mm/vm.hpp"
#include "kernel/mm/zone.hpp"
#include "kernel/task.hpp"
#include "kernel/ucontext.hpp"
#include "memory_internal.hpp"
#include <atomic>

KLOG_MODULE(mm);
namespace memory
{

VirtBootAllocator *VirtBootAllocatorV;
PhyBootAllocator *PhyBootAllocatorV;
KernelCommonAllocator *KernelCommonAllocatorV;
KernelVirtualAllocator *KernelVirtualAllocatorV;
MemoryAllocator *MemoryAllocatorV;
zones *KernelBuddyAllocatorV;

lock::spinlock_t buddy_lock;
lock::spinlock_t kernel_vmalloc_paging_lock;

u64 max_memory_available;
u64 max_memory_maped;
u64 limit;
zones *global_zones;

vm::info_t *kernel_vm_info;

constinit kmalloc_t kmalloc_fixed_slab_size[] = {
    {8, "kmalloc-8"},       {16, "kmalloc-16"},     {24, "kmalloc-24"},     {32, "kmalloc-32"},
    {40, "kmalloc-40"},     {48, "kmalloc-48"},     {56, "kmalloc-56"},     {64, "kmalloc-64"},
    {80, "kmalloc-80"},     {96, "kmalloc-96"},     {112, "kmalloc-112"},   {128, "kmalloc-128"},
    {160, "kmalloc-160"},   {192, "kmalloc-192"},   {256, "kmalloc-256"},   {384, "kmalloc-384"},
    {448, "kmalloc-448"},   {512, "kmalloc-512"},   {768, "kmalloc-768"},   {960, "kmalloc-960"},
    {1024, "kmalloc-1024"}, {1536, "kmalloc-1536"}, {2048, "kmalloc-2048"}, {3072, "kmalloc-3072"},
    {4096, "kmalloc-4096"}, {6144, "kmalloc-6144"}, {8192, "kmalloc-8192"}};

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
    if (KernelBuddyAllocatorV != nullptr)
    {
        KernelBuddyAllocatorV->copy_allocation_counters(result.allocation_requests, result.allocation_failures,
                                                        result.requested_pages, result.buddy_allocations,
                                                        result.buddy_frees, result.allocation_failures_by_order);
        for (u32 order = 0; order < allocator_status_t::buddy_order_count; ++order)
            result.buddy_free_blocks[order] = KernelBuddyAllocatorV->free_blocks(order);
        const bool category_shards_valid =
            KernelBuddyAllocatorV->copy_physical_category_pages(result.physical_category_pages);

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
        const u64 allocated_pages =
            result.usable_pages > result.free_pages ? result.usable_pages - result.free_pages : 0;
        result.physical_categories_valid = category_shards_valid && !category_total_overflowed &&
                                           result.free_pages <= result.usable_pages &&
                                           category_pages == allocated_pages;
    }
    return result;
}

u32 visit_slab_cache_status(void (*callback)(const slab_cache_status_t &, void *), void *context, u32 capacity)
{
    if (callback == nullptr || capacity == 0)
        return 0;
    u32 copied = 0;
    for (u32 index = 0; index < kmalloc_fixed_slab_count && copied < capacity; ++index)
        if (kmalloc_fixed_slab_size[index].group != nullptr)
        {
            slab_cache_status_t snapshot{};
            kmalloc_fixed_slab_size[index].group->snapshot(snapshot);
            callback(snapshot, context);
            copied++;
        }

    slab_cache_pool *const pools[] = {global_kmalloc_slab_domain, global_dma_slab_domain, global_object_slab_domain,
                                      global_acpi_slab_domain};
    for (auto *pool : pools)
    {
        if (pool == nullptr || copied == capacity)
            continue;
        copied += pool->visit_status(callback, context, capacity - copied);
    }
    return copied;
}

namespace
{
constinit std::atomic_uint64_t cow_fault_count{0};
constinit std::atomic_uint64_t tlb_shootdown_count{0};
constinit std::atomic_uint64_t tlb_shootdown_cpu_count{0};
constinit memory::dma_mapping_metrics dma_metrics;
} // namespace

void record_cow_fault() { cow_fault_count.fetch_add(1, std::memory_order_relaxed); }

void record_tlb_shootdown(u64 remote_cpus)
{
    tlb_shootdown_count.fetch_add(1, std::memory_order_relaxed);
    tlb_shootdown_cpu_count.fetch_add(remote_cpus, std::memory_order_relaxed);
}

void record_dma_mapping(u64 physical_address)
{
    if ((physical_address & (page_size - 1)) != 0 || KernelBuddyAllocatorV == nullptr)
        KLOG_PANIC("DMA pin refers to an invalid physical page address={}", log::hex(physical_address));

    auto *metadata = KernelBuddyAllocatorV->get_page(pa2va<void *>(phy_addr_t::from(physical_address)));
    if (metadata == nullptr)
        KLOG_PANIC("DMA pin page is outside managed memory address={}", log::hex(physical_address));
    if (metadata->get_ref_count() == 0 || !metadata->has_flags(page::buddy_used))
        KLOG_PANIC("DMA pin page is not allocated address={}", log::hex(physical_address));
    bool first_pin = false;
    if (!metadata->pin_dma(first_pin))
        KLOG_PANIC("DMA pin reference count overflow address={}", log::hex(physical_address));

    dma_metrics.record_mapping(first_pin);
}

void release_dma_mapping(u64 physical_address)
{
    if ((physical_address & (page_size - 1)) != 0 || KernelBuddyAllocatorV == nullptr)
        KLOG_PANIC("DMA unpin refers to an invalid physical page address={}", log::hex(physical_address));

    auto *metadata = KernelBuddyAllocatorV->get_page(pa2va<void *>(phy_addr_t::from(physical_address)));
    if (metadata == nullptr)
        KLOG_PANIC("DMA unpin page is outside managed memory address={}", log::hex(physical_address));
    if (metadata->get_ref_count() == 0 || !metadata->has_flags(page::buddy_used))
        KLOG_PANIC("DMA unpin page is not allocated address={}", log::hex(physical_address));
    bool last_pin = false;
    if (!metadata->unpin_dma(last_pin))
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

void *kmalloc(u64 size, u64 align)
{
#if defined(NAOS_KASAN_SHADOW)
    static constexpr char nmi_message[] = "KASAN: kmalloc from NMI context is unsupported";
    kasan::reject_nmi_allocator_use(nmi_message, sizeof(nmi_message) - 1);
#endif
    if (unlikely(align > size))
    {
        KLOG_PANIC("align is larger than size");
    }
    constexpr u64 slab_count = sizeof(kmalloc_fixed_slab_size) / sizeof(kmalloc_fixed_slab_size[0]);
    if (unlikely(size > kmalloc_fixed_slab_size[slab_count - 1].size))
    {
        KLOG_PANIC("allocate size is too large");
    }

    u64 left = 0;
    u64 right = slab_count;
    while (left < right)
    {
        const u64 mid = left + (right - left) / 2;
        if (kmalloc_fixed_slab_size[mid].size < size)
            left = mid + 1;
        else
            right = mid;
    }
    if (unlikely(left >= slab_count || kmalloc_fixed_slab_size[left].size < size))
    {
        KLOG_PANIC("failed to find a slab class for allocation size={}", size);
    }

    SlabObjectAllocator allocator(kmalloc_fixed_slab_size[left].group);
    auto ptr = allocator.allocate(size, align);
    kassert((reinterpret_cast<u64>(ptr) & (align - 1)) == 0, "check alignment fail");
    return ptr;
}

void kfree(void *addr)
{
#if defined(NAOS_KASAN_SHADOW)
    static constexpr char nmi_message[] = "KASAN: kfree from NMI context is unsupported";
    kasan::reject_nmi_allocator_use(nmi_message, sizeof(nmi_message) - 1);
#endif
#if defined(NAOS_KASAN_SHADOW)
    page *owner_page = nullptr;
    slab_group *s = slab_group::get_group_from(addr, &owner_page);
#else
    slab_group *s = slab_group::get_group_from(addr);
#endif
    if (s == nullptr)
    {
        KLOG_PANIC("address isn't malloc from kmalloc {}", log::hex(addr));
        return;
    }
#if defined(NAOS_KASAN_SHADOW)
    s->free_with_owner_page(addr, owner_page);
#else
    SlabObjectAllocator allocator(s);
    allocator.deallocate(addr);
#endif
    return;
}

void *vmalloc(u64 size, u64 align)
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
        // Keep VMA reservation and page-table installation atomic with respect
        // to vfree(). Releasing the VMA before unmapping the pages lets another
        // CPU reserve the same range while the old PTEs are still present.
        uctx::RawSpinLockUninterruptibleContext icu(kernel_vmalloc_paging_lock);
        auto vm = kernel_vm_info->vma().allocate_map(mapped_size, 0, vm::page_fault_method::none, 0, alignment);
        if (vm == nullptr)
            KLOG_PANIC("vmalloc exhausted");
        vm_start = vm->start;

#if defined(NAOS_KASAN_SHADOW)
        if (!kasan::is_ready())
        {
            KLOG_PANIC("vmalloc used before KASAN shadow is ready");
            return nullptr;
        }
        if (!kasan::prepare_vmalloc_shadow(reinterpret_cast<void *>(vm_start), vm->end - vm_start, size))
        {
            const u64 failed_size = vm->end - vm_start;
            kernel_vm_info->vma().deallocate_map(vm);
            KLOG_PANIC("KASAN vmalloc shadow budget or range failure address={} size={} mapped={}", log::hex(vm_start),
                       size, failed_size);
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

void vfree(void *addr)
{
#if defined(NAOS_KASAN_SHADOW)
    if (addr != nullptr)
    {
        static constexpr char nmi_message[] = "KASAN: vfree from NMI context is unsupported";
        kasan::reject_nmi_allocator_use(nmi_message, sizeof(nmi_message) - 1);
    }
#endif
    u64 start = 0;
    u64 end = 0;
    u64 pages = 0;
    {
        // Keep the VMA reserved while the mapping is being removed. The marker
        // prevents a second free from starting the same deferred unmap.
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

    // The VMA remains marked unmapping, so a new allocation cannot reuse its
    // address while the remote CPUs discard stale translations.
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

void *malloc_page(physical_page_category category)
{
#if defined(NAOS_KASAN_SHADOW)
    static constexpr char nmi_message[] = "KASAN: page allocation from NMI context is unsupported";
    kasan::reject_nmi_allocator_use(nmi_message, sizeof(nmi_message) - 1);
#endif
    return KernelBuddyAllocatorV->allocate_category(memory::page_size, 0, category);
}

void free_page(void *addr)
{
#if defined(NAOS_KASAN_SHADOW)
    static constexpr char nmi_message[] = "KASAN: page free from NMI context is unsupported";
    kasan::reject_nmi_allocator_use(nmi_message, sizeof(nmi_message) - 1);
#endif
    KernelBuddyAllocatorV->deallocate(addr);
}

void *KernelCommonAllocator::allocate(u64 size, u64 align) noexcept { return kmalloc(size, align); }

void KernelCommonAllocator::deallocate(void *p) noexcept { kfree(p); }

void *KernelVirtualAllocator::allocate(u64 size, u64 align) noexcept { return vmalloc(size, align); }

void KernelVirtualAllocator::deallocate(void *p) noexcept { vfree(p); }

void *MemoryAllocator::allocate(u64 size, u64 align) noexcept
{
    if (size > 4096)
    {
        return vmalloc(size, align);
    }
    return kmalloc(size, align);
}

void MemoryAllocator::deallocate(void *p) noexcept
{
#if defined(NAOS_KASAN_SHADOW)
    if (p != nullptr)
    {
        static constexpr char nmi_message[] = "KASAN: memory free from NMI context is unsupported";
        kasan::reject_nmi_allocator_use(nmi_message, sizeof(nmi_message) - 1);
    }
#endif
    const u64 address = reinterpret_cast<u64>(p);
    if (address >= kernel_mmap_bottom_address && address < kernel_mmap_top_address)
    {
        vfree(p);
        return;
    }
    kfree(p);
}

std::atomic_uint64_t io_map_bottom_ptr = io_map_bottom_address;
u64 alloc_io_mmap_address(u64 bytes, u64 align)
{
    return detail::reserve_io_mapping_address(io_map_bottom_ptr, bytes, align);
}

} // namespace memory
