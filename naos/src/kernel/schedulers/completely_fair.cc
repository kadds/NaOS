#include "kernel/schedulers/completely_fair.hpp"
#include "kernel/clock.hpp"
#include "kernel/cpu.hpp"
#include "kernel/mm/memory.hpp"
#include "kernel/schedulers/thread_transition.hpp"
#include "kernel/task.hpp"
#include "kernel/timer.hpp"
#include "kernel/ucontext.hpp"

KLOG_MODULE(sched);
namespace task::scheduler
{
using thread_time_cf_t = cfs_thread_metadata;

namespace
{
u8 node_height(const thread_time_cf_t *node) { return node == nullptr ? 0 : node->height; }

void update_node_metadata(thread_time_cf_t *node)
{
    const auto left = node_height(node->left);
    const auto right = node_height(node->right);
    node->height = static_cast<u8>((left > right ? left : right) + 1);
    node->subtree_affinity_mask = node->thread->cpumask.mask;
    if (node->left != nullptr)
        node->subtree_affinity_mask |= node->left->subtree_affinity_mask;
    if (node->right != nullptr)
        node->subtree_affinity_mask |= node->right->subtree_affinity_mask;
}

bool key_before(const thread_time_cf_t *left, const thread_time_cf_t *right)
{
    if (left->vtime != right->vtime)
        return left->vtime < right->vtime;
    if (left->thread->tid != right->thread->tid)
        return left->thread->tid < right->thread->tid;
    return reinterpret_cast<u64>(left->thread) < reinterpret_cast<u64>(right->thread);
}

thread_time_cf_t *rotate_right(thread_time_cf_t *root)
{
    auto *pivot = root->left;
    root->left = pivot->right;
    pivot->right = root;
    update_node_metadata(root);
    update_node_metadata(pivot);
    return pivot;
}

thread_time_cf_t *rotate_left(thread_time_cf_t *root)
{
    auto *pivot = root->right;
    root->right = pivot->left;
    pivot->left = root;
    update_node_metadata(root);
    update_node_metadata(pivot);
    return pivot;
}

thread_time_cf_t *rebalance(thread_time_cf_t *root)
{
    if (root == nullptr)
        return nullptr;
    update_node_metadata(root);
    const auto balance = static_cast<i16>(node_height(root->left)) - static_cast<i16>(node_height(root->right));
    if (balance > 1)
    {
        if (node_height(root->left->right) > node_height(root->left->left))
            root->left = rotate_left(root->left);
        return rotate_right(root);
    }
    if (balance < -1)
    {
        if (node_height(root->right->left) > node_height(root->right->right))
            root->right = rotate_right(root->right);
        return rotate_left(root);
    }
    return root;
}

thread_time_cf_t *insert_node(thread_time_cf_t *root, thread_time_cf_t *node)
{
    if (root == nullptr)
        return node;
    if (key_before(node, root))
        root->left = insert_node(root->left, node);
    else
        root->right = insert_node(root->right, node);
    return rebalance(root);
}

thread_time_cf_t *detach_min(thread_time_cf_t *root, thread_time_cf_t *&minimum)
{
    if (root->left == nullptr)
    {
        minimum = root;
        return root->right;
    }
    root->left = detach_min(root->left, minimum);
    return rebalance(root);
}

thread_time_cf_t *remove_node(thread_time_cf_t *root, thread_time_cf_t *target, bool &removed)
{
    if (root == nullptr)
        return nullptr;
    if (key_before(target, root))
        root->left = remove_node(root->left, target, removed);
    else if (key_before(root, target))
        root->right = remove_node(root->right, target, removed);
    else if (root == target)
    {
        removed = true;
        if (root->left == nullptr)
            return root->right;
        if (root->right == nullptr)
            return root->left;

        thread_time_cf_t *successor = nullptr;
        auto *right = detach_min(root->right, successor);
        successor->left = root->left;
        successor->right = right;
        return rebalance(successor);
    }
    else
        return root;
    return rebalance(root);
}

thread_time_cf_t *find_min(thread_time_cf_t *root)
{
    if (root == nullptr)
        return nullptr;
    while (root->left != nullptr)
        root = root->left;
    return root;
}

thread_t *find_migratable(thread_time_cf_t *node, cpu::cpu_data_t &source, u32 destination, bool affinity_only)
{
    const u64 destination_mask = 1ul << destination;
    if (node == nullptr || (node->subtree_affinity_mask & destination_mask) == 0)
        return nullptr;
    if (auto *candidate = find_migratable(node->left, source, destination, affinity_only))
        return candidate;
    if (node->thread != source.get_task() && detail::dispatchable(node->thread) &&
        (node->thread->cpumask.mask & destination_mask) &&
        (!affinity_only || !(node->thread->cpumask.mask & (1ul << source.id()))))
        return node->thread;
    return find_migratable(node->right, source, destination, affinity_only);
}
} // namespace

struct cfs_ready_tree
{
    thread_time_cf_t *root = nullptr;
    thread_time_cf_t *first = nullptr;
    u64 count = 0;

