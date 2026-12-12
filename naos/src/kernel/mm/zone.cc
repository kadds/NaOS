#include "kernel/mm/zone.hpp"
#include "kernel/arch/mm.hpp"
#include "kernel/clock.hpp"
#include "kernel/common.hpp"
#include "kernel/cpu.hpp"
#include "kernel/log.hpp"
#include "kernel/mm/kasan.hpp"
#include "kernel/mm/memory.hpp"
#include "kernel/mm/page.hpp"
#include "kernel/ucontext.hpp"
#include "zone_buddy.hpp"
#include <atomic>
#include <new>

KLOG_MODULE(mm);
namespace memory
{

using detail::buddy_t;

static_assert(cpu::allocator_cpu_metrics_t::buddy_order_count == zones::buddy_order_count);
static_assert(cpu::allocator_cpu_metrics_t::buddy_failure_order_count == zones::buddy_failure_order_count);
static_assert(cpu::allocator_cpu_metrics_t::physical_category_count == static_cast<u32>(physical_page_category::count));

void zones::record_allocation_request(u64 requested_pages)
{
    if (cpu::current_is_initialized())
    {
        auto &metrics = cpu::current().edit_allocator_metrics();
        metrics.allocation_requests.fetch_add(1, std::memory_order_relaxed);
        metrics.requested_pages.fetch_add(requested_pages, std::memory_order_relaxed);
        return;
    }
    early_allocation_requests_.fetch_add(1, std::memory_order_relaxed);
    early_requested_pages_.fetch_add(requested_pages, std::memory_order_relaxed);
}

void zones::record_allocation_order(int order)
{
    if (order < 0 || order > buddy_max_order)
        return;
    if (cpu::current_is_initialized())
    {
        cpu::current().edit_allocator_metrics().allocations_by_order[order].fetch_add(1, std::memory_order_relaxed);
        return;
    }
    early_allocations_by_order_[order].fetch_add(1, std::memory_order_relaxed);
}

void zones::record_free(int order)
{
    if (order < 0 || order > buddy_max_order)
        return;
    if (cpu::current_is_initialized())
    {
        cpu::current().edit_allocator_metrics().frees_by_order[order].fetch_add(1, std::memory_order_relaxed);
        return;
    }
    early_frees_by_order_[order].fetch_add(1, std::memory_order_relaxed);
}

void zones::record_allocation_failure(int order)
{
    if (order < 0)
        order = 0;
    if (order > buddy_max_order)
        order = buddy_max_order + 1;
    if (cpu::current_is_initialized())
    {
        auto &metrics = cpu::current().edit_allocator_metrics();
        metrics.allocation_failures.fetch_add(1, std::memory_order_relaxed);
        metrics.failures_by_order[order].fetch_add(1, std::memory_order_relaxed);
        return;
    }
    early_allocation_failures_.fetch_add(1, std::memory_order_relaxed);
    early_allocation_failures_by_order_[order].fetch_add(1, std::memory_order_relaxed);
}

void zones::record_physical_category_pages(physical_page_category category, i64 delta_pages)
{
    const auto index = static_cast<u32>(category);
    if (index >= static_cast<u32>(physical_page_category::count))
        return;
    if (cpu::current_is_initialized())
    {
        cpu::current().edit_allocator_metrics().physical_category_pages[index].fetch_add(delta_pages,
                                                                                         std::memory_order_relaxed);
        return;
    }
    early_physical_category_pages_[index].fetch_add(delta_pages, std::memory_order_relaxed);
}

#if defined(NAOS_BOOT_MEMORY_PROFILE)
// Debugger-visible totals after bootstrap reservations have been replayed.
// Count allocator pages, including reserved pages and rounded buddy blocks.
constinit std::atomic_uint64_t boot_profile_used_pages{0};
constinit std::atomic_uint64_t boot_profile_peak_pages{0};

static void profile_allocation(u64 pages)
{
    const u64 used = boot_profile_used_pages.fetch_add(pages, std::memory_order_relaxed) + pages;
    auto peak = boot_profile_peak_pages.load(std::memory_order_relaxed);
    while (used > peak && !boot_profile_peak_pages.compare_exchange_weak(peak, used, std::memory_order_relaxed))
    {
    }
}
#endif

void zone::initialize_runtime_allocator()
{
    kassert(impl == nullptr, "zone runtime allocator initialized more than once");
    auto *const allocator = new (impl_ptr_) buddy_t(page_count, detail::buddy_operator(page_array));
    impl = allocator;

    u64 index = 0;
    while (index < page_count)
    {
        while (index < page_count && !page_array[index].has_flags(page::buddy_unavailable))
            ++index;
        const u64 first = index;
        while (index < page_count && page_array[index].has_flags(page::buddy_unavailable))
            ++index;
        if (first == index)
            continue;

        if (!allocator->alloc_at(static_cast<u32>(first), static_cast<u32>(index - first)))
            KLOG_PANIC("bootstrap page reservation replay failed zone={} first={} pages={}", log::hex(this), first,
                       index - first);
        for (u64 reserved = first; reserved < index; ++reserved)
            page_array[reserved].remove_flags(page::buddy_unavailable);
    }
}

void zones::initialize_runtime_allocators()
{
    for (int index = 0; index < zone_count(); ++index)
        zone_array_[index].initialize_runtime_allocator();
#if defined(NAOS_BOOT_MEMORY_PROFILE)
    profile_allocation(total_pages() - free_pages());
#endif
}

#if defined(NAOS_KASAN_SHADOW) || defined(NAOS_BOOT_MEMORY_PROFILE)
u64 buddy_block_size(const page *p)
{
    const int order = p->get_buddy_order();
    if (unlikely(order < 0 || order > detail::max_buddy_order))
        KLOG_PANIC("buddy page has invalid order {}", order);
    return memory::page_size << order;
}
#endif

page *zones::get_page(void *ptr)
{
    phy_addr_t p = va2pa(ptr);
    zone *z = which(p);
    if (unlikely(z == nullptr))
    {
        return nullptr;
    }
    return z->address_to_page(p);
}

u32 zones::get_page_reference(void *ptr)
{
    auto page = get_page(ptr);
    if (page != nullptr)
    {
        return page->get_ref_count();
    }
    return 0;
}

u64 zones::total_pages() const
{
    u64 ret = 0;
    for (int i = 0; i < active_zones(); i++)
    {
        ret += zone_array_[i].total_pages();
    }
    return ret;
}

u64 zones::free_pages() const
{
    u64 ret = 0;
    for (int i = 0; i < active_zones(); i++)
    {
        ret += zone_array_[i].free_pages();
    }
    return ret;
}

u64 zones::reserved_pages() const
{
    u64 ret = 0;
    for (int i = 0; i < active_zones(); i++)
        ret += zone_array_[i].reserved_pages();
    return ret;
}

zone *zones::which(phy_addr_t ptr)
{
    int i = 0, j = active_zones();
    while (i < j)
    {
        int mid = i + (j - i) / 2;
        phy_addr_t start = zone_array_[mid].range_beg();
        phy_addr_t end = zone_array_[mid].range_end();
        if (ptr >= start && ptr < end)
        {
            return &zone_array_[mid];
        }
        else if (ptr < start)
        {
            j = mid;
        }
        else
        {
            i = mid + 1;
        }
    }
    return nullptr;
}

void *zones::allocate(size_t size, size_t align) noexcept
{
    return allocate_category(size, align, physical_page_category::kernel_other);
}

void *zones::allocate_category(size_t size, size_t align, physical_page_category category) noexcept
{
#if defined(NAOS_KASAN_SHADOW)
    static constexpr char nmi_message[] = "KASAN: buddy allocation from NMI context is unsupported";
    kasan::reject_nmi_allocator_use(nmi_message, sizeof(nmi_message) - 1);
#endif
    // ignore align
    if (size > ~size_t{0} - (memory::page_size - 1))
        KLOG_PANIC("Kernel allocation size overflows page rounding size={}", size);
    const u64 requested_bytes = size;
    size = align_up(size, memory::page_size);
    u64 pages = size / memory::page_size;
    record_allocation_request(pages);
    const int requested_order = pages == 0 ? 0 : 64 - __builtin_clzll(pages - 1);
    if (requested_order > buddy_max_order)
    {
        record_allocation_failure(requested_order);
        KLOG_PANIC("Kernel OOM allocate pages {}", pages);
    }
    // select one zone
    for (int i = 0; i < active_zones(); i++)
    {
        phy_addr_t p = zone_array_[i].malloc(pages, requested_bytes);
        if (p != nullptr)
        {
            auto *allocated_page = zone_array_[i].address_to_page(p);
            record_allocation_order(allocated_page->get_buddy_order());
            allocated_page->set_category(category);
            record_physical_category_pages(category, static_cast<i64>(1ull << allocated_page->get_buddy_order()));
            auto ptr = pa2va(p);
#ifdef _DEBUG
            memset(ptr, 0xFAFF'FEF0, requested_bytes);
#endif
            return ptr;
        }
    }
    record_allocation_failure(requested_order);
    KLOG_PANIC("Kernel OOM allocate pages {}", pages);
}

void *zones::try_allocate(size_t size, size_t align) noexcept
{
    return try_allocate_category(size, align, physical_page_category::kernel_other);
}

void *zones::try_allocate_category(size_t size, size_t align, physical_page_category category) noexcept
{
    if (size == 0 || align == 0 || (align & (align - 1)) != 0 || size > ~size_t{0} - (memory::page_size - 1))
        return nullptr;
#if defined(NAOS_KASAN_SHADOW)
    static constexpr char nmi_message[] = "KASAN: buddy allocation from NMI context is unsupported";
    kasan::reject_nmi_allocator_use(nmi_message, sizeof(nmi_message) - 1);
#endif
    const size_t rounded_size = align_up(size, memory::page_size);
    const u64 pages = rounded_size / memory::page_size;
    record_allocation_request(pages);
    const int requested_order = pages == 0 ? 0 : 64 - __builtin_clzll(pages - 1);
    if (requested_order > buddy_max_order)
    {
        record_allocation_failure(requested_order);
        return nullptr;
    }
    for (int index = 0; index < active_zones(); ++index)
    {
        const phy_addr_t physical = zone_array_[index].malloc(pages, size);
        if (physical == nullptr)
            continue;
        auto *allocated_page = zone_array_[index].address_to_page(physical);
        const int order = allocated_page->get_buddy_order();
        void *const virtual_address = pa2va(physical);
        if ((reinterpret_cast<u64>(physical()) & (align - 1)) != 0 ||
            (reinterpret_cast<u64>(virtual_address) & (align - 1)) != 0)
        {
            record_allocation_order(order);
            if (zone_array_[index].free(physical))
                record_free(order);
            continue;
        }
        allocated_page->set_category(category);
        record_physical_category_pages(category, static_cast<i64>(1ull << order));
        record_allocation_order(order);
        return virtual_address;
    }
    record_allocation_failure(requested_order);
    return nullptr;
}

void zones::deallocate(void *ptr) noexcept
{
#if defined(NAOS_KASAN_SHADOW)
    if (ptr != nullptr)
    {
        static constexpr char nmi_message[] = "KASAN: buddy free from NMI context is unsupported";
        kasan::reject_nmi_allocator_use(nmi_message, sizeof(nmi_message) - 1);
    }
#endif
    phy_addr_t p = va2pa(ptr);
    zone *z = which(p);
    kassert(z != nullptr, "Not found this zone at {}", log::hex(p()));
    const int order = z->address_to_page(p)->get_buddy_order();
    const auto category = z->address_to_page(p)->get_category();
    if (z->free(p))
    {
        record_free(order);
        record_physical_category_pages(category, -static_cast<i64>(1ull << order));
    }
}

void zones::copy_allocation_counters(u64 &requests, u64 &failures, u64 &requested_pages, u64 *allocations, u64 *frees,
                                     u64 *failures_by_order) const
{
    requests = early_allocation_requests_.load(std::memory_order_relaxed);
    failures = early_allocation_failures_.load(std::memory_order_relaxed);
    requested_pages = early_requested_pages_.load(std::memory_order_relaxed);
    for (int order = 0; order < buddy_order_count; ++order)
    {
        allocations[order] = early_allocations_by_order_[order].load(std::memory_order_relaxed);
        frees[order] = early_frees_by_order_[order].load(std::memory_order_relaxed);
    }
    for (int order = 0; order < buddy_failure_order_count; ++order)
        failures_by_order[order] = early_allocation_failures_by_order_[order].load(std::memory_order_relaxed);

    for (u32 cpu_id = 0; cpu_id < cpu::count(); ++cpu_id)
    {
        const auto *const cpu_data = cpu::get_if_initialized(cpu_id);
        if (cpu_data == nullptr)
            continue;
        const auto &metrics = cpu_data->get_allocator_metrics();
        requests += metrics.allocation_requests.load(std::memory_order_relaxed);
        failures += metrics.allocation_failures.load(std::memory_order_relaxed);
        requested_pages += metrics.requested_pages.load(std::memory_order_relaxed);
        for (u32 order = 0; order < buddy_order_count; ++order)
        {
            allocations[order] += metrics.allocations_by_order[order].load(std::memory_order_relaxed);
            frees[order] += metrics.frees_by_order[order].load(std::memory_order_relaxed);
        }
        for (u32 order = 0; order < buddy_failure_order_count; ++order)
            failures_by_order[order] += metrics.failures_by_order[order].load(std::memory_order_relaxed);
    }
}

bool zones::copy_physical_category_pages(u64 *categories) const
{
    if (categories == nullptr)
        return false;
    bool valid = true;
    for (u32 category = 0; category < static_cast<u32>(physical_page_category::count); ++category)
    {
        i64 total = early_physical_category_pages_[category].load(std::memory_order_relaxed);
        for (u32 cpu_id = 0; cpu_id < cpu::count(); ++cpu_id)
        {
            const auto *const cpu_data = cpu::get_if_initialized(cpu_id);
            if (cpu_data == nullptr)
                continue;
            const i64 delta =
                cpu_data->get_allocator_metrics().physical_category_pages[category].load(std::memory_order_relaxed);
            i64 next = 0;
            if (__builtin_add_overflow(total, delta, &next))
            {
                valid = false;
                break;
            }
            total = next;
        }
        if (total < 0)
        {
            valid = false;
            categories[category] = 0;
        }
        else
        {
            categories[category] = static_cast<u64>(total);
        }
    }
    return valid;
}

u64 zones::free_blocks(int order)
{
    if (order < 0 || order > buddy_max_order)
        return 0;
    u64 total = 0;
    for (int index = 0; index < active_zones(); ++index)
        total += zone_array_[index].free_blocks(order);
    return total;
}

void zones::page_add_reference(void *ptr)
{
    phy_addr_t p = va2pa(ptr);
    zone *z = which(p);
    kassert(z != nullptr, "Not found this zone at {}", log::hex(p()));
    z->page_add_reference(p);
}

page *zone::page_end() const { return page_beg() + page_count; }

phy_addr_t zone::malloc(u64 pages, u64 requested_bytes)
{
#if defined(NAOS_KASAN_SHADOW)
    static constexpr char nmi_message[] = "KASAN: zone allocation from NMI context is unsupported";
    kasan::reject_nmi_allocator_use(nmi_message, sizeof(nmi_message) - 1);
#endif
#if !defined(NAOS_KASAN_SHADOW)
    (void)requested_bytes;
#endif
    phy_addr_t address = nullptr;
#if defined(NAOS_KASAN_SHADOW)
    u64 allocated_bytes = 0;
#endif
    {
        uctx::RawSpinLockUninterruptibleContext ctx(spin);
        auto impl = reinterpret_cast<buddy_t *>(impl_ptr_);
        auto index = impl->alloc(pages);
        if (likely(index.has_value()))
        {
            page *p = page_array + *index;
            if (p->get_ref_count() != 0)
                KLOG_PANIC("ref count == 0 malloc {}", pages);
            p->add_ref_count();
            address = page_to_address(p);
#if defined(NAOS_KASAN_SHADOW)
            allocated_bytes = buddy_block_size(p);
#endif
#if defined(NAOS_BOOT_MEMORY_PROFILE)
            profile_allocation(buddy_block_size(p) / page_size);
#endif
        }
    }
#if defined(NAOS_KASAN_SHADOW)
    // The block is reserved and has a reference, but its pointer has not been
    // published yet. Set its requested payload and tail redzone outside the
    // zone spinlock.
    if (address() != nullptr && kasan::is_ready())
    {
        if (requested_bytes > allocated_bytes || !kasan::unpoison(pa2va(address), requested_bytes))
            KLOG_PANIC("KASAN failed to unpoison buddy allocation address={} requested={} block={}",
                       log::hex(address.get()), requested_bytes, allocated_bytes);

        if (requested_bytes > ~u64{0} - (1UL << kasan::shadow_scale) + 1)
            KLOG_PANIC("KASAN buddy request size overflows redzone alignment size={}", requested_bytes);
        const u64 redzone_offset = memory::align_up(requested_bytes, 1UL << kasan::shadow_scale);
        if (redzone_offset < allocated_bytes &&
            !kasan::poison(reinterpret_cast<byte *>(pa2va(address)) + redzone_offset, allocated_bytes - redzone_offset,
                           kasan::poison_reason::redzone))
            KLOG_PANIC("KASAN failed to poison buddy allocation tail address={} offset={} size={}",
                       log::hex(address.get()), redzone_offset, allocated_bytes - redzone_offset);
    }
#endif
    return address;
}

void zone::page_add_reference(phy_addr_t ptr)
{
    page *p = address_to_page(ptr);
    uctx::RawSpinLockUninterruptibleContext ctx(spin);
    if (p->get_ref_count() > 0)
    {
        p->add_ref_count();
    }
    else
    {
        KLOG_PANIC("ref count == 0 at {}", log::hex(ptr.get()));
    }
}

bool zone::free(phy_addr_t ptr)
{
#if defined(NAOS_KASAN_SHADOW)
    static constexpr char nmi_message[] = "KASAN: zone free from NMI context is unsupported";
    kasan::reject_nmi_allocator_use(nmi_message, sizeof(nmi_message) - 1);
#endif
    page *p = address_to_page(ptr);
#if defined(NAOS_KASAN_SHADOW)
    bool released = false;
    u64 released_bytes = 0;
    {
        uctx::RawSpinLockUninterruptibleContext ctx(spin);
        if (p->get_ref_count() > 0)
        {
            p->remove_ref_count();
            if (p->get_ref_count() == 0)
            {
                released = true;
            }
        }
        else
        {
            KLOG_PANIC("ref count == 0 at {}", log::hex(ptr.get()));
        }

        if (released)
            released_bytes = buddy_block_size(p);
    }
    if (!released)
        return false;

    // A zero reference count prevents resurrection; the block remains marked
    // buddy-used until shadow poisoning finishes, so do not hold the zone lock
    // while clearing a potentially large shadow interval.
    if (kasan::is_ready() && !kasan::poison(pa2va(ptr), released_bytes, kasan::poison_reason::freed))
        KLOG_PANIC("KASAN failed to poison buddy release address={} size={}", log::hex(ptr.get()), released_bytes);

    uctx::RawSpinLockUninterruptibleContext ctx(spin);
    if (p->get_ref_count() != 0)
        KLOG_PANIC("buddy page reference changed during final release address={}", log::hex(ptr.get()));
    if (p->dma_pin_count() != 0)
        KLOG_PANIC("freeing DMA-pinned buddy page address={} pins={}", log::hex(ptr.get()), p->dma_pin_count());
    auto impl = reinterpret_cast<buddy_t *>(impl_ptr_);
    if (unlikely(!impl->free(p - page_array)))
        KLOG_PANIC("buddy free failed page_index={}", p - page_array);
#if defined(NAOS_BOOT_MEMORY_PROFILE)
    boot_profile_used_pages.fetch_sub(released_bytes / page_size, std::memory_order_relaxed);
#endif
    return true;
#else
    uctx::RawSpinLockUninterruptibleContext ctx(spin);
    bool released = false;
    if (p->get_ref_count() > 0)
    {
        p->remove_ref_count();
        if (p->get_ref_count() == 0)
        {
            if (p->dma_pin_count() != 0)
                KLOG_PANIC("freeing DMA-pinned buddy page address={} pins={}", log::hex(ptr.get()), p->dma_pin_count());
            auto impl = reinterpret_cast<buddy_t *>(impl_ptr_);
#if defined(NAOS_BOOT_MEMORY_PROFILE)
            const u64 released_pages = buddy_block_size(p) / page_size;
#endif
            [[maybe_unused]] bool ok = impl->free(p - page_array);
            kassert(ok, "fail {}", p - page_array);
            released = ok;
#if defined(NAOS_BOOT_MEMORY_PROFILE)
            if (ok)
                boot_profile_used_pages.fetch_sub(released_pages, std::memory_order_relaxed);
#endif
        }
    }
    return released;
#endif
}

u64 zone::free_pages() const
{
    auto impl = reinterpret_cast<const buddy_t *>(impl_ptr_);
    return impl->free_pages();
}

u64 zone::free_blocks(int order)
{
    if (order < 0 || order > detail::max_buddy_order)
        return 0;
    uctx::RawSpinLockUninterruptibleContext ctx(spin);
    return reinterpret_cast<buddy_t *>(impl_ptr_)->free_blocks(order);
}

page *zone::address_to_page(phy_addr_t ptr) const
{
    i64 off = ptr - start;
    if (unlikely(off < 0 || static_cast<u64>(off) >= page_count * memory::page_size))
        KLOG_PANIC("physical address is outside zone ptr={} zone_start={} offset={} pages={}", log::hex(ptr.get()),
                   log::hex(start.get()), off, page_count);
    return page_array + static_cast<u64>(off) / memory::page_size;
}

phy_addr_t zone::page_to_address(page *p) const
{
    i64 index = p - page_array;
    if (unlikely(index < 0))
    {
        return nullptr;
    }
    kassert((u64)index < page_count, "invalid index");
    auto ptr = start + memory::page_size * index;
    kassert(ptr < va2pa(page_array), "invalid offset");
    return ptr;
}

} // namespace memory
