#include "kernel/mm/reclaim.hpp"
#include "kernel/arch/idt.hpp"
#include "kernel/irq.hpp"
#include "kernel/lock.hpp"
#include "kernel/log.hpp"
#include "kernel/mm/memory.hpp"
#include "kernel/mm/slab.hpp"
#include "kernel/mm/zone.hpp"
#include "kernel/task.hpp"
#include "kernel/ucontext.hpp"
#include "kernel/wait.hpp"
#include <atomic>

KLOG_MODULE(mm);

namespace memory::reclaim
{
namespace
{
constinit lock::spinlock_t shrinker_lock{};
constinit shrinker *shrinker_head = nullptr;

constinit std::atomic<u32> pressure_level_state{static_cast<u32>(memory_pressure_level::normal)};
constinit std::atomic<bool> reclaimd_running{false};
constinit std::atomic<bool> reclaim_requested{false};
constinit std::atomic<u64> stat_reclaimd_wakeups{0};
constinit std::atomic<u64> stat_direct_reclaim_runs{0};
constinit std::atomic<u64> stat_reclaimed_pages{0};
constinit std::atomic<u64> stat_oom_kills{0};

constinit std::atomic<void (*)(memory_pressure_level) noexcept> pressure_observer{nullptr};

alignas(task::wait_queue_t) byte reclaim_wq_storage[sizeof(task::wait_queue_t)];
task::wait_queue_t *reclaim_wq = nullptr;

void update_pressure_level(memory_pressure_level next) noexcept
{
    const u32 next_val = static_cast<u32>(next);
    const u32 prev_val = pressure_level_state.exchange(next_val, std::memory_order_acq_rel);
    if (prev_val != next_val)
    {
        if (auto cb = pressure_observer.load(std::memory_order_acquire))
            cb(next);
    }
}

bool any_zone_below_low() noexcept
{
    if (global_zones == nullptr)
        return false;
    for (int i = 0; i < global_zones->zone_count(); ++i)
    {
        const auto *z = global_zones->at(i);
        if (z->free_pages() < z->watermark_low())
            return true;
    }
    return false;
}

bool all_zones_above_high() noexcept
{
    if (global_zones == nullptr)
        return true;
    for (int i = 0; i < global_zones->zone_count(); ++i)
    {
        const auto *z = global_zones->at(i);
        if (z->free_pages() < z->watermark_high())
            return false;
    }
    return true;
}

// --- Built-in shrinkers ---

u64 count_slab_empty(void *) noexcept { return slab_registry::count_empty_slab_pages(); }
u64 reclaim_slab_empty(void *, u64) noexcept { return slab_registry::shrink_all_empty_slabs(); }

u64 count_slab_magazines(void *) noexcept { return slab_registry::count_magazine_objects(); }
u64 reclaim_slab_magazines(void *, u64) noexcept
{
    slab_registry::drain_all_magazines();
    return slab_registry::shrink_all_empty_slabs();
}

constinit shrinker slab_empty_shrinker = {
    "slab_empty", 0, &count_slab_empty, &reclaim_slab_empty, nullptr, nullptr,
};

constinit shrinker slab_magazine_shrinker = {
    "slab_magazine", 1, &count_slab_magazines, &reclaim_slab_magazines, nullptr, nullptr,
};

#if defined(NAOS_KASAN_SHADOW)
u64 count_kasan_quarantine(void *) noexcept { return slab_registry::count_kasan_quarantine_pages(); }
u64 reclaim_kasan_quarantine(void *, u64 target) noexcept { return slab_registry::drain_kasan_quarantine(target); }

constinit shrinker kasan_quarantine_shrinker = {
    "kasan_quarantine", 2, &count_kasan_quarantine, &reclaim_kasan_quarantine, nullptr, nullptr,
};
#endif

void mm_reclaimd_main(task::thread_start_info_t *)
{
    KLOG_INFO("mm_reclaimd started");
    for (;;)
    {
        if (reclaim_wq != nullptr)
        {
            reclaim_wq->do_wait([] { return reclaim_requested.load(std::memory_order_acquire); }, nullptr, nullptr,
                                nullptr, false, task::block_reason::other);
        }
        reclaim_requested.store(false, std::memory_order_release);

        auto *cur = task::current();
        if (cur != nullptr)
            cur->reclaiming = true;

        u64 total = 0;
        for (int pass = 0; pass < 4 && !all_zones_above_high(); ++pass)
        {
            const u64 reclaimed = run_shrinkers(64);
            total += reclaimed;
            if (reclaimed == 0)
                break;
        }

        if (cur != nullptr)
            cur->reclaiming = false;

        if (all_zones_above_high())
            update_pressure_level(memory_pressure_level::normal);
        else if (!any_zone_below_low())
            update_pressure_level(memory_pressure_level::low);

        if (total > 0)
            KLOG_DEBUG("mm_reclaimd reclaimed {} pages", total);
    }
}
} // namespace

void register_shrinker(shrinker *s) noexcept
{
    if (s == nullptr || s->reclaim == nullptr)
        return;
    uctx::RawSpinLockUninterruptibleContext ctx(shrinker_lock);
    s->next = nullptr;
    if (shrinker_head == nullptr || s->priority < shrinker_head->priority)
    {
        s->next = shrinker_head;
        shrinker_head = s;
        return;
    }
    shrinker *cur = shrinker_head;
    while (cur->next != nullptr && cur->next->priority <= s->priority)
        cur = cur->next;
    s->next = cur->next;
    cur->next = s;
}

void init() noexcept
{
    register_shrinker(&slab_empty_shrinker);
    register_shrinker(&slab_magazine_shrinker);
#if defined(NAOS_KASAN_SHADOW)
    register_shrinker(&kasan_quarantine_shrinker);
#endif

    reclaim_wq = new (reclaim_wq_storage) task::wait_queue_t();
    reclaimd_running.store(true, std::memory_order_release);
    task::create_kernel_process("mm_reclaimd", &mm_reclaimd_main, nullptr, 0);
}

void notify_low_watermark(bool critical) noexcept
{
    const auto target = critical ? memory_pressure_level::critical : memory_pressure_level::low;
    const u32 cur = pressure_level_state.load(std::memory_order_relaxed);
    if (static_cast<u32>(target) > cur)
        update_pressure_level(target);

    if (!reclaimd_running.load(std::memory_order_acquire) || reclaim_wq == nullptr)
        return;
    if (!reclaim_requested.exchange(true, std::memory_order_acq_rel))
    {
        stat_reclaimd_wakeups.fetch_add(1, std::memory_order_relaxed);
        reclaim_wq->do_wake_up(1);
    }
}

void check_pressure_recovery() noexcept
{
    if (pressure_level_state.load(std::memory_order_relaxed) == static_cast<u32>(memory_pressure_level::normal))
        return;
    if (all_zones_above_high())
        update_pressure_level(memory_pressure_level::normal);
}

u64 run_shrinkers(u64 target_pages) noexcept
{
    shrinker *list[32]{};
    u32 count = 0;
    {
        uctx::RawSpinLockUninterruptibleContext ctx(shrinker_lock);
        for (shrinker *s = shrinker_head; s != nullptr && count < 32; s = s->next)
            list[count++] = s;
    }

    u64 total_reclaimed = 0;
    for (u32 i = 0; i < count; ++i)
    {
        const u64 remaining = target_pages > total_reclaimed ? target_pages - total_reclaimed : 1;
        const u64 reclaimed = list[i]->reclaim(list[i]->ctx, remaining);
        total_reclaimed += reclaimed;
        if (target_pages > 0 && total_reclaimed >= target_pages)
            break;
    }
    if (total_reclaimed > 0)
        stat_reclaimed_pages.fetch_add(total_reclaimed, std::memory_order_relaxed);
    return total_reclaimed;
}

u64 direct_reclaim(u64 target_pages) noexcept
{
    if (!reclaimd_running.load(std::memory_order_acquire))
        return 0;
    if (!arch::idt::interrupts_enabled())
        return 0;
    auto *cur = task::current();
    if (cur == nullptr || cur->reclaiming)
        return 0;

    cur->reclaiming = true;
    stat_direct_reclaim_runs.fetch_add(1, std::memory_order_relaxed);
    const u64 reclaimed = run_shrinkers(target_pages);
    cur->reclaiming = false;
    return reclaimed;
}

bool try_oom_kill() noexcept
{
    if (!reclaimd_running.load(std::memory_order_acquire) || global_zones == nullptr)
        return false;
    const u64 managed = global_zones->total_pages();
    const u64 reserved = global_zones->reserved_pages();
    const u64 usable = managed > reserved ? managed - reserved : 1;
    if (task::kill_oom_victim(usable))
    {
        stat_oom_kills.fetch_add(1, std::memory_order_relaxed);
        return true;
    }
    return false;
}

memory_pressure_level current_pressure_level() noexcept
{
    return static_cast<memory_pressure_level>(pressure_level_state.load(std::memory_order_acquire));
}

reclaim_stats_t stats() noexcept
{
    return {
        stat_reclaimd_wakeups.load(std::memory_order_relaxed), stat_direct_reclaim_runs.load(std::memory_order_relaxed),
        stat_reclaimed_pages.load(std::memory_order_relaxed),  stat_oom_kills.load(std::memory_order_relaxed),
        pressure_level_state.load(std::memory_order_acquire),
    };
}

void set_pressure_observer(void (*callback)(memory_pressure_level level) noexcept) noexcept
{
    pressure_observer.store(callback, std::memory_order_release);
}

} // namespace memory::reclaim

