#pragma once

#include "freelibcxx/vector.hpp"
#include "kernel/capability.hpp"
#include "kernel/ipc/bounded_queue.hpp"
#include "kernel/ipc/core_lock.hpp"
#include "kernel/ipc/latency_histogram.hpp"
#include "kernel/lock.hpp"
#include "kernel/mm/new.hpp"
#include "kernel/resource.hpp"
#include "kernel/wait.hpp"
#include "naos/abi.h"
#include "naos/ipc_core.h"
#include "naos/ipc_metrics.h"
#include <atomic>

namespace naos::ipc
{

class protocol_state;
class invocation_state;
class protocol_endpoint;
class invocation_object;
class responder_object;

class protocol_descriptor final : public kobject
{
  public:
    explicit protocol_descriptor(const na_protocol_descriptor_t &descriptor);

    static type_e type_of() { return type_e::protocol_descriptor; }

    const na_protocol_descriptor_t &descriptor() const { return descriptor_; }
    bool matches(const na_uuid_t &uuid) const;

  private:
    na_protocol_descriptor_t descriptor_{};
};

enum class endpoint_role : u8
{
    client,
    server,
};

class protocol_endpoint final : public kobject
{
  public:
    protocol_endpoint(handle_t<protocol_state> state, endpoint_role role);
    ~protocol_endpoint() override;

    protocol_endpoint(const protocol_endpoint &) = delete;
    protocol_endpoint &operator=(const protocol_endpoint &) = delete;

    static type_e type_of(endpoint_role role)
    {
        return role == endpoint_role::client ? type_e::protocol_client_end : type_e::protocol_server_end;
    }

    bool capability_is_unique() const override { return true; }
    void on_capability_acquire(capability::location where) override;
    void on_capability_release(capability::location where) override;
    void on_capability_handoff(capability::location from, capability::location to) override;
    na_signal_t capability_signals() const override;
    u64 capability_state() const override;

    protocol_state *state() { return state_.operator&(); }
    const protocol_state *state() const { return state_.operator&(); }
    const handle_t<protocol_state> &state_ref() const { return state_; }
    endpoint_role role() const { return role_; }
    void begin_operation();
    void end_operation();
    void acquire_kernel_reference();
    void release_kernel_reference();

  private:
    handle_t<protocol_state> state_;
    endpoint_role role_;
};

class invocation_state
{
  public:
    invocation_state(u64 method_id, u64 operation_budget, u64 max_response_bytes = NA_CHANNEL_MAX_MESSAGE_BYTES,
                     u64 max_response_resources = NA_CHANNEL_MAX_RESOURCES);
    ~invocation_state();

    invocation_state(const invocation_state &) = delete;
    invocation_state &operator=(const invocation_state &) = delete;

    na_signal_t signals() const;
    task::wait_queue_t &wait_queue() { return wait_queue_; }
    u64 method_id() const;
    u64 operation_deadline() const;

    bool begin_receive();
    void rollback_receive();
    bool finish_dispatch();
    void mark_dispatched();
    void set_queue_owner(const handle_t<protocol_state> &owner);
    void mark_protocol_admitted();
    void set_metrics_sample_start(u64 sample_time_ns)
    {
        metrics_started_at_ns_.store(sample_time_ns, std::memory_order_relaxed);
    }
    void set_completion_route(handle_t<protocol_state> target, u64 token);
    void bind_self_control(handle_control *control);
    handle_t<invocation_state> retain_self();
    using deferred_cancel_callback = void (*)(void *context, u64 token);
    using deferred_context_lifetime_callback = void (*)(void *context);
    bool set_deferred_cancel(void *context, u64 token, deferred_cancel_callback callback, const khandle &owner,
                             deferred_context_lifetime_callback retain_context = nullptr,
                             deferred_context_lifetime_callback release_context = nullptr);
    void clear_deferred_cancel(void *context, u64 token);
    void clear_queue_owner();
    bool cancellation_requested() const;
    bool execution_interrupted() const;
    void mark_dispatch_deferred();
    void clear_dispatch_deferred();
    bool dispatch_deferred() const;
    void set_execution_wait_queue(task::wait_queue_t *queue);
    void clear_execution_wait_queue(task::wait_queue_t *queue);
    bool cancel(protocol_state *queue_owner);
    na_status_t arm_deadline(const handle_t<invocation_state> &self);
    void expire_deadline();
    void deadline_fired();
    void close_client();
    void abandon_responder();
    bool consume_responder();
    bool reserve_result_budget();

