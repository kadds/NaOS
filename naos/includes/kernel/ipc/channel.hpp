#pragma once

#include "freelibcxx/function_ref.hpp"
#include "freelibcxx/vector.hpp"
#include "kernel/capability.hpp"
#include "kernel/ipc/core_lock.hpp"
#include "kernel/lock.hpp"
#include "kernel/mm/new.hpp"
#include "kernel/resource.hpp"
#include "kernel/time.hpp"
#include "kernel/wait.hpp"
#include "naos/ipc_core.h"
#include "naos/ipc_metrics.h"
#include <atomic>

namespace naos::ipc
{

class channel_state;

class channel_message
{
  public:
    channel_message(naos_ipc_channel_t *channel, u64 byte_count, u64 resource_count);
    ~channel_message();

    channel_message(const channel_message &) = delete;
    channel_message &operator=(const channel_message &) = delete;

    bool valid() const;

    byte *bytes();
    const byte *bytes() const;
    u64 byte_count() const;
    u64 resource_count() const;
    u64 resource_capacity() const;
    naos_ipc_message_t *core_message() { return message_; }

  private:
    naos_ipc_message_t *message_;
};

class raw_channel_endpoint : public kobject
{
  public:
    raw_channel_endpoint(channel_state *state, u8 side);
    ~raw_channel_endpoint() override;

    raw_channel_endpoint(const raw_channel_endpoint &) = delete;
    raw_channel_endpoint &operator=(const raw_channel_endpoint &) = delete;

    static type_e type_of() { return type_e::raw_channel_end; }

    bool capability_is_unique() const override { return true; }
    void on_capability_acquire(capability::location where) override;
    void on_capability_release(capability::location where) override;
    void on_capability_handoff(capability::location from, capability::location to) override;
    na_signal_t capability_signals() const override;

    channel_state *state() const { return state_; }
    u8 side() const { return side_; }
    void begin_operation();
    void end_operation();

  private:
    friend class channel_state;
    channel_state *state_;
    u8 side_;
    bool provisional_root_ = true;
};

class channel_state
{
  public:
    using peer_closed_callback = void (*)(void *context, u64 token);
    static constexpr u64 collection_reachable_bit = u64(1) << 63;
    static constexpr u64 collection_epoch_mask = ~collection_reachable_bit;
    channel_state(u64 max_messages, u64 max_bytes, u64 max_resources
#if defined(NAOS_TEST_RAW_CHANNEL_ORPHANS)
                  ,
                  bool test_orphan_marked = false
#endif
    );
    ~channel_state();

    channel_state(const channel_state &) = delete;
    channel_state &operator=(const channel_state &) = delete;

    na_signal_t signals(u8 side) const;
    na_status_t enqueue(u8 sender, channel_message *message, capability::transfer_record_list &records,
                        task::resource_table_t &resources);
    na_status_t enqueue_kernel(u8 sender, channel_message *message, capability::transfer_record_list &records,
                               u64 max_queue_messages = 0);
    na_status_t claim_receive(u8 side, channel_message *&message);
    bool cancel_receive(u8 side, channel_message *message);
    bool commit_receive(u8 side, channel_message *message);
    void note_bytes_copied(u64 byte_count);
    void record_receive(u64 transferred_capabilities);
    bool discard(u8 side, channel_message *&message);
    void snapshot_metrics(na_ipc_endpoint_metrics_t &result, u8 side, u64 endpoint_id, u64 scope) const;

    void endpoint_object_created(raw_channel_endpoint *endpoint);
    void endpoint_object_destroyed(raw_channel_endpoint *endpoint);
    void kernel_owner_acquired(u8 side);
    void kernel_owner_released(u8 side);
    bool register_peer_closed_callback(u8 watched_side, void *context, u64 token, peer_closed_callback callback);
    void unregister_peer_closed_callback(u8 watched_side, void *context, u64 token);
    void capability_acquired(raw_channel_endpoint *endpoint, capability::location where);
    void capability_released(u8 side, capability::location where);
    void begin_operation();
    bool try_begin_operation();
    void wait_for_collection_reap();
    void end_operation();

    bool has_root(u64 queued_endpoint_references = 0) const;
    bool can_reap_operations() const;
    bool rooted_or_active_for_collection(u64 queued_endpoint_references);
    bool try_begin_collection_reap(u64 queued_endpoint_references);
    void end_collection_reap();
    u64 queued_messages(u8 side) const;
    u64 max_messages() const;
    bool collect_reachable_states(u64 collection_epoch, freelibcxx::vector<channel_state *> &work, u8 side,
                                  naos_ipc_channel_visit_cursor_t &cursor, bool &complete,
                                  bool &restart_required) const;
    bool in_collection_snapshot(u64 collection_epoch) const
    {
        return (collection_state_epoch_ & collection_epoch_mask) == collection_epoch;
    }
    bool mark_reachable_for_collection(u64 collection_epoch)
    {
        if (!in_collection_snapshot(collection_epoch) || (collection_state_epoch_ & collection_reachable_bit) != 0)
            return false;
        collection_state_epoch_ |= collection_reachable_bit;
        return true;
    }
    bool reachable_for_collection(u64 collection_epoch) const
    {
        return in_collection_snapshot(collection_epoch) && (collection_state_epoch_ & collection_reachable_bit) != 0;
    }
    u64 queued_endpoint_references_for_collection() const { return collection_queued_endpoint_references_; }
    bool add_queued_endpoint_reference_for_collection(u64 collection_epoch)
    {
        if (!in_collection_snapshot(collection_epoch))
            return true;
        if (collection_queued_endpoint_references_ == ~u64(0))
            return false;
        collection_queued_endpoint_references_++;
        return true;
    }
    bool remove_queued_endpoint_reference_for_collection(u64 collection_epoch)
    {
        if (!in_collection_snapshot(collection_epoch))
            return true;
        if (collection_queued_endpoint_references_ == 0)
            return false;
        collection_queued_endpoint_references_--;
        return true;
    }
    void start_collection_snapshot(u64 collection_epoch)
    {
        collection_state_epoch_ = collection_epoch;
        collection_queued_endpoint_references_ = 0;
    }
    bool discard_orphan_messages(u64 collection_epoch = 0);
    bool discard_orphan_messages(u64 collection_epoch, u64 message_budget, bool &complete);
    u64 endpoint_object_count() const;
    void notify_readiness();
    void notify_waiters();
    task::wait_queue_t &wait_queue() { return wait_queue_; }

