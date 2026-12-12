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
void record_scheduler_time(u64 start_ns)
{
    const auto end_ns = timer::get_high_resolution_time_ns();
    if (end_ns >= start_ns)
        cpu::current().edit_metrics().scheduler_time_ns.fetch_add(end_ns - start_ns, std::memory_order_relaxed);
}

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

thread_t *find_migratable(thread_time_cf_t *node, thread_t *current, u32 destination_cpu)
{
    // Ready-tree nodes are runnable threads and the current thread has already
    // been removed from the tree. The subtree OR skips every range that cannot
    // run on this destination while preserving vruntime/tid order.
    const u64 destination_mask = 1ul << destination_cpu;
    if (node == nullptr || (node->subtree_affinity_mask & destination_mask) == 0)
        return nullptr;
    if (node->left != nullptr && (node->left->subtree_affinity_mask & destination_mask) != 0)
        if (auto *candidate = find_migratable(node->left, current, destination_cpu); candidate != nullptr)
            return candidate;
    if (node->thread != current && node->thread->state == thread_state::ready &&
        (node->thread->cpumask.mask & destination_mask))
        return node->thread;
    if (node->right != nullptr && (node->right->subtree_affinity_mask & destination_mask) != 0)
        return find_migratable(node->right, current, destination_cpu);
    return nullptr;
}

bool can_keep_running(thread_t *thread, const thread_t *idle)
{
    if (thread == nullptr || thread == idle || thread->state != thread_state::running ||
        thread->exit_lifecycle.started() || thread->schedule_data != &thread->cfs_scheduler_data ||
        (thread->attributes &
         (thread_attributes::block_to_stop | thread_attributes::on_migrate | thread_attributes::job_control_stopped)) ||
        thread->process == nullptr)
        return false;

    const auto flags = thread->process->attributes.load(std::memory_order_acquire);
    return (flags & (process_attributes::destroy | process_attributes::no_thread)) == 0 &&
           (!(flags & process_attributes::userspace) || thread->process->mm_info != nullptr);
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
    u64 min_vruntime;
};

cpu_task_list_cf_t *get_cpu_task_list()
{
    return (cpu_task_list_cf_t *)cpu::current().get_schedule_data((int)completely_fair_scheduler::clazz);
}

thread_time_cf_t *get_schedule_data(thread_t *thd) { return (thread_time_cf_t *)thd->schedule_data; }

void completely_fair_scheduler::init_cpu()
{
    auto task_list = memory::New<cpu_task_list_cf_t>(memory::KernelCommonAllocatorV);
    cpu::current().set_schedule_data((int)clazz, task_list);
    auto *idle = cpu::current().get_idle_task();
    idle->cfs_scheduler_data = thread_time_cf_t{};
    idle->cfs_scheduler_data.thread = idle;
    task_list->min_vruntime = 0;
    auto &data = cpu::current().edit_load_data();
    data.last_sched_time = timer::get_high_resolution_time();
    data.last_tick_time = timer::get_high_resolution_time();

    idle->schedule_data = &idle->cfs_scheduler_data;
    idle->scheduler = this;
}

void completely_fair_scheduler::destroy_cpu()
{
    memory::Delete<>(memory::KernelCommonAllocatorV,
                     (cpu_task_list_cf_t *)cpu::current().get_schedule_data((int)clazz));
}

void completely_fair_scheduler::add(thread_t *thread)
{
    auto task_list = get_cpu_task_list();
    thread->cfs_scheduler_data = thread_time_cf_t{};
    thread->cfs_scheduler_data.thread = thread;
    thread->cpuid = cpu::current().id();
    thread->schedule_data = &thread->cfs_scheduler_data;
    uctx::UninterruptibleContext icu;
    if (!task_list->runable_list.insert(thread))
        KLOG_PANIC("CFS failed to add thread to ready tree: tid={}", thread->tid);
}