    // Adapter callbacks used by the transport-neutral invocation core. They
    // wake kernel wait queues and perform the protocol-queue removal without
    // exposing either type to the shared library.
    void notify_core_waiters();
    void notify_readiness();
    void invocation_object_created(invocation_object *object);
    void invocation_object_destroyed(invocation_object *object);
    void responder_object_created(responder_object *object);
    void responder_object_destroyed(responder_object *object);
    void wake_core_execution();
    bool remove_queued_from_core();
    void record_result_delivery(u64 bytes, u64 capabilities);

    static std::uint8_t *allocate_reply_payload(u64 size);
    static void free_reply_payload(std::uint8_t *ptr, u64 size);

    bool complete_reply(freelibcxx::vector<byte> &&bytes, capability::transfer_record_list &&resources,
                        i64 protocol_error = 0, task::resource_table_t *source_resources = nullptr);
    bool complete_reply(freelibcxx::vector<byte> &bytes, capability::transfer_record_list &resources,
                        i64 protocol_error = 0, task::resource_table_t *source_resources = nullptr);
    bool complete_reply_span(const byte *data, u64 size, capability::transfer_record_list &resources,
                             i64 protocol_error = 0, task::resource_table_t *source_resources = nullptr);
    bool complete_reply_adopt(std::uint8_t *owned_bytes, u64 size, capability::transfer_record_list &resources,
                              i64 protocol_error = 0, task::resource_table_t *source_resources = nullptr);
    bool complete_failure(na_execution_outcome_t outcome, na_outcome_reason_t reason, i64 protocol_error = 0);
    bool complete_not_delivered(na_outcome_reason_t reason);
    bool deadline_expired(bool dispatched_unknown);
    bool response_within_limits(u64 bytes, u64 resources) const;

    na_status_t claim_result(na_result_frame_t &frame, freelibcxx::vector<byte> &bytes,
                             capability::transfer_record_list &resources);
    na_status_t claim_result_peek(na_result_frame_t &frame, const byte *&bytes_ptr, u64 &byte_count,
                                  capability::transfer_record_list &resources);
    void restore_result(freelibcxx::vector<byte> &&bytes, capability::transfer_record_list &&resources);
    void restore_result_peek(capability::transfer_record_list &&resources);
    na_status_t commit_result();

    // Set by the sole kernel dispatcher before publishing a successful reply.
    // A delayed take (including a retry after EFAULT) must revalidate access.
    using delivery_check = bool (*)(const kobject &, const task::process_t &);
    void require_delivery_check(khandle owner, delivery_check check)
    {
        delivery_owner_ = std::move(owner);
        delivery_check_ = check;
    }
    bool may_deliver(const task::process_t &caller) const
    {
        return !delivery_check_ || delivery_check_(*delivery_owner_, caller);
    }

