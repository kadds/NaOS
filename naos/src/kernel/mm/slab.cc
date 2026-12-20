#include "kernel/mm/slab.hpp"
#include "freelibcxx/string.hpp"
#include "kernel/arch/cpu.hpp"
#include "kernel/cpu.hpp"
#include "kernel/lock.hpp"
#include "kernel/log.hpp"
#include "kernel/mm/kasan.hpp"
#include "kernel/mm/memory.hpp"
#include "kernel/mm/new.hpp"
#include "kernel/mm/page.hpp"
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
#if !defined(NAOS_KASAN_SHADOW)
// Only the fixed, small kmalloc classes use magazines. Each CPU owns its
// cache and touches the shared slab bitmap only when moving a batch.
constexpr u32 magazine_classes = 16; // kmalloc-8 through kmalloc-384
constexpr u32 magazine_capacity = 16;
constexpr u32 magazine_batch = 8;
struct alignas(64) cpu_magazine
{
    void *slots[magazine_capacity]{};
    std::atomic<u32> count{0};
    std::atomic<u64> allocations{0};
    std::atomic<u64> frees{0};
};
cpu_magazine magazines[magazine_classes][arch::cpu::max_cpu_support]{};

cpu_magazine *local_magazine(u32 index)
{
    if (index >= magazine_classes || !cpu::current_is_initialized() || cpu::count() <= 1)
        return nullptr;
    return &magazines[index][cpu::current().id()];
}
#endif
#if defined(NAOS_KASAN_SHADOW)
constexpr u64 quarantine_budget_divisor = 64;
constexpr u64 quarantine_budget_cap = 16 * 1024 * 1024;
constexpr u32 quarantine_slots_per_cpu = 64;
constexpr u32 quarantine_max_drain_slots = 64;
constexpr u64 quarantine_max_drain_bytes = 64 * 1024;

// This counts both queued objects and batched per-CPU capacity credits.
// Reserving credits in batches avoids a shared atomic operation for every free.
std::atomic<u64> quarantine_reserved_bytes{0};
std::atomic<u64> quarantine_unassigned_bypassed_slots{0};
static_assert(std::atomic<u64>::is_always_lock_free);

struct quarantine_entry
{
    slab_group *group = nullptr;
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

u64 total_quarantine_budget()
{
    const u64 memory_budget = memory::get_max_available_memory() / quarantine_budget_divisor;
#if defined(NAOS_KASAN_QUARANTINE_AUTO)
    return memory_budget < quarantine_budget_cap ? memory_budget : quarantine_budget_cap;
#else
    constexpr u64 configured_budget = NAOS_KASAN_QUARANTINE_BYTES;
    return memory_budget < configured_budget ? memory_budget : configured_budget;
#endif
}

u64 per_cpu_quarantine_budget(u64 total_budget)
{
    u64 cpu_count = cpu::count();
    if (cpu_count == 0)
        cpu_count = 1;
    if (cpu_count > arch::cpu::max_cpu_support)
        cpu_count = arch::cpu::max_cpu_support;
    return total_budget / cpu_count;
}

bool reserve_quarantine_capacity(u64 bytes, u64 budget)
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

void release_quarantine_capacity(u64 bytes)
{
    if (bytes != 0)
        quarantine_reserved_bytes.fetch_sub(bytes, std::memory_order_relaxed);
}

bool enqueue_quarantined_slot(slab_group *group, slab *owner, u64 index, u64 charge, u64 total_budget)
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

    // CPU count can increase during SMP startup. Drop now-excess cached credit;
    // already queued bytes remain reserved until that CPU drains them.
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

    queue.entries[queue.tail] = {group, owner, index, charge};
    queue.tail = (queue.tail + 1) % quarantine_slots_per_cpu;
    queue.count++;
    queue.held_bytes += charge;
    queue.stats_held_bytes.fetch_add(charge, std::memory_order_relaxed);
    queue.stats_held_slots.fetch_add(1, std::memory_order_relaxed);
    return true;
}

void drain_quarantine_if_requested()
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

        entry.group->release_quarantined(entry.owner, entry.index);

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