    // The orphan collector owns this intrusive registry linkage. Keeping both
    // links in the state makes insertion and unlink allocation-free and O(1)
    // while its raw spinlock is held.
    channel_state *registry_prev() const { return registry_prev_; }
    void set_registry_prev(channel_state *previous) { registry_prev_ = previous; }
    channel_state *registry_next() const { return registry_next_; }
    void set_registry_next(channel_state *next) { registry_next_ = next; }
    bool registry_linked() const { return registry_linked_; }
    void set_registry_linked(bool linked) { registry_linked_ = linked; }
#if defined(NAOS_TEST_RAW_CHANNEL_ORPHANS)
    bool test_orphan_marked() const { return test_orphan_marked_; }
#endif
    u8 side_for(const raw_channel_endpoint *endpoint) const;

  private:
    core_lock core_lock_;
    naos_ipc_lock_t core_lock_api_;
    ::lock::spinlock_t lifecycle_lock_;
    task::wait_queue_t wait_queue_;
    task::wait_queue_t collection_gate_wait_queue_;
    u64 endpoint_objects_ = 0;
    raw_channel_endpoint *endpoints_[2] = {};
    u64 roots_[2] = {};
    u64 transit_roots_[2] = {};
    u64 kernel_roots_[2] = {};
    u64 provisional_roots_[2] = {};
    naos_ipc_wait_notifier_t core_notifier_api_;
    naos_ipc_channel_t *channel_;
    struct peer_closed_registration
    {
        void *context = nullptr;
        u64 token = 0;
        peer_closed_callback callback = nullptr;
        bool active = false;
        bool dispatched = false;
        std::atomic<u64> in_flight{0};
    } peer_closed_[2];
    channel_state *registry_prev_ = nullptr;
    channel_state *registry_next_ = nullptr;
    bool registry_linked_ = false;
    std::atomic_uint64_t metric_sends_{0};
    std::atomic_uint64_t metric_receives_{0};
    std::atomic_uint64_t metric_bytes_copied_{0};
    std::atomic_uint64_t metric_capabilities_transferred_{0};
    bool collection_reaping_ = false;
    bool collection_retry_on_idle_ = false;
    // Collector scratch is protected by registry_collection_lock and
    // orphan_graph_lock. Epoch tags replace per-pass membership/mark arrays.
    u64 collection_state_epoch_ = 0;
    u64 collection_queued_endpoint_references_ = 0;
#if defined(NAOS_TEST_RAW_CHANNEL_ORPHANS)
    bool test_orphan_marked_ = false;
#endif
    void dispatch_peer_closed(u8 watched_side);
    bool rooted_for_collection_locked(u64 queued_endpoint_references) const;

  public:
    bool valid() const;
    naos_ipc_channel_t *core_channel() const { return channel_; }
};

na_status_t create_raw_channel(khandle &left, khandle &right, const na_channel_options_t *options);
// Kernel callers already own their options in trusted memory and must not pass
// them through the usercopy-based syscall helper above.
na_status_t create_raw_channel_kernel(khandle &left, khandle &right, const na_channel_options_t *options);

na_status_t send_raw_channel(task::resource_table_t &resources, na_handle_t endpoint,
                             const na_channel_send_frame_t *frame);
na_status_t receive_raw_channel(task::resource_table_t &resources, na_handle_t endpoint,
                                na_channel_receive_frame_t *frame);
na_status_t receive_raw_channel_kernel(task::resource_table_t &resources, na_handle_t endpoint, byte *bytes,
                                       u64 byte_capacity, u64 &actual_bytes, freelibcxx::vector<na_handle_t> &handles);
na_status_t send_raw_channel_kernel(task::resource_table_t &resources, na_handle_t endpoint, const byte *bytes,
                                    u64 byte_count);
na_status_t send_raw_channel_kernel(const khandle &endpoint, const byte *bytes, u64 byte_count);
na_status_t discard_raw_channel(task::resource_table_t &resources, na_handle_t endpoint);
na_status_t wait_for_condition(task::wait_queue_t &queue, freelibcxx::function_ref<bool()> condition,
                               timeclock::microsecond_t deadline,
                               freelibcxx::function_ref<void()> exit_cleanup = nullptr);
na_status_t wait_for_raw_channel(task::resource_table_t &resources, na_handle_t handle, na_signal_t signals,
                                 timeclock::microsecond_t deadline);

void init_orphaned_channel_collector();
void retry_orphaned_channel_collector() noexcept;
void request_orphaned_channel_collection() noexcept;

} // namespace naos::ipc
