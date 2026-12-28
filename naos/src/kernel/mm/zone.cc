#include "kernel/mm/zone.hpp"
#include "kernel/arch/idt.hpp"
#include "kernel/arch/mm.hpp"
#include "kernel/clock.hpp"
#include "kernel/common.hpp"
#include "kernel/cpu.hpp"
#include "kernel/log.hpp"
#include "kernel/mm/kasan.hpp"
#include "kernel/mm/memblock.hpp"
#include "kernel/mm/memory.hpp"
#include "kernel/mm/page.hpp"
#include "kernel/mm/reclaim.hpp"
#include "kernel/mm/vmemmap.hpp"
#include "kernel/task.hpp"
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

namespace
{
constexpr pfn_t dma32_limit_pfn = memblock_dma32_limit >> pfn_shift; // 0x100000 (4 GiB)

NAOS_KASAN_NOSAN bool all_pfns_valid(pfn_t start_pfn, pfn_t end_pfn) noexcept
{
    // Step by section/page boundaries to verify contiguous vmemmap coverage.
    pfn_t pfn = start_pfn;
    while (pfn < end_pfn)
    {
        if (!pfn_valid(pfn))
            return false;
        const u64 next_sec_pfn = ((pfn >> (section_shift - pfn_shift)) + 1) << (section_shift - pfn_shift);
        // Check a point every 256 pages (1 MiB) and the end of each partial span.
        pfn_t step = pfn + 256;
        if (step > next_sec_pfn)
            step = next_sec_pfn;
        if (step > end_pfn)
            step = end_pfn;
        if (step > pfn + 1 && !pfn_valid(step - 1))
            return false;
        pfn = step;
    }
    return true;
}

#if defined(NAOS_KASAN_SHADOW) || defined(NAOS_BOOT_MEMORY_PROFILE)
u64 buddy_block_size(const page *p) noexcept
{
    const int order = p->buddy_order();
    if (unlikely(order < 0 || order > detail::max_buddy_order))
        KLOG_PANIC("buddy page has invalid order {}", order);
    return memory::page_size << order;
}
#endif

#if defined(NAOS_BOOT_MEMORY_PROFILE)
constinit std::atomic_uint64_t boot_profile_used_pages{0};
constinit std::atomic_uint64_t boot_profile_peak_pages{0};

void profile_allocation(u64 pages) noexcept
{
    const u64 used = boot_profile_used_pages.fetch_add(pages, std::memory_order_relaxed) + pages;
    auto peak = boot_profile_peak_pages.load(std::memory_order_relaxed);
    while (used > peak && !boot_profile_peak_pages.compare_exchange_weak(peak, used, std::memory_order_relaxed))
    {
    }
}
#endif
} // namespace

NAOS_KASAN_NOSAN void zone::init(u8 id, zone_type type, pfn_t start_pfn, pfn_t end_pfn) noexcept
{
    id_ = id;
    type_ = type;
    start_pfn_ = start_pfn;
    end_pfn_ = end_pfn;
    page_count_ = end_pfn > start_pfn ? end_pfn - start_pfn : 0;
    reserved_page_count_ = 0;
    wmark_min_ = 0;
    wmark_low_ = 0;
    wmark_high_ = 0;
    impl_ = nullptr;
}

void zone::compute_watermarks() noexcept
{
    const u64 usable = usable_pages();
    constexpr u64 max_high = memory_size_mb(16) / page_size;
    constexpr u64 max_low = memory_size_mb(8) / page_size;
    constexpr u64 max_min = memory_size_mb(2) / page_size;

    wmark_high_ = usable / 10;
    if (wmark_high_ > max_high)
        wmark_high_ = max_high;

    wmark_low_ = usable / 20;
    if (wmark_low_ > max_low)
        wmark_low_ = max_low;

    wmark_min_ = usable / 50;
    if (wmark_min_ > max_min)
        wmark_min_ = max_min;

    if (wmark_min_ > wmark_low_)
        wmark_min_ = wmark_low_;
    if (wmark_low_ > wmark_high_)
        wmark_low_ = wmark_high_;
}