u64 checked_kasan_align_up(u64 value, u64 alignment)
{
    if (alignment == 0 || (alignment & (alignment - 1)) != 0 || value > ~u64{0} - (alignment - 1))
        KLOG_PANIC("invalid KASAN slab alignment value={} alignment={}", value, alignment);
    return (value + alignment - 1) & ~(alignment - 1);
}

u64 checked_kasan_slot_stride(u64 payload_size, u64 left_redzone, u64 right_redzone, u64 alignment)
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

slab_cache_pool *global_kmalloc_slab_domain, *global_dma_slab_domain, *global_object_slab_domain,
    *global_acpi_slab_domain;
slab *slab_group::new_memory_node()
{
    void *allocation = memory::KernelBuddyAllocatorV->try_allocate_category(
        page_pre_slab * memory::page_size, 8, memory::physical_page_category::kernel_heap);
    if (allocation == nullptr)
    {
        allocation_failure_count++;
        KLOG_PANIC("slab backing allocation failed cache={} pages={}", name.cdata(), page_pre_slab);
    }
    slab *s = static_cast<slab *>(allocation);
    new (s) slab(node_pre_slab, 0);

    s->data_ptr = (char *)s + sizeof(slab);
    const u64 alignment = slot_alignment_value();
    s->data_ptr = (char *)(((u64)s->data_ptr + alignment - 1) & ~(alignment - 1));
    s->bitmap.reset_all();
#if defined(NAOS_KASAN_SHADOW)
    if (memory::kasan::is_ready() &&
        !memory::kasan::poison(s->data_ptr, static_cast<u64>(node_pre_slab) * slot_stride_value(),
                               memory::kasan::poison_reason::redzone))
        KLOG_PANIC("failed to poison new slab slots group={} slab={}", log::hex(this), log::hex(s));
#endif
    page *p = memory::global_zones->get_page(s);
    for (u32 i = 0; i < page_pre_slab; i++, p++)
    {
        p->set_ref_slab(this);
        p->add_flags(page::slab_set);
    }

    all_obj_count += node_pre_slab;
    return s;
}

void slab_group::delete_memory_node(slab *s)
{
    if (unlikely(s == nullptr || s->rest != node_pre_slab || all_obj_count < node_pre_slab ||
                 all_obj_used > all_obj_count - node_pre_slab))
    {
        KLOG_PANIC("slab release with live objects slab={} rest={} target={}", log::hex(s), s == nullptr ? 0 : s->rest,
                   node_pre_slab);
    }
    all_obj_count -= node_pre_slab;
    page *page_entry = memory::global_zones->get_page(s);
    for (u32 i = 0; i < page_pre_slab; ++i, ++page_entry)
    {
        page_entry->set_ref_slab(nullptr);
        page_entry->remove_flags(page::slab_set);
    }
    s->~slab();
#if defined(NAOS_KASAN_SHADOW)
    if (memory::kasan::is_ready() && !memory::kasan::unpoison(s, static_cast<u64>(page_pre_slab) * memory::page_size))
        KLOG_PANIC("failed to unpoison reclaimed slab backing group={} slab={}", log::hex(this), log::hex(s));
#endif
    memory::KernelBuddyAllocatorV->deallocate(s);
}

slab_group::slab_group(u64 size, const char *name, u64 align, u64 flags, bool static_name, u32 magazine_index)
#if defined(NAOS_KASAN_SHADOW)
    : slot_alignment(align < 8 ? 8 : align)
    , obj_align_size(checked_kasan_align_up(size, slot_alignment))
    , payload_offset(checked_kasan_align_up(16, slot_alignment))
    , slot_stride(checked_kasan_slot_stride(obj_align_size, payload_offset, payload_offset, slot_alignment))
#else
    : obj_align_size((size + align - 1) & ~(align - 1))
#endif
    , size(size)
    , name(static_name ? freelibcxx::string::from_cstr(name)
                       : freelibcxx::const_string_view(name).to_string(memory::KernelCommonAllocatorV))
    , flags(flags)
