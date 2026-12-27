#include "kernel/ipc/channel.hpp"
#include "kernel/ipc/epoll.hpp"

#include "kernel/arch/klib.hpp"
#include "kernel/cpu.hpp"
#include "kernel/log.hpp"
#include "kernel/mm/memory.hpp"
#include "kernel/mm/new.hpp"
#include "kernel/mutex.hpp"
#include "kernel/task.hpp"
#include "kernel/timer.hpp"
#include "kernel/ucontext.hpp"
#include "kernel/usercopy.hpp"
#include <limits>
#include <utility>

namespace naos::ipc
{
KLOG_MODULE(ipc);
namespace
{
lock::spinlock_t registry_lock;
lock::mutex_t registry_collection_lock;
lock::mutex_t orphan_graph_lock;
channel_state *registry = nullptr;
std::atomic_uint64_t registry_count{0};
std::atomic_bool orphan_collection_pending{true};
std::atomic_bool orphan_collection_wakeup_queued{false};
std::atomic_bool orphan_collection_worker_started{false};
u64 orphan_collection_epoch = 0;
constexpr u64 orphan_collection_retry_initial_us = 100'000;
constexpr u64 orphan_collection_retry_max_us = 1'000'000;
constexpr u64 orphan_collection_batch_states = 32;
constexpr u64 orphan_collection_batch_messages = 16;
std::atomic<u64> orphan_collection_retry_delay{orphan_collection_retry_initial_us};
std::atomic<u64> orphan_collection_start_failures{0};
std::atomic_bool orphan_collection_retry_due{false};
std::atomic_bool orphan_collection_retry_timer_pending{false};
task::wait_queue_t orphan_collection_wait_queue;

void mark_orphan_collection_pending() noexcept
{
    orphan_collection_pending.store(true, std::memory_order_release);
    request_orphaned_channel_collection();
}

class conditional_mutex_guard
{
  public:
    conditional_mutex_guard(lock::mutex_t &mutex, bool acquire)
        : mutex_(acquire ? &mutex : nullptr)
    {
        if (mutex_ != nullptr)
            mutex_->lock();
    }

    conditional_mutex_guard(const conditional_mutex_guard &) = delete;
    conditional_mutex_guard &operator=(const conditional_mutex_guard &) = delete;

    ~conditional_mutex_guard()
    {
        if (mutex_ != nullptr)
            mutex_->unlock();
    }