void zone::initialize_runtime_allocator() noexcept
{
    kassert(impl_ == nullptr, "zone runtime allocator initialized more than once");
    page *const base = pfn_to_page(start_pfn_);

    // Initially mark every page in this zone cluster as reserved (unavailable)
    // and stamp zone_id. Then clear flag_buddy_unavailable ONLY for free ranges
    // reported by memblock_for_each_free_range().
    for (u64 i = 0; i < page_count_; ++i)
    {
        base[i].set_zone_id(id_);
        base[i].add_flags(page::flag_buddy_unavailable);
    }

    struct clear_ctx
    {
        pfn_t zone_start;
        pfn_t zone_end;
        page *base;
    } cctx{start_pfn_, end_pfn_, base};

    memblock_for_each_free_range(
        [](u64 phys_base, u64 phys_size, void *raw) {
            auto *c = static_cast<clear_ctx *>(raw);
            pfn_t r_start = phys_base >> pfn_shift;
            pfn_t r_end = (phys_base + phys_size) >> pfn_shift;
            if (r_end <= c->zone_start || r_start >= c->zone_end)
                return;
            if (r_start < c->zone_start)
                r_start = c->zone_start;
            if (r_end > c->zone_end)
                r_end = c->zone_end;
            for (pfn_t pfn = r_start; pfn < r_end; ++pfn)
                c->base[pfn - c->zone_start].remove_flags(page::flag_buddy_unavailable);
        },
        &cctx);

    auto *const allocator = new (impl_ptr_) buddy_t(static_cast<u32>(page_count_), detail::buddy_operator(base));
    impl_ = allocator;

    // Replay all non-free runs (holes + reserved regions) into buddy via alloc_at().
    u64 index = 0;
    reserved_page_count_ = 0;
    while (index < page_count_)
    {
        while (index < page_count_ && !base[index].has_flag(page::flag_buddy_unavailable))
            ++index;
        const u64 first = index;
        while (index < page_count_ && base[index].has_flag(page::flag_buddy_unavailable))
            ++index;
        if (first == index)
            continue;

        const u64 run_len = index - first;
        if (!allocator->alloc_at(static_cast<u32>(first), static_cast<u32>(run_len)))
            KLOG_PANIC("memblock reservation replay failed zone={} first={} pages={}", id_, first, run_len);

        for (u64 i = first; i < index; ++i)
        {
            base[i].remove_flags(page::flag_buddy_unavailable);
            base[i].set_type(page_type::reserved);
            base[i].init_ref(1);
            base[i].reset_payload();
        }
        reserved_page_count_ += run_len;
    }

    compute_watermarks();
    KLOG_INFO("Logical zone {} ({}) pfn={}-{} total={} usable={} reserved={} free={} wmarks={}/{}/{}", id_,
              type_ == zone_type::dma32 ? "DMA32" : "Normal", log::hex(start_pfn_), log::hex(end_pfn_), page_count_,
              usable_pages(), reserved_page_count_, free_pages(), wmark_min_, wmark_low_, wmark_high_);
}

u64 zone::free_pages() const noexcept
{
    if (impl_ == nullptr)
        return 0;
    return reinterpret_cast<const buddy_t *>(impl_ptr_)->free_pages();
}

u64 zone::free_blocks(int order) noexcept
{
    if (impl_ == nullptr || order < 0 || order > detail::max_buddy_order)
        return 0;
    uctx::RawSpinLockUninterruptibleContext ctx(spin_);
    return reinterpret_cast<buddy_t *>(impl_ptr_)->free_blocks(order);
}