#if !defined(NAOS_KASAN_SHADOW)
    , align(align)
#endif
    , all_obj_count(0)
    , all_obj_used(0)
    , free_head(nullptr)
    , used_head(nullptr)
#if !defined(NAOS_KASAN_SHADOW)
    , magazine_index(magazine_index)
#endif
{
#if defined(NAOS_KASAN_SHADOW)
    (void)magazine_index;
#endif
    const u64 slot_alignment = slot_alignment_value();
    const u64 slot_stride = slot_stride_value();
    u64 restsize = memory::page_size - memory::align_up(sizeof(slab), slot_alignment);

    if (slot_stride * 64 > restsize)
    {
        if (slot_stride * 16 > restsize)
        {
            if (slot_stride * 4 > restsize)
            {
                if (slot_stride > restsize)
                {
                    page_pre_slab = 16;
                    node_pre_slab = (restsize + memory::page_size * 15) / slot_stride;
                }
                else
                {
                    page_pre_slab = 8;
                    node_pre_slab = (restsize + memory::page_size * 7) / slot_stride;
                }
            }
            else
            {
                page_pre_slab = 4;
                node_pre_slab = (restsize + memory::page_size * 3) / slot_stride;
            }
        }
        else
        {
            // 63 - 251
            page_pre_slab = 2;
            node_pre_slab = (restsize + memory::page_size) / slot_stride;
        }
    }
    else
    {
        // first page can save element >= 64
        page_pre_slab = 1;
        node_pre_slab = restsize / slot_stride;
    }
}

#if !defined(NAOS_KASAN_SHADOW)
void slab_group::set_slot_live(void *ptr, bool live)
{
    if (unlikely(ptr == nullptr))
        KLOG_PANIC("null magazine slot");
    const u64 address = reinterpret_cast<u64>(ptr);
    auto *owner = reinterpret_cast<slab *>(address & ~(memory::page_size * page_pre_slab - 1));
    const u64 offset = address - reinterpret_cast<u64>(owner->data_ptr);
    const u64 index = offset / slot_stride_value();
    if (unlikely(offset % slot_stride_value() != 0 || index >= node_pre_slab))
        KLOG_PANIC("invalid magazine slot ptr={}", log::hex(ptr));
    auto &word = owner->live_bits[index / 64];
    const u64 bit = 1ul << (index % 64);
    const auto previous =
        live ? word.fetch_or(bit, std::memory_order_relaxed) : word.fetch_and(~bit, std::memory_order_relaxed);
    if (unlikely(((previous & bit) != 0) == live))
        KLOG_PANIC("invalid magazine slot lifetime ptr={}", log::hex(ptr));
}
#endif

void *slab_group::alloc()
{
    uctx::UninterruptibleContext interrupts;
#if !defined(NAOS_KASAN_SHADOW)
    if (auto *cache = local_magazine(magazine_index))
    {
        auto count = cache->count.load(std::memory_order_relaxed);
        if (count == 0)
        {
            uctx::RawWriteLockContext guard(slab_lock);
            for (; count < magazine_batch; ++count)
                cache->slots[count] = alloc_locked();
            cache->count.store(count, std::memory_order_relaxed);
        }
        auto *ptr = cache->slots[--count];
        set_slot_live(ptr, true);
        cache->count.store(count, std::memory_order_relaxed);
        cache->allocations.fetch_add(1, std::memory_order_relaxed);
        return ptr;
    }
#endif
    uctx::RawWriteLockContext guard(slab_lock);
    auto *ptr = alloc_locked();
    ++allocation_count;
#if !defined(NAOS_KASAN_SHADOW)
    if (magazine_index < magazine_classes)
        set_slot_live(ptr, true);
#endif
    return ptr;
}

