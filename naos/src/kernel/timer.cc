#include "kernel/timer.hpp"
#include "kernel/timer_work_budget.hpp"

#include "kernel/arch/acpi/acpipm.hpp"
#include "kernel/arch/cpu.hpp"
#include "kernel/arch/hpet.hpp"
#include "kernel/arch/io_apic.hpp"
#include "kernel/arch/kvm_pvclock.hpp"
#include "kernel/arch/local_apic.hpp"
#include "kernel/arch/pit.hpp"
#include "kernel/arch/tsc.hpp"
#include "kernel/clock.hpp"
#include "kernel/cmdline.hpp"
#include "kernel/common.hpp"
#include "kernel/cpu.hpp"
#include "kernel/irq.hpp"
#include "kernel/lock.hpp"
#include "kernel/log.hpp"
#include "kernel/mm/new.hpp"
#include "kernel/ucontext.hpp"

KLOG_MODULE(kernel);
namespace timer
{
namespace
{
constexpr u32 max_due_timer_callbacks_per_tick = 32;
constexpr u32 watcher_cpu_id_shift = 56;
constexpr u64 watcher_sequence_mask = (u64{1} << watcher_cpu_id_shift) - 1;
static_assert(arch::cpu::max_cpu_support <= (u32{1} << (64 - watcher_cpu_id_shift)));

struct watcher_lifetime
{
    watcher_id id = invalid_watcher_id;
    timeclock::nanosecond_t expires_ns = 0;
    timer_handler handler;
    u32 cpu_id = 0;
    std::atomic_uint32_t references{1};
    std::atomic_bool completed{false};
    struct tree_links
    {
        watcher_lifetime *left = nullptr;
        watcher_lifetime *right = nullptr;
        watcher_lifetime *parent = nullptr;
        u8 height = 0;
    } trees[2]{};
};

enum class watcher_tree_kind : u8
{
    deadline,
    identity,
};

constexpr u64 tree_index(watcher_tree_kind kind) { return static_cast<u64>(kind); }

watcher_lifetime::tree_links &links(watcher_lifetime *node, watcher_tree_kind kind)
{
    return node->trees[tree_index(kind)];
}

const watcher_lifetime::tree_links &links(const watcher_lifetime *node, watcher_tree_kind kind)
{
    return node->trees[tree_index(kind)];
}

int compare_watchers(const watcher_lifetime *left, const watcher_lifetime *right, watcher_tree_kind kind)
{
    if (kind == watcher_tree_kind::deadline && left->expires_ns != right->expires_ns)
        return left->expires_ns < right->expires_ns ? -1 : 1;
    if (left->id == right->id)
        return 0;
    return left->id < right->id ? -1 : 1;
}

u8 tree_height(const watcher_lifetime *node, watcher_tree_kind kind)
{
    return node == nullptr ? 0 : links(node, kind).height;
}

void update_tree_height(watcher_lifetime *node, watcher_tree_kind kind)
{
    auto &node_links = links(node, kind);
    const u8 left = tree_height(node_links.left, kind);
    const u8 right = tree_height(node_links.right, kind);
    node_links.height = static_cast<u8>(1 + (left > right ? left : right));
}

void replace_tree_node(watcher_lifetime *&root, watcher_lifetime *node, watcher_lifetime *replacement,
                       watcher_tree_kind kind)
{
    auto *parent = links(node, kind).parent;
    if (parent == nullptr)
        root = replacement;
    else if (links(parent, kind).left == node)
        links(parent, kind).left = replacement;
    else
        links(parent, kind).right = replacement;
    if (replacement != nullptr)
        links(replacement, kind).parent = parent;
}

watcher_lifetime *rotate_tree_left(watcher_lifetime *&root, watcher_lifetime *node, watcher_tree_kind kind)
{
    auto *pivot = links(node, kind).right;
    auto *middle = links(pivot, kind).left;
    replace_tree_node(root, node, pivot, kind);
    links(pivot, kind).left = node;
    links(node, kind).parent = pivot;
    links(node, kind).right = middle;
    if (middle != nullptr)
        links(middle, kind).parent = node;
    update_tree_height(node, kind);
    update_tree_height(pivot, kind);
    return pivot;
}

watcher_lifetime *rotate_tree_right(watcher_lifetime *&root, watcher_lifetime *node, watcher_tree_kind kind)
{
    auto *pivot = links(node, kind).left;
    auto *middle = links(pivot, kind).right;
    replace_tree_node(root, node, pivot, kind);
    links(pivot, kind).right = node;
    links(node, kind).parent = pivot;
    links(node, kind).left = middle;
    if (middle != nullptr)
        links(middle, kind).parent = node;
    update_tree_height(node, kind);
    update_tree_height(pivot, kind);
    return pivot;
}

void rebalance_tree(watcher_lifetime *&root, watcher_lifetime *node, watcher_tree_kind kind)
{
    while (node != nullptr)
    {
        update_tree_height(node, kind);
        const int balance = static_cast<int>(tree_height(links(node, kind).left, kind)) -
                            static_cast<int>(tree_height(links(node, kind).right, kind));
        watcher_lifetime *subtree_root = node;
        if (balance > 1)
        {
            auto *left = links(node, kind).left;
            if (tree_height(links(left, kind).left, kind) < tree_height(links(left, kind).right, kind))
                rotate_tree_left(root, left, kind);
            subtree_root = rotate_tree_right(root, node, kind);
        }
        else if (balance < -1)
        {
            auto *right = links(node, kind).right;
            if (tree_height(links(right, kind).right, kind) < tree_height(links(right, kind).left, kind))
                rotate_tree_right(root, right, kind);
            subtree_root = rotate_tree_left(root, node, kind);
        }
        node = links(subtree_root, kind).parent;
    }
}

void insert_tree_node(watcher_lifetime *&root, watcher_lifetime *node, watcher_tree_kind kind)
{
    auto &node_links = links(node, kind);
    node_links = {};
    node_links.height = 1;
    if (root == nullptr)
    {
        root = node;
        return;
    }

    auto *parent = root;
    for (;;)
    {
        auto *&child = compare_watchers(node, parent, kind) < 0 ? links(parent, kind).left : links(parent, kind).right;
        if (child == nullptr)
        {
            child = node;
            node_links.parent = parent;
            rebalance_tree(root, parent, kind);
            return;
        }
        parent = child;
    }
}

watcher_lifetime *find_tree_node(watcher_lifetime *root, watcher_id id, watcher_tree_kind kind)
{
    auto *node = root;
    while (node != nullptr)
    {
        const int comparison = id == node->id ? 0 : (id < node->id ? -1 : 1);
        if (comparison == 0)
            return node;
        node = comparison < 0 ? links(node, kind).left : links(node, kind).right;
    }
    return nullptr;
}

watcher_lifetime *minimum_tree_node(watcher_lifetime *root, watcher_tree_kind kind)
{
    if (root == nullptr)
        return nullptr;
    while (links(root, kind).left != nullptr)
        root = links(root, kind).left;
    return root;
}

void remove_tree_node(watcher_lifetime *&root, watcher_lifetime *node, watcher_tree_kind kind)
{
    auto *rebalance_from = static_cast<watcher_lifetime *>(nullptr);
    auto *left = links(node, kind).left;
    auto *right = links(node, kind).right;
    if (left == nullptr)
    {
        rebalance_from = links(node, kind).parent;
        replace_tree_node(root, node, right, kind);
    }
    else if (right == nullptr)
    {
        rebalance_from = links(node, kind).parent;
        replace_tree_node(root, node, left, kind);
    }
    else
    {
        auto *successor = minimum_tree_node(right, kind);
        if (links(successor, kind).parent != node)
        {
            rebalance_from = links(successor, kind).parent;
            replace_tree_node(root, successor, links(successor, kind).right, kind);
            links(successor, kind).right = right;
            links(right, kind).parent = successor;
        }
        else
        {
            rebalance_from = successor;
        }
        replace_tree_node(root, node, successor, kind);
        links(successor, kind).left = left;
        links(left, kind).parent = successor;
        update_tree_height(successor, kind);
    }

    links(node, kind) = {};
    rebalance_tree(root, rebalance_from, kind);
}

struct cpu_timer_t
{
    lock::spinlock_t lock;
    watcher_lifetime *deadline_root = nullptr;
    watcher_lifetime *deadline_min = nullptr;
    watcher_lifetime *identity_root = nullptr;
    u64 deadline_generation = 0;
#if defined(NAOS_TEST_IRQ_LATENCY)
    struct
    {
        bool reported = false;
        u64 start_ns = 0;
        u64 armed_deadline_ns = 0;
        u64 pending_deadline_ns = 0;
        u64 latest_irq_ns = 0;
        u64 max_irq_gap_ns = 0;
        u64 sample_count = 0;
        u64 max_deadline_to_irq_ns = 0;
        u64 max_irq_to_soft_ns = 0;
        u64 worst_deadline_ns = 0;
        u64 worst_deadline_to_soft_ns = 0;
        u64 worst_deadline_to_irq_ns = 0;
        u64 worst_irq_to_soft_ns = 0;
        u64 longest_irq_started_ns = 0;
        u64 longest_irq_ns = 0;
        u64 longest_irq_vector = 0;
        u64 longest_callback_start_ns = 0;
        u64 longest_callback_ns = 0;
        u64 longest_terminal_flush_start_ns = 0;
        u64 longest_terminal_flush_ns = 0;
        u64 longest_terminal_rendered_cells = 0;
        u64 longest_terminal_ram_render_ns = 0;
        u64 longest_terminal_framebuffer_commit_ns = 0;
        u64 console_flush_requests = 0;
        u64 console_flush_worker_runs = 0;
    } latency;
#endif
};

enum class clock_kind : u8
{
    none,
    pvclock,
    tsc,
    platform,
};

cpu_timer_t *timer_queues[arch::cpu::max_cpu_support]{};
std::atomic<watcher_lifetime *> active_callbacks[arch::cpu::max_cpu_support]{};
lock::spinlock_t timer_spinlock;
std::atomic_uint64_t next_watcher_sequence[arch::cpu::max_cpu_support]{};
irq::registration *tick_registration = nullptr;
timeclock::event_clock *global_platform_clock = nullptr;
clock_kind selected_clock_kind = clock_kind::none;
u64 selected_tsc_frequency_hz = 0;
std::atomic_uint64_t late_deadlines{0};
std::atomic_uint64_t ap_registration_failures{0};
std::atomic_uint64_t stale_interrupts{0};
std::atomic_uint64_t source_arm_failures{0};

watcher_id allocate_watcher_id(u32 cpu_id) noexcept
{
    if (cpu_id >= arch::cpu::max_cpu_support)
        return invalid_watcher_id;

    auto &sequence = next_watcher_sequence[cpu_id];
    u64 current = sequence.load(std::memory_order_relaxed);
    while (current < watcher_sequence_mask)
    {
        const u64 next = current + 1;
        if (sequence.compare_exchange_weak(current, next, std::memory_order_relaxed, std::memory_order_relaxed))
            return (static_cast<u64>(cpu_id) << watcher_cpu_id_shift) | next;
    }
    return invalid_watcher_id;
}

template <typename Atomic> void increment_saturated(Atomic &counter) noexcept
{
    auto old = counter.load(std::memory_order_relaxed);
    while (old != static_cast<u64>(-1) &&
           !counter.compare_exchange_weak(old, old + 1, std::memory_order_relaxed, std::memory_order_relaxed))
    {
    }
}

void retain_watcher(watcher_lifetime *lifetime) noexcept
{
    lifetime->references.fetch_add(1, std::memory_order_relaxed);
}

void release_watcher(watcher_lifetime *lifetime) noexcept
{
    if (lifetime->references.fetch_sub(1, std::memory_order_acq_rel) == 1)
        memory::KernelCommonAllocatorV->Delete(lifetime);
}

bool is_current_callback(watcher_lifetime *lifetime) noexcept
{
    if (!cpu::has_init())
        return false;
    const u32 cpu_id = cpu::current().id();
    return cpu_id < arch::cpu::max_cpu_support && active_callbacks[cpu_id].load(std::memory_order_acquire) == lifetime;
}

timeclock::event_clock *get_event_clock() noexcept
{
    if (!cpu::has_init())
        return nullptr;
    return cpu::current().get_event_clock();
}

timeclock::event_source *get_event_source() noexcept
{
    if (!cpu::has_init())
        return nullptr;
    return cpu::current().get_event_source();
}

cpu_timer_t *current_timer_queue() noexcept
{
    if (!cpu::has_init())
        return nullptr;
    const u32 id = cpu::current().id();
    if (id >= arch::cpu::max_cpu_support)
        return nullptr;
    return timer_queues[id];
}

void rearm_current_cpu_locked(cpu_timer_t &queue) noexcept
{
    auto *source = get_event_source();
    auto *clock = get_event_clock();
    if (source == nullptr || clock == nullptr)
        return;

    ++queue.deadline_generation;
    if (queue.deadline_generation == 0)
        ++queue.deadline_generation;

    auto *earliest = queue.deadline_min;
    if (earliest == nullptr)
    {
        source->cancel(queue.deadline_generation);
#if defined(NAOS_TEST_IRQ_LATENCY)
        queue.latency.armed_deadline_ns = 0;
#endif
        return;
    }

    const auto deadline_ns = earliest->expires_ns;
    const auto now_ns = clock->now_ns();
    // A deadline can become due while waiting for the CPU queue lock. Keep the
    // request structurally valid and let the soft timer path perform the
    // authoritative time-domain check.
    const timeclock::deadline_request request{now_ns < deadline_ns ? now_ns : deadline_ns, deadline_ns,
                                              queue.deadline_generation};
    if (source->arm(request) != timeclock::arm_result::armed)
        increment_saturated(source_arm_failures);
#if defined(NAOS_TEST_IRQ_LATENCY)
    else if (!queue.latency.reported)
        queue.latency.armed_deadline_ns = deadline_ns;
#endif
}

watcher_id insert_watcher_on_current_cpu(timeclock::nanosecond_t time_ns, bool relative, timer_handler handler,
                                         watcher_lifetime *lifetime) noexcept
{
    for (;;)
    {
        if (!cpu::has_init())
            return invalid_watcher_id;
        const u32 cpu_id = cpu::current().id();
        if (cpu_id >= arch::cpu::max_cpu_support)
            return invalid_watcher_id;
        auto *queue = timer_queues[cpu_id];
        if (queue == nullptr)
            return invalid_watcher_id;

        uctx::RawSpinLockUninterruptibleContext guard(queue->lock);
        // The caller can migrate between reading its CPU id and acquiring the
        // queue lock. Retry so queue ownership and the event source agree.
        if (cpu::current().id() != cpu_id)
            continue;

        timeclock::nanosecond_t expires_ns = time_ns;
        const auto now_ns = get_high_resolution_time_ns();
        if (relative)
        {
            if (!timeclock::try_add_nanoseconds(now_ns, time_ns, expires_ns))
                return invalid_watcher_id;
        }
        else if (now_ns >= expires_ns)
        {
            return invalid_watcher_id;
        }

        const watcher_id id = allocate_watcher_id(cpu_id);
        if (id == invalid_watcher_id)
            return invalid_watcher_id;
        lifetime->id = id;
        lifetime->cpu_id = cpu_id;
        lifetime->expires_ns = expires_ns;
        lifetime->handler = handler;

        auto *previous_earliest = queue->deadline_min;
        insert_tree_node(queue->deadline_root, lifetime, watcher_tree_kind::deadline);
        insert_tree_node(queue->identity_root, lifetime, watcher_tree_kind::identity);
        if (previous_earliest == nullptr ||
            compare_watchers(lifetime, previous_earliest, watcher_tree_kind::deadline) < 0)
        {
            queue->deadline_min = lifetime;
            rearm_current_cpu_locked(*queue);
        }
        return id;
    }
}

void on_tick(u64 vector) noexcept
{
    (void)vector;
    auto *queue = current_timer_queue();
    auto *clock = get_event_clock();
    if (queue == nullptr || clock == nullptr)
    {
        increment_saturated(stale_interrupts);
        return;
    }
#if defined(NAOS_TEST_IRQ_LATENCY)
    auto &latency = queue->latency;
    if (!latency.reported && latency.pending_deadline_ns != 0)
    {
        const auto now_ns = clock->now_ns();
        const auto deadline = latency.pending_deadline_ns;
        latency.pending_deadline_ns = 0;
        const auto deadline_to_irq = latency.latest_irq_ns > deadline ? latency.latest_irq_ns - deadline : 0;
        const auto irq_to_soft = now_ns - latency.latest_irq_ns;
        const auto deadline_to_soft = now_ns > deadline ? now_ns - deadline : 0;
        ++latency.sample_count;
        if (deadline_to_irq > latency.max_deadline_to_irq_ns)
            latency.max_deadline_to_irq_ns = deadline_to_irq;
        if (irq_to_soft > latency.max_irq_to_soft_ns)
            latency.max_irq_to_soft_ns = irq_to_soft;
        if (deadline_to_soft > latency.worst_deadline_to_soft_ns)
        {
            latency.worst_deadline_ns = deadline;
            latency.worst_deadline_to_soft_ns = deadline_to_soft;
            latency.worst_deadline_to_irq_ns = deadline_to_irq;
            latency.worst_irq_to_soft_ns = irq_to_soft;
        }
    }
#endif
    if (selected_clock_kind == clock_kind::pvclock &&
        static_cast<arch::kvm_pvclock::clock *>(clock)->take_retry_warning())
        KLOG_WARN("KVM pvclock seqlock remained unstable; using cached conversion parameters");

    detail::drain_bounded_due_work(
        max_due_timer_callbacks_per_tick,
        [&] {
            watcher_lifetime *lifetime = nullptr;
            const u32 cpu_id = cpu::current().id();
            if (cpu_id >= arch::cpu::max_cpu_support)
            {
                increment_saturated(stale_interrupts);
                return false;
            }
            const auto current_ns = clock->now_ns();
            {
                uctx::RawSpinLockUninterruptibleContext guard(queue->lock);
                lifetime = queue->deadline_min;
                if (lifetime == nullptr || lifetime->expires_ns > current_ns)
                {
                    rearm_current_cpu_locked(*queue);
                    return false;
                }
                remove_tree_node(queue->deadline_root, lifetime, watcher_tree_kind::deadline);
                remove_tree_node(queue->identity_root, lifetime, watcher_tree_kind::identity);
                queue->deadline_min = minimum_tree_node(queue->deadline_root, watcher_tree_kind::deadline);
                active_callbacks[cpu_id].store(lifetime, std::memory_order_release);
                if (current_ns > lifetime->expires_ns)
                    increment_saturated(late_deadlines);
            }
        // The callback runs outside the CPU queue lock. Its identity
        // remains published so cancel() can retain and wait for it.
#if defined(NAOS_TEST_IRQ_LATENCY)
            const auto callback_started_ns = latency.reported ? 0 : clock->now_ns();
#endif
            lifetime->handler(lifetime->expires_ns / timeclock::nanoseconds_per_microsecond);
#if defined(NAOS_TEST_IRQ_LATENCY)
            if (callback_started_ns != 0)
            {
                const auto elapsed_ns = clock->now_ns() - callback_started_ns;
                if (elapsed_ns > latency.longest_callback_ns)
                {
                    latency.longest_callback_start_ns = callback_started_ns;
                    latency.longest_callback_ns = elapsed_ns;
                }
            }
#endif
            {
                uctx::RawSpinLockUninterruptibleContext guard(queue->lock);
                active_callbacks[cpu_id].store(nullptr, std::memory_order_release);
                lifetime->completed.store(true, std::memory_order_release);
            }
            release_watcher(lifetime);
            return true;
        },
        [] { irq::raise_soft_irq(irq::soft_vector::timer); });
}

timeclock::event_clock *make_platform_clock() noexcept
{
    const bool enable_hpet = cmdline::get_bool("hpet", false);
    const bool enable_acpipm = cmdline::get_bool("acpipm", true);
    const bool enable_pit = cmdline::get_bool("pit", true);

    arch::device::PIT::disable_all();
    if (enable_hpet)
    {
        auto *clock = arch::device::HPET::make_event_clock();
        if (clock != nullptr && clock->start_cpu())
            return clock;
    }
    if (enable_acpipm)
    {
        auto *clock = arch::device::ACPI::make_event_clock();
        if (clock != nullptr && clock->start_cpu())
            return clock;
    }
    if (enable_pit && arch::APIC::exist(arch::APIC::gsi_vector::pit))
    {
        auto *clock = arch::device::PIT::make_event_clock();
        if (clock != nullptr && clock->start_cpu())
            return clock;
    }
    return nullptr;
}

timeclock::event_clock *select_bsp_clock(arch::kvm_pvclock::policy kvm_policy) noexcept
{
    if (kvm_policy != arch::kvm_pvclock::policy::disabled)
    {
        const auto features = arch::kvm_pvclock::detect();
        KLOG_INFO("KVM pvclock probe clocksource2={} stable-bit={} available={}", features.clocksource2,
                  features.stable_bit, features.available);
        auto *pvclock = arch::kvm_pvclock::make_event_clock(kvm_policy);
        if (pvclock != nullptr && pvclock->start_cpu())
        {
            selected_clock_kind = clock_kind::pvclock;
            return pvclock;
        }
        if (kvm_policy == arch::kvm_pvclock::policy::required)
            KLOG_PANIC("kvmclock=on requested, but KVM CLOCKSOURCE2 or the first pvclock sample is unavailable");
        KLOG_WARN("KVM pvclock unavailable; falling back to a non-PV event clock");
    }
    else
    {
        KLOG_INFO("kvmclock=off: KVM pvclock probing and MSR registration disabled");
    }

    auto *tsc = arch::TSC::make_event_clock();
    if (tsc != nullptr && tsc->start_cpu())
    {
        selected_tsc_frequency_hz = static_cast<arch::TSC::clock *>(tsc)->frequency_hz();
        selected_clock_kind = clock_kind::tsc;
        return tsc;
    }

    global_platform_clock = make_platform_clock();
    if (global_platform_clock == nullptr)
        KLOG_PANIC("timer is not available: no KVM pvclock, TSC, HPET, ACPI PM, or PIT clock");

    if (tsc != nullptr)
    {
        auto *tsc_clock = static_cast<arch::TSC::clock *>(tsc);
        if (tsc_clock->calibrate(*global_platform_clock) && tsc_clock->start_cpu())
        {
            selected_tsc_frequency_hz = tsc_clock->frequency_hz();
            selected_clock_kind = clock_kind::tsc;
            return tsc_clock;
        }
    }
    selected_clock_kind = clock_kind::platform;
    return global_platform_clock;
}

timeclock::event_clock *select_ap_clock() noexcept
{
    switch (selected_clock_kind)
    {
        case clock_kind::pvclock: {
            auto *clock = arch::kvm_pvclock::make_event_clock(arch::kvm_pvclock::policy::required);
            if (clock != nullptr && clock->start_cpu())
                return clock;
            increment_saturated(ap_registration_failures);
            KLOG_PANIC("AP {} failed to register its KVM pvclock page", cpu::current().id());
        }
        case clock_kind::tsc: {
            auto *clock = arch::TSC::make_event_clock(selected_tsc_frequency_hz);
            if (clock != nullptr && clock->start_cpu())
                return clock;
            increment_saturated(ap_registration_failures);
            KLOG_PANIC("AP {} failed to start the selected TSC event clock", cpu::current().id());
        }
        case clock_kind::platform:
            return global_platform_clock;
        case clock_kind::none:
            break;
    }
    return nullptr;
}
} // namespace

#if defined(NAOS_TEST_IRQ_LATENCY)
void record_lapic_irq(timeclock::nanosecond_t now_ns) noexcept
{
    auto *queue = current_timer_queue();
    if (queue == nullptr || now_ns == 0 || queue->latency.reported)
        return;
    auto &latency = queue->latency;
    if (latency.start_ns == 0)
        latency.start_ns = now_ns;
    if (latency.latest_irq_ns != 0 && now_ns - latency.latest_irq_ns > latency.max_irq_gap_ns)
        latency.max_irq_gap_ns = now_ns - latency.latest_irq_ns;
    latency.latest_irq_ns = now_ns;
    latency.pending_deadline_ns = latency.armed_deadline_ns;
    latency.armed_deadline_ns = 0;
}

void record_irq_duration(u64 vector, timeclock::nanosecond_t entered_ns) noexcept
{
    auto *queue = current_timer_queue();
    if (queue == nullptr || entered_ns == 0 || queue->latency.reported || queue->latency.start_ns == 0)
        return;
    auto &latency = queue->latency;
    const auto elapsed_ns = get_high_resolution_time_ns() - entered_ns;
    if (elapsed_ns > latency.longest_irq_ns)
    {
        latency.longest_irq_started_ns = entered_ns;
        latency.longest_irq_ns = elapsed_ns;
        latency.longest_irq_vector = vector;
    }
}

void record_terminal_flush(timeclock::nanosecond_t entered_ns, u64 rendered_cells, u64 ram_render_ns,
                           u64 framebuffer_commit_ns) noexcept
{
    auto *queue = current_timer_queue();
    if (queue == nullptr || entered_ns == 0 || queue->latency.reported)
        return;
    auto &latency = queue->latency;
    const auto elapsed_ns = get_high_resolution_time_ns() - entered_ns;
    if (elapsed_ns > latency.longest_terminal_flush_ns)
    {
        latency.longest_terminal_flush_start_ns = entered_ns;
        latency.longest_terminal_flush_ns = elapsed_ns;
        latency.longest_terminal_rendered_cells = rendered_cells;
        latency.longest_terminal_ram_render_ns = ram_render_ns;
        latency.longest_terminal_framebuffer_commit_ns = framebuffer_commit_ns;
    }
}

void record_console_flush_request() noexcept
{
    auto *queue = current_timer_queue();
    if (queue != nullptr && !queue->latency.reported)
        ++queue->latency.console_flush_requests;
}

void record_console_flush_worker_run() noexcept
{
    auto *queue = current_timer_queue();
    if (queue != nullptr && !queue->latency.reported)
        ++queue->latency.console_flush_worker_runs;
}

void report_irq_latency()
{
    constexpr u64 window_ns = 5 * timeclock::nanoseconds_per_second;
    constexpr auto us = timeclock::nanoseconds_per_microsecond;
    auto *queue = current_timer_queue();
    if (queue == nullptr || queue->latency.reported)
        return;

    decltype(queue->latency) sample;
    {
        uctx::UninterruptibleContext guard;
        if (queue->latency.start_ns == 0 || get_high_resolution_time_ns() - queue->latency.start_ns < window_ns)
            return;
        queue->latency.reported = true;
        sample = queue->latency;
    }
    KLOG_INFO("irq latency cpu={} samples={} max_irq_gap_us={} max_deadline_to_irq_us={} max_irq_to_soft_us={} "
              "worst_deadline_us={} worst_deadline_to_irq_us={} worst_irq_to_soft_us={} "
              "longest_irq_start_us={} longest_irq_us={} longest_irq_vector={}",
              cpu::current().id(), sample.sample_count, sample.max_irq_gap_ns / us, sample.max_deadline_to_irq_ns / us,
              sample.max_irq_to_soft_ns / us, sample.worst_deadline_ns / us, sample.worst_deadline_to_irq_ns / us,
              sample.worst_irq_to_soft_ns / us, sample.longest_irq_started_ns / us, sample.longest_irq_ns / us,
              sample.longest_irq_vector);
    KLOG_INFO(
        "timer work cpu={} longest_callback_start_us={} longest_callback_us={} longest_terminal_flush_start_us={} "
        "longest_terminal_flush_us={} terminal_cells={} terminal_ram_render_us={} terminal_fb_commit_us={} "
        "console_flush_requests={} console_flush_worker_runs={}",
        cpu::current().id(), sample.longest_callback_start_ns / us, sample.longest_callback_ns / us,
        sample.longest_terminal_flush_start_ns / us, sample.longest_terminal_flush_ns / us,
        sample.longest_terminal_rendered_cells, sample.longest_terminal_ram_render_ns / us,
        sample.longest_terminal_framebuffer_commit_ns / us, sample.console_flush_requests,
        sample.console_flush_worker_runs);
}
#endif

void init()
{
    uctx::RawSpinLockUninterruptibleContext timer_guard(timer_spinlock);
    auto *queue = memory::New<cpu_timer_t>(memory::KernelCommonAllocatorV);
    if (queue == nullptr)
        KLOG_PANIC("unable to allocate CPU timer queue");
    cpu::current().set_timer_queue(queue);
    timer_queues[cpu::current().id()] = queue;

    timeclock::event_clock *clock = nullptr;
    if (cpu::current().is_bsp())
    {
        auto selection = arch::kvm_pvclock::policy::auto_select;
        if (auto configured = cmdline::get("kvmclock"); configured.has_value())
            selection = arch::kvm_pvclock::parse_policy(configured->data());
        clock = select_bsp_clock(selection);
    }
    else
    {
        clock = select_ap_clock();
    }
    if (clock == nullptr)
        KLOG_PANIC("CPU {} has no event clock", cpu::current().id());
    cpu::current().set_event_clock(clock);

    auto *source = arch::APIC::make_event_source();
    if (source == nullptr || !source->calibrate(*clock) || !source->start_cpu())
        KLOG_PANIC("CPU {} failed to start Local APIC event source", cpu::current().id());
    cpu::current().set_event_source(source);

    if (cpu::current().is_bsp())
    {
        KLOG_INFO("event-clock={} event-source={} cross-cpu-monotonic={}", clock->name(), source->name(),
                  clock->cross_cpu_monotonic());
        if (selected_clock_kind == clock_kind::pvclock)
        {
            const auto health = static_cast<arch::kvm_pvclock::clock *>(clock)->health();
            KLOG_INFO("pvclock health stable-samples={} seqlock-retries={} cached-fallbacks={} backward-clamps={} "
                      "invalid-samples={} paused-samples={}",
                      health.stable_samples, health.seqlock_retries, health.cached_fallbacks, health.backward_clamps,
                      health.invalid_samples, health.paused_samples);
        }
        const auto timer_health = diagnostics();
        KLOG_INFO(
            "timer health late-deadlines={} AP-registration-failures={} stale-interrupts={} source-arm-failures={}",
            timer_health.late_deadlines, timer_health.ap_registration_failures, timer_health.stale_interrupts,
            timer_health.source_arm_failures);
        timeclock::init();
        timeclock::start_tick();
        tick_registration = memory::New<irq::registration>(memory::KernelCommonAllocatorV);
        *tick_registration = irq::register_soft_handler(irq::soft_vector::timer, irq::soft_handler::bind<&on_tick>());
    }
    else
    {
        KLOG_INFO("AP {} event-clock={} event-source={} registered", cpu::current().id(), clock->name(),
                  source->name());
    }
}

timeclock::nanosecond_t get_high_resolution_time_ns() noexcept
{
    auto *clock = get_event_clock();
    return clock == nullptr ? 0 : clock->now_ns();
}

bool high_resolution_time_is_cross_cpu_monotonic() noexcept
{
    auto *clock = get_event_clock();
    return clock != nullptr && clock->cross_cpu_monotonic();
}

timeclock::microsecond_t get_high_resolution_time()
{
    return get_high_resolution_time_ns() / timeclock::nanoseconds_per_microsecond;
}

void busywait(timeclock::microsecond_t duration)
{
    const auto start = get_high_resolution_time();
    timeclock::microsecond_t deadline = 0;
    if (!timeclock::try_add_microseconds(start, duration, deadline))
        return;
    volatile int value = 0;
    while (get_high_resolution_time() < deadline)
    {
        for (int i = 0; i < 100; i++)
            value = value + static_cast<int>(duration) - i;
    }
}

watcher_id schedule_after(timeclock::microsecond_t duration, timer_handler handler)
{
    if (handler == nullptr)
        return invalid_watcher_id;
    if (current_timer_queue() == nullptr)
        return invalid_watcher_id;

    timeclock::nanosecond_t duration_ns = 0;
    if (!timeclock::try_microseconds_to_nanoseconds(duration, duration_ns))
        return invalid_watcher_id;
    auto *lifetime = memory::KernelCommonAllocatorV->New<watcher_lifetime>();
    if (lifetime == nullptr)
        return invalid_watcher_id;

    const watcher_id id = insert_watcher_on_current_cpu(duration_ns, true, handler, lifetime);
    if (id == invalid_watcher_id)
        release_watcher(lifetime);
    return id;
}

watcher_id schedule_at(timeclock::microsecond_t expires_time_point, timer_handler handler)
{
    if (handler == nullptr)
        return invalid_watcher_id;
    if (current_timer_queue() == nullptr)
        return invalid_watcher_id;
    timeclock::nanosecond_t expires_ns = 0;
    if (!timeclock::try_microseconds_to_nanoseconds(expires_time_point, expires_ns))
        return invalid_watcher_id;
    auto *lifetime = memory::KernelCommonAllocatorV->New<watcher_lifetime>();
    if (lifetime == nullptr)
        return invalid_watcher_id;

    const watcher_id id = insert_watcher_on_current_cpu(expires_ns, false, handler, lifetime);
    if (id == invalid_watcher_id)
        release_watcher(lifetime);
    return id;
}

bool cancel(watcher_id id)
{
    if (id == invalid_watcher_id)
        return false;

    const u32 cpu_id = static_cast<u32>(id >> watcher_cpu_id_shift);
    if (cpu_id >= arch::cpu::max_cpu_support)
        return false;
    auto *queue = timer_queues[cpu_id];
    if (queue == nullptr)
        return false;

    watcher_lifetime *removed = nullptr;
    watcher_lifetime *active = nullptr;
    {
        uctx::RawSpinLockUninterruptibleContext guard(queue->lock);
        removed = find_tree_node(queue->identity_root, id, watcher_tree_kind::identity);
        if (removed != nullptr)
        {
            const bool was_earliest = queue->deadline_min == removed;
            remove_tree_node(queue->deadline_root, removed, watcher_tree_kind::deadline);
            remove_tree_node(queue->identity_root, removed, watcher_tree_kind::identity);
            removed->completed.store(true, std::memory_order_release);
            if (was_earliest)
                queue->deadline_min = minimum_tree_node(queue->deadline_root, watcher_tree_kind::deadline);
            // A remote source ignores the stale interrupt and rearms on its
            // next soft timer pass. The local source can be updated directly.
            if (was_earliest && cpu_id == cpu::current().id())
                rearm_current_cpu_locked(*queue);
        }
        else
        {
            active = active_callbacks[cpu_id].load(std::memory_order_acquire);
            if (active != nullptr && active->id == id && !is_current_callback(active))
                retain_watcher(active);
            else if (active != nullptr && active->id != id)
                active = nullptr;
        }
    }

    if (removed != nullptr)
    {
        removed->completed.store(true, std::memory_order_release);
        release_watcher(removed);
        return true;
    }
    if (active == nullptr || is_current_callback(active))
        return false;

    while (!active->completed.load(std::memory_order_acquire))
        cpu_pause();
    release_watcher(active);
    return false;
}

diagnostics_snapshot diagnostics() noexcept
{
    return {late_deadlines.load(std::memory_order_relaxed), ap_registration_failures.load(std::memory_order_relaxed),
            stale_interrupts.load(std::memory_order_relaxed), source_arm_failures.load(std::memory_order_relaxed)};
}

} // namespace timer