  private:
    lock::mutex_t *mutex_;
};

std::atomic<naos_ipc_domain_t *> core_domain{nullptr};
core_lock core_domain_lock;

void *core_control_allocate(void *, std::size_t size, std::size_t alignment)
{
    return memory::KernelCommonAllocatorV->allocate(size, alignment);
}

void core_control_deallocate(void *, void *pointer, std::size_t, std::size_t)
{
    if (pointer != nullptr)
        memory::KernelCommonAllocatorV->deallocate(pointer);
}

void *core_payload_allocate(void *, std::size_t size, std::size_t alignment)
{
    return memory::MemoryAllocatorV->allocate(size, alignment);
}

void core_payload_deallocate(void *, void *pointer, std::size_t, std::size_t)
{
    if (pointer != nullptr)
        memory::MemoryAllocatorV->deallocate(pointer);
}

void core_notify(void *context)
{
    auto *state = static_cast<channel_state *>(context);
    if (state != nullptr)
    {
        state->notify_readiness();
        state->notify_waiters();
    }
}

naos_ipc_allocator_t core_control_allocator{nullptr, core_control_allocate, core_control_deallocate};
naos_ipc_allocator_t core_payload_allocator{nullptr, core_payload_allocate, core_payload_deallocate};
naos_ipc_lock_t core_domain_lock_api{&core_domain_lock, core_lock_acquire, core_lock_release};

naos_ipc_domain_t *get_core_domain()
{
    auto *domain = core_domain.load(std::memory_order_acquire);
    if (domain != nullptr)
        return domain;

    naos_ipc_domain_config_t config{};
    config.memory = &core_control_allocator;
    config.synchronization = &core_domain_lock_api;
    config.max_messages = NA_CHANNEL_GLOBAL_MAX_MESSAGES;
    config.max_bytes = NA_CHANNEL_GLOBAL_MAX_BYTES;
    config.max_resources = NA_CHANNEL_GLOBAL_MAX_RESOURCES;
    auto *candidate = naos_ipc_domain_create(&config);
    if (candidate == nullptr)
        return nullptr;
    domain = nullptr;
    if (core_domain.compare_exchange_strong(domain, candidate, std::memory_order_release, std::memory_order_acquire))
        return candidate;
    naos_ipc_domain_destroy(candidate);
    return domain;
}

struct kernel_resource_holder
{
    capability::transferred_resource resource;
};

void release_kernel_resource(void *, void *value) noexcept
{
    auto *holder = static_cast<kernel_resource_holder *>(value);
    memory::Delete<>(memory::KernelCommonAllocatorV, holder);
}

void clear_core_resource(naos_ipc_resource_t &resource)
{
    resource.context = nullptr;
    resource.value = nullptr;
    resource.release = nullptr;
}

bool make_core_resource_batch(capability::transfer_record_list &records,
                              freelibcxx::vector<naos_ipc_resource_t> &resources)
{
    resources.ensure(records.size());
    if (records.size() != 0 && resources.data() == nullptr)
        return false;
    for (u64 i = 0; i < records.size(); i++)
    {
        auto *holder = memory::New<kernel_resource_holder>(memory::KernelCommonAllocatorV);
        if (holder == nullptr)
        {
            for (u64 j = 0; j < resources.size(); j++)
            {
                auto *previous = static_cast<kernel_resource_holder *>(resources[j].value);
                if (previous == nullptr)
                    continue;
                clear_core_resource(resources[j]);
                records[j].resource = std::move(previous->resource);
                memory::Delete<>(memory::KernelCommonAllocatorV, previous);
            }
            return false;
        }
        holder->resource = std::move(records[i].resource);
        resources.push_back(naos_ipc_resource_t{nullptr, holder, release_kernel_resource});
    }
    return true;
}

void restore_core_resource_batch(capability::transfer_record_list &records,
                                 freelibcxx::vector<naos_ipc_resource_t> &resources)
{
    for (u64 i = 0; i < resources.size(); i++)
    {
        auto *holder = static_cast<kernel_resource_holder *>(resources[i].value);
        if (holder == nullptr)
            continue;
        clear_core_resource(resources[i]);
        records[i].resource = std::move(holder->resource);
        memory::Delete<>(memory::KernelCommonAllocatorV, holder);
    }
}

bool register_state(channel_state *state)
{
    {
        uctx::RawSpinLockUninterruptibleContext icu(registry_lock);
        state->set_registry_prev(nullptr);
        state->set_registry_next(registry);
        if (registry != nullptr)
            registry->set_registry_prev(state);
        state->set_registry_linked(true);
        registry = state;
        registry_count.fetch_add(1, std::memory_order_release);
    }
    mark_orphan_collection_pending();
    return true;
}

void unregister_state_locked(channel_state *state)
{
    if (state == nullptr || !state->registry_linked())
        return;
    auto *previous = state->registry_prev();
    auto *next = state->registry_next();
    if ((previous == nullptr && registry != state) || (previous != nullptr && previous->registry_next() != state) ||
        (next != nullptr && next->registry_prev() != state))
        return;
    if (previous != nullptr)
        previous->set_registry_next(next);
    else
        registry = next;
    if (next != nullptr)
        next->set_registry_prev(previous);
    state->set_registry_prev(nullptr);
    state->set_registry_next(nullptr);
    state->set_registry_linked(false);
    registry_count.fetch_sub(1, std::memory_order_release);
}

na_status_t copy_from_user(void *destination, u64 source, u64 size)
{
    return naos::usercopy::copy_from(destination, source, size);
}

na_status_t copy_to_user(u64 destination, const void *source, u64 size)
{
    return naos::usercopy::copy_to(destination, source, size);
}

bool valid_struct_size(u32 actual, u64 expected) { return actual == expected; }

struct reachable_states_context
{
    u64 collection_epoch;
    freelibcxx::vector<channel_state *> *work;
    bool overflow = false;
};

struct queued_reference_count_context
{
    u64 collection_epoch;
    bool overflow = false;
};

void count_queued_resource_target(void *context, u64, void *, void *value) noexcept
{
    auto *counts = static_cast<queued_reference_count_context *>(context);
    auto *holder = static_cast<kernel_resource_holder *>(value);
    if (holder == nullptr || !holder->resource.valid() || !holder->resource.object()->is<raw_channel_endpoint>())
        return;
    auto *endpoint = holder->resource.object()->get<raw_channel_endpoint>();
    if (endpoint == nullptr)
        return;
    auto *target = endpoint->state();
    if (target != nullptr && !target->add_queued_endpoint_reference_for_collection(counts->collection_epoch))
        counts->overflow = true;
}

void count_queued_message_references(void *context, naos_ipc_message_t *message) noexcept
{
    if (message != nullptr)
        naos_ipc_message_visit_resources(message, count_queued_resource_target, context);
}

bool count_queued_endpoint_references_batch(channel_state *source, u8 side, u64 collection_epoch,
                                            naos_ipc_channel_visit_cursor_t &cursor, bool &complete,
                                            bool &restart_required)
{
    queued_reference_count_context context{collection_epoch};
    if (source == nullptr)
    {
        complete = true;
        restart_required = false;
        return true;
    }
    int visit_complete = 0;
    int visit_restart = 0;
    const auto status = naos_ipc_channel_visit_queued_messages_bounded(
        source->core_channel(), side, &cursor, orphan_collection_batch_messages, count_queued_message_references,
        &context, &visit_complete, &visit_restart);
    complete = visit_complete != 0;
    restart_required = visit_restart != 0;
    return status == NAOS_IPC_STATUS_OK && !context.overflow;
}

struct queued_reference_release_context
{
    u64 collection_epoch;
    bool valid = true;
};

void release_queued_resource_target(void *context, u64, void *, void *value) noexcept
{
    auto *release = static_cast<queued_reference_release_context *>(context);
    auto *holder = static_cast<kernel_resource_holder *>(value);
    if (holder == nullptr || !holder->resource.valid() || !holder->resource.object()->is<raw_channel_endpoint>())
        return;
    auto *endpoint = holder->resource.object()->get<raw_channel_endpoint>();
    auto *target = endpoint == nullptr ? nullptr : endpoint->state();
    if (target != nullptr && !target->remove_queued_endpoint_reference_for_collection(release->collection_epoch))
        release->valid = false;
}

void release_queued_message_references(u64 collection_epoch, channel_message *message, bool &valid)
{
    if (collection_epoch == 0 || message == nullptr)
        return;
    queued_reference_release_context context{collection_epoch};
    naos_ipc_message_visit_resources(message->core_message(), release_queued_resource_target, &context);
    valid = valid && context.valid;
}

void collect_resource_target(void *context, u64, void *, void *value) noexcept
{
    auto *targets = static_cast<reachable_states_context *>(context);
    auto *holder = static_cast<kernel_resource_holder *>(value);
    if (holder == nullptr || !holder->resource.valid() || !holder->resource.object()->is<raw_channel_endpoint>())
        return;
    auto *endpoint = holder->resource.object()->get<raw_channel_endpoint>();
    if (endpoint != nullptr)
    {
        auto *target = endpoint->state();
        if (target == nullptr || !target->in_collection_snapshot(targets->collection_epoch) ||
            !target->mark_reachable_for_collection(targets->collection_epoch))
            return;
        if (targets->work->size() >= targets->work->capacity())
        {
            targets->overflow = true;
            return;
        }
        const auto previous_size = targets->work->size();
        targets->work->push_back(target);
        if (targets->work->size() != previous_size + 1)
        {
            targets->overflow = true;
            return;
        }
    }
}

void collect_message_targets(void *context, naos_ipc_message_t *message) noexcept
{
    if (message == nullptr)
        return;
    naos_ipc_message_visit_resources(message, collect_resource_target, context);
}

bool take_kernel_resource(channel_message *message, u64 index, capability::transferred_resource &resource)
{
    naos_ipc_resource_t core_resource{};
    const auto status = naos_ipc_message_take_resource(message->core_message(), index, &core_resource);
    if (status != NA_STATUS_OK || core_resource.value == nullptr)
    {
        naos_ipc_resource_reset(&core_resource);
        return false;
    }
    auto *holder = static_cast<kernel_resource_holder *>(core_resource.value);
    clear_core_resource(core_resource);
    if (holder == nullptr)
        return false;
    resource = std::move(holder->resource);
    memory::Delete<>(memory::KernelCommonAllocatorV, holder);
    return resource.valid();
}
} // namespace

channel_message::channel_message(naos_ipc_channel_t *channel, u64 byte_count, u64 resource_count)
    : message_(channel == nullptr ? nullptr : naos_ipc_message_create(channel, byte_count, resource_count))
{
    if (message_ != nullptr)
        naos_ipc_message_set_user_context(message_, this);
}

channel_message::~channel_message()
{
    if (message_ != nullptr)
        naos_ipc_message_destroy(message_);
}

bool channel_message::valid() const { return message_ != nullptr && naos_ipc_message_valid(message_); }

byte *channel_message::bytes()
{
    return reinterpret_cast<byte *>(message_ == nullptr ? nullptr : naos_ipc_message_bytes(message_));
}

const byte *channel_message::bytes() const
{
    return reinterpret_cast<const byte *>(message_ == nullptr ? nullptr : naos_ipc_message_const_bytes(message_));
}

u64 channel_message::byte_count() const { return message_ == nullptr ? 0 : naos_ipc_message_byte_count(message_); }

u64 channel_message::resource_count() const
{
    return message_ == nullptr ? 0 : naos_ipc_message_resource_count(message_);
}

u64 channel_message::resource_capacity() const
{
    return message_ == nullptr ? 0 : naos_ipc_message_resource_capacity(message_);
}

channel_state::channel_state(u64 max_messages, u64 max_bytes, u64 max_resources
#if defined(NAOS_TEST_RAW_CHANNEL_ORPHANS)
                             ,
                             bool test_orphan_marked
#endif
                             )
    : core_lock_()
    , core_lock_api_{&core_lock_, core_lock_acquire, core_lock_release}
    , core_notifier_api_{this, core_notify}
    , channel_(nullptr)
#if defined(NAOS_TEST_RAW_CHANNEL_ORPHANS)
    , test_orphan_marked_(test_orphan_marked)
#endif
{
    const auto domain = get_core_domain();
    if (domain == nullptr)
        return;
    naos_ipc_channel_config_t config{};
    config.owner_domain = domain;
    config.control_memory = &core_control_allocator;
    config.payload_memory = &core_payload_allocator;
    config.synchronization = &core_lock_api_;
    config.notifier = &core_notifier_api_;
    config.max_messages = max_messages;
    config.max_bytes = max_bytes;
    config.max_resources = max_resources;
    config.clock = nullptr;
    config.handles = nullptr;
    channel_ = naos_ipc_channel_create(&config);
}

channel_state::~channel_state()
{
    if (channel_ == nullptr)
        return;
    discard_orphan_messages();
    naos_ipc_channel_destroy(channel_);
    channel_ = nullptr;
}

bool channel_state::valid() const { return channel_ != nullptr && naos_ipc_channel_valid(channel_); }

na_signal_t channel_state::signals(u8 side) const
{
    return channel_ == nullptr ? 0 : naos_ipc_channel_signals(channel_, side);
}

u64 channel_state::queued_messages(u8 side) const
{
    return channel_ == nullptr ? 0 : naos_ipc_channel_queued_messages(channel_, side);
}

u64 channel_state::max_messages() const { return channel_ == nullptr ? 0 : naos_ipc_channel_max_messages(channel_); }

u64 channel_state::endpoint_object_count() const
{
    if (channel_ == nullptr)
        return 0;
    uctx::RawSpinLockUninterruptibleContext guard(const_cast<lock::spinlock_t &>(lifecycle_lock_));
    return endpoint_objects_;
}

na_status_t channel_state::enqueue(u8 sender, channel_message *message, capability::transfer_record_list &records,
                                   task::resource_table_t &resources)
{
    if (!valid() || message == nullptr || records.size() > message->resource_capacity())
        return NA_STATUS_INVALID_ARGUMENT;
    freelibcxx::vector<naos_ipc_resource_t> core_resources(memory::KernelCommonAllocatorV);
    if (!make_core_resource_batch(records, core_resources))
        return NA_STATUS_RESOURCE_EXHAUSTED;
    const u64 bytes_copied = message->byte_count();
    conditional_mutex_guard graph_guard(orphan_graph_lock, records.size() != 0);
    const auto result = static_cast<na_status_t>(naos_ipc_channel_enqueue(
        channel_, sender, message->core_message(), core_resources.data(), core_resources.size(), 0));
    if (result == NA_STATUS_OK)
    {
        resources.commit_native_batch(records);
        metric_sends_.fetch_add(1, std::memory_order_relaxed);
        metric_bytes_copied_.fetch_add(bytes_copied, std::memory_order_relaxed);
        if (cpu::current_is_initialized())
        {
            auto &metrics = cpu::current().edit_metrics();
            metrics.ipc_sends.fetch_add(1, std::memory_order_relaxed);
            metrics.ipc_bytes_copied.fetch_add(bytes_copied, std::memory_order_relaxed);
        }
        if (records.size() != 0)
            mark_orphan_collection_pending();
    }
    else
    {
        restore_core_resource_batch(records, core_resources);
        const auto restore_status = resources.restore_native_batch(records);
        if (restore_status != NA_STATUS_OK)
            return restore_status;
    }
    return result;
}

na_status_t channel_state::enqueue_kernel(u8 sender, channel_message *message,
                                          capability::transfer_record_list &records, u64 max_queue_messages)
{
    if (!valid() || message == nullptr || records.size() > message->resource_capacity())
        return NA_STATUS_INVALID_ARGUMENT;
    freelibcxx::vector<naos_ipc_resource_t> core_resources(memory::KernelCommonAllocatorV);
    if (!make_core_resource_batch(records, core_resources))
        return NA_STATUS_RESOURCE_EXHAUSTED;
    const u64 bytes_copied = message->byte_count();
    const u64 transferred_capabilities = records.size();
    conditional_mutex_guard graph_guard(orphan_graph_lock, records.size() != 0);
    const auto result = static_cast<na_status_t>(naos_ipc_channel_enqueue(
        channel_, sender, message->core_message(), core_resources.data(), core_resources.size(), max_queue_messages));
    if (result != NA_STATUS_OK)
        restore_core_resource_batch(records, core_resources);
    else
    {
        metric_sends_.fetch_add(1, std::memory_order_relaxed);
        metric_bytes_copied_.fetch_add(bytes_copied, std::memory_order_relaxed);
        metric_capabilities_transferred_.fetch_add(transferred_capabilities, std::memory_order_relaxed);
        if (cpu::current_is_initialized())
        {
            auto &metrics = cpu::current().edit_metrics();
            metrics.ipc_sends.fetch_add(1, std::memory_order_relaxed);
            metrics.ipc_bytes_copied.fetch_add(bytes_copied, std::memory_order_relaxed);
            metrics.ipc_capabilities_transferred.fetch_add(transferred_capabilities, std::memory_order_relaxed);
        }
        if (records.size() != 0)
            mark_orphan_collection_pending();
    }
    return result;
}

na_status_t channel_state::claim_receive(u8 side, channel_message *&message)
{
    message = nullptr;
    if (!valid() || side > 1)
        return NA_STATUS_INVALID_ARGUMENT;
    naos_ipc_message_t *core_message = nullptr;
    const auto status = static_cast<na_status_t>(naos_ipc_channel_claim_receive(channel_, side, &core_message));
    if (status == NA_STATUS_OK)
    {
        message = static_cast<channel_message *>(naos_ipc_message_user_context(core_message));
    }
    return status;
}

bool channel_state::cancel_receive(u8 side, channel_message *message)
{
    if (!valid() || side > 1 || message == nullptr)
        return false;
    return naos_ipc_channel_cancel_receive(channel_, side, message->core_message()) != 0;
}

bool channel_state::commit_receive(u8 side, channel_message *message)
{
    if (!valid() || side > 1 || message == nullptr)
        return false;
    return naos_ipc_channel_commit_receive(channel_, side, message->core_message()) != 0;
}

void channel_state::note_bytes_copied(u64 byte_count)
{
    metric_bytes_copied_.fetch_add(byte_count, std::memory_order_relaxed);
    if (cpu::current_is_initialized())
        cpu::current().edit_metrics().ipc_bytes_copied.fetch_add(byte_count, std::memory_order_relaxed);
}

void channel_state::record_receive(u64 transferred_capabilities)
{
    metric_receives_.fetch_add(1, std::memory_order_relaxed);
    metric_capabilities_transferred_.fetch_add(transferred_capabilities, std::memory_order_relaxed);
    if (cpu::current_is_initialized())
    {
        auto &metrics = cpu::current().edit_metrics();
        metrics.ipc_receives.fetch_add(1, std::memory_order_relaxed);
        metrics.ipc_capabilities_transferred.fetch_add(transferred_capabilities, std::memory_order_relaxed);
    }
}

bool channel_state::discard(u8 side, channel_message *&message)
{
    message = nullptr;
    if (!valid() || side > 1)
        return false;
    naos_ipc_message_t *core_message = nullptr;
    if (naos_ipc_channel_discard(channel_, side, &core_message) == 0)
        return false;
    message = static_cast<channel_message *>(naos_ipc_message_user_context(core_message));
    return message != nullptr;
}

void channel_state::snapshot_metrics(na_ipc_endpoint_metrics_t &result, u8 side, u64 endpoint_id, u64 scope) const
{
    result = {};
    result.struct_size = sizeof(result);
    result.version = NA_IPC_ENDPOINT_METRICS_API_VERSION;
    result.endpoint_id = endpoint_id;
    result.sample_time_ns = timer::get_high_resolution_time_ns();
    result.protocol_scope = scope;
    result.endpoint_role = side;
    result.sends = metric_sends_.load(std::memory_order_relaxed);
    result.receives = metric_receives_.load(std::memory_order_relaxed);
    result.bytes_copied = metric_bytes_copied_.load(std::memory_order_relaxed);
    result.capabilities_transferred = metric_capabilities_transferred_.load(std::memory_order_relaxed);
    result.validity = NA_IPC_ENDPOINT_METRICS_VALID_COUNTERS | NA_IPC_ENDPOINT_METRICS_VALID_BYTES_COPIED |
                      NA_IPC_ENDPOINT_METRICS_VALID_CAPABILITIES_TRANSFERRED;
}

void channel_state::endpoint_object_created(raw_channel_endpoint *endpoint)
{
    if (channel_ == nullptr)
        return;
    for (;;)
    {
        bool created = false;
        {
            uctx::RawSpinLockUninterruptibleContext guard(lifecycle_lock_);
            if (!collection_reaping_)
            {
                endpoint_objects_++;
                if (endpoint != nullptr && endpoint->side() <= 1)
                {
                    endpoints_[endpoint->side()] = endpoint;
                    provisional_roots_[endpoint->side()]++;
                }
                created = true;
            }
        }
        if (created)
            break;
        wait_for_collection_reap();
    }
    mark_orphan_collection_pending();
}

void channel_state::endpoint_object_destroyed(raw_channel_endpoint *endpoint)
{
    if (channel_ == nullptr)
        return;
    bool last_endpoint_object = false;
    bool provisional_root_removed = false;
    {
        uctx::RawSpinLockUninterruptibleContext guard(lifecycle_lock_);
        if (endpoint_objects_ != 0)
            endpoint_objects_--;
        last_endpoint_object = endpoint_objects_ == 0;
        if (endpoint != nullptr && endpoint->side() <= 1 && endpoints_[endpoint->side()] == endpoint)
            endpoints_[endpoint->side()] = nullptr;
        if (endpoint != nullptr && endpoint->side() <= 1 && endpoint->provisional_root_)
        {
            auto &provisional = provisional_roots_[endpoint->side()];
            if (provisional != 0)
            {
                provisional--;
                provisional_root_removed = true;
            }
            endpoint->provisional_root_ = false;
        }
    }
    if (last_endpoint_object || provisional_root_removed)
        mark_orphan_collection_pending();
}

void channel_state::notify_readiness()
{
    // The lifecycle lock is also the endpoint lifetime pin.  Do not copy raw
    // pointers out of it: endpoint destruction clears the slot and may free
    // the object on another CPU immediately after the lock is released.
    uctx::RawSpinLockUninterruptibleContext guard(lifecycle_lock_);
    for (auto *endpoint : endpoints_)
        if (endpoint != nullptr)
            endpoint->notify_readiness();
}

void channel_state::notify_waiters() { wait_queue_.do_wake_up(); }

void channel_state::kernel_owner_acquired(u8 side)
{
    if (side > 1)
        return;
    for (;;)
    {
        bool acquired = false;
        {
            uctx::RawSpinLockUninterruptibleContext guard(lifecycle_lock_);
            if (!collection_reaping_)
            {
                naos_ipc_channel_side_reference_acquired(channel_, side);
                auto *endpoint = endpoints_[side];
                if (endpoint != nullptr && endpoint->provisional_root_)
                {
                    if (provisional_roots_[side] != 0)
                        provisional_roots_[side]--;
                    endpoint->provisional_root_ = false;
                }
                kernel_roots_[side]++;
                acquired = true;
            }
        }
        if (acquired)
            break;
        wait_for_collection_reap();
    }
    mark_orphan_collection_pending();
}

void channel_state::kernel_owner_released(u8 side)
{
    if (side > 1)
        return;
    naos_ipc_channel_side_reference_released(channel_, side);
    dispatch_peer_closed(side);
    {
        uctx::RawSpinLockUninterruptibleContext guard(lifecycle_lock_);
        if (kernel_roots_[side] != 0)
            kernel_roots_[side]--;
    }
    mark_orphan_collection_pending();
}

bool channel_state::register_peer_closed_callback(u8 watched_side, void *context, u64 token,
                                                  peer_closed_callback callback)
{
    if (watched_side > 1 || context == nullptr || callback == nullptr || channel_ == nullptr)
        return false;
    {
        uctx::RawSpinLockUninterruptibleContext guard(lifecycle_lock_);
        auto &registration = peer_closed_[watched_side];
        if (registration.active || registration.in_flight.load(std::memory_order_acquire) != 0)
            return false;
        registration.context = context;
        registration.token = token;
        registration.callback = callback;
        registration.dispatched = false;
        registration.active = true;
    }
    dispatch_peer_closed(watched_side);
    return true;
}

void channel_state::unregister_peer_closed_callback(u8 watched_side, void *context, u64 token)
{
    if (watched_side > 1)
        return;
    auto &registration = peer_closed_[watched_side];
    {
        uctx::RawSpinLockUninterruptibleContext guard(lifecycle_lock_);
        if (registration.active && registration.context == context && registration.token == token)
        {
            registration.active = false;
            registration.context = nullptr;
            registration.token = 0;
            registration.callback = nullptr;
        }
    }
    while (registration.in_flight.load(std::memory_order_acquire) != 0)
        cpu_pause();
}

void channel_state::dispatch_peer_closed(u8 watched_side)
{
    if (watched_side > 1 || channel_ == nullptr ||
        (naos_ipc_channel_signals(channel_, static_cast<u8>(1 - watched_side)) & NA_SIGNAL_PEER_CLOSED) == 0)
        return;

    void *context = nullptr;
    u64 token = 0;
    peer_closed_callback callback = nullptr;
    {
        uctx::RawSpinLockUninterruptibleContext guard(lifecycle_lock_);
        auto &registration = peer_closed_[watched_side];
        if (!registration.active || registration.dispatched || registration.callback == nullptr)
            return;
        registration.dispatched = true;
        registration.in_flight.fetch_add(1, std::memory_order_acq_rel);
        context = registration.context;
        token = registration.token;
        callback = registration.callback;
    }
    callback(context, token);
    peer_closed_[watched_side].in_flight.fetch_sub(1, std::memory_order_acq_rel);
}

void channel_state::capability_acquired(raw_channel_endpoint *endpoint, capability::location where)
{
    if (endpoint == nullptr || endpoint->side() > 1)
        return;
    const auto side = endpoint->side();
    for (;;)
    {
        bool acquired = false;
        {
            uctx::RawSpinLockUninterruptibleContext guard(lifecycle_lock_);
            if (!collection_reaping_)
            {
                naos_ipc_channel_side_reference_acquired(channel_, side);
                if (endpoint->provisional_root_)
                {
                    if (provisional_roots_[side] != 0)
                        provisional_roots_[side]--;
                    endpoint->provisional_root_ = false;
                }
                switch (where)
                {
                    case capability::location::table_root:
                        roots_[side]++;
                        break;
                    case capability::location::in_transit:
                        transit_roots_[side]++;
                        break;
                }
                acquired = true;
            }
        }
        if (acquired)
            break;
        wait_for_collection_reap();
    }
    mark_orphan_collection_pending();
}

void channel_state::capability_released(u8 side, capability::location where)
{
    if (side > 1)
        return;
    naos_ipc_channel_side_reference_released(channel_, side);
    dispatch_peer_closed(side);
    {
        uctx::RawSpinLockUninterruptibleContext guard(lifecycle_lock_);
        u64 *count = nullptr;
        switch (where)
        {
            case capability::location::table_root:
                count = &roots_[side];
                break;
            case capability::location::in_transit:
                count = &transit_roots_[side];
                break;
        }
        if (count != nullptr && *count != 0)
            (*count)--;
    }
    mark_orphan_collection_pending();
}

void channel_state::begin_operation()
{
    if (channel_ == nullptr)
    {
        KLOG_WARN("channel operation on invalid state {}", log::hex(reinterpret_cast<u64>(this)));
        return;
    }
    for (;;)
    {
        if (try_begin_operation())
            return;
        wait_for_collection_reap();
    }
}

bool channel_state::try_begin_operation()
{
    if (channel_ == nullptr)
        return false;
    uctx::RawSpinLockUninterruptibleContext guard(lifecycle_lock_);
    if (collection_reaping_)
        return false;
    naos_ipc_channel_begin_operation(channel_);
    return true;
}

void channel_state::wait_for_collection_reap()
{
    const auto gate_open = [this] {
        uctx::RawSpinLockUninterruptibleContext guard(const_cast<lock::spinlock_t &>(lifecycle_lock_));
        return !collection_reaping_;
    };
    while (!gate_open())
    {
        const auto result = collection_gate_wait_queue_.do_wait_result(gate_open, nullptr, nullptr, nullptr, false,
                                                                       nullptr, task::block_reason::mutex);
        if (result == task::wait_result::process_exit)
            task::thread_yield();
    }
}

void channel_state::end_operation()
{
    if (channel_ == nullptr)
        return;
    bool retry_collection = false;
    {
        uctx::RawSpinLockUninterruptibleContext guard(lifecycle_lock_);
        naos_ipc_channel_end_operation(channel_);
        if (collection_retry_on_idle_ && naos_ipc_channel_can_reap(channel_))
        {
            collection_retry_on_idle_ = false;
            retry_collection = true;
        }
    }
    if (retry_collection)
        mark_orphan_collection_pending();
}

bool channel_state::rooted_for_collection_locked(u64 queued_endpoint_references) const
{
    if (channel_ == nullptr)
        return false;
    // Transferred-resource hooks count every in-transit endpoint. Subtract the
    // references currently owned by queued messages so they act as graph edges,
    // while any unqueued transit resource remains an external root. A mismatch
    // is treated as a root to fail conservatively during concurrent mutation.
    u64 transit_references = transit_roots_[0] + transit_roots_[1];
    u64 external_references =
        roots_[0] + roots_[1] + kernel_roots_[0] + kernel_roots_[1] + provisional_roots_[0] + provisional_roots_[1];
    if (external_references != 0 || transit_references != queued_endpoint_references)
        return true;
    return false;
}

bool channel_state::has_root(u64 queued_endpoint_references) const
{
    if (channel_ == nullptr)
        return false;
    uctx::RawSpinLockUninterruptibleContext guard(const_cast<lock::spinlock_t &>(lifecycle_lock_));
    return rooted_for_collection_locked(queued_endpoint_references);
}

bool channel_state::can_reap_operations() const { return channel_ != nullptr && naos_ipc_channel_can_reap(channel_); }

bool channel_state::rooted_or_active_for_collection(u64 queued_endpoint_references)
{
    if (channel_ == nullptr)
        return false;
    uctx::RawSpinLockUninterruptibleContext guard(lifecycle_lock_);
    if (rooted_for_collection_locked(queued_endpoint_references))
        return true;
    if (!naos_ipc_channel_can_reap(channel_))
    {
        collection_retry_on_idle_ = true;
        return true;
    }
    return false;
}

bool channel_state::try_begin_collection_reap(u64 queued_endpoint_references)
{
    if (channel_ == nullptr)
        return false;
    uctx::RawSpinLockUninterruptibleContext guard(lifecycle_lock_);
    if (collection_reaping_ || rooted_for_collection_locked(queued_endpoint_references))
        return false;
    if (!naos_ipc_channel_can_reap(channel_))
    {
        collection_retry_on_idle_ = true;
        return false;
    }
    collection_reaping_ = true;
    return true;
}

void channel_state::end_collection_reap()
{
    bool wake = false;
    {
        uctx::RawSpinLockUninterruptibleContext guard(lifecycle_lock_);
        if (collection_reaping_)
        {
            collection_reaping_ = false;
            wake = true;
        }
    }
    if (wake)
        collection_gate_wait_queue_.do_wake_up();
}

bool channel_state::collect_reachable_states(u64 collection_epoch, freelibcxx::vector<channel_state *> &work, u8 side,
                                             naos_ipc_channel_visit_cursor_t &cursor, bool &complete,
                                             bool &restart_required) const
{
    reachable_states_context context{collection_epoch, &work};
    int visit_complete = 0;
    int visit_restart = 0;
    const auto status = naos_ipc_channel_visit_queued_messages_bounded(
        channel_, side, &cursor, orphan_collection_batch_messages, collect_message_targets, &context, &visit_complete,
        &visit_restart);
    complete = visit_complete != 0;
    restart_required = visit_restart != 0;
    return status == NAOS_IPC_STATUS_OK && !context.overflow;
}

bool channel_state::discard_orphan_messages(u64 collection_epoch)
{
    bool complete = false;
    return discard_orphan_messages(collection_epoch, ~u64(0), complete) && complete;
}

bool channel_state::discard_orphan_messages(u64 collection_epoch, u64 message_budget, bool &complete)
{
    complete = false;
    bool references_valid = true;
    u64 discarded = 0;
    for (u8 side = 0; side < 2; side++)
    {
        while (discarded < message_budget)
        {
            channel_message *message = nullptr;
            if (!discard(side, message))
                break;
            release_queued_message_references(collection_epoch, message, references_valid);
            memory::Delete<>(memory::KernelCommonAllocatorV, message);
            discarded++;
        }
    }
    complete = queued_messages(0) == 0 && queued_messages(1) == 0;
    return references_valid;
}

u8 channel_state::side_for(const raw_channel_endpoint *endpoint) const
{
    return endpoint == nullptr ? 0 : endpoint->side();
}

raw_channel_endpoint::raw_channel_endpoint(channel_state *state, u8 side)
    : kobject(type_e::raw_channel_end)
    , state_(state)
    , side_(side)
{
    if (state_ != nullptr)
        state_->endpoint_object_created(this);
}

raw_channel_endpoint::~raw_channel_endpoint()
{
    if (state_ != nullptr)
        state_->endpoint_object_destroyed(this);
}

void raw_channel_endpoint::on_capability_acquire(capability::location where)
{
    if (state_ != nullptr)
        state_->capability_acquired(this, where);
}

void raw_channel_endpoint::on_capability_release(capability::location where)
{
    if (state_ != nullptr)
        state_->capability_released(side_, where);
}

void raw_channel_endpoint::on_capability_handoff(capability::location from, capability::location to)
{
    (void)to;
    if (state_ != nullptr)
        state_->capability_released(side_, from);
}

na_signal_t raw_channel_endpoint::capability_signals() const { return state_ == nullptr ? 0 : state_->signals(side_); }

void raw_channel_endpoint::begin_operation()
{
    if (state_ != nullptr && state_->valid())
        state_->begin_operation();
    else
        KLOG_WARN("channel endpoint operation on invalid state {}", log::hex(reinterpret_cast<u64>(state_)));
}

void raw_channel_endpoint::end_operation()
{
    if (state_ != nullptr && state_->valid())
        state_->end_operation();
}

namespace
{
na_status_t create_raw_channel_with_options(khandle &left, khandle &right, na_channel_options_t values)
{
    if (values.max_messages > NA_CHANNEL_MAX_MESSAGES || values.max_bytes > NA_CHANNEL_MAX_MESSAGE_BYTES * 16 ||
        values.max_resources > NA_CHANNEL_DEFAULT_MAX_RESOURCES)
        return NA_STATUS_INVALID_ARGUMENT;

    auto *state = memory::New<channel_state>(memory::KernelCommonAllocatorV, values.max_messages, values.max_bytes,
                                             values.max_resources
#if defined(NAOS_TEST_RAW_CHANNEL_ORPHANS)
                                             ,
                                             (values.flags & NA_CHANNEL_FLAG_TEST_ORPHAN_MARKER) != 0
#endif
    );
    if (state == nullptr)
        return NA_STATUS_RESOURCE_EXHAUSTED;
    if (!state->valid())
    {
        memory::Delete<>(memory::KernelCommonAllocatorV, state);
        return NA_STATUS_RESOURCE_EXHAUSTED;
    }
    auto left_endpoint = handle_t<raw_channel_endpoint>::make(state, 0);
    auto right_endpoint = handle_t<raw_channel_endpoint>::make(state, 1);
    if (!left_endpoint || !right_endpoint)
    {
        left_endpoint.reset();
        right_endpoint.reset();
        memory::Delete<>(memory::KernelCommonAllocatorV, state);
        return NA_STATUS_RESOURCE_EXHAUSTED;
    }
    if (!register_state(state))
    {
        left_endpoint.reset();
        right_endpoint.reset();
        memory::Delete<>(memory::KernelCommonAllocatorV, state);
        return NA_STATUS_RESOURCE_EXHAUSTED;
    }
    left = left_endpoint;
    right = right_endpoint;
    return NA_STATUS_OK;
}
} // namespace

na_status_t create_raw_channel(khandle &left, khandle &right, const na_channel_options_t *options)
{
    na_channel_options_t values{};
    values.struct_size = sizeof(values);
    values.max_messages = NA_CHANNEL_DEFAULT_MAX_MESSAGES;
    values.max_bytes = NA_CHANNEL_DEFAULT_MAX_BYTES;
    values.max_resources = NA_CHANNEL_DEFAULT_MAX_RESOURCES;
    if (options != nullptr)
    {
        const auto status = naos::usercopy::copy_versioned(values, options);
        if (status != NA_STATUS_OK)
            return status;
        if (!valid_struct_size(values.struct_size, sizeof(values)) || values.reserved0 != 0 ||
#if defined(NAOS_TEST_RAW_CHANNEL_ORPHANS)
            (values.flags & ~NA_CHANNEL_FLAG_TEST_ORPHAN_MARKER) != 0
#else
            values.flags != 0
#endif
        )
            return NA_STATUS_INVALID_ARGUMENT;
    }
    if (values.max_messages == 0)
        values.max_messages = NA_CHANNEL_DEFAULT_MAX_MESSAGES;
    if (values.max_bytes == 0)
        values.max_bytes = NA_CHANNEL_DEFAULT_MAX_BYTES;
    if (values.max_resources == 0)
        values.max_resources = NA_CHANNEL_DEFAULT_MAX_RESOURCES;
    return create_raw_channel_with_options(left, right, values);
}

na_status_t create_raw_channel_kernel(khandle &left, khandle &right, const na_channel_options_t *options)
{
    na_channel_options_t values{};
    values.struct_size = sizeof(values);
    values.max_messages = NA_CHANNEL_DEFAULT_MAX_MESSAGES;
    values.max_bytes = NA_CHANNEL_DEFAULT_MAX_BYTES;
    values.max_resources = NA_CHANNEL_DEFAULT_MAX_RESOURCES;
    if (options != nullptr)
    {
        values = *options;
        if (!valid_struct_size(values.struct_size, sizeof(values)) || values.flags != 0 || values.reserved0 != 0)
            return NA_STATUS_INVALID_ARGUMENT;
    }
    if (values.max_messages == 0)
        values.max_messages = NA_CHANNEL_DEFAULT_MAX_MESSAGES;
    if (values.max_bytes == 0)
        values.max_bytes = NA_CHANNEL_DEFAULT_MAX_BYTES;
    if (values.max_resources == 0)
        values.max_resources = NA_CHANNEL_DEFAULT_MAX_RESOURCES;
    return create_raw_channel_with_options(left, right, values);
}

namespace
{
struct raw_channel_operation_admission
{
    channel_state *state = nullptr;
    na_meta_rights_t required_rights = 0;
    na_status_t status = NA_STATUS_OK;
};

bool try_admit_raw_channel_operation(void *opaque, const capability::entry &entry)
{
    auto *admission = static_cast<raw_channel_operation_admission *>(opaque);
    if (admission == nullptr)
        return true;
    if ((entry.meta.meta_rights & admission->required_rights) != admission->required_rights)
    {
        admission->status = NA_STATUS_ACCESS_DENIED;
        return true;
    }
    if (entry.meta.binding != NA_BINDING_RAW_CHANNEL_END || !entry.object)
    {
        admission->status = NA_STATUS_WRONG_BINDING;
        return true;
    }
    auto *endpoint = entry.object->get<raw_channel_endpoint>();
    if (endpoint == nullptr || endpoint->state() == nullptr)
    {
        admission->status = NA_STATUS_WRONG_BINDING;
        return true;
    }
    admission->state = endpoint->state();
    if (!admission->state->valid())
    {
        admission->status = NA_STATUS_WRONG_BINDING;
        return true;
    }
    if (!admission->state->try_begin_operation())
        return false;
    return true;
}

na_status_t lookup_raw_channel_for_operation(task::resource_table_t &resources, na_handle_t handle,
                                             na_meta_rights_t required_rights, capability::entry &entry,
                                             raw_channel_endpoint *&endpoint)
{
    for (;;)
    {
        raw_channel_operation_admission admission{};
        admission.required_rights = required_rights;
        const auto lookup =
            resources.lookup_native_with_admission(handle, entry, try_admit_raw_channel_operation, &admission);
        if (lookup == task::resource_table_t::native_lookup_result::not_found)
            return NA_STATUS_INVALID_HANDLE;
        if (lookup == task::resource_table_t::native_lookup_result::retry)
        {
            admission.state->wait_for_collection_reap();
            entry.object.reset();
            continue;
        }
        if (lookup != task::resource_table_t::native_lookup_result::ready)
            return NA_STATUS_INVALID_HANDLE;
        if (admission.status != NA_STATUS_OK)
            return admission.status;
        endpoint = entry.object ? entry.object->get<raw_channel_endpoint>() : nullptr;
        return endpoint == nullptr ? NA_STATUS_WRONG_BINDING : NA_STATUS_OK;
    }
}
} // namespace

na_status_t send_raw_channel(task::resource_table_t &resources, na_handle_t endpoint,
                             const na_channel_send_frame_t *frame)
{
    capability::entry target;
    raw_channel_endpoint *channel = nullptr;
    const auto lookup_status = lookup_raw_channel_for_operation(resources, endpoint, 0, target, channel);
    if (lookup_status != NA_STATUS_OK)
        return lookup_status;
    auto finish = [&](na_status_t status) {
        channel->end_operation();
        return status;
    };

    na_channel_send_frame_t values{};
    auto status = naos::usercopy::copy_versioned(values, frame);
    if (status != NA_STATUS_OK)
        return finish(status);
    if (!valid_struct_size(values.struct_size, sizeof(values)) || values.flags != 0 || values.reserved0 != 0 ||
        values.reserved1 != 0)
        return finish(NA_STATUS_INVALID_ARGUMENT);
    if (values.byte_count > NA_CHANNEL_MAX_MESSAGE_BYTES || values.resource_count > NA_CHANNEL_MAX_RESOURCES)
        return finish(NA_STATUS_INVALID_MESSAGE);
    if (values.byte_count != 0 && values.bytes == 0)
        return finish(NA_STATUS_FAULT);
    if (values.resource_count != 0 && values.resources == 0)
        return finish(NA_STATUS_FAULT);
    if (!naos::usercopy::valid_range(values.bytes, values.byte_count) ||
        !naos::usercopy::valid_range(values.resources, values.resource_count * sizeof(na_resource_disposition_t)))
        return finish(NA_STATUS_FAULT);
    if (naos::usercopy::ranges_overlap(reinterpret_cast<u64>(frame), sizeof(*frame), values.bytes, values.byte_count) ||
        naos::usercopy::ranges_overlap(reinterpret_cast<u64>(frame), sizeof(*frame), values.resources,
                                       values.resource_count * sizeof(na_resource_disposition_t)) ||
        naos::usercopy::ranges_overlap(values.bytes, values.byte_count, values.resources,
                                       values.resource_count * sizeof(na_resource_disposition_t)))
        return finish(NA_STATUS_INVALID_ARGUMENT);

    auto *message = memory::New<channel_message>(memory::KernelCommonAllocatorV, channel->state()->core_channel(),
                                                 values.byte_count, values.resource_count);
    if (message == nullptr || !message->valid())
    {
        if (message != nullptr)
            memory::Delete<>(memory::KernelCommonAllocatorV, message);
        return finish(NA_STATUS_RESOURCE_EXHAUSTED);
    }
    status = copy_from_user(message->bytes(), values.bytes, values.byte_count);
    if (status != NA_STATUS_OK)
    {
        memory::Delete<>(memory::KernelCommonAllocatorV, message);
        return finish(status);
    }

    freelibcxx::vector<na_resource_disposition_t> dispositions(memory::KernelCommonAllocatorV);
    dispositions.ensure(values.resource_count);
    if (values.resource_count != 0 && dispositions.data() == nullptr)
    {
        memory::Delete<>(memory::KernelCommonAllocatorV, message);
        return finish(NA_STATUS_RESOURCE_EXHAUSTED);
    }
    for (u64 i = 0; i < values.resource_count; i++)
    {
        na_resource_disposition_t disposition{};
        status = copy_from_user(&disposition, values.resources + i * sizeof(na_resource_disposition_t),
                                sizeof(na_resource_disposition_t));
        if (status != NA_STATUS_OK)
        {
            memory::Delete<>(memory::KernelCommonAllocatorV, message);
            return finish(status);
        }
        dispositions.push_back(disposition);
    }

    capability::transfer_record_list records(memory::KernelCommonAllocatorV);
    status = resources.take_native_batch(dispositions.data(), dispositions.size(), endpoint, records);
    if (status != NA_STATUS_OK)
    {
        memory::Delete<>(memory::KernelCommonAllocatorV, message);
        return finish(status);
    }
    status = channel->state()->enqueue(channel->side(), message, records, resources);
    if (status != NA_STATUS_OK)
        memory::Delete<>(memory::KernelCommonAllocatorV, message);
    return finish(status);
}

na_status_t send_raw_channel_kernel(task::resource_table_t &resources, na_handle_t endpoint, const byte *bytes,
                                    u64 byte_count)
{
    capability::entry target;
    raw_channel_endpoint *channel = nullptr;
    const auto lookup_status = lookup_raw_channel_for_operation(resources, endpoint, 0, target, channel);
    if (lookup_status != NA_STATUS_OK)
        return lookup_status;
    auto finish = [&](na_status_t status) {
        channel->end_operation();
        return status;
    };
    if (byte_count > NA_CHANNEL_MAX_MESSAGE_BYTES || (byte_count != 0 && bytes == nullptr))
        return finish(NA_STATUS_INVALID_MESSAGE);

    auto *message =
        memory::New<channel_message>(memory::KernelCommonAllocatorV, channel->state()->core_channel(), byte_count, 0);
    if (message == nullptr || !message->valid())
    {
        if (message != nullptr)
            memory::Delete<>(memory::KernelCommonAllocatorV, message);
        return finish(NA_STATUS_RESOURCE_EXHAUSTED);
    }
    if (byte_count != 0)
        memcpy(message->bytes(), bytes, byte_count);

    capability::transfer_record_list records(memory::KernelCommonAllocatorV);
    const auto status = channel->state()->enqueue(channel->side(), message, records, resources);
    if (status != NA_STATUS_OK)
        memory::Delete<>(memory::KernelCommonAllocatorV, message);
    return finish(status);
}

na_status_t send_raw_channel_kernel(const khandle &endpoint, const byte *bytes, u64 byte_count)
{
    if (!endpoint)
        return NA_STATUS_INVALID_HANDLE;
    auto *channel = endpoint.as<raw_channel_endpoint>().operator&();
    if (channel == nullptr)
        return NA_STATUS_WRONG_BINDING;
    channel->begin_operation();
    auto finish = [&](na_status_t status) {
        channel->end_operation();
        return status;
    };
    if (byte_count > NA_CHANNEL_MAX_MESSAGE_BYTES || (byte_count != 0 && bytes == nullptr))
        return finish(NA_STATUS_INVALID_MESSAGE);

    auto *message =
        memory::New<channel_message>(memory::KernelCommonAllocatorV, channel->state()->core_channel(), byte_count, 0);
    if (message == nullptr || !message->valid())
    {
        if (message != nullptr)
            memory::Delete<>(memory::KernelCommonAllocatorV, message);
        return finish(NA_STATUS_RESOURCE_EXHAUSTED);
    }
    if (byte_count != 0)
        memcpy(message->bytes(), bytes, byte_count);

    capability::transfer_record_list records(memory::KernelCommonAllocatorV);
    const auto status = channel->state()->enqueue_kernel(channel->side(), message, records);
    if (status != NA_STATUS_OK)
        memory::Delete<>(memory::KernelCommonAllocatorV, message);
    return finish(status);
}

na_status_t receive_raw_channel(task::resource_table_t &resources, na_handle_t endpoint,
                                na_channel_receive_frame_t *frame)
{
    capability::entry target;
    raw_channel_endpoint *channel = nullptr;
    const auto lookup_status = lookup_raw_channel_for_operation(resources, endpoint, 0, target, channel);
    if (lookup_status != NA_STATUS_OK)
        return lookup_status;
    auto finish = [&](na_status_t status) {
        channel->end_operation();
        return status;
    };

    na_channel_receive_frame_t values{};
    auto status = naos::usercopy::copy_versioned(values, frame);
    if (status != NA_STATUS_OK)
        return finish(status);
    if (!valid_struct_size(values.struct_size, sizeof(values)) || values.flags != 0 || values.method_id != 0 ||
        values.responder != NA_HANDLE_INVALID || values.caller_pid != 0 || values.caller_euid != 0 ||
        values.caller_egid != 0 || values.caller_ruid != 0 || values.caller_rgid != 0 ||
        values.caller_cred_generation != 0)
        return finish(NA_STATUS_INVALID_ARGUMENT);
    if (values.byte_capacity > NA_CHANNEL_MAX_MESSAGE_BYTES || values.resource_capacity > NA_CHANNEL_MAX_RESOURCES)
        return finish(NA_STATUS_INVALID_ARGUMENT);

    channel_message *message = nullptr;
    status = channel->state()->claim_receive(channel->side(), message);
    if (status != NA_STATUS_OK)
        return finish(status);
    auto cancel = [&] { channel->state()->cancel_receive(channel->side(), message); };

    values.method_id = 0;
    values.responder = NA_HANDLE_INVALID;
    values.actual_bytes = 0;
    values.actual_resources = 0;
    values.required_bytes = message->byte_count();
    values.required_resources = message->resource_count();
    if (values.byte_capacity < message->byte_count() || values.resource_capacity < message->resource_count())
    {
        status = copy_to_user(reinterpret_cast<u64>(frame), &values, sizeof(values));
        cancel();
        return finish(status == NA_STATUS_OK ? NA_STATUS_BUFFER_TOO_SMALL : status);
    }
    if (!naos::usercopy::valid_output_range(values.bytes, values.byte_capacity))
    {
        cancel();
        return finish(NA_STATUS_FAULT);
    }
    if (!naos::usercopy::valid_output_range(values.resources, values.resource_capacity * sizeof(na_handle_t)))
    {
        cancel();
        return finish(NA_STATUS_FAULT);
    }
    if (naos::usercopy::ranges_overlap(reinterpret_cast<u64>(frame), sizeof(*frame), values.bytes,
                                       message->byte_count()) ||
        naos::usercopy::ranges_overlap(reinterpret_cast<u64>(frame), sizeof(*frame), values.resources,
                                       message->resource_count() * sizeof(na_handle_t)) ||
        naos::usercopy::ranges_overlap(values.bytes, message->byte_count(), values.resources,
                                       message->resource_count() * sizeof(na_handle_t)))
    {
        cancel();
        return finish(NA_STATUS_INVALID_ARGUMENT);
    }

    freelibcxx::vector<na_handle_t> reserved(memory::KernelCommonAllocatorV);
    status = resources.reserve_native(reserved, message->resource_count());
    if (status != NA_STATUS_OK)
    {
        cancel();
        return finish(status);
    }
    status = copy_to_user(values.bytes, message->bytes(), message->byte_count());
    if (status == NA_STATUS_OK)
        channel->state()->note_bytes_copied(message->byte_count());
    if (status == NA_STATUS_OK && message->resource_count() != 0)
        status = copy_to_user(values.resources, reserved.data(), message->resource_count() * sizeof(na_handle_t));
    if (status != NA_STATUS_OK)
    {
        resources.rollback_native(reserved);
        cancel();
        return finish(status);
    }

    values.actual_bytes = message->byte_count();
    values.actual_resources = message->resource_count();
    values.required_bytes = 0;
    values.required_resources = 0;
    status = copy_to_user(reinterpret_cast<u64>(frame), &values, sizeof(values));
    if (status != NA_STATUS_OK)
    {
        resources.rollback_native(reserved);
        cancel();
        return finish(status);
    }

    conditional_mutex_guard graph_guard(orphan_graph_lock, message->resource_count() != 0);
    for (u64 i = 0; i < message->resource_count(); i++)
    {
        capability::transferred_resource resource;
        if (!take_kernel_resource(message, i, resource))
        {
            for (u64 j = 0; j < i; j++)
                resources.close_native(reserved[j]);
            resources.rollback_native(reserved);
            if (channel->state()->commit_receive(channel->side(), message))
                memory::Delete<>(memory::KernelCommonAllocatorV, message);
            else
                channel->state()->cancel_receive(channel->side(), message);
            return finish(NA_STATUS_RESOURCE_EXHAUSTED);
        }
        status = resources.activate_native(reserved[i], std::move(resource));
        if (status != NA_STATUS_OK)
        {
            for (u64 j = 0; j < i; j++)
                resources.close_native(reserved[j]);
            resources.rollback_native(reserved);
            if (channel->state()->commit_receive(channel->side(), message))
                memory::Delete<>(memory::KernelCommonAllocatorV, message);
            else
                cancel();
            return finish(status);
        }
    }
    if (!channel->state()->commit_receive(channel->side(), message))
    {
        for (auto handle : reserved)
            resources.close_native(handle);
        cancel();
        return finish(NA_STATUS_RESOURCE_EXHAUSTED);
    }
    channel->state()->record_receive(message->resource_count());
    memory::Delete<>(memory::KernelCommonAllocatorV, message);
    return finish(NA_STATUS_OK);
}

na_status_t receive_raw_channel_kernel(task::resource_table_t &resources, na_handle_t endpoint, byte *bytes,
                                       u64 byte_capacity, u64 &actual_bytes, freelibcxx::vector<na_handle_t> &handles)
{
    actual_bytes = 0;
    handles.clear();
    capability::entry target;
    raw_channel_endpoint *channel = nullptr;
    const auto lookup_status = lookup_raw_channel_for_operation(resources, endpoint, 0, target, channel);
    if (lookup_status != NA_STATUS_OK)
        return lookup_status;
    auto finish = [&](na_status_t status) {
        channel->end_operation();
        return status;
    };

    channel_message *message = nullptr;
    auto status = channel->state()->claim_receive(channel->side(), message);
    if (status != NA_STATUS_OK)
        return finish(status);
    auto cancel = [&] { channel->state()->cancel_receive(channel->side(), message); };

    actual_bytes = message->byte_count();
    if ((actual_bytes != 0 && bytes == nullptr) || actual_bytes > byte_capacity ||
        message->resource_count() > NA_CAPABILITY_MAX_PER_PROCESS)
    {
        actual_bytes = 0;
        cancel();
        return finish(NA_STATUS_BUFFER_TOO_SMALL);
    }

    status = resources.reserve_native(handles, message->resource_count());
    if (status != NA_STATUS_OK)
    {
        KLOG_ERROR("kernel channel receive could not reserve {} resource handles: status={}", message->resource_count(),
                   status);
        actual_bytes = 0;
        cancel();
        return finish(status);
    }
    if (message->byte_count() != 0)
    {
        memcpy(bytes, message->bytes(), message->byte_count());
        channel->state()->note_bytes_copied(message->byte_count());
    }

    conditional_mutex_guard graph_guard(orphan_graph_lock, message->resource_count() != 0);
    for (u64 i = 0; i < message->resource_count(); i++)
    {
        capability::transferred_resource resource;
        if (!take_kernel_resource(message, i, resource))
        {
            KLOG_ERROR("kernel channel receive could not extract resource {} of {}", i, message->resource_count());
            for (u64 j = 0; j < i; j++)
                resources.close_native(handles[j]);
            resources.rollback_native(handles);
            actual_bytes = 0;
            if (channel->state()->commit_receive(channel->side(), message))
                memory::Delete<>(memory::KernelCommonAllocatorV, message);
            else
                channel->state()->cancel_receive(channel->side(), message);
            return finish(NA_STATUS_RESOURCE_EXHAUSTED);
        }
        status = resources.activate_native(handles[i], std::move(resource));
        if (status != NA_STATUS_OK)
        {
            KLOG_ERROR("kernel channel receive could not activate resource {} of {}: status={}", i,
                       message->resource_count(), status);
            for (u64 j = 0; j < i; j++)
                resources.close_native(handles[j]);
            resources.rollback_native(handles);
            actual_bytes = 0;
            if (channel->state()->commit_receive(channel->side(), message))
                memory::Delete<>(memory::KernelCommonAllocatorV, message);
            else
                cancel();
            return finish(status);
        }
    }
    if (!channel->state()->commit_receive(channel->side(), message))
    {
        KLOG_ERROR("kernel channel receive could not commit message with {} resources", message->resource_count());
        for (auto handle : handles)
            resources.close_native(handle);
        resources.rollback_native(handles);
        actual_bytes = 0;
        cancel();
        return finish(NA_STATUS_RESOURCE_EXHAUSTED);
    }
    channel->state()->record_receive(message->resource_count());
    memory::Delete<>(memory::KernelCommonAllocatorV, message);
    return finish(NA_STATUS_OK);
}

na_status_t discard_raw_channel(task::resource_table_t &resources, na_handle_t endpoint)
{
    capability::entry target;
    raw_channel_endpoint *channel = nullptr;
    const auto lookup_status = lookup_raw_channel_for_operation(resources, endpoint, 0, target, channel);
    if (lookup_status != NA_STATUS_OK)
        return lookup_status;
    channel_message *message = nullptr;
    conditional_mutex_guard graph_guard(orphan_graph_lock, true);
    const bool discarded = channel->state()->discard(channel->side(), message);
    channel->end_operation();
    if (!discarded)
    {
        return NA_STATUS_WOULD_BLOCK;
    }
    memory::Delete<>(memory::KernelCommonAllocatorV, message);
    return NA_STATUS_OK;
}

namespace
{
struct deadline_wakeup
{
    task::wait_queue_t *queue;