  private:
    khandle delivery_owner_;
    delivery_check delivery_check_ = nullptr;
    void record_final_metrics(bool reply, bool timed_out, u64 bytes, u64 capabilities);
    mutable lock::spinlock_t lock_;
    task::wait_queue_t wait_queue_;
    task::wait_queue_t *execution_wait_queue_ = nullptr;
    handle_t<protocol_state> queue_owner_;
    handle_t<protocol_state> metrics_owner_;
    std::atomic_uint64_t metrics_started_at_ns_{0};
    std::atomic_bool final_metrics_recorded_{false};
    bool protocol_admission_pending_ = false;
    bool protocol_admitted_ = false;
    bool pending_final_metrics_ = false;
    bool pending_final_reply_ = false;
    bool pending_final_timed_out_ = false;
    u64 pending_final_bytes_ = 0;
    u64 pending_final_capabilities_ = 0;
    handle_control *self_control_ = nullptr;
    void *deferred_cancel_context_ = nullptr;
    u64 deferred_cancel_token_ = 0;
    deferred_cancel_callback deferred_cancel_callback_ = nullptr;
    deferred_context_lifetime_callback deferred_context_release_ = nullptr;
    khandle deferred_cancel_owner_;
    bool dispatch_deferred_ = false;
    core_lock core_lock_;
    naos_ipc_lock_t core_lock_api_{};
    naos_ipc_wait_notifier_t core_notifier_api_{};
    naos_ipc_clock_t core_clock_api_{};
    naos_ipc_invocation_callbacks_t core_callbacks_{};
    alignas(16) unsigned char core_storage_[768];
    naos_ipc_invocation_t *core_ = nullptr;
    bool core_in_place_ = false;
    u64 deadline_watcher_ = 0;
    void *deadline_watch_ = nullptr;
    invocation_object *invocation_object_ = nullptr;
    responder_object *responder_object_ = nullptr;
    handle_t<protocol_state> completion_target_;
    u64 completion_token_ = 0;
    std::atomic_bool completion_enqueued_{false};

    void disarm_deadline();
    void cancel_deferred_watch();
};

class invocation_object final : public kobject
{
  public:
    explicit invocation_object(handle_t<invocation_state> state);
    ~invocation_object() override;

    static type_e type_of() { return type_e::invocation; }

    bool capability_is_unique() const override { return true; }
    void on_capability_release(capability::location where) override;
    na_signal_t capability_signals() const override;
    u64 capability_state() const override;

    invocation_state *state() { return state_.operator&(); }
    const invocation_state *state() const { return state_.operator&(); }
    handle_t<invocation_state> state_ref() const { return state_; }

  private:
    handle_t<invocation_state> state_;
};

class responder_object final : public kobject
{
  public:
    explicit responder_object(handle_t<invocation_state> state);
    ~responder_object() override;

    static type_e type_of() { return type_e::responder; }

    bool capability_is_unique() const override { return true; }
    void on_capability_release(capability::location where) override;
    na_signal_t capability_signals() const override;
    u64 capability_state() const override;

    invocation_state *state() { return state_.operator&(); }
    const invocation_state *state() const { return state_.operator&(); }
    bool consume()
    {
        if (!state_ || !state_->consume_responder())
            return false;
        consumed_ = true;
        return true;
    }

  private:
    handle_t<invocation_state> state_;
    bool consumed_;
};

struct invocation_request
{
    handle_t<invocation_state> state;
    u64 method_id = 0;
    u64 operation_deadline = 0;
    process_id caller_pid = 0;
    u32 caller_euid = 0;
    u32 caller_egid = 0;
    u32 caller_ruid = 0;
    u32 caller_rgid = 0;
    u64 caller_cred_generation = 0;
    u32 caller_cpu = ~u32{0};
    u64 metrics_enqueued_at_ns = 0;
    u64 metrics_claimed_at_ns = 0;
    task::resource_table_t *source_resources = nullptr;
    // Queue accounting must survive delivery moving resources out of this
    // request into the receiver's table.
    u64 queued_resource_count = 0;
    static constexpr u64 inline_byte_capacity = 256;
    alignas(8) byte inline_bytes[inline_byte_capacity];
    u64 inline_byte_len = 0;
    freelibcxx::vector<byte> bytes;
    capability::transfer_record_list resources;
    capability::transferred_resource responder;
    invocation_request *discard_next = nullptr;

    const byte *payload_data() const { return inline_byte_len != 0 ? inline_bytes : bytes.data(); }
    u64 payload_size() const { return inline_byte_len != 0 ? inline_byte_len : bytes.size(); }
    bool payload_empty() const { return payload_size() == 0; }

