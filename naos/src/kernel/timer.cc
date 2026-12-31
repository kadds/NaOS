#include "kernel/timer.hpp"

#include "kernel/accounting.hpp"
#include "kernel/arch/acpi/acpipm.hpp"
#include "kernel/arch/cpu.hpp"
#include "kernel/arch/cpu_info.hpp"
#include "kernel/arch/hpet.hpp"
#include "kernel/arch/io_apic.hpp"
#include "kernel/arch/kvm_pvclock.hpp"
#include "kernel/arch/local_apic.hpp"
#include "kernel/arch/pit.hpp"
#include "kernel/arch/regs.hpp"
#include "kernel/arch/tsc.hpp"
#include "kernel/clock.hpp"
#include "kernel/cmdline.hpp"
#include "kernel/common.hpp"
#include "kernel/cpu.hpp"
#include "kernel/irq.hpp"
#include "kernel/log.hpp"
#include "kernel/mm/new.hpp"
#include "kernel/scheduler.hpp"
#include "kernel/smp.hpp"
#include "kernel/task/profile_session.hpp"
#include "kernel/ucontext.hpp"

KLOG_MODULE(kernel);
namespace timer
{
DEFINE_STATIC_KEY_FALSE(full_nohz_key);
DEFINE_STATIC_KEY_FALSE(nohz_off_key);
DEFINE_STATIC_KEY_FALSE_FALLBACK(fast_event_clocks_ready_key);

namespace
{
constexpr u32 max_due_timer_callbacks_per_tick = 32;
constexpr u32 watcher_cpu_id_shift = 56;
constexpr u64 watcher_sequence_mask = (u64{1} << watcher_cpu_id_shift) - 1;
constexpr u64 tick_period_ns = 5'000'000;
constexpr u64 default_housekeeping_period_ns = 1'000'000'000;
constexpr u64 acpi_pm_half_range_ns = 2'300'000'000ULL;
constexpr u64 acpi_pm_full_range_ns = 4'700'000'000ULL;
constexpr u64 rearm_threshold_ns = 1'000;
u64 housekeeping_period_ns = default_housekeeping_period_ns;
constexpr u64 no_deadline = ~u64{0};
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

enum class tick_state : u8
{
    periodic,
    idle_stopped,
    busy_stopped,
};

enum class clock_kind : u8
{
    none,
    pvclock,
    tsc,
    platform,
};

enum class platform_clock_kind : u8
{
    none,
    hpet,
    acpipm,
    pit,
};

struct cpu_timer_t
{
    lock::spinlock_t lock;
    watcher_lifetime *deadline_root = nullptr;
    watcher_lifetime *deadline_min = nullptr;
    watcher_lifetime *identity_root = nullptr;
    u64 deadline_generation = 0;
    timeclock::event_clock *clock = nullptr;
    timeclock::event_source *source = nullptr;
    u32 cpu_id = 0;
    tick_state state = tick_state::periodic;
    bool tick_enabled = false;
    u64 tick_deadline_ns = 0;
    bool housekeeping_enabled = false;
    u64 housekeeping_deadline_ns = 0;
    bool sample_enabled = false;
    u64 sample_deadline_ns = 0;
    bool summary_enabled = false;
    u64 summary_deadline_ns = 0;
    u32 pending_restart_reasons = 0;
    bool dispatching_due = false;
    bool programmed_valid = false;
    u64 programmed_deadline_ns = 0;
    u64 state_enter_ns = 0;
};

cpu_timer_t *timer_queues[arch::cpu::max_cpu_support]{};
std::atomic<watcher_lifetime *> active_callbacks[arch::cpu::max_cpu_support]{};
lock::spinlock_t timer_spinlock;
std::atomic_uint64_t next_watcher_sequence[arch::cpu::max_cpu_support]{};
irq::registration *tick_registration = nullptr;
timeclock::event_clock *global_platform_clock = nullptr;
clock_kind selected_clock_kind = clock_kind::none;
platform_clock_kind selected_platform_clock_kind = platform_clock_kind::none;
bool selected_pvclock_stable = false;
u64 selected_tsc_frequency_hz = 0;
std::atomic_uint64_t late_deadlines{0};
std::atomic_uint64_t ap_registration_failures{0};
std::atomic_uint64_t stale_interrupts{0};
std::atomic_uint64_t source_arm_failures{0};
nohz_mode requested_nohz_mode = nohz_mode::idle;
nohz_mode active_nohz_mode = nohz_mode::idle;
u64 summary_interval_ns = 0;
bool summary_interval_configured = false;
const char *requested_lapic_timer_text = "auto";
const char *lapic_timer_selection_reason = nullptr;

void increment_saturated(std::atomic_uint64_t &counter) noexcept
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
        memory::KernelAllocatorV->Delete(lifetime);
}

bool is_current_callback(watcher_lifetime *lifetime) noexcept
{
    if (!cpu::has_init())
        return false;
    const u32 cpu_id = cpu::current().id();
    return cpu_id < arch::cpu::max_cpu_support && active_callbacks[cpu_id].load(std::memory_order_acquire) == lifetime;
}

cpu_timer_t *current_timer_queue() noexcept
{
    if (!cpu::current_is_initialized())
        return nullptr;
    const u32 id = cpu::current().id();
    if (id >= arch::cpu::max_cpu_support)
        return nullptr;
    return timer_queues[id];
}

timeclock::event_clock *get_event_clock() noexcept
{
    if (kernel::patch::static_branch_likely(fast_event_clocks_ready_key))
        return cpu::current().get_event_clock();
    if (!cpu::has_init())
        return nullptr;
    return cpu::current().get_event_clock();
}

cpu::cpu_metrics_t *metrics_for_queue(cpu_timer_t &queue) noexcept
{
    auto *owner = cpu::get_if_initialized(queue.cpu_id);
    return owner == nullptr ? nullptr : &owner->edit_metrics();
}

bool string_equals(const char *value, const char *expected) noexcept
{
    if (value == nullptr || expected == nullptr)
        return false;
    while (*value != 0 || *expected != 0)
    {
        if (*value++ != *expected++)
            return false;
    }
    return true;
}

u64 effective_deadline_locked(const cpu_timer_t &queue) noexcept
{
    u64 earliest = no_deadline;
    if (queue.deadline_min != nullptr && queue.deadline_min->expires_ns < earliest)
        earliest = queue.deadline_min->expires_ns;
    if (queue.tick_enabled && queue.tick_deadline_ns < earliest)
        earliest = queue.tick_deadline_ns;
    if (queue.housekeeping_enabled && queue.housekeeping_deadline_ns < earliest)
        earliest = queue.housekeeping_deadline_ns;
    if (queue.sample_enabled && queue.sample_deadline_ns < earliest)
        earliest = queue.sample_deadline_ns;
    if (queue.summary_enabled && queue.summary_deadline_ns < earliest)
        earliest = queue.summary_deadline_ns;
    return earliest;
}

void rearm_current_cpu_locked(cpu_timer_t &queue, u64 now_ns) noexcept
{
    auto *source = queue.source;
    if (source == nullptr)
        return;

    auto *metrics = metrics_for_queue(queue);
    const u64 earliest = effective_deadline_locked(queue);
    if (earliest == no_deadline)
    {
        if (queue.programmed_valid || source->is_armed())
        {
            ++queue.deadline_generation;
            if (queue.deadline_generation == 0)
                ++queue.deadline_generation;
            source->cancel(queue.deadline_generation);
            queue.programmed_valid = false;
            queue.programmed_deadline_ns = 0;
        }
        return;
    }

    if (queue.programmed_valid && source->is_armed())
    {
        const u64 difference = earliest > queue.programmed_deadline_ns ? earliest - queue.programmed_deadline_ns
                                                                       : queue.programmed_deadline_ns - earliest;
        if (difference < rearm_threshold_ns)
        {
            if (metrics != nullptr)
            {
                metrics->rearm_skipped.fetch_add(1, std::memory_order_relaxed);
                metrics->arm_skipped.fetch_add(1, std::memory_order_relaxed);
            }
            return;
        }
    }

    ++queue.deadline_generation;
    if (queue.deadline_generation == 0)
        ++queue.deadline_generation;
    const auto observed_now = now_ns < earliest ? now_ns : earliest;
    const timeclock::deadline_request request{observed_now, earliest, queue.deadline_generation};
    const auto result = source->arm(request);
    if (result == timeclock::arm_result::armed)
    {
        queue.programmed_valid = true;
        queue.programmed_deadline_ns = earliest;
        if (metrics != nullptr)
            metrics->arm_count.fetch_add(1, std::memory_order_relaxed);
    }
    else
    {
        queue.programmed_valid = false;
        queue.programmed_deadline_ns = 0;
        increment_saturated(source_arm_failures);
    }
}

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

watcher_id insert_watcher_on_current_cpu(timeclock::nanosecond_t time_ns, bool relative, timer_handler handler,
                                         watcher_lifetime *lifetime) noexcept
{
    for (;;)
    {
        if (!cpu::current_is_initialized())
            return invalid_watcher_id;
        const u32 cpu_id = cpu::current().id();
        if (cpu_id >= arch::cpu::max_cpu_support)
            return invalid_watcher_id;
        auto *queue = timer_queues[cpu_id];
        if (queue == nullptr)
            return invalid_watcher_id;

        uctx::RawSpinLockUninterruptibleContext guard(queue->lock);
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
            if (!queue->dispatching_due)
                rearm_current_cpu_locked(*queue, now_ns);
        }
        return id;
    }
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
        {
            selected_platform_clock_kind = platform_clock_kind::hpet;
            return clock;
        }
    }
    if (enable_acpipm)
    {
        auto *clock = arch::device::ACPI::make_event_clock();
        if (clock != nullptr && clock->start_cpu())
        {
            selected_platform_clock_kind = platform_clock_kind::acpipm;
            return clock;
        }
    }
    if (enable_pit && arch::APIC::exist(arch::APIC::gsi_vector::pit))
    {
        auto *clock = arch::device::PIT::make_event_clock();
        if (clock != nullptr && clock->start_cpu())
        {
            selected_platform_clock_kind = platform_clock_kind::pit;
            return clock;
        }
    }
    return nullptr;
}