    void wake(timeclock::microsecond_t) noexcept
    {
        if (queue != nullptr)
            queue->do_wake_up();
    }
};
} // namespace

na_status_t wait_for_condition(task::wait_queue_t &queue, freelibcxx::function_ref<bool()> condition,
                               timeclock::microsecond_t deadline, freelibcxx::function_ref<void()> exit_cleanup)
{
    if (condition())
        return NA_STATUS_OK;
    if (deadline == 0)
        return NA_STATUS_WOULD_BLOCK;

    timer::watcher_id deadline_watcher = timer::invalid_watcher_id;
    deadline_wakeup wake{&queue};
    auto *waiter = task::current();
    const auto disarm_deadline = [&]() {
        if (deadline_watcher == timer::invalid_watcher_id)
            return;
        const auto watcher = deadline_watcher;
        (void)timer::cancel(watcher);
        deadline_watcher = timer::invalid_watcher_id;
        if (waiter != nullptr && waiter->wait_timeout_watcher == watcher)
            waiter->wait_timeout_watcher = timer::invalid_watcher_id;
    };
    const bool bounded = deadline != std::numeric_limits<u64>::max();
    const auto expired = [&]() { return bounded && timer::get_high_resolution_time() >= deadline; };
    if (bounded)
    {
        if (expired())
            return NA_STATUS_WAIT_TIMED_OUT;
        deadline_watcher = timer::schedule_at(deadline, timer::timer_handler::bind<&deadline_wakeup::wake>(wake));
        if (deadline_watcher == timer::invalid_watcher_id)
        {
            // The deadline can expire between the initial check and timer
            // insertion. That is a normal timed-out wait, not allocation
            // exhaustion (which would surface as a runtime panic in callers
            // such as Tokio's mio selector).
            if (expired())
                return NA_STATUS_WAIT_TIMED_OUT;
            return NA_STATUS_RESOURCE_EXHAUSTED;
        }
        if (waiter != nullptr)
            waiter->wait_timeout_watcher = deadline_watcher;
    }

    const auto ready_or_expired = [&]() { return condition() || expired(); };
    for (;;)
    {
        if (condition())
            break;
        if (expired())
        {
            disarm_deadline();
            return NA_STATUS_WAIT_TIMED_OUT;
        }
        const auto result = queue.do_wait_result(ready_or_expired, nullptr, nullptr, nullptr, false, nullptr,
                                                 task::block_reason::wait_set);
        if (result == task::wait_result::interrupted)
        {
            disarm_deadline();
            return NA_STATUS_INTERRUPTED;
        }
        if (result == task::wait_result::process_exit)
        {
            disarm_deadline();
            if (exit_cleanup)
                exit_cleanup();
            task::do_exit_thread(0);
        }
    }

    disarm_deadline();
    return NA_STATUS_OK;
}

na_status_t wait_for_raw_channel(task::resource_table_t &resources, na_handle_t handle, na_signal_t signals,
                                 timeclock::microsecond_t deadline)
{
    if (handle == NA_HANDLE_INVALID || signals == 0)
        return NA_STATUS_INVALID_ARGUMENT;
    capability::entry entry;
    raw_channel_endpoint *endpoint = nullptr;
    const auto lookup_status = lookup_raw_channel_for_operation(resources, handle, NA_RIGHT_WAIT, entry, endpoint);
    if (lookup_status != NA_STATUS_OK)
        return lookup_status;

    // `entry.object` keeps the endpoint alive while the borrowed state queue
    // and predicate are used. Closing the table slot concurrently therefore
    // becomes the normal peer-closed signal instead of invalidating a raw
    // pointer under the waiter.
    auto object = entry.object;
    bool operation_active = true;
    auto exit_cleanup = [&] {
        if (operation_active)
        {
            endpoint->end_operation();
            operation_active = false;
        }
        object.reset();
        entry.object.reset();
    };
    const auto status = wait_for_condition(
        endpoint->state()->wait_queue(), [&] { return (object->capability_signals() & signals) != 0; }, deadline,
        exit_cleanup);
    if (operation_active)
        endpoint->end_operation();
    return status;
}

static void collect_orphaned_channels_now()
{
    // Ordinary byte traffic reaches this function for lifecycle cleanup, but
    // it does not change the channel graph. Leave the global registry walk and
    // its scratch allocations to calls following a root/endpoint change.
    if (!orphan_collection_pending.load(std::memory_order_acquire))
        return;
    bool expected_pending = true;
    if (!orphan_collection_pending.compare_exchange_strong(expected_pending, false, std::memory_order_acq_rel,
                                                           std::memory_order_acquire))
        return;

    // Serialize collectors, but hold the raw registry lock only for the bounded
    // pointer snapshot and final unlink phase.
    registry_collection_lock.lock();
    struct retry_collection_on_failure
    {
        bool complete = false;
        ~retry_collection_on_failure()
        {
            if (!complete)
                orphan_collection_pending.store(true, std::memory_order_release);
        }
    } retry;

    freelibcxx::vector<channel_state *> states(memory::MemoryAllocatorV);
    for (;;)
    {
        states.clear();
        const u64 expected = registry_count.load(std::memory_order_acquire);
        if (!states.ensure(expected) || states.capacity() < expected)
        {
            registry_collection_lock.unlock();
            return;
        }
        bool retry_snapshot = false;
        bool complete_snapshot = true;
        {
            uctx::RawSpinLockUninterruptibleContext registry_icu(registry_lock);
            if (registry_count.load(std::memory_order_acquire) > states.capacity())
            {
                retry_snapshot = true;
            }
            else
            {
                for (auto *state = registry; state != nullptr; state = state->registry_next())
                {
                    const auto previous_size = states.size();
                    states.push_back(state);
                    if (states.size() != previous_size + 1)
                    {
                        complete_snapshot = false;
                        break;
                    }
                }
            }
        }
        if (retry_snapshot)
            continue;
        if (!complete_snapshot)
        {
            registry_collection_lock.unlock();
            return;
        }
        break;
    }
    if (states.empty())
    {
        retry.complete = true;
        registry_collection_lock.unlock();
        return;
    }

    freelibcxx::vector<channel_state *> work(memory::MemoryAllocatorV);
    freelibcxx::vector<channel_state *> reap(memory::MemoryAllocatorV);
    if (!work.ensure(states.size()) || work.capacity() < states.size() || !reap.ensure(states.size()) ||
        reap.capacity() < states.size())
    {
        registry_collection_lock.unlock();
        return;
    }

    orphan_collection_epoch = (orphan_collection_epoch + 1) & channel_state::collection_epoch_mask;
    if (orphan_collection_epoch == 0)
        orphan_collection_epoch = 1;
    const u64 collection_epoch = orphan_collection_epoch;
    for (auto *state : states)
        state->start_collection_snapshot(collection_epoch);

    // Scan one source channel at a time under the graph gate, then let other
    // threads run. Lifecycle and resource-edge changes set pending; any change
    // invalidates this pass, which retries from a fresh snapshot.
    for (u64 index = 0; index < states.size(); index++)
    {
        if (orphan_collection_pending.load(std::memory_order_acquire))
        {
            registry_collection_lock.unlock();
            return;
        }
        bool references_valid = true;
        for (u8 side = 0; references_valid && side < 2; side++)
        {
            naos_ipc_channel_visit_cursor_t cursor{};
            bool complete = false;
            while (!complete)
            {
                bool batch_valid = false;
                bool restart_required = false;
                {
                    conditional_mutex_guard graph_guard(orphan_graph_lock, true);
                    if (!orphan_collection_pending.load(std::memory_order_acquire))
                        batch_valid = count_queued_endpoint_references_batch(states[index], side, collection_epoch,
                                                                             cursor, complete, restart_required);
                }
                if (!batch_valid || restart_required || orphan_collection_pending.load(std::memory_order_acquire))
                {
                    references_valid = false;
                    break;
                }
                if (!complete)
                    task::thread_yield();
            }
        }
        if (!references_valid || orphan_collection_pending.load(std::memory_order_acquire))
        {
            registry_collection_lock.unlock();
            return;
        }
        if ((index + 1) % orphan_collection_batch_states == 0)
            task::thread_yield();
    }

    bool traversal_complete = true;
    for (u64 index = 0; index < states.size(); index++)
    {
        if (orphan_collection_pending.load(std::memory_order_acquire))
        {
            registry_collection_lock.unlock();
            return;
        }
        auto *state = states[index];
        if (state->rooted_or_active_for_collection(state->queued_endpoint_references_for_collection()))
        {
            state->mark_reachable_for_collection(collection_epoch);
            const auto previous_size = work.size();
            work.push_back(state);
            if (work.size() != previous_size + 1)
            {
                traversal_complete = false;
                break;
            }
        }
        if ((index + 1) % orphan_collection_batch_states == 0)
            task::thread_yield();
    }
    for (u64 index = 0; traversal_complete && index < work.size(); index++)
    {
        if (orphan_collection_pending.load(std::memory_order_acquire))
        {
            registry_collection_lock.unlock();
            return;
        }
        bool source_valid = true;
        for (u8 side = 0; source_valid && side < 2; side++)
        {
            naos_ipc_channel_visit_cursor_t cursor{};
            bool complete = false;
            while (!complete)
            {
                bool batch_valid = false;
                bool restart_required = false;
                {
                    conditional_mutex_guard graph_guard(orphan_graph_lock, true);
                    if (!orphan_collection_pending.load(std::memory_order_acquire))
                        batch_valid = work[index]->collect_reachable_states(collection_epoch, work, side, cursor,
                                                                            complete, restart_required);
                }
                if (!batch_valid || restart_required || orphan_collection_pending.load(std::memory_order_acquire))
                {
                    source_valid = false;
                    break;
                }
                if (!complete)
                    task::thread_yield();
            }
        }
        if (!source_valid || orphan_collection_pending.load(std::memory_order_acquire))
        {
            traversal_complete = false;
            break;
        }
        if ((index + 1) % orphan_collection_batch_states == 0)
            task::thread_yield();
    }
    if (!traversal_complete)
    {
        registry_collection_lock.unlock();
        return;
    }

    struct collection_gate_guard
    {
        explicit collection_gate_guard(freelibcxx::vector<channel_state *> &states)
            : states_(states)
        {
        }

        ~collection_gate_guard() { release(); }

        void release()
        {
            if (!active_)
                return;
            for (auto *state : states_)
                state->end_collection_reap();
            active_ = false;
        }

        freelibcxx::vector<channel_state *> &states_;
        bool active_ = true;
    } gates(reap);

    // Gate every candidate before mutating any queue. The graph lock is
    // released between batches; a root or edge change aborts this preflight,
    // so no candidate is partially discarded from a stale reachability pass.
    u64 gate_index = 0;
    while (gate_index < states.size())
    {
        bool gate_batch_complete = true;
        {
            conditional_mutex_guard graph_guard(orphan_graph_lock, true);
            if (orphan_collection_pending.load(std::memory_order_acquire))
            {
                registry_collection_lock.unlock();
                return;
            }
            const auto remaining = states.size() - gate_index;
            const auto batch_end = remaining <= orphan_collection_batch_states
                                       ? states.size()
                                       : gate_index + orphan_collection_batch_states;
            for (; gate_index < batch_end; gate_index++)
            {
                auto *state = states[gate_index];
                if (state->reachable_for_collection(collection_epoch))
                    continue;
                if (!state->try_begin_collection_reap(state->queued_endpoint_references_for_collection()))
                {
                    gate_batch_complete = false;
                    break;
                }
                const auto previous_size = reap.size();
                reap.push_back(state);
                if (reap.size() != previous_size + 1)
                {
                    state->end_collection_reap();
                    gate_batch_complete = false;
                    break;
                }
            }
        }
        if (!gate_batch_complete)
        {
            registry_collection_lock.unlock();
            return;
        }
        if (gate_index < states.size())
            task::thread_yield();
    }
    if (orphan_collection_pending.load(std::memory_order_acquire))
    {
        registry_collection_lock.unlock();
        return;
    }
    for (auto *state : reap)
    {
        bool complete = false;
        while (!complete)
        {
            bool references_valid = false;
            {
                conditional_mutex_guard graph_guard(orphan_graph_lock, true);
                references_valid =
                    state->discard_orphan_messages(collection_epoch, orphan_collection_batch_messages, complete);
            }
            if (!references_valid)
            {
                registry_collection_lock.unlock();
                return;
            }
            if (!complete)
                task::thread_yield();
        }
    }
    {
        conditional_mutex_guard graph_guard(orphan_graph_lock, true);
        uctx::RawSpinLockUninterruptibleContext registry_icu(registry_lock);
        for (auto *state : reap)
            if (state->endpoint_object_count() == 0)
                unregister_state_locked(state);
    }
    gates.release();
#if defined(NAOS_TEST_RAW_CHANNEL_ORPHANS)
    u64 test_marked_reaped = 0;
#endif
    for (auto *state : reap)
    {
        if (!state->registry_linked())
        {
#if defined(NAOS_TEST_RAW_CHANNEL_ORPHANS)
            const bool test_orphan_marked = state->test_orphan_marked();
#endif
            memory::Delete<>(memory::KernelCommonAllocatorV, state);
#if defined(NAOS_TEST_RAW_CHANNEL_ORPHANS)
            if (test_orphan_marked)
                test_marked_reaped++;
#endif
        }
    }
#if defined(NAOS_TEST_RAW_CHANNEL_ORPHANS)
    if (test_marked_reaped == 2)
        KLOG_INFO("rawchannel-orphan-test: PASS reaped=2");
#endif
    retry.complete = true;
    registry_collection_lock.unlock();
}

namespace
{
void orphan_collection_worker(task::thread_start_info_t *)
{
    for (;;)
    {
        orphan_collection_wait_queue.do_wait([] { return orphan_collection_pending.load(std::memory_order_acquire); },
                                             nullptr, nullptr, nullptr, false, task::block_reason::notification);
        orphan_collection_wakeup_queued.store(false, std::memory_order_release);
        collect_orphaned_channels_now();
        // Allocation failure or concurrent lifecycle changes may leave work
        // pending. Avoid spinning while memory pressure prevents progress.
        if (orphan_collection_pending.load(std::memory_order_acquire))
            (void)task::do_sleep(1'000);
    }
}

void orphan_collection_retry_tick(timeclock::microsecond_t) noexcept
{
    // Only wake the idle loop; allocation and process creation stay there.
    orphan_collection_retry_due.store(true, std::memory_order_release);
}

void schedule_orphan_collection_retry() noexcept
{
    bool expected = false;
    if (!orphan_collection_retry_timer_pending.compare_exchange_strong(expected, true, std::memory_order_acq_rel,
                                                                       std::memory_order_acquire))
        return;
    const u64 delay = orphan_collection_retry_delay.load(std::memory_order_relaxed);
    const auto watcher = timer::schedule_after(static_cast<timeclock::microsecond_t>(delay),
                                               timer::timer_handler::bind<&orphan_collection_retry_tick>());
    if (watcher == timer::invalid_watcher_id)
    {
        orphan_collection_retry_timer_pending.store(false, std::memory_order_release);
        KLOG_WARN("unable to schedule orphan channel collector retry timer delay_us={}", delay);
    }
}

bool try_start_orphan_collection_worker() noexcept
{
    bool expected = false;
    if (!orphan_collection_worker_started.compare_exchange_strong(expected, true, std::memory_order_acq_rel,
                                                                  std::memory_order_acquire))
        return true;
    if (task::create_kernel_process("channel-gc", &orphan_collection_worker, nullptr, 0) != nullptr)
    {
        const auto failures = orphan_collection_start_failures.exchange(0, std::memory_order_relaxed);
        orphan_collection_retry_due.store(false, std::memory_order_release);
        orphan_collection_retry_timer_pending.store(false, std::memory_order_release);
        orphan_collection_retry_delay.store(orphan_collection_retry_initial_us, std::memory_order_relaxed);
        if (failures != 0)
            KLOG_INFO("orphan channel collector started after allocation retries={}", failures);
        return true;
    }

    orphan_collection_worker_started.store(false, std::memory_order_release);
    const u64 delay = orphan_collection_retry_delay.load(std::memory_order_relaxed);
    const u64 failures = orphan_collection_start_failures.fetch_add(1, std::memory_order_relaxed) + 1;
    if (failures == 1 || (failures & (failures - 1)) == 0)
        KLOG_WARN("unable to create orphan channel collector; retrying in {} us (failures={})", delay, failures);
    schedule_orphan_collection_retry();
    orphan_collection_retry_delay.store(delay >= orphan_collection_retry_max_us / 2 ? orphan_collection_retry_max_us
                                                                                    : delay * 2,
                                        std::memory_order_relaxed);
    return false;
}
} // namespace

void request_orphaned_channel_collection() noexcept
{
    if (!orphan_collection_pending.load(std::memory_order_acquire))
        return;
    if (!orphan_collection_worker_started.load(std::memory_order_acquire))
        // Lifecycle callbacks can run while a resource-table lock is held.
        // Keep pre-worker registration/release paths bounded; init starts the
        // collector and consumes the pending state after early services boot.
        return;
    if (!orphan_collection_wakeup_queued.exchange(true, std::memory_order_acq_rel))
        orphan_collection_wait_queue.do_wake_up();
}

void init_orphaned_channel_collector() { (void)try_start_orphan_collection_worker(); }

void retry_orphaned_channel_collector() noexcept
{
    if (orphan_collection_worker_started.load(std::memory_order_acquire))
        return;
    if (!orphan_collection_retry_due.exchange(false, std::memory_order_acq_rel))
        return;
    orphan_collection_retry_timer_pending.store(false, std::memory_order_release);
    (void)try_start_orphan_collection_worker();
}

} // namespace naos::ipc
