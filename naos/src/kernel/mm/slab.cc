#include "kernel/mm/slab.hpp"
#include "kernel/arch/cpu.hpp"
#include "kernel/cpu.hpp"
#include "kernel/lock.hpp"
#include "kernel/log.hpp"
#include "kernel/mm/kasan.hpp"
#include "kernel/mm/memory.hpp"
#include "kernel/mm/page.hpp"
#include "kernel/mm/vmemmap.hpp"
#include "kernel/mm/zone.hpp"
#include "kernel/ucontext.hpp"
#include <atomic>
#include <new>

KLOG_MODULE(mm);

#if defined(NAOS_KASAN_SHADOW) && defined(_DEBUG)
extern "C" void *naos_kasan_raw_memset(void *destination, int value, u64 size) noexcept;
#endif

namespace memory
{
namespace
{
constinit lock::spinlock_t registry_lock{};
constinit slab_cache *registry_head = nullptr;
constinit slab_cache *registry_tail = nullptr;

u32 pages_to_order_slab(u64 pages) noexcept
{
    if (pages <= 1)
        return 0;
    return static_cast<u32>(64 - __builtin_clzll(pages - 1));
}

#if defined(NAOS_KASAN_SHADOW)
constexpr u64 quarantine_budget_divisor = 64;
constexpr u64 quarantine_budget_cap = 16 * 1024 * 1024;
constexpr u32 quarantine_slots_per_cpu = 64;
constexpr u32 quarantine_max_drain_slots = 64;
constexpr u64 quarantine_max_drain_bytes = 64 * 1024;

std::atomic<u64> quarantine_reserved_bytes{0};
std::atomic<u64> quarantine_unassigned_bypassed_slots{0};
static_assert(std::atomic<u64>::is_always_lock_free);

struct quarantine_entry
{
    slab_cache *cache = nullptr;
    slab *owner = nullptr;
    u64 index = 0;
    u64 charge = 0;
};
static_assert(sizeof(quarantine_entry) == 32);

struct alignas(64) per_cpu_quarantine
{
    quarantine_entry entries[quarantine_slots_per_cpu]{};
    u32 head = 0;
    u32 tail = 0;
    u32 count = 0;
    u64 held_bytes = 0;
    u64 reserved_bytes = 0;
    std::atomic<bool> drain_requested{false};
    bool draining = false;
    std::atomic<u64> stats_held_bytes{0};
    std::atomic<u64> stats_held_slots{0};
    std::atomic<u64> stats_bypassed_slots{0};
    std::atomic<u64> stats_drained_slots{0};
};

static_assert(alignof(per_cpu_quarantine) == 64);
static_assert(sizeof(per_cpu_quarantine) % 64 == 0);

per_cpu_quarantine quarantine_queues[arch::cpu::max_cpu_support]{};

u64 total_quarantine_budget() noexcept
{
    const u64 memory_budget = memory::get_max_available_memory() / quarantine_budget_divisor;
#if defined(NAOS_KASAN_QUARANTINE_AUTO)
    return memory_budget < quarantine_budget_cap ? memory_budget : quarantine_budget_cap;
#else
    constexpr u64 configured_budget = NAOS_KASAN_QUARANTINE_BYTES;
    return memory_budget < configured_budget ? memory_budget : configured_budget;
#endif
}

u64 per_cpu_quarantine_budget(u64 total_budget) noexcept
{
    u64 cpu_count = cpu::count();
    if (cpu_count == 0)
        cpu_count = 1;
    if (cpu_count > arch::cpu::max_cpu_support)
        cpu_count = arch::cpu::max_cpu_support;
    return total_budget / cpu_count;
}

bool reserve_quarantine_capacity(u64 bytes, u64 budget) noexcept
{
    u64 reserved = quarantine_reserved_bytes.load(std::memory_order_relaxed);
    while (reserved <= budget && bytes <= budget - reserved)
    {
        if (quarantine_reserved_bytes.compare_exchange_weak(reserved, reserved + bytes, std::memory_order_relaxed,
                                                            std::memory_order_relaxed))
            return true;
    }
    return false;
}

void release_quarantine_capacity(u64 bytes) noexcept
{
    if (bytes != 0)
        quarantine_reserved_bytes.fetch_sub(bytes, std::memory_order_relaxed);
}

bool enqueue_quarantined_slot(slab_cache *cache, slab *owner, u64 index, u64 charge, u64 total_budget) noexcept
{
    if (!cpu::current_is_initialized())
    {
        quarantine_unassigned_bypassed_slots.fetch_add(1, std::memory_order_relaxed);
        return false;
    }

    const u32 cpu_id = cpu::current().id();
    if (cpu_id >= arch::cpu::max_cpu_support)
    {
        quarantine_unassigned_bypassed_slots.fetch_add(1, std::memory_order_relaxed);
        return false;
    }

    auto &queue = quarantine_queues[cpu_id];
    const u64 budget = per_cpu_quarantine_budget(total_budget);

    if (queue.reserved_bytes > budget)
    {
        const u64 target_reserved = queue.held_bytes > budget ? queue.held_bytes : budget;
        if (queue.reserved_bytes > target_reserved)
        {
            const u64 released = queue.reserved_bytes - target_reserved;
            queue.reserved_bytes = target_reserved;
            release_quarantine_capacity(released);
        }
    }

    if (charge == 0 || charge > quarantine_max_drain_bytes || charge > budget ||
        queue.count == quarantine_slots_per_cpu || queue.held_bytes > budget - charge)
    {
        if (queue.count != 0)
            queue.drain_requested.store(true, std::memory_order_relaxed);
        queue.stats_bypassed_slots.fetch_add(1, std::memory_order_relaxed);
        return false;
    }

    const u64 local_credit = queue.reserved_bytes - queue.held_bytes;
    if (local_credit < charge)
    {
        const u64 needed = charge - local_credit;
        const u64 local_room = budget - queue.reserved_bytes;
        const u64 page_mask = memory::page_size - 1;
        u64 refill = needed;
        if (needed <= ~u64{0} - page_mask)
            refill = (needed + page_mask) & ~page_mask;
        const u64 remaining_slots = quarantine_slots_per_cpu - queue.count;
        const u64 queue_capacity = charge * remaining_slots;
        if (refill > local_room)
            refill = local_room;
        if (refill > queue_capacity)
            refill = queue_capacity;

        bool reserved = reserve_quarantine_capacity(refill, total_budget);
        if (!reserved && refill != needed)
        {
            refill = needed;
            reserved = reserve_quarantine_capacity(refill, total_budget);
        }
        if (!reserved)
        {
            if (queue.count != 0)
                queue.drain_requested.store(true, std::memory_order_relaxed);
            queue.stats_bypassed_slots.fetch_add(1, std::memory_order_relaxed);
            return false;
        }
        queue.reserved_bytes += refill;
    }

    queue.entries[queue.tail] = {cache, owner, index, charge};
    queue.tail = (queue.tail + 1) % quarantine_slots_per_cpu;
    queue.count++;
    queue.held_bytes += charge;
    queue.stats_held_bytes.fetch_add(charge, std::memory_order_relaxed);
    queue.stats_held_slots.fetch_add(1, std::memory_order_relaxed);
    return true;
}

void drain_quarantine_if_requested() noexcept
{
    if (!cpu::current_is_initialized())
        return;

    const u32 cpu_id = cpu::current().id();
    if (cpu_id >= arch::cpu::max_cpu_support)
        return;

    auto &queue = quarantine_queues[cpu_id];
    if (!queue.drain_requested.load(std::memory_order_relaxed))
        return;
    if (!arch::idt::interrupts_enabled())
        return;

    bool old_if = arch::idt::save_and_disable();
    if (!queue.drain_requested.load(std::memory_order_relaxed) || queue.draining)
    {
        if (old_if)
            arch::idt::enable();
        return;
    }
    queue.drain_requested.store(false, std::memory_order_relaxed);
    queue.draining = true;
    if (old_if)
        arch::idt::enable();

    u32 drained_slots = 0;
    u64 drained_bytes = 0;
    while (drained_slots < quarantine_max_drain_slots)
    {
        old_if = arch::idt::save_and_disable();
        if (queue.count == 0)
        {
            if (old_if)
                arch::idt::enable();
            break;
        }

        const quarantine_entry entry = queue.entries[queue.head];
        if (drained_slots != 0 && entry.charge > quarantine_max_drain_bytes - drained_bytes)
        {
            queue.drain_requested.store(true, std::memory_order_relaxed);
            if (old_if)
                arch::idt::enable();
            break;
        }
        queue.head = (queue.head + 1) % quarantine_slots_per_cpu;
        queue.count--;
        if (old_if)
            arch::idt::enable();

        entry.cache->release_quarantined(entry.owner, entry.index);

        old_if = arch::idt::save_and_disable();
        queue.held_bytes -= entry.charge;
        queue.stats_held_bytes.fetch_sub(entry.charge, std::memory_order_relaxed);
        queue.stats_held_slots.fetch_sub(1, std::memory_order_relaxed);
        queue.stats_drained_slots.fetch_add(1, std::memory_order_relaxed);
        if (old_if)
            arch::idt::enable();

        drained_slots++;
        drained_bytes += entry.charge;
    }
    old_if = arch::idt::save_and_disable();
    queue.draining = false;
    const u64 cpu_budget = per_cpu_quarantine_budget(total_quarantine_budget());
    u64 target_reserved = queue.reserved_bytes;
    if (queue.count == 0)
        target_reserved = queue.held_bytes;
    else if (target_reserved > cpu_budget)
        target_reserved = queue.held_bytes > cpu_budget ? queue.held_bytes : cpu_budget;
    if (target_reserved < queue.reserved_bytes)
    {
        const u64 released = queue.reserved_bytes - target_reserved;
        queue.reserved_bytes = target_reserved;
        release_quarantine_capacity(released);
    }
    queue.drain_requested.store(queue.count != 0, std::memory_order_relaxed);
    if (old_if)
        arch::idt::enable();
}

u64 checked_kasan_align_up(u64 value, u64 alignment) noexcept
{
    if (alignment == 0 || (alignment & (alignment - 1)) != 0 || value > ~u64{0} - (alignment - 1))
        KLOG_PANIC("invalid KASAN slab alignment value={} alignment={}", value, alignment);
    return (value + alignment - 1) & ~(alignment - 1);
}

u64 checked_kasan_slot_stride(u64 payload_size, u64 left_redzone, u64 right_redzone, u64 alignment) noexcept
{
    if (payload_size > ~u64{0} - left_redzone || payload_size + left_redzone > ~u64{0} - right_redzone)
        KLOG_PANIC("KASAN slab slot size overflow payload={} left={} right={}", payload_size, left_redzone,
                   right_redzone);
    return checked_kasan_align_up(payload_size + left_redzone + right_redzone, alignment);
}
#endif
} // namespace

namespace kasan
{
quarantine_stats get_quarantine_stats()
{
#if defined(NAOS_KASAN_SHADOW)
    quarantine_stats result{};
    result.budget_bytes = total_quarantine_budget();
    result.bypassed_slots = quarantine_unassigned_bypassed_slots.load(std::memory_order_relaxed);
    for (u32 cpu_id = 0; cpu_id < arch::cpu::max_cpu_support; ++cpu_id)
    {
        const auto &queue = quarantine_queues[cpu_id];
        result.held_bytes += queue.stats_held_bytes.load(std::memory_order_relaxed);
        result.held_slots += queue.stats_held_slots.load(std::memory_order_relaxed);
        result.bypassed_slots += queue.stats_bypassed_slots.load(std::memory_order_relaxed);
        result.drained_slots += queue.stats_drained_slots.load(std::memory_order_relaxed);
    }
    return result;
#else
    return {};
#endif
}
} // namespace kasan

// --- slab_cache implementation ---

slab_cache::slab_cache(const char *name, u64 size, u64 align, u64 flags) noexcept
#if defined(NAOS_KASAN_SHADOW)
    : slot_alignment_(align < 8 ? 8 : align)
    , obj_align_size_(checked_kasan_align_up(size, slot_alignment_))
    , payload_offset_(checked_kasan_align_up(16, slot_alignment_))
    , slot_stride_(checked_kasan_slot_stride(obj_align_size_, payload_offset_, payload_offset_, slot_alignment_))
#else
    : obj_align_size_(align_up(size, align < 8 ? 8 : align))
#endif
    , size_(size)
    , name_(name != nullptr ? name : "unnamed")
    , flags_(flags)
#if !defined(NAOS_KASAN_SHADOW)
    , align_(align < 8 ? 8 : align)
#endif
{
    const u64 slot_alignment = slot_alignment_value();
    const u64 slot_stride = slot_stride_value();
    const u64 header_aligned = align_up(sizeof(slab), slot_alignment);
    const u64 restsize = page_size > header_aligned ? page_size - header_aligned : 0;

    if (slot_stride * 64 > restsize)
    {
        if (slot_stride * 16 > restsize)
        {
            if (slot_stride * 4 > restsize)
            {
                if (slot_stride > restsize)
                {
                    page_pre_slab_ = 16;
                    node_pre_slab_ = static_cast<u32>((page_size * 16 - header_aligned) / slot_stride);
                }
                else
                {
                    page_pre_slab_ = 8;
                    node_pre_slab_ = static_cast<u32>((page_size * 8 - header_aligned) / slot_stride);
                }
            }
            else
            {
                page_pre_slab_ = 4;
                node_pre_slab_ = static_cast<u32>((page_size * 4 - header_aligned) / slot_stride);
            }
        }
        else
        {
            page_pre_slab_ = 2;
            node_pre_slab_ = static_cast<u32>((page_size * 2 - header_aligned) / slot_stride);
        }
    }
    else
    {
        page_pre_slab_ = 1;
        node_pre_slab_ = static_cast<u32>(restsize / slot_stride);
    }

    if (node_pre_slab_ > 512)
        node_pre_slab_ = 512;

#if !defined(NAOS_KASAN_SHADOW)
    // Allocate unified per-CPU magazines for this cache directly from buddy pages.
    constexpr u64 mag_bytes = sizeof(slab_cpu_magazine) * arch::cpu::max_cpu_support;
    const u64 mag_pages = align_up(mag_bytes, page_size) / page_size;
    void *const mag_mem =
        try_alloc_pages(pages_to_order_slab(mag_pages), alloc_flags::zero, physical_page_category::kernel_heap);
    if (mag_mem != nullptr)
    {
        magazines_ = static_cast<slab_cpu_magazine *>(mag_mem);
        for (u32 i = 0; i < arch::cpu::max_cpu_support; ++i)
            new (&magazines_[i]) slab_cpu_magazine();
    }
#endif
}

slab *slab_cache::new_memory_node() noexcept
{
    const u32 order = pages_to_order_slab(page_pre_slab_);
    void *const allocation = try_alloc_pages(order, alloc_flags::none, physical_page_category::kernel_heap);
    if (unlikely(allocation == nullptr))
    {
        ++allocation_failure_count_;
        return nullptr;
    }

    slab *const s = new (allocation) slab(node_pre_slab_, color_offset_);
    s->data_ptr = reinterpret_cast<char *>(s) + align_up(sizeof(slab), slot_alignment_value());
    s->bitmap.reset_all();
#if !defined(NAOS_KASAN_SHADOW)
    for (auto &word : s->live_bits)
        word.store(0, std::memory_order_relaxed);
#endif
#if defined(NAOS_KASAN_SHADOW)
    if (kasan::is_ready() && !kasan::poison(s->data_ptr, static_cast<u64>(node_pre_slab_) * slot_stride_value(),
                                            kasan::poison_reason::redzone))
        KLOG_PANIC("failed to poison new slab slots cache={} slab={}", log::hex(this), log::hex(s));
#endif

    page *p = va_to_page(s);
    for (u32 i = 0; i < page_pre_slab_; ++i, ++p)
        slab_page_view(p).bind(this);

    all_obj_count_ += node_pre_slab_;
    return s;
}

void slab_cache::delete_memory_node(slab *s) noexcept
{
    if (unlikely(s == nullptr || s->rest != node_pre_slab_ || all_obj_count_ < node_pre_slab_ ||
                 all_obj_used_ > all_obj_count_ - node_pre_slab_))
    {
        KLOG_PANIC("slab release with live objects slab={} rest={} target={}", log::hex(s), s == nullptr ? 0 : s->rest,
                   node_pre_slab_);
    }
    all_obj_count_ -= node_pre_slab_;
    page *p = va_to_page(s);
    for (u32 i = 0; i < page_pre_slab_; ++i, ++p)
        slab_page_view(p).unbind();
    s->~slab();
#if defined(NAOS_KASAN_SHADOW)
    if (kasan::is_ready() && !kasan::unpoison(s, static_cast<u64>(page_pre_slab_) * page_size))
        KLOG_PANIC("failed to unpoison reclaimed slab backing cache={} slab={}", log::hex(this), log::hex(s));
#endif
    free_pages(s);
}

#if !defined(NAOS_KASAN_SHADOW)
slab_cpu_magazine *slab_cache::local_magazine() noexcept
{
    if (magazines_ == nullptr || !cpu::current_is_initialized())
        return nullptr;
    const u32 cid = cpu::current().id();
    if (unlikely(cid >= arch::cpu::max_cpu_support))
        return nullptr;
    return &magazines_[cid];
}

void slab_cache::set_slot_live(void *ptr, bool live) noexcept
{
    if (unlikely(ptr == nullptr))
        KLOG_PANIC("null magazine slot");
    const u64 address = reinterpret_cast<u64>(ptr);
    auto *const owner = reinterpret_cast<slab *>(address & ~(page_size * page_pre_slab_ - 1));
    const u64 offset = address - reinterpret_cast<u64>(owner->data_ptr);
    const u64 index = offset / slot_stride_value();
    if (unlikely(offset % slot_stride_value() != 0 || index >= node_pre_slab_))
        KLOG_PANIC("invalid magazine slot ptr={}", log::hex(ptr));
    auto &word = owner->live_bits[index / 64];
    const u64 bit = 1ull << (index % 64);
    const auto previous =
        live ? word.fetch_or(bit, std::memory_order_relaxed) : word.fetch_and(~bit, std::memory_order_relaxed);
    if (unlikely(((previous & bit) != 0) == live))
        KLOG_PANIC("invalid magazine slot lifetime ptr={}", log::hex(ptr));
}

void slab_cache::drain_local_magazine(slab_cpu_magazine *cache) noexcept
{
    if (cache == nullptr)
        return;
    uctx::UninterruptibleContext interrupts;
    cache->drain_requested.store(false, std::memory_order_relaxed);
    u32 count = cache->count.load(std::memory_order_relaxed);
    if (count == 0)
        return;
    uctx::RawWriteLockContext guard(slab_lock_);
    while (count > 0)
        free_locked(cache->slots[--count], nullptr);
    cache->count.store(0, std::memory_order_relaxed);
}
#endif

void *slab_cache::try_alloc(u64 requested_size) noexcept
{
#if defined(NAOS_KASAN_SHADOW)
    static constexpr char nmi_message[] = "KASAN: slab allocation from NMI context is unsupported";
    kasan::reject_nmi_allocator_use(nmi_message, sizeof(nmi_message) - 1);
    const u64 unpoison_bytes = (requested_size == 0 || requested_size > size_) ? size_ : requested_size;
#else
    (void)requested_size;
#endif

    void *ptr = nullptr;
    {
        uctx::UninterruptibleContext interrupts;
#if !defined(NAOS_KASAN_SHADOW)
        if (auto *cache = local_magazine())
        {
            if (unlikely(cache->drain_requested.load(std::memory_order_relaxed)))
                drain_local_magazine(cache);

            u32 count = cache->count.load(std::memory_order_relaxed);
            if (count == 0)
            {
                uctx::RawWriteLockContext guard(slab_lock_);
                for (; count < slab_magazine_batch; ++count)
                {
                    void *const item = try_alloc_locked();
                    if (unlikely(item == nullptr))
                        break;
                    cache->slots[count] = item;
                }
                cache->count.store(count, std::memory_order_relaxed);
            }
            if (likely(count > 0))
            {
                ptr = cache->slots[--count];
                set_slot_live(ptr, true);
                cache->count.store(count, std::memory_order_relaxed);
                cache->allocations.fetch_add(1, std::memory_order_relaxed);
                return ptr;
            }
            return nullptr;
        }
#endif
        uctx::RawWriteLockContext guard(slab_lock_);
        ptr = try_alloc_locked();
        if (likely(ptr != nullptr))
        {
            ++allocation_count_;
#if !defined(NAOS_KASAN_SHADOW)
            if (magazines_ != nullptr)
                set_slot_live(ptr, true);
#endif
        }
    }

#if defined(NAOS_KASAN_SHADOW)
    if (ptr != nullptr)
    {
        if (kasan::is_ready() && !kasan::unpoison(ptr, unpoison_bytes))
            KLOG_PANIC("failed to unpoison slab object cache={} ptr={} size={}", log::hex(this), log::hex(ptr),
                       unpoison_bytes);
        drain_quarantine_if_requested();
    }
#endif
    return ptr;
}

void *slab_cache::alloc(u64 requested_size) noexcept
{
    void *const ptr = try_alloc(requested_size);
    if (unlikely(ptr == nullptr))
        KLOG_PANIC("slab_cache OOM cache={} size={}", name_, size_);
    return ptr;
}

void *slab_cache::try_alloc_locked() noexcept
{
    if (free_head_ == nullptr)
    {
        free_head_ = new_memory_node();
        if (unlikely(free_head_ == nullptr))
            return nullptr;
    }
    slab *const s = free_head_;
    auto &bitmap = s->bitmap;
    if (unlikely(s->rest == 0 || all_obj_used_ >= all_obj_count_))
    {
        KLOG_PANIC("slab free-list/accounting corruption slab={} rest={} used={} total={}", log::hex(s), s->rest,
                   all_obj_used_, all_obj_count_);
    }
    const u64 i = bitmap.scan_zero();
    if (unlikely(i >= bitmap.count() || i >= node_pre_slab_))
        KLOG_PANIC("slab bitmap has no free slot slab={} index={}", log::hex(s), i);
    if (unlikely(bitmap.get_bit(i)))
        KLOG_PANIC("slab bitmap scan returned an occupied slot slab={} index={}", log::hex(s), i);

    bitmap.set_bit(i);
    s->rest--;
    all_obj_used_++;

    if (s->rest == 0)
    {
        free_head_ = free_head_->next;
        if (used_head_ == nullptr)
        {
            s->next = nullptr;
            s->prev = nullptr;
        }
        else
        {
            s->prev = nullptr;
            s->next = used_head_;
            used_head_->prev = s;
        }
        used_head_ = s;
        if (free_head_)
            free_head_->prev = nullptr;
    }
    return s->data_ptr + i * slot_stride_value() + payload_offset_value();
}

void slab_cache::free(void *ptr, page *owner_page) noexcept
{
    if (unlikely(ptr == nullptr))
        return;
#if defined(NAOS_KASAN_SHADOW)
    static constexpr char nmi_message[] = "KASAN: slab free from NMI context is unsupported";
    kasan::reject_nmi_allocator_use(nmi_message, sizeof(nmi_message) - 1);
    free_impl(ptr, owner_page);
    drain_quarantine_if_requested();
#else
    (void)owner_page;
    uctx::UninterruptibleContext interrupts;
    if (magazines_ != nullptr)
        set_slot_live(ptr, false);
    if (auto *cache = local_magazine())
    {
        if (unlikely(cache->drain_requested.load(std::memory_order_relaxed)))
            drain_local_magazine(cache);

        u32 count = cache->count.load(std::memory_order_relaxed);
        if (count == slab_magazine_capacity)
        {
            uctx::RawWriteLockContext guard(slab_lock_);
            for (u32 i = 0; i < slab_magazine_batch; ++i)
                free_locked(cache->slots[--count], nullptr);
            cache->count.store(count, std::memory_order_relaxed);
        }
#ifdef _DEBUG
        memset(ptr, 0xff, obj_align_size_);
#endif
        cache->slots[count++] = ptr;
        cache->count.store(count, std::memory_order_relaxed);
        cache->frees.fetch_add(1, std::memory_order_relaxed);
        return;
    }
    free_impl(ptr, nullptr);
#endif
}

void slab_cache::free_impl(void *ptr, page *owner_page) noexcept
{
    uctx::RawWriteLockUninterruptibleContext ctx(slab_lock_);
    free_locked(ptr, owner_page);
    ++free_count_;
}

void slab_cache::free_locked(void *ptr, page *owner_page) noexcept
{
    if (unlikely(ptr == nullptr))
        KLOG_PANIC("free null slab pointer");

    const u64 address = reinterpret_cast<u64>(ptr);
#if defined(NAOS_KASAN_SHADOW)
    const auto page_address = reinterpret_cast<void *>(address & ~(page_size - 1));
    page *const page_entry = owner_page == nullptr ? va_to_page(page_address) : owner_page;
    if (unlikely(page_entry == nullptr || page_entry->type() != page_type::slab ||
                 slab_page_view(page_entry).owner() != this))
        KLOG_PANIC("free pointer has no slab owner ptr={} cache={}", log::hex(ptr), log::hex(this));
#else
    (void)owner_page;
#endif
    const u64 slot_stride = slot_stride_value();
    byte *const page_addr = reinterpret_cast<byte *>(address & ~(page_size * page_pre_slab_ - 1));
    slab *const s = reinterpret_cast<slab *>(page_addr);
    const u64 payload_address = reinterpret_cast<u64>(s->data_ptr) + payload_offset_value();
    if (unlikely(address < payload_address))
        KLOG_PANIC("free pointer precedes slab payloads ptr={} payload={}", log::hex(ptr), log::hex(payload_address));
    const u64 offset = address - payload_address;
    if (unlikely(offset % slot_stride != 0))
        KLOG_PANIC("free pointer is not a slab payload boundary ptr={} offset={} slot_stride={}", log::hex(ptr), offset,
                   slot_stride);
    const u64 index = offset / slot_stride;
    if (unlikely(index >= node_pre_slab_ || index >= s->bitmap.count()))
        KLOG_PANIC("free pointer is outside slab objects ptr={} index={}", log::hex(ptr), index);
    if (unlikely(!s->bitmap.get_bit(index)))
        KLOG_PANIC("free of unallocated slab slot or double free ptr={} index={}", log::hex(ptr), index);

#if defined(NAOS_KASAN_SHADOW)
    if (kasan::is_ready())
    {
        const auto shadow = kasan::check(ptr, 1);
        if (shadow.error == kasan::access_error::poisoned &&
            shadow.shadow == static_cast<u8>(kasan::poison_reason::freed))
            KLOG_PANIC("double free of quarantined slab object ptr={} index={}", log::hex(ptr), index);
    }
#endif
    if (unlikely(s->rest >= node_pre_slab_ || all_obj_used_ == 0 || all_obj_used_ > all_obj_count_))
        KLOG_PANIC("slab free accounting corruption slab={} rest={} used={} total={}", log::hex(s), s->rest,
                   all_obj_used_, all_obj_count_);

    bool release_slot = true;
#if defined(_DEBUG)
#if defined(NAOS_KASAN_SHADOW)
    naos_kasan_raw_memset(ptr, 0xFF, obj_align_size_);
#else
    memset(ptr, 0xFF, obj_align_size_);
#endif
#endif

#if defined(NAOS_KASAN_SHADOW)
    if (kasan::is_ready())
    {
        const u64 quarantine_budget = total_quarantine_budget();
        const bool quarantined =
            quarantine_budget != 0 && enqueue_quarantined_slot(this, s, index, slot_stride, quarantine_budget);
        if (!kasan::poison(ptr, obj_align_size_, kasan::poison_reason::freed))
            KLOG_PANIC("failed to poison freed slab object cache={} ptr={}", log::hex(this), log::hex(ptr));
        release_slot = !quarantined;
    }
#endif

    if (release_slot)
    {
        s->bitmap.reset_bit(index);
        s->rest++;
        all_obj_used_--;
        if (s->rest == 1)
        {
            slab *const p = s->prev;
            slab *const n = s->next;
            if (unlikely((p == nullptr && used_head_ != s) || (p != nullptr && p->next != s) ||
                         (n != nullptr && n->prev != s)))
                KLOG_PANIC("full slab is missing from used list slab={}", log::hex(s));
            if (n != nullptr)
                n->prev = p;
            if (p == nullptr)
                used_head_ = n;
            else
                p->next = n;
            s->prev = nullptr;
            s->next = free_head_;
            if (free_head_)
                free_head_->prev = s;
            free_head_ = s;
        }
    }

    // Keep at most one empty slab in free_head_ during normal operation.
    if (release_slot && s->rest == node_pre_slab_)
    {
        for (auto *node = free_head_; node; node = node->next)
        {
            if (node == s || node->rest != node_pre_slab_)
                continue;
            if (s->prev)
                s->prev->next = s->next;
            else
                free_head_ = s->next;
            if (s->next)
                s->next->prev = s->prev;
            delete_memory_node(s);
            break;
        }
    }
}

u64 slab_cache::shrink_empty_slabs() noexcept
{
    u64 reclaimed_pages = 0;
    uctx::RawWriteLockUninterruptibleContext ctx(slab_lock_);
    slab *node = free_head_;
    while (node != nullptr)
    {
        slab *const next = node->next;
        if (node->rest == node_pre_slab_)
        {
            if (node->prev)
                node->prev->next = next;
            else
                free_head_ = next;
            if (next)
                next->prev = node->prev;
            delete_memory_node(node);
            reclaimed_pages += page_pre_slab_;
        }
        node = next;
    }
    return reclaimed_pages;
}

u64 slab_cache::drain_magazines() noexcept
{
#if defined(NAOS_KASAN_SHADOW)
    return 0;
#else
    if (magazines_ == nullptr)
        return 0;
    u64 drained = 0;
    const u32 my_cpu = cpu::current_is_initialized() ? cpu::current().id() : ~u32{0};
    const u32 cpus = cpu::count() > 0 && cpu::count() <= arch::cpu::max_cpu_support ? cpu::count() : 1;
    for (u32 cid = 0; cid < cpus; ++cid)
    {
        if (cid == my_cpu)
        {
            const u32 before = magazines_[cid].count.load(std::memory_order_relaxed);
            drain_local_magazine(&magazines_[cid]);
            drained += before;
        }
        else if (magazines_[cid].count.load(std::memory_order_relaxed) > 0)
        {
            magazines_[cid].drain_requested.store(true, std::memory_order_relaxed);
        }
    }
    return drained;
#endif
}

void slab_cache::snapshot(slab_cache_status_t &result) noexcept
{
    uctx::RawReadLockUninterruptibleContext ctx(slab_lock_);
    result = {};
    result.object_size = size_;
    result.active_objects = all_obj_used_;
    result.total_objects = all_obj_count_;
    result.allocations = allocation_count_;
    result.frees = free_count_;
    result.allocation_failures = allocation_failure_count_;
#if !defined(NAOS_KASAN_SHADOW)
    if (magazines_ != nullptr)
    {
        for (u32 cid = 0; cid < arch::cpu::max_cpu_support; ++cid)
        {
            auto &cache = magazines_[cid];
            result.per_cpu_cache_objects += cache.count.load(std::memory_order_relaxed);
            result.allocations += cache.allocations.load(std::memory_order_relaxed);
            result.frees += cache.frees.load(std::memory_order_relaxed);
        }
        result.active_objects = result.per_cpu_cache_objects <= result.active_objects
                                    ? result.active_objects - result.per_cpu_cache_objects
                                    : 0;
    }
#endif
    u64 nlen = 0;
    while (name_[nlen] != '\0' && nlen < sizeof(result.name) - 1)
    {
        result.name[nlen] = name_[nlen];
        ++nlen;
    }
    result.name[nlen] = '\0';

    for (auto *node = free_head_; node != nullptr; node = node->next)
        if (node->rest == node_pre_slab_)
            result.empty_slabs++;
    for (auto *node = used_head_; node != nullptr; node = node->next)
        if (node->rest == node_pre_slab_)
            result.empty_slabs++;
    result.validity = 1ull | 2ull | 4ull | 8ull;
}

#if defined(NAOS_KASAN_SHADOW)
void slab_cache::release_quarantined(slab *s, u64 index) noexcept
{
    uctx::RawWriteLockUninterruptibleContext ctx(slab_lock_);
    if (unlikely(s == nullptr || index >= node_pre_slab_ || index >= s->bitmap.count() || !s->bitmap.get_bit(index) ||
                 s->rest >= node_pre_slab_ || all_obj_used_ == 0 || all_obj_used_ > all_obj_count_))
        KLOG_PANIC("invalid quarantined slab slot release cache={} slab={} index={}", log::hex(this), log::hex(s),
                   index);

    s->bitmap.reset_bit(index);
    s->rest++;
    all_obj_used_--;
    if (s->rest == 1)
    {
        slab *const p = s->prev;
        slab *const n = s->next;
        if (unlikely((p == nullptr && used_head_ != s) || (p != nullptr && p->next != s) ||
                     (n != nullptr && n->prev != s)))
            KLOG_PANIC("quarantined full slab is missing from used list slab={}", log::hex(s));
        if (n != nullptr)
            n->prev = p;
        if (p == nullptr)
            used_head_ = n;
        else
            p->next = n;
        s->prev = nullptr;
        s->next = free_head_;
        if (free_head_ != nullptr)
            free_head_->prev = s;
        free_head_ = s;
    }
}
#endif

void slab_cache::initialize_shadow_tracking() noexcept
{
#if defined(NAOS_KASAN_SHADOW)
    if (!kasan::is_shadow_mapped())
        return;

    auto initialize_node = [this](slab *node) {
        const u64 slot_stride = slot_stride_value();
        const u64 payload_offset = payload_offset_value();
        for (u64 index = 0; index < node_pre_slab_; ++index)
        {
            auto *const slot = node->data_ptr + index * slot_stride;
            const bool allocated = node->bitmap.get_bit(index);
            bool success = kasan::poison(slot, slot_stride, kasan::poison_reason::redzone);
            if (allocated)
                success = success && kasan::unpoison(slot + payload_offset, obj_align_size_);
            if (!success)
                return false;
        }
        return true;
    };

    for (slab *node = free_head_; node != nullptr; node = node->next)
        if (!initialize_node(node))
            KLOG_PANIC("failed to initialize free slab shadow cache={} slab={}", log::hex(this), log::hex(node));
    for (slab *node = used_head_; node != nullptr; node = node->next)
        if (!initialize_node(node))
            KLOG_PANIC("failed to initialize used slab shadow cache={} slab={}", log::hex(this), log::hex(node));
#endif
}

slab_cache *slab_cache::from_pointer(void *ptr, page **owner_page) noexcept
{
    if (owner_page != nullptr)
        *owner_page = nullptr;
    if (unlikely(ptr == nullptr))
        return nullptr;
    page *const p = va_to_page(ptr);
    if (likely(p != nullptr && p->type() == page_type::slab))
    {
        slab_cache *const cache = slab_page_view(p).owner();
        if (cache != nullptr && owner_page != nullptr)
            *owner_page = p;
        return cache;
    }
    return nullptr;
}

// --- slab_registry ---

void slab_registry::register_cache(slab_cache *cache) noexcept
{
    if (cache == nullptr)
        return;
    uctx::RawSpinLockUninterruptibleContext ctx(registry_lock);
    cache->registry_next_ = nullptr;
    if (registry_tail == nullptr)
    {
        registry_head = cache;
        registry_tail = cache;
    }
    else
    {
        registry_tail->registry_next_ = cache;
        registry_tail = cache;
    }
}

u32 slab_registry::visit_status(void (*callback)(const slab_cache_status_t &, void *), void *context,
                                u32 capacity) noexcept
{
    if (callback == nullptr || capacity == 0)
        return 0;
    // Snapshot cache pointers under the short registry lock, then snapshot each cache without holding registry_lock.
    slab_cache *caches[128]{};
    u32 count = 0;
    {
        uctx::RawSpinLockUninterruptibleContext ctx(registry_lock);
        for (auto *c = registry_head; c != nullptr && count < 128 && count < capacity; c = c->registry_next_)
            caches[count++] = c;
    }
    for (u32 i = 0; i < count; ++i)
    {
        slab_cache_status_t snap{};
        caches[i]->snapshot(snap);
        callback(snap, context);
    }
    return count;
}

u64 slab_registry::shrink_all_empty_slabs() noexcept
{
    slab_cache *caches[128]{};
    u32 count = 0;
    {
        uctx::RawSpinLockUninterruptibleContext ctx(registry_lock);
        for (auto *c = registry_head; c != nullptr && count < 128; c = c->registry_next_)
            caches[count++] = c;
    }
    u64 reclaimed = 0;
    for (u32 i = 0; i < count; ++i)
        reclaimed += caches[i]->shrink_empty_slabs();
    return reclaimed;
}

u64 slab_registry::drain_all_magazines() noexcept
{
    slab_cache *caches[128]{};
    u32 count = 0;
    {
        uctx::RawSpinLockUninterruptibleContext ctx(registry_lock);
        for (auto *c = registry_head; c != nullptr && count < 128; c = c->registry_next_)
            caches[count++] = c;
    }
    u64 drained = 0;
    for (u32 i = 0; i < count; ++i)
        drained += caches[i]->drain_magazines();
    return drained;
}

u64 slab_registry::count_empty_slab_pages() noexcept
{
    slab_cache *caches[128]{};
    u32 count = 0;
    {
        uctx::RawSpinLockUninterruptibleContext ctx(registry_lock);
        for (auto *c = registry_head; c != nullptr && count < 128; c = c->registry_next_)
            caches[count++] = c;
    }
    u64 pages = 0;
    for (u32 i = 0; i < count; ++i)
    {
        slab_cache_status_t snap{};
        caches[i]->snapshot(snap);
        pages += snap.empty_slabs * caches[i]->page_pre_slab_;
    }
    return pages;
}

u64 slab_registry::count_magazine_objects() noexcept
{
#if defined(NAOS_KASAN_SHADOW)
    return 0;
#else
    slab_cache *caches[128]{};
    u32 count = 0;
    {
        uctx::RawSpinLockUninterruptibleContext ctx(registry_lock);
        for (auto *c = registry_head; c != nullptr && count < 128; c = c->registry_next_)
            caches[count++] = c;
    }
    u64 objects = 0;
    for (u32 i = 0; i < count; ++i)
    {
        slab_cache_status_t snap{};
        caches[i]->snapshot(snap);
        objects += snap.per_cpu_cache_objects;
    }
    return objects;
#endif
}

#if defined(NAOS_KASAN_SHADOW)
u64 slab_registry::count_kasan_quarantine_pages() noexcept
{
    const auto stats = kasan::get_quarantine_stats();
    return (stats.held_bytes + page_size - 1) / page_size;
}

u64 slab_registry::drain_kasan_quarantine(u64 target_pages) noexcept
{
    (void)target_pages;
    if (!cpu::current_is_initialized())
        return 0;
    const u32 my_cpu = cpu::current().id();
    const u32 cpus = cpu::count() > 0 && cpu::count() <= arch::cpu::max_cpu_support ? cpu::count() : 1;
    for (u32 cid = 0; cid < cpus; ++cid)
    {
        if (quarantine_queues[cid].stats_held_slots.load(std::memory_order_relaxed) > 0)
            quarantine_queues[cid].drain_requested.store(true, std::memory_order_relaxed);
    }
    if (my_cpu < arch::cpu::max_cpu_support)
        drain_quarantine_if_requested();
    return shrink_all_empty_slabs();
}
#endif

slab_cache *create_slab_cache(const char *name, u64 size, u64 align, u64 flags) noexcept
{
    void *const mem = alloc_pages(0, alloc_flags::no_fail, physical_page_category::kernel_heap);
    auto *const cache = new (mem) slab_cache(name, size, align, flags);
    slab_registry::register_cache(cache);
    return cache;
}

} // namespace memory