void *slab_group::alloc_locked()
{
    if (free_head == nullptr)
    {
        free_head = new_memory_node();
    }
    slab *slab = free_head;
    auto &bitmap = slab->bitmap;
    if (unlikely(slab->rest == 0 || all_obj_used >= all_obj_count))
    {
        KLOG_PANIC("slab free-list/accounting corruption slab={} rest={} used={} total={}", log::hex(slab), slab->rest,
                   all_obj_used, all_obj_count);
    }
    u64 i = bitmap.scan_zero();
    if (unlikely(i >= bitmap.count() || i >= node_pre_slab))
    {
        KLOG_PANIC("slab bitmap has no free slot slab={} index={} bitmap_count={} slab_count={}", log::hex(slab), i,
                   bitmap.count(), node_pre_slab);
    }
    if (unlikely(bitmap.get_bit(i)))
    {
        KLOG_PANIC("slab bitmap scan returned an occupied slot slab={} index={}", log::hex(slab), i);
    }
    bitmap.set_bit(i);
    if (unlikely(!bitmap.get_bit(i)))
    {
        KLOG_PANIC("slab bitmap failed to mark allocated slot slab={} index={}", log::hex(slab), i);
    }

    slab->rest--;
    all_obj_used++;

    if (slab->rest == 0)
    {
        free_head = free_head->next;
        if (used_head == nullptr)
        {
            slab->next = nullptr;
            slab->prev = nullptr;
        }
        else
        {
            slab->prev = nullptr;
            slab->next = used_head;
            used_head->prev = slab;
        }
        used_head = slab;
        if (free_head)
        {
            free_head->prev = nullptr;
        }
    }
    return slab->data_ptr + i * slot_stride_value() + payload_offset_value();
}

void slab_group::free(void *ptr)
{
#if !defined(NAOS_KASAN_SHADOW)
    uctx::UninterruptibleContext interrupts;
    if (magazine_index < magazine_classes)
        set_slot_live(ptr, false);
    if (auto *cache = local_magazine(magazine_index))
    {
        auto count = cache->count.load(std::memory_order_relaxed);
        if (count == magazine_capacity)
        {
            uctx::RawWriteLockContext guard(slab_lock);
            for (u32 i = 0; i < magazine_batch; ++i)
                free_locked(cache->slots[--count], nullptr);
            cache->count.store(count, std::memory_order_relaxed);
        }
#ifdef _DEBUG
        memset(ptr, 0xff, obj_align_size);
#endif
        cache->slots[count++] = ptr;
        cache->count.store(count, std::memory_order_relaxed);
        cache->frees.fetch_add(1, std::memory_order_relaxed);
        return;
    }
#endif
    free_impl(ptr, nullptr);
}

#if defined(NAOS_KASAN_SHADOW)
void slab_group::free_with_owner_page(void *ptr, page *owner_page)
{
    free_impl(ptr, owner_page);
    drain_quarantine_if_requested();
}
#endif

void slab_group::free_impl(void *ptr, page *owner_page)
{
    uctx::RawWriteLockUninterruptibleContext ctx(slab_lock);
    free_locked(ptr, owner_page);
    ++free_count;
}