namespace memory
{
namespace
{
constinit std::atomic<memory_pressure_stream *> global_pressure_stream{nullptr};

void pressure_stream_observer(memory_pressure_level level) noexcept
{
    if (auto *stream = global_pressure_stream.load(std::memory_order_acquire))
        stream->on_pressure_change(level);
}
} // namespace

memory_pressure_stream::memory_pressure_stream() noexcept
    : kobject(kobject::type_e::memory_pressure_stream)
{
    global_pressure_stream.store(this, std::memory_order_release);
    reclaim::set_pressure_observer(&pressure_stream_observer);
}

na_signal_t memory_pressure_stream::capability_signals() const noexcept
{
    return reclaim::current_pressure_level() != memory_pressure_level::normal ? NA_SIGNAL_READABLE : 0;
}

void memory_pressure_stream::on_pressure_change(memory_pressure_level level) noexcept
{
    (void)level;
    generation_.fetch_add(1, std::memory_order_acq_rel);
    notify_readiness();
}

i64 memory_pressure_stream::read(byte *data, u64 size) noexcept
{
    if (data == nullptr || size == 0)
        return 0;
    const char *text = "normal\n";
    switch (reclaim::current_pressure_level())
    {
        case memory_pressure_level::low:
            text = "low\n";
            break;
        case memory_pressure_level::critical:
            text = "critical\n";
            break;
        default:
            text = "normal\n";
            break;
    }
    u64 len = 0;
    while (text[len] != '\0')
        ++len;
    const u64 copy_len = len < size ? len : size;
    memcpy(data, text, copy_len);
    return static_cast<i64>(copy_len);
}

i64 memory_pressure_stream::write(const byte *, u64) noexcept { return -13; }
} // namespace memory