    static invocation_request *create(freelibcxx::Allocator *allocator, handle_t<invocation_state> state, u64 method_id,
                                      u64 operation_deadline, process_id caller_pid, u32 caller_cpu,
                                      u32 caller_euid = 0, u32 caller_egid = 0, u32 caller_ruid = 0,
                                      u32 caller_rgid = 0, u64 caller_cred_generation = 0);
    static void destroy(invocation_request *request);

    invocation_request(freelibcxx::Allocator *allocator, handle_t<invocation_state> state, u64 method_id,
                       u64 operation_deadline, process_id caller_pid, u32 caller_cpu, u32 caller_euid = 0,
                       u32 caller_egid = 0, u32 caller_ruid = 0, u32 caller_rgid = 0, u64 caller_cred_generation = 0)
        : state(std::move(state))
        , method_id(method_id)
        , operation_deadline(operation_deadline)
        , caller_pid(caller_pid)
        , caller_euid(caller_euid)
        , caller_egid(caller_egid)
        , caller_ruid(caller_ruid)
        , caller_rgid(caller_rgid)
        , caller_cred_generation(caller_cred_generation)
        , caller_cpu(caller_cpu)
        , bytes(allocator)
        , resources(allocator)
    {
    }

    invocation_request(const invocation_request &) = delete;
    invocation_request &operator=(const invocation_request &) = delete;
};

class protocol_state
{
  public:
    protocol_state(const na_protocol_descriptor_t &descriptor, u64 max_messages, u64 max_bytes, u64 max_resources);
    ~protocol_state();

    protocol_state(const protocol_state &) = delete;
    protocol_state &operator=(const protocol_state &) = delete;

    const na_protocol_descriptor_t &descriptor() const { return descriptor_; }
    na_signal_t signals(endpoint_role role) const;
    na_status_t enqueue(invocation_request *request, bool *queued = nullptr);
    invocation_request *remove_queued(invocation_state *state);
    na_status_t claim(invocation_request *&request);
    bool cancel_claim(invocation_request *request);
    bool commit_claim(invocation_request *request);
    bool abort_claim(invocation_request *request);
    void endpoint_acquired(endpoint_role role, capability::location where);
    void endpoint_released(endpoint_role role, capability::location where);
    void endpoint_object_created(protocol_endpoint *endpoint);
    void endpoint_object_destroyed(protocol_endpoint *endpoint);
    void notify_readiness();
    task::wait_queue_t &server_wait_queue() { return server_wait_queue_; }
    void begin_operation();
    void end_operation();
    void close_server_queue();
    void protocol_violation();
    void record_reply(u64 bytes);
    void note_bytes_copied(u64 byte_count);
    void record_capability_transfer(u64 transferred_capabilities);
    void record_receive(u32 caller_cpu, u64 transferred_capabilities);
    void record_failure(bool timed_out);
    void set_histograms_enabled(bool enabled) { metrics_histograms_enabled_.store(enabled, std::memory_order_release); }
    bool histograms_enabled() const { return metrics_histograms_enabled_.load(std::memory_order_relaxed); }
    void record_histogram(na_ipc_endpoint_histogram_kind_t kind, u64 duration_ns);
    void snapshot_metrics(na_ipc_endpoint_metrics_t &result) const;
    bool valid() const { return valid_; }

    struct completed_entry
    {
        handle_t<invocation_state> state;
        u64 token = 0;
    };
    bool register_routed_in_flight(handle_t<invocation_state> state, u64 token);
    void enqueue_completed(handle_t<invocation_state> state, u64 token);
    bool pop_completed(completed_entry &out);
    void push_completed_front(completed_entry &&entry);
    bool cancel_routed_token(u64 token);

  private:
    struct queue
    {
        queue(invocation_request **storage, u64 capacity)
            : storage(storage)
            , fifo(storage, capacity)
            , bytes(0)
            , resources(0)
        {
        }