    bool empty() const { return count == 0; }
    u64 size() const { return count; }
    thread_t *front() const { return first == nullptr ? nullptr : first->thread; }

    bool insert(thread_t *thread)
    {
        auto *node = static_cast<thread_time_cf_t *>(thread->schedule_data);
        if (node == nullptr || node->queued)
            return false;
        node->thread = thread;
        node->left = nullptr;
        node->right = nullptr;
        node->height = 1;
        node->subtree_affinity_mask = thread->cpumask.mask;
        root = insert_node(root, node);
        if (first == nullptr || key_before(node, first))
            first = node;
        node->queued = true;
        ++count;
        return true;
    }

    bool remove(thread_t *thread)
    {
        auto *node = static_cast<thread_time_cf_t *>(thread->schedule_data);
        if (node == nullptr || !node->queued)
            return false;
        bool removed = false;
        root = remove_node(root, node, removed);
        if (!removed)
            return false;
        const bool removed_first = first == node;
        node->left = nullptr;
        node->right = nullptr;
        node->height = 1;
        node->subtree_affinity_mask = 0;
        node->queued = false;
        --count;
        if (removed_first)
            first = find_min(root);
        return true;
    }
};

struct cfs_blocked_list
{
    thread_time_cf_t *head = nullptr;
    thread_time_cf_t *tail = nullptr;

    bool push_back(thread_t *thread)
    {
        auto *node = static_cast<thread_time_cf_t *>(thread->schedule_data);
        if (node == nullptr || node->blocked)
            return false;
        node->blocked_previous = tail;
        node->blocked_next = nullptr;
        if (tail != nullptr)
            tail->blocked_next = node;
        else
            head = node;
        tail = node;
        node->blocked = true;
        return true;
    }