void slab_group::free_locked(void *ptr, page *owner_page)
{
    if (unlikely(ptr == nullptr))
    {
        KLOG_PANIC("free null slab pointer");
    }
    const u64 address = reinterpret_cast<u64>(ptr);
#if defined(NAOS_KASAN_SHADOW)
    const auto page_address = reinterpret_cast<void *>(address & ~(memory::page_size - 1));
    page *page_entry = owner_page == nullptr ? memory::global_zones->get_page(page_address) : owner_page;
    if (unlikely(page_entry == nullptr || !page_entry->has_flags(page::slab_set) || page_entry->get_ref_slab() != this))
        KLOG_PANIC("free pointer has no slab owner ptr={} group={}", log::hex(ptr), log::hex(this));
#else
    (void)owner_page;
#endif
    const u64 slot_stride = slot_stride_value();
    byte *page_addr = reinterpret_cast<byte *>(address & ~(memory::page_size * page_pre_slab - 1));
    slab *s = reinterpret_cast<slab *>(page_addr);
    const u64 payload_address = reinterpret_cast<u64>(s->data_ptr) + payload_offset_value();
    if (unlikely(address < payload_address))
        KLOG_PANIC("free pointer precedes slab payloads ptr={} payload={}", log::hex(ptr), log::hex(payload_address));
    const u64 offset = address - payload_address;
    if (unlikely(offset % slot_stride != 0))
        KLOG_PANIC("free pointer is not a slab payload boundary ptr={} offset={} slot_stride={}", log::hex(ptr), offset,
                   slot_stride);
    const u64 index = offset / slot_stride;
    if (unlikely(index >= node_pre_slab || index >= s->bitmap.count()))
        KLOG_PANIC("free pointer is outside slab objects ptr={} index={} slab_count={} bitmap_count={}", log::hex(ptr),
                   index, node_pre_slab, s->bitmap.count());
    if (unlikely(!s->bitmap.get_bit(index)))
    {
        KLOG_PANIC("free of unallocated slab slot or double free ptr={} index={}", log::hex(ptr), index);
    }
#if defined(NAOS_KASAN_SHADOW)
    if (memory::kasan::is_ready())
    {
        const auto shadow = memory::kasan::check(ptr, 1);
        if (shadow.error == memory::kasan::access_error::poisoned &&
            shadow.shadow == static_cast<u8>(memory::kasan::poison_reason::freed))
            KLOG_PANIC("double free of quarantined slab object ptr={} index={}", log::hex(ptr), index);
    }
#endif
    if (unlikely(s->rest >= node_pre_slab || all_obj_used == 0 || all_obj_used > all_obj_count))
    {
        KLOG_PANIC("slab free accounting corruption slab={} rest={} used={} total={}", log::hex(s), s->rest,
                   all_obj_used, all_obj_count);
    }

    bool release_slot = true;
#if defined(_DEBUG)
#if defined(NAOS_KASAN_SHADOW)
    naos_kasan_raw_memset(ptr, 0xFFFF'FFFF, obj_align_size);
#else
    memset(ptr, 0xFFFF'FFFF, obj_align_size);
#endif
#endif

#if defined(NAOS_KASAN_SHADOW)
    if (memory::kasan::is_ready())
    {
        const u64 quarantine_budget = total_quarantine_budget();
        const bool quarantined =
            quarantine_budget != 0 && enqueue_quarantined_slot(this, s, index, slot_stride, quarantine_budget);
        if (!memory::kasan::poison(ptr, obj_align_size, memory::kasan::poison_reason::freed))
            KLOG_PANIC("failed to poison freed slab object group={} ptr={}", log::hex(this), log::hex(ptr));
        release_slot = !quarantined;
    }
#endif

    if (release_slot)
    {
        s->bitmap.reset_bit(index);
        s->rest++;
        all_obj_used--;
        if (s->rest == 1)
        {
            slab *p = s->prev;
            slab *n = s->next;
            if (unlikely((p == nullptr && used_head != s) || (p != nullptr && p->next != s) ||
                         (n != nullptr && n->prev != s)))
            {
                KLOG_PANIC("full slab is missing from used list slab={} prev={} next={}", log::hex(s), log::hex(p),
                           log::hex(n));
            }
            if (n != nullptr)
            {
                n->prev = p;
            }
            if (p == nullptr)
            {
                used_head = n;
            }
            else
            {
                p->next = n;
            }
            s->prev = nullptr;
            s->next = free_head;
            if (free_head)
            {
                if (unlikely(free_head->prev != nullptr))
                {
                    KLOG_PANIC("slab free-list head has a predecessor head={} prev={}", log::hex(free_head),
                               log::hex(free_head->prev));
                }
                free_head->prev = s;
            }
            free_head = s;
        }
    }
    if (release_slot && s->rest == node_pre_slab)
    {
        for (auto *node = free_head; node; node = node->next)
        {
            if (node == s || node->rest != node_pre_slab)
                continue;
            if (s->prev)
                s->prev->next = s->next;
            else
                free_head = s->next;
            if (s->next)
                s->next->prev = s->prev;
            delete_memory_node(s);
            break;
        }
    }
}

void slab_group::snapshot(slab_cache_status_t &result)
{
    uctx::RawReadLockUninterruptibleContext ctx(slab_lock);
    result = {};
    result.object_size = size;
    result.active_objects = all_obj_used;
    result.total_objects = all_obj_count;
    result.allocations = allocation_count;
    result.frees = free_count;
    result.allocation_failures = allocation_failure_count;
#if !defined(NAOS_KASAN_SHADOW)
    if (magazine_index < magazine_classes)
    {
        for (auto &cache : magazines[magazine_index])
        {
            result.per_cpu_cache_objects += cache.count.load(std::memory_order_relaxed);
            result.allocations += cache.allocations.load(std::memory_order_relaxed);
            result.frees += cache.frees.load(std::memory_order_relaxed);
        }
        result.active_objects = result.per_cpu_cache_objects <= result.active_objects
                                    ? result.active_objects - result.per_cpu_cache_objects
                                    : 0;
    }
#endif
    const auto name_bytes = name.size() < sizeof(result.name) - 1 ? name.size() : sizeof(result.name) - 1;
    memcpy(result.name, name.cdata(), name_bytes);
    for (auto *node = free_head; node != nullptr; node = node->next)
        if (node->rest == node_pre_slab)
            result.empty_slabs++;
    for (auto *node = used_head; node != nullptr; node = node->next)
        if (node->rest == node_pre_slab)
            result.empty_slabs++;
    result.validity = 1ull | 2ull | 4ull | 8ull;
}

#if defined(NAOS_KASAN_SHADOW)
void slab_group::release_quarantined(slab *s, u64 index)
{
    uctx::RawWriteLockUninterruptibleContext ctx(slab_lock);
    if (unlikely(s == nullptr || index >= node_pre_slab || index >= s->bitmap.count() || !s->bitmap.get_bit(index) ||
                 s->rest >= node_pre_slab || all_obj_used == 0 || all_obj_used > all_obj_count))
        KLOG_PANIC("invalid quarantined slab slot release group={} slab={} index={}", log::hex(this), log::hex(s),
                   index);

    s->bitmap.reset_bit(index);
    s->rest++;
    all_obj_used--;
    if (s->rest == 1)
    {
        slab *p = s->prev;
        slab *n = s->next;
        if (unlikely((p == nullptr && used_head != s) || (p != nullptr && p->next != s) ||
                     (n != nullptr && n->prev != s)))
            KLOG_PANIC("quarantined full slab is missing from used list slab={} prev={} next={}", log::hex(s),
                       log::hex(p), log::hex(n));
        if (n != nullptr)
            n->prev = p;
        if (p == nullptr)
            used_head = n;
        else
            p->next = n;
        s->prev = nullptr;
        s->next = free_head;
        if (free_head != nullptr)
        {
            if (unlikely(free_head->prev != nullptr))
                KLOG_PANIC("slab free-list head has a predecessor head={} prev={}", log::hex(free_head),
                           log::hex(free_head->prev));
            free_head->prev = s;
        }
        free_head = s;
    }
}
#endif

void slab_group::initialize_shadow_tracking()
{
#if defined(NAOS_KASAN_SHADOW)
    if (!memory::kasan::is_shadow_mapped())
        return;

    auto initialize_node = [this](slab *node) {
        const u64 slot_stride = slot_stride_value();
        const u64 payload_offset = payload_offset_value();
        for (u64 index = 0; index < node_pre_slab; ++index)
        {
            auto *slot = node->data_ptr + index * slot_stride;
            const bool allocated = node->bitmap.get_bit(index);
            bool success = memory::kasan::poison(slot, slot_stride, memory::kasan::poison_reason::redzone);
            if (allocated)
                success = success && memory::kasan::unpoison(slot + payload_offset, obj_align_size);
            if (!success)
                return false;
        }
        return true;
    };

    for (slab *node = free_head; node != nullptr; node = node->next)
        if (!initialize_node(node))
            KLOG_PANIC("failed to initialize free slab shadow group={} slab={}", log::hex(this), log::hex(node));
    for (slab *node = used_head; node != nullptr; node = node->next)
        if (!initialize_node(node))
            KLOG_PANIC("failed to initialize used slab shadow group={} slab={}", log::hex(this), log::hex(node));
#endif
}

slab_group *slab_group::get_group_from(void *ptr, page **owner_page)
{
    if (owner_page != nullptr)
        *owner_page = nullptr;
    byte *page_addr = reinterpret_cast<byte *>(reinterpret_cast<u64>(ptr) & ~(memory::page_size - 1));
    page *p = memory::global_zones->get_page(page_addr);
    if (likely(p != nullptr))
    {
        if (!p->has_flags(page::slab_set))
            return nullptr;
        slab_group *const group = p->get_ref_slab();
        if (group != nullptr && owner_page != nullptr)
            *owner_page = p;
        return group;
    }
    return nullptr;
}

slab_group *slab_cache_pool::find_slab_group(const freelibcxx::string &name)
{
    uctx::RawReadLockUninterruptibleContext ctx(group_lock);
    return map.get(name).value_or(nullptr);
}

u32 slab_cache_pool::visit_status(void (*callback)(const slab_cache_status_t &, void *), void *context, u32 capacity)
{
    if (callback == nullptr || capacity == 0)
        return 0;
    uctx::RawReadLockUninterruptibleContext ctx(group_lock);
    u32 copied = 0;
    for (auto it = map.begin(); it != map.end() && copied < capacity; ++it)
    {
        if (it->value == nullptr)
            continue;
        slab_cache_status_t snapshot{};
        it->value->snapshot(snapshot);
        callback(snapshot, context);
        copied++;
    }
    return copied;
}

slab_group *slab_cache_pool::create_new_slab_group(u64 size, freelibcxx::string name, u64 align, u64 flags)
{
    uctx::RawWriteLockUninterruptibleContext ctx(group_lock);
    slab_group *group = memory::New<slab_group>(memory::KernelCommonAllocatorV, size, name.data(), align, flags);
    map.insert(std::move(name), group);
    return group;
}

void slab_cache_pool::remove_slab_group(slab_group *slab_obj)
{
    uctx::RawWriteLockUninterruptibleContext ctx(group_lock);
    map.remove(slab_obj->get_name());
}

slab_cache_pool::slab_cache_pool()
    : map(memory::KernelCommonAllocatorV)
{
}

void *SlabObjectAllocator::allocate(u64 size, u64 align) noexcept
{
#if defined(NAOS_KASAN_SHADOW)
    static constexpr char nmi_message[] = "KASAN: slab allocation from NMI context is unsupported";
    memory::kasan::reject_nmi_allocator_use(nmi_message, sizeof(nmi_message) - 1);
#endif
    if (unlikely(size > slab_obj->get_size()))
        KLOG_PANIC("slab allocator can not alloc a larger size");

    auto ptr = slab_obj->alloc();
#if defined(NAOS_KASAN_SHADOW)
    if (memory::kasan::is_ready() && !memory::kasan::unpoison(ptr, size))
        KLOG_PANIC("failed to unpoison slab object group={} ptr={} size={}", log::hex(slab_obj), log::hex(ptr), size);
    drain_quarantine_if_requested();
#endif
    // #ifdef _DEBUG
    //     if (ptr != nullptr)
    //     {
    //         memset(ptr, 0xFFFF'FFFF, size);
    //     }
    // #endif
    return ptr;
};

void SlabObjectAllocator::deallocate(void *ptr) noexcept
{
#if defined(NAOS_KASAN_SHADOW)
    static constexpr char nmi_message[] = "KASAN: slab free from NMI context is unsupported";
    memory::kasan::reject_nmi_allocator_use(nmi_message, sizeof(nmi_message) - 1);
#endif
#if defined(_DEBUG) && !defined(NAOS_KASAN_SHADOW)
    if (ptr != nullptr)
    {
        memset(ptr, 0xFFFF'FFFF, slab_obj->get_size());
    }
#endif
#if defined(NAOS_KASAN_SHADOW)
    slab_obj->free_with_owner_page(ptr, nullptr);
#else
    slab_obj->free(ptr);
#endif
};

} // namespace memory