        invocation_request **storage;
        bounded_queue<invocation_request *> fifo;
        u64 bytes;
        u64 resources;
    };

    na_protocol_descriptor_t descriptor_{};
    queue *queue_;
    u64 max_messages_;
    u64 max_bytes_;
    u64 max_resources_;
    mutable lock::spinlock_t lock_;
    std::atomic_uint64_t owners_[2];
    std::atomic_uint64_t roots_[2];
    std::atomic_uint64_t active_operations_;
    std::atomic_uint64_t active_claims_;
    bool valid_;
    bool server_closed_;
    protocol_endpoint *endpoints_[2] = {};
    std::atomic_uint64_t metric_calls_{0};
    std::atomic_uint64_t metric_replies_{0};
    std::atomic_uint64_t metric_sends_{0};
    std::atomic_uint64_t metric_receives_{0};
    std::atomic_uint64_t metric_local_calls_{0};
    std::atomic_uint64_t metric_remote_calls_{0};
    std::atomic_uint64_t metric_bytes_copied_{0};
    std::atomic_uint64_t metric_capabilities_transferred_{0};
    std::atomic_uint64_t metric_blocked_calls_{0};
    std::atomic_uint64_t metric_failed_calls_{0};
    std::atomic_uint64_t metric_timed_out_calls_{0};
    std::atomic_bool metrics_histograms_enabled_{false};
    latency_histogram histograms_[NA_IPC_ENDPOINT_METRICS_HISTOGRAM_KIND_COUNT]{};
    freelibcxx::vector<completed_entry> completed_queue_;
    freelibcxx::vector<completed_entry> routed_in_flight_;
    task::wait_queue_t server_wait_queue_;
};

na_status_t create_protocol_descriptor(task::resource_table_t &resources, const na_protocol_descriptor_t *input,
                                       na_handle_t *output);
na_status_t create_protocol_endpoint(task::resource_table_t &resources, na_handle_t descriptor,
                                     const na_protocol_endpoint_options_t *options, na_handle_t *client,
                                     na_handle_t *server);
na_status_t create_protocol_endpoint_objects(const na_protocol_descriptor_t &descriptor,
                                             const na_protocol_endpoint_options_t *options, khandle &client,
                                             khandle &server, capability::metadata &client_metadata,
                                             capability::metadata &server_metadata);
handle_t<invocation_state> submit_kernel_invocation(const khandle &target, u64 method_id,
                                                    freelibcxx::vector<byte> &&bytes,
                                                    capability::transfer_record_list &&resources);
na_status_t invoke_submit(task::resource_table_t &resources, na_handle_t target, const na_submit_frame_t *frame,
                          na_handle_t *invocation, bool oneway);
na_status_t invoke_call(task::resource_table_t &resources, na_handle_t target, na_invoke_call_frame_t *frame);
na_status_t client_take_completed(task::resource_table_t &resources, na_handle_t client, na_result_frame_t *frame,
                                  u64 *correlation_token);
na_status_t client_cancel_token(task::resource_table_t &resources, na_handle_t client, u64 correlation_token);
na_status_t receive_protocol(task::resource_table_t &resources, na_handle_t endpoint,
                             na_channel_receive_frame_t *frame);
na_status_t reply_recv_protocol(task::resource_table_t &resources, na_handle_t endpoint, na_reply_recv_frame_t *frame);
na_status_t invocation_cancel(task::resource_table_t &resources, na_handle_t invocation);
na_status_t invocation_take_result(task::resource_table_t &resources, na_handle_t invocation, na_result_frame_t *frame);
na_status_t responder_reply(task::resource_table_t &resources, na_handle_t responder, const na_reply_frame_t *frame);
na_status_t responder_fail(task::resource_table_t &resources, na_handle_t responder, const na_fail_frame_t *frame);

void init_kernel_dispatch_worker();

} // namespace naos::ipc