    bool remove(thread_t *thread)
    {
        auto *node = static_cast<thread_time_cf_t *>(thread->schedule_data);
        if (node == nullptr || !node->blocked)
            return false;
        if (node->blocked_previous != nullptr)
            node->blocked_previous->blocked_next = node->blocked_next;
        else
            head = node->blocked_next;
        if (node->blocked_next != nullptr)
            node->blocked_next->blocked_previous = node->blocked_previous;
        else
            tail = node->blocked_previous;
        node->blocked_previous = nullptr;
        node->blocked_next = nullptr;
        node->blocked = false;
        return true;
    }
};

struct cpu_task_list_cf_t
{
    cfs_ready_tree runable_list;
    cfs_blocked_list block_list;
    i64 min_vruntime = 0;
};

namespace
{
constexpr u64 nice_0_vtime_delta = 1024;
constexpr u64 nice_0_weight = 1024;
constexpr i64 wakeup_credit = 1024;
constexpr i64 max_vtime_credit = 2048;
constexpr i64 max_vtime_lag = 10240;

constexpr u32 nice_to_weight[40] = {
    /* -20 */ 88761, 71755, 56483, 46273, 36291,
    /* -15 */ 29154, 23254, 18705, 14949, 11916,
    /* -10 */ 9548,  7620,  6100,  4904,  3906,
    /*  -5 */ 3121,  2501,  1991,  1586,  1277,
    /*   0 */ 1024,  820,   655,   526,   423,
    /*   5 */ 335,   272,   215,   172,   137,
    /*  10 */ 110,   87,    70,    56,    45,
    /*  15 */ 36,    29,    23,    18,    15,
};

cpu_task_list_cf_t &get_cpu_task_list(cpu::cpu_data_t &owner)
{
    return *static_cast<cpu_task_list_cf_t *>(owner.get_schedule_data((int)completely_fair_scheduler::clazz));
}

thread_time_cf_t *get_schedule_data(thread_t *thd) { return &thd->cfs_scheduler_data; }

void update_min_vruntime(cpu::cpu_data_t &owner)
{
    auto &rq = get_cpu_task_list(owner);
    auto *cur = owner.get_task();
    auto *first = rq.runable_list.front();
    bool running = cur != nullptr && cur != owner.get_idle_task() && cur->state == thread_state::running &&
                   cur->schedule_data == &cur->cfs_scheduler_data;
    if (!running && first == nullptr)
        return;
    i64 value = running ? get_schedule_data(cur)->vtime : get_schedule_data(first)->vtime;
    if (first != nullptr && get_schedule_data(first)->vtime < value)
        value = get_schedule_data(first)->vtime;
    if (value > rq.min_vruntime)
        rq.min_vruntime = value;
}

struct cfs_queues
{
    cpu_task_list_cf_t &cpu;
    bool remove_ready(thread_t *thread) { return cpu.runable_list.remove(thread); }
    void remove_blocked(thread_t *thread) { (void)cpu.block_list.remove(thread); }
    void add_ready(thread_t *thread)
    {
        if (!cpu.runable_list.insert(thread))
            KLOG_PANIC("CFS thread entered the ready tree more than once: tid={}", thread->tid);
    }
    void add_blocked(thread_t *thread)
    {
        if (!cpu.block_list.push_back(thread))
            KLOG_PANIC("CFS thread entered the blocked list more than once: tid={}", thread->tid);
    }
};
} // namespace

void completely_fair_scheduler::init_cpu()
{
    auto &owner = cpu::current();
    owner.set_schedule_data((int)clazz, memory::New<cpu_task_list_cf_t>(memory::KernelAllocatorV));
    auto *idle = owner.get_idle_task();
    idle->cfs_scheduler_data = {};
    idle->cfs_scheduler_data.thread = idle;
    idle->schedule_data = &idle->cfs_scheduler_data;
    idle->scheduler = this;
    owner.edit_load_data().last_sched_time = timer::get_high_resolution_time();
    owner.edit_load_data().last_tick_time = timer::get_high_resolution_time();
}

void completely_fair_scheduler::destroy_cpu()
{
    memory::Delete<>(memory::KernelAllocatorV, &get_cpu_task_list(cpu::current()));
}

void completely_fair_scheduler::add(thread_t *thread, cpu::cpu_data_t &owner)
{
    auto &rq = get_cpu_task_list(owner);
    update_min_vruntime(owner);
    thread->cfs_scheduler_data = {};
    thread->cfs_scheduler_data.vtime_delta = cfs_vtime_delta_for_nice(thread->dynamic_priority);
    thread->cfs_scheduler_data.thread = thread;
    thread->cfs_scheduler_data.vtime = rq.min_vruntime;
    thread->schedule_data = &thread->cfs_scheduler_data;
    cfs_queues{rq}.add_ready(thread);
}

void completely_fair_scheduler::remove(thread_t *thread, cpu::cpu_data_t &owner)
{
    if (owner.ipc_handoff_hint == thread)
        owner.ipc_handoff_hint = nullptr;
    cfs_queues queues{get_cpu_task_list(owner)};
    queues.remove_ready(thread);
    queues.remove_blocked(thread);
    thread->cfs_scheduler_data = {};
    thread->schedule_data = nullptr;
    update_min_vruntime(owner);
}

void completely_fair_scheduler::update_state(thread_t *thread, thread_state state, cpu::cpu_data_t &owner)
{
    auto &rq = get_cpu_task_list(owner);
    update_min_vruntime(owner);
    if (state == thread_state::ready && thread->state == thread_state::stop)
    {
        auto &vtime = thread->cfs_scheduler_data.vtime;
        if (vtime < rq.min_vruntime - wakeup_credit)
            vtime = rq.min_vruntime - wakeup_credit;
    }
    cfs_queues queues{rq};
    if (!detail::update_state(thread, state, queues, owner))
        KLOG_PANIC("Invalid CFS transition: {} -> {}", static_cast<u64>(thread->state.load()), static_cast<u64>(state));
    update_min_vruntime(owner);
}

void completely_fair_scheduler::prepare_switch_out(thread_t *thread, cpu::cpu_data_t &owner)
{
    cfs_queues queues{get_cpu_task_list(owner)};
    detail::prepare_switch_out(thread, queues, owner);
    update_min_vruntime(owner);
}

thread_t *completely_fair_scheduler::pick_next(cpu::cpu_data_t &owner)
{
    auto &rq = get_cpu_task_list(owner);
    update_min_vruntime(owner);
    auto *best = find_migratable(rq.runable_list.root, owner, owner.id(), false);
    auto *cur = owner.get_task();
    if (cur->scheduler == this && detail::can_keep_running(cur, owner) &&
        (best == nullptr || !key_before(get_schedule_data(best), get_schedule_data(cur))))
        return cur;
    return best;
}

thread_t *completely_fair_scheduler::pick_handoff(cpu::cpu_data_t &owner, thread_t *hint)
{
    if (hint == nullptr || hint->scheduler != this || hint->state != thread_state::ready ||
        !hint->cfs_scheduler_data.queued || hint->cpuid.load(std::memory_order_acquire) != owner.id() ||
        (hint->cpumask.mask & (1ul << owner.id())) == 0)
        return nullptr;
    auto &rq = get_cpu_task_list(owner);
    update_min_vruntime(owner);
    // Bound direct handoff by one nice-0 quantum (wakeup_credit) so a busy IPC
    // pair cannot starve other runnable CFS threads on the same CPU.
    if (hint->cfs_scheduler_data.vtime > rq.min_vruntime + wakeup_credit)
        return nullptr;
    return hint;
}

void completely_fair_scheduler::take_ready(thread_t *thread, cpu::cpu_data_t &owner)
{
    if (!get_cpu_task_list(owner).runable_list.remove(thread))
        KLOG_PANIC("CFS failed to remove selected thread: tid={}", thread->tid);
}

void completely_fair_scheduler::schedule_tick(u64 now_ns)
{
    auto &owner = cpu::current();
    detail::account_current_execution(owner, now_ns);
    auto *cur = owner.get_task();
    auto &rq = get_cpu_task_list(owner);
    auto *data = get_schedule_data(cur);
    (void)data;
    update_min_vruntime(owner);
    const u64 now_us = now_ns / timeclock::nanoseconds_per_microsecond;
    if (now_us >= owner.edit_load_data().last_sched_time &&
        now_us - owner.edit_load_data().last_sched_time >= sched_min_granularity_us)
    {
        auto *next = rq.runable_list.front();
        if (next != nullptr &&
            (cur == owner.get_idle_task() || get_schedule_data(next)->vtime <= get_schedule_data(cur)->vtime))
            cur->attributes |= thread_attributes::need_schedule;
    }
}

u64 completely_fair_scheduler::scheduleable_task_count(cpu::cpu_data_t &owner)
{
    return get_cpu_task_list(owner).runable_list.size();
}

thread_t *completely_fair_scheduler::get_migratable_task(cpu::cpu_data_t &source, u32 destination, bool affinity_only)
{
    return find_migratable(get_cpu_task_list(source).runable_list.root, source, destination, affinity_only);
}

void completely_fair_scheduler::migrate(thread_t *thread, cpu::cpu_data_t &source, cpu::cpu_data_t &destination)
{
    if (source.ipc_handoff_hint == thread)
        source.ipc_handoff_hint = nullptr;
    auto &src = get_cpu_task_list(source);
    auto &dst = get_cpu_task_list(destination);
    update_min_vruntime(source);
    update_min_vruntime(destination);
    auto &vtime = thread->cfs_scheduler_data.vtime;
    i64 delta = vtime - src.min_vruntime;
    if (delta < -max_vtime_credit)
        delta = -max_vtime_credit;
    if (delta > max_vtime_lag)
        delta = max_vtime_lag;
    take_ready(thread, source);
    thread->cpuid.store(destination.id(), std::memory_order_release);
    vtime = dst.min_vruntime + delta;
    cfs_queues{dst}.add_ready(thread);
    update_min_vruntime(source);
    update_min_vruntime(destination);
}

void completely_fair_scheduler::set_affinity(thread_t *thread, cpu_mask_t mask, cpu::cpu_data_t &owner)
{
    auto &ready = get_cpu_task_list(owner).runable_list;
    const bool queued = ready.remove(thread);
    thread->cpumask = mask;
    if (queued && !ready.insert(thread))
        KLOG_PANIC("CFS failed to refresh affinity: tid={}", thread->tid);
}

completely_fair_scheduler::completely_fair_scheduler()
    : sched_min_granularity_us(2000)
    , sched_wakeup_granularity_us(1)
{
}

u64 cfs_vtime_delta_for_nice(i8 nice)
{
    i32 clamped = static_cast<i32>(nice);
    if (clamped < -20)
        clamped = -20;
    if (clamped > 19)
        clamped = 19;
    const u64 weight = nice_to_weight[clamped + 20];
    const u64 delta = (nice_0_vtime_delta * nice_0_weight) / weight;
    return delta == 0 ? 1 : delta;
}
} // namespace task::scheduler