timeclock::event_clock *select_bsp_clock(arch::kvm_pvclock::policy kvm_policy) noexcept
{
    const bool enable_tsc = cmdline::get_bool("tsc", true);
    if (kvm_policy != arch::kvm_pvclock::policy::disabled)
    {
        const auto features = arch::kvm_pvclock::detect();
        KLOG_INFO("KVM pvclock probe clocksource2={} stable-bit={} available={}", features.clocksource2,
                  features.stable_bit, features.available);
        auto *pvclock = arch::kvm_pvclock::make_event_clock(kvm_policy);
        if (pvclock != nullptr && pvclock->start_cpu())
        {
            selected_clock_kind = clock_kind::pvclock;
            selected_pvclock_stable = static_cast<arch::kvm_pvclock::clock *>(pvclock)->stable_bit_available();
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

    auto *tsc = enable_tsc ? arch::TSC::make_event_clock() : nullptr;
    if (tsc != nullptr && tsc->start_cpu())
    {
        selected_tsc_frequency_hz = static_cast<arch::TSC::clock *>(tsc)->frequency_hz();
        arch::TSC::configure_frequency(selected_tsc_frequency_hz);
        selected_clock_kind = clock_kind::tsc;
        return tsc;
    }

    global_platform_clock = make_platform_clock();
    if (global_platform_clock == nullptr)
        KLOG_PANIC("timer is not available: no KVM pvclock, TSC, HPET, ACPI PM, or PIT clock");

    if (enable_tsc && tsc != nullptr)
    {
        auto *tsc_clock = static_cast<arch::TSC::clock *>(tsc);
        if (tsc_clock->calibrate(*global_platform_clock) && tsc_clock->start_cpu())
        {
            selected_tsc_frequency_hz = tsc_clock->frequency_hz();
            arch::TSC::configure_frequency(selected_tsc_frequency_hz);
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

nohz_mode parse_nohz_mode() noexcept
{
    auto value = cmdline::get("nohz");
    if (!value.has_value())
        return nohz_mode::idle;
    const char *text = value->data();
    if (string_equals(text, "off") || string_equals(text, "0"))
        return nohz_mode::off;
    if (string_equals(text, "full"))
        return nohz_mode::full;
    if (string_equals(text, "idle") || string_equals(text, "on") || string_equals(text, "1"))
        return nohz_mode::idle;
    KLOG_WARN("nohz: unrecognized value '{}'; using idle", text);
    return nohz_mode::idle;
}

enum class lapic_timer_param : u8
{
    auto_select,
    oneshot,
    tsc_deadline,
};

lapic_timer_param parse_lapic_timer_param() noexcept
{
    auto value = cmdline::get("lapic_timer");
    if (!value.has_value())
        return lapic_timer_param::auto_select;
    const char *text = value->data();
    if (string_equals(text, "auto"))
        return lapic_timer_param::auto_select;
    if (string_equals(text, "oneshot") || string_equals(text, "one-shot"))
        return lapic_timer_param::oneshot;
    if (string_equals(text, "tscdeadline") || string_equals(text, "tsc-deadline"))
        return lapic_timer_param::tsc_deadline;
    KLOG_WARN("lapic_timer: unrecognized value '{}'; using auto", text);
    return lapic_timer_param::auto_select;
}

u64 parse_housekeeping_period_ns() noexcept
{
    const auto milliseconds = cmdline::get_int("nohz_housekeeping_ms", 1000);
    if (milliseconds <= 0)
        return default_housekeeping_period_ns;
    return static_cast<u64>(milliseconds) * 1'000'000ULL;
}

u64 parse_summary_interval_ns() noexcept
{
    const auto seconds = cmdline::get_int("nohz_log_interval", 0);
    if (seconds <= 0)
        return 0;
    return static_cast<u64>(seconds) * 1'000'000'000ULL;
}

void select_bsp_policy() noexcept
{
    requested_nohz_mode = parse_nohz_mode();
    active_nohz_mode = requested_nohz_mode;
    const char *degrade_reason = nullptr;

    if (selected_clock_kind == clock_kind::platform && selected_platform_clock_kind == platform_clock_kind::pit &&
        active_nohz_mode != nohz_mode::off)
    {
        active_nohz_mode = nohz_mode::off;
        degrade_reason = "clock-pit";
    }
    if (active_nohz_mode == nohz_mode::full && !arch::cpu_info::has_feature(arch::cpu_info::feature::constant_tsc))
    {
        active_nohz_mode = nohz_mode::idle;
        degrade_reason = "no-constant-tsc";
    }
    if (active_nohz_mode == nohz_mode::full && selected_clock_kind == clock_kind::pvclock && !selected_pvclock_stable)
    {
        active_nohz_mode = nohz_mode::idle;
        degrade_reason = "tsc-unsync";
    }

    const auto requested_timer = parse_lapic_timer_param();
    requested_lapic_timer_text = requested_timer == lapic_timer_param::tsc_deadline ? "tscdeadline"
                                 : requested_timer == lapic_timer_param::oneshot    ? "oneshot"
                                                                                    : "auto";
    u64 tsc_frequency = arch::TSC::configured_frequency_hz();
    if (requested_timer != lapic_timer_param::oneshot || active_nohz_mode == nohz_mode::full)
    {
        const auto cpuid15 = arch::cpu_info::get_tsc_cpuid15_info();
        if (tsc_frequency == 0 && cpuid15.has_frequency())
            tsc_frequency = cpuid15.frequency_hz();
        if (tsc_frequency == 0 && selected_clock_kind == clock_kind::tsc)
            tsc_frequency = selected_tsc_frequency_hz;
        if (tsc_frequency == 0 && selected_clock_kind == clock_kind::pvclock)
        {
            auto *pv = static_cast<arch::kvm_pvclock::clock *>(cpu::current().get_event_clock());
            if (pv != nullptr)
                tsc_frequency = pv->tsc_frequency_hz();
        }
        if (tsc_frequency == 0 && arch::cpu_info::has_feature(arch::cpu_info::feature::tsc_deadline) &&
            (arch::cpu_info::has_feature(arch::cpu_info::feature::constant_tsc) ||
             (selected_clock_kind == clock_kind::pvclock && selected_pvclock_stable)))
        {
            auto *reference = cpu::current().get_event_clock();
            if (reference != nullptr)
                tsc_frequency = arch::TSC::calibrate_frequency(*reference);
        }
        if (tsc_frequency != 0)
            arch::TSC::configure_frequency(tsc_frequency);
    }
    selected_tsc_frequency_hz = arch::TSC::configured_frequency_hz();

    const bool tsc_deadline_feature = arch::cpu_info::has_feature(arch::cpu_info::feature::tsc_deadline);
    const bool frequency_known = arch::TSC::configured_frequency_hz() != 0;
    const bool invariant_tsc = arch::cpu_info::has_feature(arch::cpu_info::feature::constant_tsc);
    const bool kvm_stable = selected_clock_kind == clock_kind::pvclock && selected_pvclock_stable &&
                            arch::cpu_info::has_feature(arch::cpu_info::feature::hypervisor);
    const char *tsc_deadline_reason = nullptr;
    if (!tsc_deadline_feature)
        tsc_deadline_reason = "cpuid-tsc-deadline-absent";
    else if (!frequency_known)
        tsc_deadline_reason = "tsc-frequency-unknown";
    else if (!(invariant_tsc || kvm_stable))
        tsc_deadline_reason = "no-invariant-tsc-or-kvm-pvclock-stable";
    const bool tsc_deadline_eligible = tsc_deadline_reason == nullptr;
    bool selected_tsc_deadline = false;
    if (requested_timer == lapic_timer_param::tsc_deadline)
    {
        if (!tsc_deadline_eligible)
            KLOG_PANIC("lapic_timer=tscdeadline requested but unsupported: reason={}", tsc_deadline_reason);
        selected_tsc_deadline = true;
    }
    else if (requested_timer == lapic_timer_param::oneshot)
    {
        selected_tsc_deadline = false;
    }
    else
    {
        selected_tsc_deadline = tsc_deadline_eligible;
    }

    arch::APIC::set_timer_mode(selected_tsc_deadline ? arch::APIC::lapic_timer_mode::tsc_deadline
                                                     : arch::APIC::lapic_timer_mode::oneshot);
    lapic_timer_selection_reason =
        requested_timer == lapic_timer_param::oneshot || selected_tsc_deadline ? nullptr : tsc_deadline_reason;
    accounting::configure(active_nohz_mode == nohz_mode::full);
    if (active_nohz_mode == nohz_mode::full)
        kernel::patch::static_key_enable(full_nohz_key);
    else if (active_nohz_mode == nohz_mode::off)
        kernel::patch::static_key_enable(nohz_off_key);

    if (summary_interval_ns == 0)
        summary_interval_configured = false;
    else
        summary_interval_configured = true;

    (void)degrade_reason;
}

void log_nohz_configuration(timeclock::event_clock *clock, timeclock::event_source *source) noexcept
{
    (void)source;
    const char *fallback = "none";
    if (active_nohz_mode == nohz_mode::off)
        fallback = "5ms(periodic)";
    else if (active_nohz_mode == nohz_mode::full)
        fallback =
            selected_clock_kind == clock_kind::platform && selected_platform_clock_kind == platform_clock_kind::acpipm
                ? "1Hz(all)"
                : "1Hz(busy only)";
    else if (selected_clock_kind == clock_kind::platform && selected_platform_clock_kind == platform_clock_kind::acpipm)
        fallback = "1Hz(all)";

    const char *reason = nullptr;
    if (active_nohz_mode != requested_nohz_mode)
    {
        if (selected_clock_kind == clock_kind::platform && selected_platform_clock_kind == platform_clock_kind::pit)
            reason = "clock-pit";
        else if (!arch::cpu_info::has_feature(arch::cpu_info::feature::constant_tsc))
            reason = "no-constant-tsc";
        else if (selected_clock_kind == clock_kind::pvclock && !selected_pvclock_stable)
            reason = "tsc-unsync";
        else
            reason = "degraded";
    }

    const auto mode = arch::APIC::get_timer_mode();
    const char *timer_name = mode == arch::APIC::lapic_timer_mode::tsc_deadline ? "tsc-deadline" : "oneshot";
    if (reason != nullptr)
        KLOG_INFO("nohz: mode={} requested={} reason={} clock={} lapic-timer={} fallback-tick={}",
                  nohz_mode_name(active_nohz_mode), nohz_mode_name(requested_nohz_mode), reason, clock->name(),
                  timer_name, fallback);
    else
        KLOG_INFO("nohz: mode={} requested={} clock={} lapic-timer={} fallback-tick={}",
                  nohz_mode_name(active_nohz_mode), nohz_mode_name(requested_nohz_mode), clock->name(), timer_name,
                  fallback);
}

void record_nohz_state_elapsed_locked(cpu_timer_t &queue, u64 now_ns) noexcept
{
    if (queue.state_enter_ns == 0 || now_ns <= queue.state_enter_ns)
        return;
    auto *metrics = metrics_for_queue(queue);
    if (metrics == nullptr)
        return;
    const u64 elapsed = now_ns - queue.state_enter_ns;
    if (queue.state == tick_state::idle_stopped)
        metrics->nohz_idle_ns.fetch_add(elapsed, std::memory_order_relaxed);
    else if (queue.state == tick_state::busy_stopped)
        metrics->nohz_busy_ns.fetch_add(elapsed, std::memory_order_relaxed);
}

tick_restart_reason take_restart_reason(cpu_timer_t &queue) noexcept
{
    const u32 mask = queue.pending_restart_reasons;
    queue.pending_restart_reasons = 0;
    for (u32 index = 0; index < static_cast<u32>(tick_restart_reason::count); ++index)
        if ((mask & (1u << index)) != 0)
            return static_cast<tick_restart_reason>(index);
    return tick_restart_reason::mode;
}

void set_tick_state_locked(cpu_timer_t &queue, tick_state desired, u64 now_ns, bool next_is_user) noexcept
{
    if (queue.state == desired)
    {
        queue.pending_restart_reasons = 0;
        return;
    }
    const auto previous = queue.state;
    auto *owner = cpu::get_if_initialized(queue.cpu_id);
    auto *metrics = metrics_for_queue(queue);
    const bool acpi_pm =
        selected_clock_kind == clock_kind::platform && selected_platform_clock_kind == platform_clock_kind::acpipm;
    record_nohz_state_elapsed_locked(queue, now_ns);
    queue.state_enter_ns = now_ns;

    if (desired == tick_state::periodic)
    {
        queue.tick_enabled = true;
        queue.tick_deadline_ns = now_ns + tick_period_ns;
        if (acpi_pm)
        {
            if (!queue.housekeeping_enabled || queue.housekeeping_deadline_ns == 0)
                queue.housekeeping_deadline_ns = now_ns + housekeeping_period_ns;
            queue.housekeeping_enabled = true;
        }
        else
        {
            queue.housekeeping_enabled = false;
            queue.housekeeping_deadline_ns = 0;
        }
        const auto reason = take_restart_reason(queue);
        if (metrics != nullptr && previous != tick_state::periodic)
        {
            metrics->tick_restarts.fetch_add(1, std::memory_order_relaxed);
            const u32 index = static_cast<u32>(reason);
            if (index < static_cast<u32>(tick_restart_reason::count))
                metrics->tick_restart_reason[index].fetch_add(1, std::memory_order_relaxed);
        }
        if (owner != nullptr && previous != tick_state::periodic)
            accounting::account_tick(*owner, next_is_user ? cpu::account_state::user : cpu::account_state::kernel,
                                     now_ns);
    }
    else
    {
        queue.tick_enabled = false;
        queue.tick_deadline_ns = 0;
        if (desired == tick_state::busy_stopped || acpi_pm)
        {
            if (!queue.housekeeping_enabled || queue.housekeeping_deadline_ns == 0)
                queue.housekeeping_deadline_ns = now_ns + housekeeping_period_ns;
            queue.housekeeping_enabled = true;
        }
        else
        {
            queue.housekeeping_enabled = false;
            queue.housekeeping_deadline_ns = 0;
        }
        if (metrics != nullptr && previous == tick_state::periodic)
            metrics->tick_stops.fetch_add(1, std::memory_order_relaxed);
        if (owner != nullptr)
            accounting::account_tick(*owner,
                                     desired == tick_state::idle_stopped
                                         ? cpu::account_state::idle
                                         : (next_is_user ? cpu::account_state::user : cpu::account_state::kernel),
                                     now_ns);
    }
    queue.state = desired;
    if (!queue.dispatching_due)
        rearm_current_cpu_locked(queue, now_ns);
}

void handle_due_internal(const regs_t *regs, u64 entry_now_ns, bool fast_path, u64 &exit_now_out) noexcept
{
    exit_now_out = 0;
    auto *queue = current_timer_queue();
    auto *clock = queue == nullptr ? nullptr : queue->clock;
    if (queue == nullptr || clock == nullptr || queue->source == nullptr)
    {
        increment_saturated(stale_interrupts);
        return;
    }
    const u32 cpu_id = queue->cpu_id;
    auto *metrics = metrics_for_queue(*queue);

    {
        uctx::RawSpinLockUninterruptibleContext guard(queue->lock);
        queue->programmed_valid = false;
        queue->programmed_deadline_ns = 0;
        queue->dispatching_due = true;
    }

    u32 processed = 0;
    bool continuation = false;

    // Profile sampling gets the original interrupted register frame and runs
    // first so budget exhaustion can never lose the context.
    if (fast_path && regs != nullptr)
    {
        bool sample_due = false;
        {
            uctx::RawSpinLockUninterruptibleContext guard(queue->lock);
            if (queue->sample_enabled && queue->sample_deadline_ns <= entry_now_ns)
            {
                sample_due = true;
                queue->sample_enabled = false;
                queue->sample_deadline_ns = 0;
            }
        }
        if (sample_due)
        {
            const u64 next = task::profile_timer_sample(regs, entry_now_ns);
            {
                uctx::RawSpinLockUninterruptibleContext guard(queue->lock);
                if (next != 0 && next != no_deadline)
                {
                    queue->sample_enabled = true;
                    queue->sample_deadline_ns = next;
                }
            }
            ++processed;
            if (metrics != nullptr)
                metrics->callbacks_run.fetch_add(1, std::memory_order_relaxed);
        }
    }

    // Scheduling tick callback.
    if (processed < max_due_timer_callbacks_per_tick)
    {
        bool run_tick = false;
        {
            uctx::RawSpinLockUninterruptibleContext guard(queue->lock);
            if (queue->state == tick_state::periodic && queue->tick_enabled && queue->tick_deadline_ns <= entry_now_ns)
            {
                run_tick = true;
                queue->tick_deadline_ns = entry_now_ns + tick_period_ns;
            }
        }
        if (run_tick)
        {
            const bool have_context = regs != nullptr;
            const bool interrupted_user = regs != nullptr && (regs->cs & 3ULL) != 0;
            task::scheduler::tick_from_timer(entry_now_ns, interrupted_user, have_context);
            ++processed;
            if (metrics != nullptr)
                metrics->callbacks_run.fetch_add(1, std::memory_order_relaxed);
        }
    }

    // 1Hz housekeeping callback.
    if (processed < max_due_timer_callbacks_per_tick)
    {
        bool run_housekeeping = false;
        {
            uctx::RawSpinLockUninterruptibleContext guard(queue->lock);
            if (queue->housekeeping_enabled && queue->housekeeping_deadline_ns <= entry_now_ns)
            {
                run_housekeeping = true;
                queue->housekeeping_deadline_ns = entry_now_ns + housekeeping_period_ns;
            }
        }
        if (run_housekeeping)
        {
            if (metrics != nullptr)
                metrics->housekeeping_ticks.fetch_add(1, std::memory_order_relaxed);
            task::scheduler::housekeeping_from_timer(entry_now_ns);
            ++processed;
            if (metrics != nullptr)
                metrics->callbacks_run.fetch_add(1, std::memory_order_relaxed);
        }
    }

    // Periodic diagnostics summary slot (BSP).
    if (processed < max_due_timer_callbacks_per_tick)
    {
        bool run_summary = false;
        {
            uctx::RawSpinLockUninterruptibleContext guard(queue->lock);
            if (queue->summary_enabled && queue->summary_deadline_ns <= entry_now_ns)
            {
                run_summary = true;
                queue->summary_deadline_ns += summary_interval_ns;
                if (queue->summary_deadline_ns <= entry_now_ns)
                    queue->summary_deadline_ns = entry_now_ns + summary_interval_ns;
            }
        }
        if (run_summary)
        {
            log::request_timer_summary();
            ++processed;
            if (metrics != nullptr)
                metrics->callbacks_run.fetch_add(1, std::memory_order_relaxed);
        }
    }

    while (processed < max_due_timer_callbacks_per_tick)
    {
        watcher_lifetime *lifetime = nullptr;
        {
            uctx::RawSpinLockUninterruptibleContext guard(queue->lock);
            auto *earliest = queue->deadline_min;
            if (earliest == nullptr || earliest->expires_ns > entry_now_ns)
                break;
            remove_tree_node(queue->deadline_root, earliest, watcher_tree_kind::deadline);
            remove_tree_node(queue->identity_root, earliest, watcher_tree_kind::identity);
            queue->deadline_min = minimum_tree_node(queue->deadline_root, watcher_tree_kind::deadline);
            lifetime = earliest;
            active_callbacks[cpu_id].store(lifetime, std::memory_order_release);
            if (entry_now_ns > lifetime->expires_ns)
                increment_saturated(late_deadlines);
        }
        lifetime->handler(lifetime->expires_ns / timeclock::nanoseconds_per_microsecond);
        {
            uctx::RawSpinLockUninterruptibleContext guard(queue->lock);
            active_callbacks[cpu_id].store(nullptr, std::memory_order_release);
            lifetime->completed.store(true, std::memory_order_release);
        }
        release_watcher(lifetime);
        ++processed;
        if (metrics != nullptr)
            metrics->callbacks_run.fetch_add(1, std::memory_order_relaxed);
    }

    {
        uctx::RawSpinLockUninterruptibleContext guard(queue->lock);
        if (processed >= max_due_timer_callbacks_per_tick)
        {
            if (queue->deadline_min != nullptr && queue->deadline_min->expires_ns <= entry_now_ns)
                continuation = true;
            if (queue->tick_enabled && queue->tick_deadline_ns <= entry_now_ns)
                continuation = true;
            if (queue->housekeeping_enabled && queue->housekeeping_deadline_ns <= entry_now_ns)
                continuation = true;
            if (queue->summary_enabled && queue->summary_deadline_ns <= entry_now_ns)
                continuation = true;
        }
        queue->dispatching_due = false;
    }

    const u64 exit_now_ns = clock->now_ns();
    exit_now_out = exit_now_ns;
    if (fast_path && regs != nullptr && cpu::current_is_initialized())
        cpu::current().set_timer_irq_exit_ns(exit_now_ns);

    if (continuation)
    {
        irq::raise_soft_irq(irq::soft_vector::timer);
    }
    else
    {
        if (fast_path && processed == 0)
        {
            uctx::RawSpinLockUninterruptibleContext guard(queue->lock);
            if (effective_deadline_locked(*queue) != no_deadline && metrics != nullptr)
                metrics->early_fires.fetch_add(1, std::memory_order_relaxed);
        }
        uctx::RawSpinLockUninterruptibleContext guard(queue->lock);
        rearm_current_cpu_locked(*queue, exit_now_ns);
    }
}

void on_soft_tick(u64 vector) noexcept
{
    (void)vector;
    auto *queue = current_timer_queue();
    auto *clock = queue == nullptr ? nullptr : queue->clock;
    if (queue == nullptr || clock == nullptr)
    {
        increment_saturated(stale_interrupts);
        return;
    }
    const u64 now_ns = clock->now_ns();
    u64 exit_now = 0;
    handle_due_internal(nullptr, now_ns, false, exit_now);
}

} // namespace

void init()
{
    uctx::RawSpinLockUninterruptibleContext timer_guard(timer_spinlock);
    auto *queue = memory::New<cpu_timer_t>(memory::KernelAllocatorV);
    if (queue == nullptr)
        KLOG_PANIC("unable to allocate CPU timer queue");
    queue->cpu_id = cpu::current().id();
    cpu::current().set_timer_queue(queue);
    timer_queues[cpu::current().id()] = queue;

    timeclock::event_clock *clock = nullptr;
    if (cpu::current().is_bsp())
    {
        summary_interval_ns = parse_summary_interval_ns();
        housekeeping_period_ns = parse_housekeeping_period_ns();
        auto selection = arch::kvm_pvclock::policy::auto_select;
        if (auto configured = cmdline::get("kvmclock"); configured.has_value())
            selection = arch::kvm_pvclock::parse_policy(configured->data());
        clock = select_bsp_clock(selection);
        if (clock == nullptr)
            KLOG_PANIC("CPU {} has no event clock", cpu::current().id());
        cpu::current().set_event_clock(clock);
        kernel::patch::static_key_enable(fast_event_clocks_ready_key);
        select_bsp_policy();
    }
    else
    {
        clock = select_ap_clock();
        if (clock == nullptr)
            KLOG_PANIC("CPU {} has no event clock", cpu::current().id());
        cpu::current().set_event_clock(clock);
    }
    queue->clock = clock;

    auto *source = arch::APIC::make_event_source();
    if (cpu::current().is_bsp())
    {
        bool started = source != nullptr && source->calibrate(*clock) && source->start_cpu();
        if (!started && arch::APIC::get_timer_mode() == arch::APIC::lapic_timer_mode::tsc_deadline)
        {
            const auto requested = parse_lapic_timer_param();
            if (requested == lapic_timer_param::tsc_deadline)
                KLOG_PANIC("CPU {} failed to start TSC-deadline timer", cpu::current().id());
            KLOG_WARN("TSC-deadline timer start failed; falling back to one-shot Local APIC timer");
            arch::APIC::set_timer_mode(arch::APIC::lapic_timer_mode::oneshot);
            lapic_timer_selection_reason = "start-failed";
            source = arch::APIC::make_event_source();
            started = source != nullptr && source->calibrate(*clock) && source->start_cpu();
        }
        if (!started)
            KLOG_PANIC("CPU {} failed to start Local APIC event source", cpu::current().id());
        const char *selected_timer_text =
            arch::APIC::get_timer_mode() == arch::APIC::lapic_timer_mode::tsc_deadline ? "tsc-deadline" : "oneshot";
        if (arch::APIC::get_timer_mode() == arch::APIC::lapic_timer_mode::tsc_deadline)
            KLOG_INFO("lapic-timer: selected=tsc-deadline requested={}", requested_lapic_timer_text);
        else if (lapic_timer_selection_reason != nullptr)
            KLOG_INFO("lapic-timer: selected={} requested={} reason={}", selected_timer_text,
                      requested_lapic_timer_text, lapic_timer_selection_reason);
        else
            KLOG_INFO("lapic-timer: selected={} requested={}", selected_timer_text, requested_lapic_timer_text);
    }
    else
    {
        if (source == nullptr || !source->calibrate(*clock) || !source->start_cpu())
        {
            increment_saturated(ap_registration_failures);
            KLOG_PANIC("CPU {} failed to start Local APIC event source", cpu::current().id());
        }
    }
    queue->source = source;
    cpu::current().set_event_source(source);
    queue->state = tick_state::periodic;
    queue->tick_enabled = false;
    queue->housekeeping_enabled = false;
    queue->state_enter_ns = clock->now_ns();
    accounting::init_cpu();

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
        if (summary_interval_configured)
        {
            uctx::RawSpinLockUninterruptibleContext guard(queue->lock);
            queue->summary_enabled = true;
            queue->summary_deadline_ns = clock->now_ns() + summary_interval_ns;
        }
        tick_registration = memory::New<irq::registration>(memory::KernelAllocatorV);
        *tick_registration =
            irq::register_soft_handler(irq::soft_vector::timer, irq::soft_handler::bind<&on_soft_tick>());
        log_nohz_configuration(clock, source);
        if (selected_clock_kind == clock_kind::platform &&
            selected_platform_clock_kind == platform_clock_kind::acpipm &&
            housekeeping_period_ns > acpi_pm_half_range_ns)
        {
            if (housekeeping_period_ns > acpi_pm_full_range_ns)
                KLOG_ERROR("nohz: acpi-pm counter wrap loss risk: fallback tick {}ms exceeds full 24-bit range",
                           housekeeping_period_ns / 1'000'000ULL);
            else
                KLOG_WARN("nohz: acpi-pm counter wrap risk: fallback tick {}ms exceeds half 24-bit range",
                          housekeeping_period_ns / 1'000'000ULL);
        }
    }
    else
    {
        const char *timer_text =
            arch::APIC::get_timer_mode() == arch::APIC::lapic_timer_mode::tsc_deadline ? "tsc-deadline" : "oneshot";
        KLOG_INFO("AP {} event-clock={} event-source={} lapic-timer={} registered", cpu::current().id(), clock->name(),
                  source->name(), timer_text);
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
    auto *lifetime = memory::KernelAllocatorV->New<watcher_lifetime>();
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
    auto *lifetime = memory::KernelAllocatorV->New<watcher_lifetime>();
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
            if (was_earliest && cpu_id == cpu::current().id() && !queue->dispatching_due)
                rearm_current_cpu_locked(*queue, get_high_resolution_time_ns());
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

nohz_mode get_nohz_mode() noexcept { return active_nohz_mode; }

const char *nohz_mode_name(nohz_mode mode) noexcept
{
    switch (mode)
    {
        case nohz_mode::off:
            return "off";
        case nohz_mode::idle:
            return "idle";
        case nohz_mode::full:
            return "full";
    }
    return "off";
}

void start_scheduler_tick_cpu() noexcept
{
    auto *queue = current_timer_queue();
    if (queue == nullptr || queue->clock == nullptr)
        return;
    const u64 now_ns = queue->clock->now_ns();
    const bool acpi_pm =
        selected_clock_kind == clock_kind::platform && selected_platform_clock_kind == platform_clock_kind::acpipm;
    {
        uctx::RawSpinLockUninterruptibleContext guard(queue->lock);
        queue->state = tick_state::periodic;
        queue->tick_enabled = true;
        queue->tick_deadline_ns = now_ns + tick_period_ns;
        queue->housekeeping_enabled = acpi_pm;
        queue->housekeeping_deadline_ns = acpi_pm ? now_ns + housekeeping_period_ns : 0;
        queue->state_enter_ns = now_ns;
        rearm_current_cpu_locked(*queue, now_ns);
    }
    auto *owner = cpu::get_if_initialized(queue->cpu_id);
    if (owner != nullptr)
        accounting::account_tick(*owner, cpu::account_state::idle, now_ns);
}

void request_tick_restart(cpu::cpu_data_t &owner, tick_restart_reason reason) noexcept
{
    if (kernel::patch::static_branch_unlikely(nohz_off_key))
        return;
    const u32 id = owner.id();
    if (id >= arch::cpu::max_cpu_support)
        return;
    auto *queue = timer_queues[id];
    if (queue == nullptr)
        return;
    bool wake = false;
    {
        uctx::RawSpinLockUninterruptibleContext guard(queue->lock);
        if (queue->state == tick_state::periodic)
            return;
        queue->pending_restart_reasons |= 1u << static_cast<u32>(reason);
        wake = true;
    }
    if (wake && !cpu::current_is_initialized())
        return;
    if (wake && id != (cpu::current_is_initialized() ? cpu::current().id() : id))
        SMP::reschedule_cpu(id);
}

void restore_tick_locked(cpu::cpu_data_t &owner, bool next_is_idle, bool can_busy_stop, u64 now_ns,
                         bool next_is_user) noexcept
{
    const u32 id = owner.id();
    if (id >= arch::cpu::max_cpu_support)
        return;
    auto *queue = timer_queues[id];
    if (queue == nullptr)
        return;
    tick_state desired = tick_state::periodic;
    if (kernel::patch::static_branch_unlikely(nohz_off_key))
        desired = tick_state::periodic;
    else if (next_is_idle)
        desired = tick_state::idle_stopped;
    else if (kernel::patch::static_branch_unlikely(full_nohz_key))
        desired = can_busy_stop ? tick_state::busy_stopped : tick_state::periodic;
    else
        desired = tick_state::periodic;

    uctx::RawSpinLockUninterruptibleContext guard(queue->lock);
    if (desired == tick_state::periodic && queue->state != tick_state::periodic && queue->pending_restart_reasons == 0)
        queue->pending_restart_reasons |= 1u << static_cast<u32>(tick_restart_reason::mode);
    set_tick_state_locked(*queue, desired, now_ns, next_is_user);
}

void resume_tick_for_housekeeping_locked(cpu::cpu_data_t &owner, u64 now_ns) noexcept
{
    const u32 id = owner.id();
    if (id >= arch::cpu::max_cpu_support)
        return;
    auto *queue = timer_queues[id];
    if (queue == nullptr)
        return;
    {
        uctx::RawSpinLockUninterruptibleContext guard(queue->lock);
        if (queue->state == tick_state::periodic)
            return;
        queue->pending_restart_reasons |= 1u << static_cast<u32>(tick_restart_reason::housekeeping);
        const bool next_user = owner.get_task() != nullptr && owner.get_task() != owner.get_idle_task() &&
                               owner.get_task()->process != nullptr &&
                               (owner.get_task()->process->attributes.load(std::memory_order_relaxed) &
                                task::process_attributes::userspace) != 0;
        set_tick_state_locked(*queue, tick_state::periodic, now_ns, next_user);
    }
}

void set_profile_deadline(timeclock::nanosecond_t deadline_ns, bool active) noexcept
{
    auto *queue = current_timer_queue();
    if (queue == nullptr || queue->clock == nullptr)
        return;
    const u64 now_ns = queue->clock->now_ns();
    uctx::RawSpinLockUninterruptibleContext guard(queue->lock);
    const bool new_active = active && deadline_ns != 0 && deadline_ns != no_deadline;
    if (queue->sample_enabled == new_active && queue->sample_deadline_ns == (new_active ? deadline_ns : 0))
        return;
    queue->sample_enabled = new_active;
    queue->sample_deadline_ns = new_active ? deadline_ns : 0;
    if (!queue->dispatching_due)
        rearm_current_cpu_locked(*queue, now_ns);
}

void note_sampler_hit() noexcept
{
    if (!cpu::current_is_initialized())
        return;
    cpu::current().edit_metrics().sampler_hits.fetch_add(1, std::memory_order_relaxed);
}

timeclock::nanosecond_t next_deadline_ns() noexcept
{
    auto *queue = current_timer_queue();
    if (queue == nullptr)
        return no_deadline;
    uctx::RawSpinLockUninterruptibleContext guard(queue->lock);
    return effective_deadline_locked(*queue);
}

void handle_due_fast(const regs_t *regs) noexcept
{
    auto *queue = current_timer_queue();
    const u64 entry_now_ns = cpu::current_is_initialized() ? cpu::current().get_timer_irq_entry_ns() : 0;
    const u64 entry =
        entry_now_ns != 0 ? entry_now_ns : (queue != nullptr && queue->clock != nullptr ? queue->clock->now_ns() : 0);
    u64 exit_now = 0;
    handle_due_internal(regs, entry, true, exit_now);
}

void note_spurious_timer_irq() noexcept
{
    if (!cpu::current_is_initialized())
        return;
    cpu::current().edit_metrics().timer_irqs_spurious.fetch_add(1, std::memory_order_relaxed);
}

void emit_diagnostics_log()
{
    const auto stats = diagnostics();
    KLOG_INFO("nohz-stats: mode={} timer_irqs={} spurious={} early_fires={} rearm_skipped={} callbacks={} "
              "tick_stops={} tick_restarts={} housekeeping={} arm={} arm_skipped={} apic_r={} apic_w={} "
              "tsc_deadline_w={} sampler_hits={} acct_boundary={} nohz_idle_ns={} nohz_busy_ns={} "
              "restart_reasons={}/{}/{}/{}/{}/{}",
              nohz_mode_name(active_nohz_mode), stats.timer_irqs, stats.timer_irqs_spurious, stats.early_fires,
              stats.rearm_skipped, stats.callbacks_run, stats.tick_stops, stats.tick_restarts, stats.housekeeping_ticks,
              stats.arm_count, stats.arm_skipped, stats.apic_reg_reads, stats.apic_reg_writes,
              stats.tsc_deadline_writes, stats.sampler_hits, stats.acct_boundary_events, stats.nohz_idle_ns,
              stats.nohz_busy_ns, stats.tick_restart_reasons[0], stats.tick_restart_reasons[1],
              stats.tick_restart_reasons[2], stats.tick_restart_reasons[3], stats.tick_restart_reasons[4],
              stats.tick_restart_reasons[5]);
}

diagnostics_snapshot diagnostics() noexcept
{
    diagnostics_snapshot result{};
    result.late_deadlines = late_deadlines.load(std::memory_order_relaxed);
    result.ap_registration_failures = ap_registration_failures.load(std::memory_order_relaxed);
    result.stale_interrupts = stale_interrupts.load(std::memory_order_relaxed);
    result.source_arm_failures = source_arm_failures.load(std::memory_order_relaxed);
    const u32 count = static_cast<u32>(cpu::count());
    for (u32 id = 0; id < count && id < arch::cpu::max_cpu_support; ++id)
    {
        auto *owner = cpu::get_if_initialized(id);
        if (owner == nullptr)
            continue;
        const auto &metrics = owner->get_metrics();
        result.timer_irqs += metrics.timer_irqs.load(std::memory_order_relaxed);
        result.timer_irqs_spurious += metrics.timer_irqs_spurious.load(std::memory_order_relaxed);
        result.early_fires += metrics.early_fires.load(std::memory_order_relaxed);
        result.rearm_skipped += metrics.rearm_skipped.load(std::memory_order_relaxed);
        result.callbacks_run += metrics.callbacks_run.load(std::memory_order_relaxed);
        result.tick_stops += metrics.tick_stops.load(std::memory_order_relaxed);
        result.tick_restarts += metrics.tick_restarts.load(std::memory_order_relaxed);
        result.housekeeping_ticks += metrics.housekeeping_ticks.load(std::memory_order_relaxed);
        result.arm_count += metrics.arm_count.load(std::memory_order_relaxed);
        result.arm_skipped += metrics.arm_skipped.load(std::memory_order_relaxed);
        result.apic_reg_reads += metrics.apic_reg_reads.load(std::memory_order_relaxed);
        result.apic_reg_writes += metrics.apic_reg_writes.load(std::memory_order_relaxed);
        result.tsc_deadline_writes += metrics.tsc_deadline_writes.load(std::memory_order_relaxed);
        result.sampler_hits += metrics.sampler_hits.load(std::memory_order_relaxed);
        result.acct_boundary_events += metrics.acct_boundary_events.load(std::memory_order_relaxed);
        result.nohz_idle_ns += metrics.nohz_idle_ns.load(std::memory_order_relaxed);
        result.nohz_busy_ns += metrics.nohz_busy_ns.load(std::memory_order_relaxed);
        for (u32 reason = 0; reason < static_cast<u32>(tick_restart_reason::count); ++reason)
            result.tick_restart_reasons[reason] += metrics.tick_restart_reason[reason].load(std::memory_order_relaxed);

        auto *queue = timer_queues[id];
        if (queue != nullptr && queue->state_enter_ns != 0 && queue->clock != nullptr)
        {
            auto *metrics_ptr = metrics_for_queue(*queue);
            if (metrics_ptr != nullptr &&
                (queue->state == tick_state::idle_stopped || queue->state == tick_state::busy_stopped))
            {
                const u64 now = queue->clock->now_ns();
                if (now > queue->state_enter_ns)
                {
                    if (queue->state == tick_state::idle_stopped)
                        result.nohz_idle_ns += now - queue->state_enter_ns;
                    else
                        result.nohz_busy_ns += now - queue->state_enter_ns;
                }
            }
        }
    }
    return result;
}

} // namespace timer