phy_addr_t zone::malloc_order(u32 order, u64 requested_bytes, alloc_flags flags) noexcept
{
#if defined(NAOS_KASAN_SHADOW)
    static constexpr char nmi_message[] = "KASAN: zone allocation from NMI context is unsupported";
    kasan::reject_nmi_allocator_use(nmi_message, sizeof(nmi_message) - 1);
#else
    (void)requested_bytes;
#endif
    (void)flags;

    const u64 pages = 1ULL << order;
    phy_addr_t address = nullptr;
    bool hit_low_wmark = false;
    bool hit_min_wmark = false;
#if defined(NAOS_KASAN_SHADOW)
    u64 allocated_bytes = 0;
#endif
    {
        uctx::RawSpinLockUninterruptibleContext ctx(spin_);
        auto *allocator = reinterpret_cast<buddy_t *>(impl_ptr_);
        const u64 cur_free = allocator->free_pages();
        if (!has_alloc_flag(flags, alloc_flags::emergency) && (cur_free < pages || cur_free - pages < wmark_min_))
        {
            hit_min_wmark = true;
        }
        else
        {
            auto index = allocator->alloc(pages);
            if (likely(index.has_value()))
            {
                page *const p = pfn_to_page(start_pfn_ + *index);
                if (unlikely(p->ref_count() != 0))
                    KLOG_PANIC("buddy allocated page with non-zero ref_count={} pfn={}", p->ref_count(),
                               log::hex(start_pfn_ + *index));
                p->reset_payload(); // Clear free-list next/prev so dma_pin_count starts at 0.
                p->set_type(page_type::allocated_buddy);
                p->init_ref(1);
                address = page_to_pa(p);
                if (unlikely(allocator->free_pages() < wmark_low_))
                    hit_low_wmark = true;
#if defined(NAOS_KASAN_SHADOW)
                allocated_bytes = buddy_block_size(p);
#endif
#if defined(NAOS_BOOT_MEMORY_PROFILE)
                profile_allocation(buddy_block_size(p) / page_size);
#endif
            }
        }
    }
    if (unlikely(hit_min_wmark))
        reclaim::notify_low_watermark(true);
    else if (unlikely(hit_low_wmark))
        reclaim::notify_low_watermark(false);
#if defined(NAOS_KASAN_SHADOW)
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

bool zone::free(phy_addr_t ptr) noexcept
{
#if defined(NAOS_KASAN_SHADOW)
    static constexpr char nmi_message[] = "KASAN: zone free from NMI context is unsupported";
    kasan::reject_nmi_allocator_use(nmi_message, sizeof(nmi_message) - 1);
#endif
    page *const p = pa_to_page(ptr);
    if (unlikely(p == nullptr))
        KLOG_PANIC("zone::free invalid physical address {}", log::hex(ptr.get()));

    // Atomic TOCTOU-free reference drop.
    if (!p->put_ref())
        return false;

    const pfn_t pfn = page_to_pfn(p);
    if (unlikely(pfn < start_pfn_ || pfn >= end_pfn_))
        KLOG_PANIC("zone::free pfn={} outside zone {} ({}-{})", log::hex(pfn), id_, log::hex(start_pfn_),
                   log::hex(end_pfn_));

    if (p->type() == page_type::allocated_buddy || p->type() == page_type::user_page)
    {
        const u32 pins = dma_page_view(p).pin_count();
        if (unlikely(pins != 0))
            KLOG_PANIC("freeing DMA-pinned buddy page address={} pins={}", log::hex(ptr.get()), pins);
    }

#if defined(NAOS_KASAN_SHADOW)
    const u64 released_bytes = buddy_block_size(p);
    if (kasan::is_ready() && !kasan::poison(pa2va(ptr), released_bytes, kasan::poison_reason::freed))
        KLOG_PANIC("KASAN failed to poison buddy release address={} size={}", log::hex(ptr.get()), released_bytes);
#endif

    {
        uctx::RawSpinLockUninterruptibleContext ctx(spin_);
        if (unlikely(p->ref_count() != 0))
            KLOG_PANIC("buddy page reference changed during final release address={}", log::hex(ptr.get()));
        p->remove_flags(page::flag_kmalloc_buddy | page::flag_compound_tail);
        p->reset_payload();
        p->set_type(page_type::allocated_buddy);
        const int block_order = p->buddy_order();
        if (block_order > 0 && block_order <= detail::max_buddy_order)
        {
            const u64 block_pages = 1ULL << block_order;
            for (u64 i = 1; i < block_pages; ++i)
            {
                p[i].remove_flags(page::flag_kmalloc_buddy | page::flag_compound_tail);
                p[i].reset_payload();
                p[i].set_type(page_type::free_buddy);
            }
        }
        auto *allocator = reinterpret_cast<buddy_t *>(impl_ptr_);
        const u32 local_index = static_cast<u32>(pfn - start_pfn_);
        if (unlikely(!allocator->free(local_index)))
            KLOG_PANIC("buddy free failed zone={} local_index={} pfn={}", id_, local_index, log::hex(pfn));
#if defined(NAOS_BOOT_MEMORY_PROFILE)
        boot_profile_used_pages.fetch_sub(buddy_block_size(p) / page_size, std::memory_order_relaxed);
#endif
    }
    if (unlikely(reclaim::current_pressure_level() != memory_pressure_level::normal && free_pages() >= wmark_high_))
        reclaim::check_pressure_recovery();
    return true;
}

// --- zones manager ---

namespace
{
struct zone_cluster_desc
{
    zone_type type;
    pfn_t start_pfn;
    pfn_t end_pfn;
};

NAOS_KASAN_NOSAN void add_cluster_piece(zone_cluster_desc *clusters, u32 &cluster_count, zone_type type,
                                        pfn_t start_pfn, pfn_t end_pfn) noexcept
{
    if (start_pfn >= end_pfn)
        return;
    if (cluster_count > 0 && clusters[cluster_count - 1].type == type)
    {
        const pfn_t prev_end = clusters[cluster_count - 1].end_pfn;
        // Coalesce into the same buddy cluster if all PFNs across the gap are vmemmap-valid
        // and the combined span fits in u32 page indices (<= 16 TiB).
        if (start_pfn >= prev_end && (end_pfn - clusters[cluster_count - 1].start_pfn) <= 0x7FFF'FFFFULL &&
            all_pfns_valid(prev_end, start_pfn))
        {
            clusters[cluster_count - 1].end_pfn = end_pfn;
            return;
        }
    }
    if (cluster_count >= zones::max_logical_zones)
        KLOG_PANIC("Too many disjoint logical zone clusters (max={})", zones::max_logical_zones);
    clusters[cluster_count++] = {type, start_pfn, end_pfn};
}
} // namespace

NAOS_KASAN_NOSAN void zones::build_from_memblock() noexcept
{
    count_ = 0;
    const auto *regions = memblock_memory_regions();
    const u32 region_count = memblock_memory_count();

    zone_cluster_desc clusters[max_logical_zones]{};
    u32 cluster_count = 0;

    for (u32 i = 0; i < region_count; ++i)
    {
        const pfn_t r_start = regions[i].base >> pfn_shift;
        const pfn_t r_end = (regions[i].base + regions[i].size) >> pfn_shift;
        if (r_end <= dma32_limit_pfn)
        {
            add_cluster_piece(clusters, cluster_count, zone_type::dma32, r_start, r_end);
        }
        else if (r_start >= dma32_limit_pfn)
        {
            add_cluster_piece(clusters, cluster_count, zone_type::normal, r_start, r_end);
        }
        else
        {
            add_cluster_piece(clusters, cluster_count, zone_type::dma32, r_start, dma32_limit_pfn);
            add_cluster_piece(clusters, cluster_count, zone_type::normal, dma32_limit_pfn, r_end);
        }
    }

    if (cluster_count == 0)
        KLOG_PANIC("No usable logical zones constructed from memblock");

    count_ = static_cast<int>(cluster_count);
    for (int i = 0; i < count_; ++i)
        zone_array_[i].init(static_cast<u8>(i), clusters[i].type, clusters[i].start_pfn, clusters[i].end_pfn);
}

void zones::initialize_runtime_allocators() noexcept
{
    for (int i = 0; i < count_; ++i)
        zone_array_[i].initialize_runtime_allocator();
#if defined(NAOS_BOOT_MEMORY_PROFILE)
    profile_allocation(total_pages() - free_pages());
#endif
}

zone *zones::zone_for_page(const page *p) noexcept
{
    if (unlikely(p == nullptr))
        return nullptr;
    const u8 id = p->zone_id();
    if (likely(id < static_cast<u8>(count_)))
        return &zone_array_[id];
    return nullptr;
}

void zones::record_allocation_request(u64 requested_pages) noexcept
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

void zones::record_allocation_order(int order) noexcept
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

void zones::record_free(int order) noexcept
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

void zones::record_allocation_failure(int order) noexcept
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

void zones::record_physical_category_pages(physical_page_category category, i64 delta_pages) noexcept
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

void *zones::try_alloc_pages_sized(u32 order, u64 requested_bytes, alloc_flags flags,
                                   physical_page_category category) noexcept
{
#if defined(NAOS_KASAN_SHADOW)
    static constexpr char nmi_message[] = "KASAN: buddy allocation from NMI context is unsupported";
    kasan::reject_nmi_allocator_use(nmi_message, sizeof(nmi_message) - 1);
#endif
    const u64 pages = order <= static_cast<u32>(buddy_max_order) ? (1ULL << order) : 0;
    record_allocation_request(pages);
    if (unlikely(order > static_cast<u32>(buddy_max_order)))
    {
        record_allocation_failure(static_cast<int>(order));
        return nullptr;
    }

    const u64 max_bytes = pages * page_size;
    if (requested_bytes == 0 || requested_bytes > max_bytes)
        requested_bytes = max_bytes;

    auto try_zone_type = [&](zone_type target_type) -> void * {
        for (int i = 0; i < count_; ++i)
        {
            if (zone_array_[i].type() != target_type)
                continue;
            const phy_addr_t p = zone_array_[i].malloc_order(order, requested_bytes, flags);
            if (p == nullptr)
                continue;

            page *const allocated_page = pa_to_page(p);
            const int actual_order = allocated_page->buddy_order();
            allocated_page->set_category(category);
            record_allocation_order(actual_order);
            record_physical_category_pages(category, static_cast<i64>(1ULL << actual_order));
            void *const va = pa2va(p);
            if (has_alloc_flag(flags, alloc_flags::zero))
                memset(va, 0, requested_bytes);
#ifdef _DEBUG
            else
                memset(va, 0xFA, requested_bytes);
#endif
            return va;
        }
        return nullptr;
    };

    auto attempt_alloc = [&](alloc_flags attempt_flags) -> void * {
        if (has_alloc_flag(attempt_flags, alloc_flags::dma32))
            return try_zone_type(zone_type::dma32);
        // Prefer Normal (>= 4 GiB) first to preserve low 4 GiB DMA32 RAM.
        void *res = try_zone_type(zone_type::normal);
        if (res == nullptr)
            res = try_zone_type(zone_type::dma32);
        return res;
    };

    void *result = attempt_alloc(flags);
    if (unlikely(result == nullptr && !has_alloc_flag(flags, alloc_flags::emergency)))
    {
        reclaim::notify_low_watermark(true);
        if (reclaim::direct_reclaim(pages > 32 ? pages : 32) > 0)
            result = attempt_alloc(flags);
    }
    if (unlikely(result == nullptr && has_alloc_flag(flags, alloc_flags::no_fail)))
    {
        for (int attempt = 0; attempt < 3 && result == nullptr; ++attempt)
        {
            if (!reclaim::try_oom_kill())
                break;
            if (arch::idt::interrupts_enabled() && task::current() != nullptr)
            {
                for (int y = 0; y < 8; ++y)
                    task::thread_yield();
            }
            reclaim::direct_reclaim(pages > 32 ? pages : 32);
            result = attempt_alloc(flags);
        }
        if (result == nullptr)
        {
            // Last resort before panicking: allow emergency reserve for no_fail kernel paths.
            result = attempt_alloc(flags | alloc_flags::emergency);
        }
    }

    if (result == nullptr)
        record_allocation_failure(static_cast<int>(order));
    return result;
}

void *zones::alloc_pages_sized(u32 order, u64 requested_bytes, alloc_flags flags,
                               physical_page_category category) noexcept
{
    void *const ptr = try_alloc_pages_sized(order, requested_bytes, flags, category);
    if (unlikely(ptr == nullptr))
        KLOG_PANIC("Kernel OOM allocate order={} pages={} flags={}", order, 1ULL << order, static_cast<u32>(flags));
    return ptr;
}

void zones::free_pages(void *va) noexcept
{
    if (unlikely(va == nullptr))
        return;
#if defined(NAOS_KASAN_SHADOW)
    static constexpr char nmi_message[] = "KASAN: buddy free from NMI context is unsupported";
    kasan::reject_nmi_allocator_use(nmi_message, sizeof(nmi_message) - 1);
#endif
    page *const p = va_to_page(va);
    if (unlikely(p == nullptr))
        KLOG_PANIC("free_pages: invalid virtual address {}", log::hex(va));
    zone *const z = zone_for_page(p);
    kassert(z != nullptr, "free_pages: no owning zone for {}", log::hex(va));
    const int order = p->buddy_order();
    const auto category = p->category();
    if (z->free(page_to_pa(p)))
    {
        record_free(order);
        record_physical_category_pages(category, -static_cast<i64>(1ULL << order));
    }
}

void zones::page_add_reference(void *ptr) noexcept
{
    page *const p = va_to_page(ptr);
    if (unlikely(p == nullptr || !p->try_get_ref()))
        KLOG_PANIC("page_add_reference failed at {}", log::hex(ptr));
}

page *zones::get_page(void *ptr) noexcept { return va_to_page(ptr); }

u32 zones::get_page_reference(void *ptr) noexcept
{
    page *const p = va_to_page(ptr);
    return p != nullptr ? p->ref_count() : 0;
}

u64 zones::total_pages() const noexcept
{
    u64 ret = 0;
    for (int i = 0; i < count_; ++i)
        ret += zone_array_[i].total_pages();
    return ret;
}

u64 zones::free_pages() const noexcept
{
    u64 ret = 0;
    for (int i = 0; i < count_; ++i)
        ret += zone_array_[i].free_pages();
    return ret;
}

u64 zones::free_pages_by_type(zone_type type) const noexcept
{
    u64 ret = 0;
    for (int i = 0; i < count_; ++i)
        if (zone_array_[i].type() == type)
            ret += zone_array_[i].free_pages();
    return ret;
}

u64 zones::total_pages_by_type(zone_type type) const noexcept
{
    u64 ret = 0;
    for (int i = 0; i < count_; ++i)
        if (zone_array_[i].type() == type)
            ret += zone_array_[i].usable_pages();
    return ret;
}

u64 zones::reserved_pages() const noexcept
{
    u64 ret = 0;
    for (int i = 0; i < count_; ++i)
        ret += zone_array_[i].reserved_pages();
    return ret;
}

u64 zones::free_blocks(int order) noexcept
{
    if (order < 0 || order > buddy_max_order)
        return 0;
    u64 total = 0;
    for (int i = 0; i < count_; ++i)
        total += zone_array_[i].free_blocks(order);
    return total;
}

void zones::copy_allocation_counters(u64 &requests, u64 &failures, u64 &requested_pages, u64 *allocations, u64 *frees,
                                     u64 *failures_by_order) const noexcept
{
    requests = early_allocation_requests_.load(std::memory_order_relaxed);
    failures = early_allocation_failures_.load(std::memory_order_relaxed);
    requested_pages = early_requested_pages_.load(std::memory_order_relaxed);
    for (u32 order = 0; order < buddy_order_count; ++order)
    {
        allocations[order] = early_allocations_by_order_[order].load(std::memory_order_relaxed);
        frees[order] = early_frees_by_order_[order].load(std::memory_order_relaxed);
    }
    for (u32 order = 0; order < buddy_failure_order_count; ++order)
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

bool zones::copy_physical_category_pages(u64 *categories) const noexcept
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

// --- Free-function primary page allocation API ---

void *try_alloc_pages(u32 order, alloc_flags flags, physical_page_category category) noexcept
{
    return global_zones->try_alloc_pages_sized(order, order <= 11 ? (page_size << order) : 0, flags, category);
}

void *try_alloc_pages_sized(u32 order, u64 requested_bytes, alloc_flags flags, physical_page_category category) noexcept
{
    return global_zones->try_alloc_pages_sized(order, requested_bytes, flags, category);
}

void *alloc_pages(u32 order, alloc_flags flags, physical_page_category category) noexcept
{
    return global_zones->alloc_pages_sized(order, order <= 11 ? (page_size << order) : 0, flags, category);
}

void free_pages(void *va) noexcept { global_zones->free_pages(va); }

u32 pages_to_order(u64 pages) noexcept
{
    if (pages <= 1)
        return 0;
    return static_cast<u32>(64 - __builtin_clzll(pages - 1));
}

} // namespace memory