namespace
{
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

void completely_fair_scheduler::remove(thread_t *thread)
{
    uctx::UninterruptibleContext guard;
    cfs_queues queues{*get_cpu_task_list()};
    queues.remove_ready(thread);
    queues.remove_blocked(thread);
    thread->cfs_scheduler_data = thread_time_cf_t{};
    thread->schedule_data = nullptr;
}

void completely_fair_scheduler::update_state(thread_t *thread, thread_state state)
{
    uctx::UninterruptibleContext guard;
    cfs_queues queues{*get_cpu_task_list()};
    if (!detail::update_state(thread, state, queues))
        KLOG_PANIC("Invalid CFS transition: {} -> {}", static_cast<u64>(thread->state), static_cast<u64>(state));
}

void completely_fair_scheduler::prepare_switch_out(thread_t *thread)
{
    uctx::UninterruptibleContext guard;
    cfs_queues queues{*get_cpu_task_list()};
    detail::prepare_switch_out(thread, queues);
}

void completely_fair_scheduler::on_migrate(thread_t *thread)
{
    auto task_list = get_cpu_task_list();
    uctx::UninterruptibleContext icu;
    auto dt = &thread->cfs_scheduler_data;
    dt->vtime_delta = 100;
    dt->vtime = 0;
    if (thread->cpuid != cpu::current().id())
    {
        if (!timer::high_resolution_time_is_cross_cpu_monotonic())
            thread->state_metrics_valid.store(false, std::memory_order_relaxed);
        cpu::current().edit_metrics().migrations_in.fetch_add(1, std::memory_order_relaxed);
        if (thread->state == thread_state::ready)
            cpu::current().edit_metrics().runqueue_length.fetch_add(1, std::memory_order_relaxed);
        thread->migrations_in.fetch_add(1, std::memory_order_relaxed);
    }
    thread->cpuid = cpu::current().id();
    if (thread->state == thread_state::ready)
    {
        if (!task_list->runable_list.insert(thread))
            KLOG_PANIC("CFS migrated thread already present in ready tree: tid={}", thread->tid);
    }
    else if (thread->state == thread_state::stop)
    {
        if (!task_list->block_list.push_back(thread))
            KLOG_PANIC("CFS migrated thread already present in blocked list: tid={}", thread->tid);
    }
    else
        KLOG_PANIC("Unknown thread state when migrate(CFS). state: {}", (u64)thread->state);
}

thread_t *completely_fair_scheduler::pick_available_task()
{
    auto task_list = get_cpu_task_list();

    while (!task_list->runable_list.empty() && !detail::dispatchable(task_list->runable_list.front()))
        task_list->runable_list.remove(task_list->runable_list.front());
    if (task_list->runable_list.empty())
        return cpu::current().get_idle_task();
    auto *thd = task_list->runable_list.front();
    if (thd == nullptr)
        KLOG_PANIC("CFS runnable entry has a null thread pointer");
    const auto *schedule_data = thd->schedule_data;
    if (schedule_data == nullptr || reinterpret_cast<u64>(schedule_data) == ~u64{0})
    {
        KLOG_PANIC("CFS runnable entry has invalid scheduler data: thread={} data={} process={} tid={} state={} "
                   "cpuid={} current={}",
                   reinterpret_cast<u64>(thd), reinterpret_cast<u64>(schedule_data),
                   reinterpret_cast<u64>(thd->process), static_cast<u64>(thd->tid), static_cast<u64>(thd->state),
                   static_cast<u64>(thd->cpuid), reinterpret_cast<u64>(current()));
    }
    task_list->runable_list.remove(thd);
    if (!task_list->runable_list.empty() && detail::dispatchable(task_list->runable_list.front()))
    {
        kassert(get_schedule_data(thd)->vtime <= get_schedule_data(task_list->runable_list.front())->vtime,
                "CFS running list check failed!");
    }
    return thd;
}

bool completely_fair_scheduler::schedule()
{
    thread_t *cur = current();
    auto &cpu = cpu::current();
    cpu.edit_metrics().schedule_count.fetch_add(1, std::memory_order_relaxed);
    u64 scheduler_start_ns = timer::get_high_resolution_time_ns();
    bool has_task = false;
    while (cur->attributes & task::thread_attributes::need_schedule)
    {
        uctx::UninterruptibleContext icu;

        auto *task_list = get_cpu_task_list();
        auto *idle = cpu.get_idle_task();
        if (cur->scheduler == this && can_keep_running(cur, idle))
        {
            auto *best = task_list->runable_list.front();
            // If the first entry is stale/undispatchable, use the normal path
            // to discard it before deciding whether the current thread wins.
            // With an empty tree, current is the only runnable task.
            if (best == nullptr ||
                (detail::dispatchable(best) && !key_before(get_schedule_data(best), get_schedule_data(cur))))
            {
                cur->attributes &= ~task::thread_attributes::need_schedule;
                continue;
            }
        }

        cur->scheduler->prepare_switch_out(cur);

        cur->attributes &= ~task::thread_attributes::need_schedule; ///< clean flags

        thread_t *next = pick_available_task();

        if (cur != next)
        {
            cpu.edit_load_data().last_sched_time = timer::get_high_resolution_time();
            cpu.edit_load_data().schedule_times++;
            task::transition_thread_state(next, task::thread_state::running);
            has_task = true;
            record_scheduler_time(scheduler_start_ns);
            task::switch_thread(cur, next);
            scheduler_start_ns = timer::get_high_resolution_time_ns();
        }
        else
        {
            task::transition_thread_state(cur, task::thread_state::running);
        }
    }

    record_scheduler_time(scheduler_start_ns);
    return has_task;
}

void completely_fair_scheduler::schedule_tick()
{
    auto cur = current();
    auto task_list = get_cpu_task_list();
    uctx::UninterruptibleContext icu;

    auto scher_data = get_schedule_data(cur);
    auto &cpu = cpu::current();
    auto ctime = timer::get_high_resolution_time();
    cpu.edit_load_data().running_task_time += ctime - cpu.edit_load_data().last_tick_time;
    cpu.edit_load_data().last_tick_time = ctime;

    scher_data->vtime += scher_data->vtime_delta;

    u64 delta = timer::get_high_resolution_time() - cpu.edit_load_data().last_sched_time;
    if (delta >= sched_min_granularity_us)
    {
        if (!task_list->runable_list.empty())
        {
            uctx::UninterruptibleContext icu;
            auto next = task_list->runable_list.front();

            if (cur == cpu::current().get_idle_task() || get_schedule_data(next)->vtime <= scher_data->vtime)
                cur->attributes |= thread_attributes::need_schedule;
        }
    }
}

u64 completely_fair_scheduler::scheduleable_task_count() { return get_cpu_task_list()->runable_list.size(); }

thread_t *completely_fair_scheduler::get_migratable_task(u32 cpuid)
{
    auto list = get_cpu_task_list();
    if (list->runable_list.empty())
        return nullptr;
    uctx::UninterruptibleContext icu;
    return find_migratable(list->runable_list.root, current(), cpuid);
}

bool completely_fair_scheduler::commit_migrate(thread_t *thd)
{
    auto list = get_cpu_task_list();
    uctx::UninterruptibleContext icu;

    // The embedded scheduler node moves by identity, so migration removes it
    // in O(log n) before the destination changes its ordering key.
    return list->runable_list.remove(thd);
}

completely_fair_scheduler::completely_fair_scheduler()
    : sched_min_granularity_us(2000)
    , sched_wakeup_granularity_us(1)
{
}

} // namespace task::scheduler
