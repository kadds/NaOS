#include <naos/ipc_core.h>

#include <atomic>
#include <cassert>
#include <cstdlib>
#include <cstring>
#include <thread>

namespace
{
std::atomic_uint allocations{0};

void *allocate(void *, std::size_t size, std::size_t alignment)
{
    allocations.fetch_add(1, std::memory_order_relaxed);
    alignment = alignment < sizeof(void *) ? sizeof(void *) : alignment;
    void *pointer = nullptr;
    return ::posix_memalign(&pointer, alignment, size) == 0 ? pointer : nullptr;
}

void deallocate(void *, void *pointer, std::size_t, std::size_t) { std::free(pointer); }

void lock_acquire(void *context)
{
    auto &lock = *static_cast<std::atomic_flag *>(context);
    while (lock.test_and_set(std::memory_order_acquire))
        std::this_thread::yield();
}

void lock_release(void *context) { static_cast<std::atomic_flag *>(context)->clear(std::memory_order_release); }

void notify(void *context) { static_cast<std::atomic_uint *>(context)->fetch_add(1, std::memory_order_relaxed); }

naos_ipc_status_t validate_waitable(void *, std::uint64_t handle)
{
    return handle == 0 ? NAOS_IPC_STATUS_INVALID_HANDLE : NAOS_IPC_STATUS_OK;
}

void release_resource(void *context, void *value)
{
    static_cast<std::atomic_uint *>(context)->fetch_add(1, std::memory_order_relaxed);
    std::free(value);
}

struct visit_result
{
    std::uint8_t values[8]{};
    std::size_t count = 0;
};

struct resource_visit_result
{
    std::size_t count = 0;
    std::uint64_t value = 0;
};

void collect_message(void *context, naos_ipc_message_t *message);

void collect_resource(void *context, std::uint64_t index, void *, void *value)
{
    auto &result = *static_cast<resource_visit_result *>(context);
    assert(index == 0);
    assert(result.count == 0);
    result.count++;
    result.value = *static_cast<std::uint64_t *>(value);
}

void ignore_resource(void *, std::uint64_t, void *, void *) {}

void collect_message_resources(void *context, naos_ipc_message_t *message)
{
    collect_message(context, message);
    naos_ipc_message_visit_resources(message, ignore_resource, nullptr);
}

void collect_message(void *context, naos_ipc_message_t *message)
{
    auto &result = *static_cast<visit_result *>(context);
    assert(result.count < sizeof(result.values));
    assert(naos_ipc_message_byte_count(message) == 1);
    result.values[result.count++] = naos_ipc_message_const_bytes(message)[0];
}

naos_ipc_message_t *create_marked_message(naos_ipc_channel_t *channel, std::uint8_t marker)
{
    auto *message = naos_ipc_message_create(channel, 1, 0);
    assert(message != nullptr);
    naos_ipc_message_bytes(message)[0] = marker;
    return message;
}

naos_ipc_message_t *create_marked_resource_message(naos_ipc_channel_t *channel, std::uint8_t marker,
                                                   std::atomic_uint &released)
{
    auto *message = naos_ipc_message_create(channel, 1, 1);
    assert(message != nullptr);
    naos_ipc_message_bytes(message)[0] = marker;
    auto *token = static_cast<std::uint64_t *>(std::malloc(sizeof(std::uint64_t)));
    assert(token != nullptr);
    *token = marker;
    naos_ipc_resource_t resource{&released, token, release_resource};
    assert(naos_ipc_channel_enqueue(channel, 0, message, &resource, 1, 0) == NAOS_IPC_STATUS_OK);
    assert(!naos_ipc_resource_valid(&resource));
    return message;
}

void drain_side(naos_ipc_channel_t *channel, std::uint8_t side)
{
    naos_ipc_message_t *message = nullptr;
    while (naos_ipc_channel_claim_receive(channel, side, &message) == NAOS_IPC_STATUS_OK)
    {
        assert(naos_ipc_channel_commit_receive(channel, side, message) != 0);
        naos_ipc_message_destroy(message);
    }
}

naos_ipc_allocator_t allocator_api{nullptr, allocate, deallocate};
} // namespace

int main()
{
    std::atomic_flag domain_lock = ATOMIC_FLAG_INIT;
    std::atomic_flag channel_lock = ATOMIC_FLAG_INIT;
    std::atomic_uint notifications{0};
    naos_ipc_lock_t domain_lock_api{&domain_lock, lock_acquire, lock_release};
    naos_ipc_lock_t channel_lock_api{&channel_lock, lock_acquire, lock_release};
    naos_ipc_wait_notifier_t notifier{&notifications, notify};
    naos_ipc_handle_table_t handles{nullptr, validate_waitable, nullptr, nullptr, nullptr};

    naos_ipc_domain_config_t domain_config{&allocator_api, &domain_lock_api, 128, 4096, 128};
    auto *domain = naos_ipc_domain_create(&domain_config);
    assert(domain != nullptr);
    naos_ipc_channel_config_t channel_config{
        domain, &allocator_api, &allocator_api, &channel_lock_api, &notifier, nullptr, &handles, 8, 128, 4};
    auto *channel = naos_ipc_channel_create(&channel_config);
    assert(channel != nullptr);
    naos_ipc_channel_side_reference_acquired(channel, 0);
    naos_ipc_channel_side_reference_acquired(channel, 1);

    naos_ipc_channel_visit_cursor_t empty_cursor{};
    visit_result empty_result{};
    int visit_complete = 0;
    int visit_restart_required = 0;
    assert(naos_ipc_channel_visit_queued_messages_bounded(channel, 0, &empty_cursor, 0, collect_message, &empty_result,
                                                          &visit_complete,
                                                          &visit_restart_required) == NAOS_IPC_STATUS_INVALID_ARGUMENT);
    assert(empty_cursor.resource_generation == 0 && empty_cursor.next_sequence == 0 && empty_cursor.end_sequence == 0);
    assert(visit_complete == 0 && visit_restart_required == 0);
    auto allocation_count_before_visit = allocations.load(std::memory_order_relaxed);
    assert(naos_ipc_channel_visit_queued_messages_bounded(channel, 0, &empty_cursor, 4, collect_message, &empty_result,
                                                          &visit_complete,
                                                          &visit_restart_required) == NAOS_IPC_STATUS_OK);
    assert(visit_complete != 0 && visit_restart_required == 0 && empty_result.count == 0);
    assert(allocations.load(std::memory_order_relaxed) == allocation_count_before_visit);

    auto *message = naos_ipc_message_create(channel, 4, 1);
    assert(message != nullptr);
    std::memcpy(naos_ipc_message_bytes(message), "test", 4);
    auto *token = static_cast<std::uint64_t *>(std::malloc(sizeof(std::uint64_t)));
    assert(token != nullptr);
    *token = 42;
    naos_ipc_resource_t resource{nullptr, token, nullptr};
    std::atomic_uint released{0};
    resource.context = &released;
    resource.release = release_resource;
    assert(naos_ipc_channel_enqueue(channel, 0, message, &resource, 1, 0) == NAOS_IPC_STATUS_OK);
    assert(!naos_ipc_resource_valid(&resource));

    naos_ipc_message_t *received = nullptr;
    assert(naos_ipc_channel_claim_receive(channel, 1, &received) == NAOS_IPC_STATUS_OK);
    assert(received != nullptr);
    assert(naos_ipc_message_byte_count(received) == 4);
    naos_ipc_resource_t received_resource{};
    assert(naos_ipc_message_take_resource(received, 0, &received_resource) == NAOS_IPC_STATUS_OK);
    assert(*static_cast<std::uint64_t *>(received_resource.value) == 42);
    naos_ipc_resource_reset(&received_resource);
    assert(naos_ipc_channel_commit_receive(channel, 1, received) != 0);
    naos_ipc_message_destroy(received);
    assert(released == 1);

    auto *first = naos_ipc_message_create(channel, 1, 0);
    auto *second = naos_ipc_message_create(channel, 1, 0);
    auto *third = naos_ipc_message_create(channel, 1, 0);
    assert(first != nullptr && second != nullptr && third != nullptr);
    assert(naos_ipc_channel_enqueue(channel, 0, first, nullptr, 0, 2) == NAOS_IPC_STATUS_OK);
    assert(naos_ipc_channel_enqueue(channel, 0, second, nullptr, 0, 2) == NAOS_IPC_STATUS_OK);
    assert(naos_ipc_channel_enqueue(channel, 0, third, nullptr, 0, 2) == NAOS_IPC_STATUS_WOULD_BLOCK);
    naos_ipc_message_destroy(third);
    assert(naos_ipc_channel_claim_receive(channel, 1, &received) == NAOS_IPC_STATUS_OK);
    assert(naos_ipc_channel_cancel_receive(channel, 1, received) != 0);
    assert(naos_ipc_channel_claim_receive(channel, 1, &received) == NAOS_IPC_STATUS_OK);
    assert(naos_ipc_channel_commit_receive(channel, 1, received) != 0);
    naos_ipc_message_destroy(received);
    assert(naos_ipc_channel_claim_receive(channel, 1, &received) == NAOS_IPC_STATUS_OK);
    assert(naos_ipc_channel_commit_receive(channel, 1, received) != 0);
    naos_ipc_message_destroy(received);

    const std::uint8_t side_one_markers[] = {10, 11, 12, 13};
    for (const auto marker : side_one_markers)
        assert(naos_ipc_channel_enqueue(channel, 0, create_marked_message(channel, marker), nullptr, 0, 0) ==
               NAOS_IPC_STATUS_OK);
    const std::uint8_t side_zero_markers[] = {20, 21};
    for (const auto marker : side_zero_markers)
        assert(naos_ipc_channel_enqueue(channel, 1, create_marked_message(channel, marker), nullptr, 0, 0) ==
               NAOS_IPC_STATUS_OK);

    naos_ipc_channel_visit_cursor_t side_one_cursor{};
    visit_result side_one_result{};
    allocation_count_before_visit = allocations.load(std::memory_order_relaxed);
    assert(naos_ipc_channel_visit_queued_messages_bounded(channel, 1, &side_one_cursor, 2, collect_message,
                                                          &side_one_result, &visit_complete,
                                                          &visit_restart_required) == NAOS_IPC_STATUS_OK);
    assert(visit_complete == 0 && visit_restart_required == 0 && side_one_result.count == 2);
    assert(side_one_result.values[0] == 10 && side_one_result.values[1] == 11);
    assert(allocations.load(std::memory_order_relaxed) == allocation_count_before_visit);
    assert(naos_ipc_channel_visit_queued_messages_bounded(channel, 1, &side_one_cursor, 2, collect_message,
                                                          &side_one_result, &visit_complete,
                                                          &visit_restart_required) == NAOS_IPC_STATUS_OK);
    assert(visit_complete != 0 && visit_restart_required == 0 && side_one_result.count == 4);
    assert(side_one_result.values[2] == 12 && side_one_result.values[3] == 13);

    naos_ipc_channel_visit_cursor_t side_zero_cursor{};
    visit_result side_zero_result{};
    assert(naos_ipc_channel_visit_queued_messages_bounded(channel, 0, &side_zero_cursor, 1, collect_message,
                                                          &side_zero_result, &visit_complete,
                                                          &visit_restart_required) == NAOS_IPC_STATUS_OK);
    assert(visit_complete == 0 && side_zero_result.count == 1 && side_zero_result.values[0] == 20);
    assert(naos_ipc_channel_visit_queued_messages_bounded(channel, 0, &side_zero_cursor, 1, collect_message,
                                                          &side_zero_result, &visit_complete,
                                                          &visit_restart_required) == NAOS_IPC_STATUS_OK);
    assert(visit_complete != 0 && side_zero_result.count == 2 && side_zero_result.values[1] == 21);

    naos_ipc_channel_visit_cursor_t byte_enqueue_cursor{};
    visit_result byte_enqueue_result{};
    assert(naos_ipc_channel_visit_queued_messages_bounded(channel, 1, &byte_enqueue_cursor, 1, collect_message,
                                                          &byte_enqueue_result, &visit_complete,
                                                          &visit_restart_required) == NAOS_IPC_STATUS_OK);
    assert(visit_complete == 0 && byte_enqueue_result.count == 1);
    assert(naos_ipc_channel_enqueue(channel, 0, create_marked_message(channel, 14), nullptr, 0, 0) ==
           NAOS_IPC_STATUS_OK);
    assert(naos_ipc_channel_visit_queued_messages_bounded(channel, 1, &byte_enqueue_cursor, 1, collect_message,
                                                          &byte_enqueue_result, &visit_complete,
                                                          &visit_restart_required) == NAOS_IPC_STATUS_OK);
    assert(visit_restart_required == 0 && visit_complete == 0 && byte_enqueue_result.count == 2);

    naos_ipc_channel_visit_cursor_t byte_dequeue_cursor{};
    visit_result byte_dequeue_result{};
    assert(naos_ipc_channel_visit_queued_messages_bounded(channel, 1, &byte_dequeue_cursor, 1, collect_message,
                                                          &byte_dequeue_result, &visit_complete,
                                                          &visit_restart_required) == NAOS_IPC_STATUS_OK);
    assert(visit_complete == 0 && byte_dequeue_result.count == 1);
    assert(naos_ipc_channel_claim_receive(channel, 1, &received) == NAOS_IPC_STATUS_OK);
    assert(naos_ipc_channel_commit_receive(channel, 1, received) != 0);
    naos_ipc_message_destroy(received);
    assert(naos_ipc_channel_visit_queued_messages_bounded(channel, 1, &byte_dequeue_cursor, 1, collect_message,
                                                          &byte_dequeue_result, &visit_complete,
                                                          &visit_restart_required) == NAOS_IPC_STATUS_OK);
    assert(visit_restart_required == 0 && visit_complete == 0 && byte_dequeue_result.count == 2);

    drain_side(channel, 1);
    drain_side(channel, 0);

    std::atomic_uint bounded_releases{0};
    assert(naos_ipc_channel_enqueue(channel, 0, create_marked_message(channel, 30), nullptr, 0, 0) ==
           NAOS_IPC_STATUS_OK);
    assert(naos_ipc_channel_enqueue(channel, 0, create_marked_message(channel, 31), nullptr, 0, 0) ==
           NAOS_IPC_STATUS_OK);
    create_marked_resource_message(channel, 99, bounded_releases);
    naos_ipc_channel_visit_cursor_t byte_churn_cursor{};
    visit_result byte_churn_result{};
    assert(naos_ipc_channel_visit_queued_messages_bounded(channel, 1, &byte_churn_cursor, 1, collect_message,
                                                          &byte_churn_result, &visit_complete,
                                                          &visit_restart_required) == NAOS_IPC_STATUS_OK);
    assert(visit_complete == 0 && byte_churn_result.count == 1 && byte_churn_result.values[0] == 30);
    for (unsigned index = 0; index < 2; index++)
    {
        assert(naos_ipc_channel_claim_receive(channel, 1, &received) == NAOS_IPC_STATUS_OK);
        assert(naos_ipc_channel_commit_receive(channel, 1, received) != 0);
        naos_ipc_message_destroy(received);
    }
    assert(naos_ipc_channel_enqueue(channel, 0, create_marked_message(channel, 32), nullptr, 0, 0) ==
           NAOS_IPC_STATUS_OK);
    assert(naos_ipc_channel_visit_queued_messages_bounded(channel, 1, &byte_churn_cursor, 1, collect_message,
                                                          &byte_churn_result, &visit_complete,
                                                          &visit_restart_required) == NAOS_IPC_STATUS_OK);
    assert(visit_restart_required == 0 && visit_complete != 0 && byte_churn_result.count == 2);
    assert(byte_churn_result.values[1] == 99);
    drain_side(channel, 1);
    assert(bounded_releases == 1);

    assert(naos_ipc_channel_enqueue(channel, 0, create_marked_message(channel, 40), nullptr, 0, 0) ==
           NAOS_IPC_STATUS_OK);
    naos_ipc_channel_visit_cursor_t resource_restart_cursor{};
    visit_result resource_restart_result{};
    assert(naos_ipc_channel_visit_queued_messages_bounded(channel, 1, &resource_restart_cursor, 1, collect_message,
                                                          &resource_restart_result, &visit_complete,
                                                          &visit_restart_required) == NAOS_IPC_STATUS_OK);
    assert(visit_complete != 0 && resource_restart_result.count == 1);
    create_marked_resource_message(channel, 41, bounded_releases);
    assert(naos_ipc_channel_visit_queued_messages_bounded(channel, 1, &resource_restart_cursor, 1, collect_message,
                                                          &resource_restart_result, &visit_complete,
                                                          &visit_restart_required) == NAOS_IPC_STATUS_OK);
    assert(visit_restart_required != 0 && visit_complete == 0 && resource_restart_result.count == 1);
    resource_restart_result.count = 0;
    assert(naos_ipc_channel_visit_queued_messages_bounded(channel, 1, &resource_restart_cursor, 4, collect_message,
                                                          &resource_restart_result, &visit_complete,
                                                          &visit_restart_required) == NAOS_IPC_STATUS_OK);
    assert(visit_restart_required == 0 && visit_complete != 0 && resource_restart_result.count == 2);
    assert(resource_restart_result.values[0] == 40 && resource_restart_result.values[1] == 41);
    drain_side(channel, 1);
    assert(bounded_releases == 2);

    create_marked_resource_message(channel, 50, bounded_releases);
    naos_ipc_channel_visit_cursor_t resource_dequeue_cursor{};
    visit_result resource_dequeue_result{};
    assert(naos_ipc_channel_visit_queued_messages_bounded(channel, 1, &resource_dequeue_cursor, 1, collect_message,
                                                          &resource_dequeue_result, &visit_complete,
                                                          &visit_restart_required) == NAOS_IPC_STATUS_OK);
    assert(visit_complete != 0 && resource_dequeue_result.count == 1 && resource_dequeue_result.values[0] == 50);
    assert(naos_ipc_channel_claim_receive(channel, 1, &received) == NAOS_IPC_STATUS_OK);
    assert(naos_ipc_channel_commit_receive(channel, 1, received) != 0);
    naos_ipc_message_destroy(received);
    assert(naos_ipc_channel_visit_queued_messages_bounded(channel, 1, &resource_dequeue_cursor, 1, collect_message,
                                                          &resource_dequeue_result, &visit_complete,
                                                          &visit_restart_required) == NAOS_IPC_STATUS_OK);
    assert(visit_restart_required != 0 && visit_complete == 0 && resource_dequeue_result.count == 1);
    assert(bounded_releases == 3);

    auto *mutable_resource_message = create_marked_resource_message(channel, 60, bounded_releases);
    naos_ipc_channel_visit_cursor_t slot_mutation_cursor{};
    visit_result slot_mutation_result{};
    assert(naos_ipc_channel_visit_queued_messages_bounded(
               channel, 1, &slot_mutation_cursor, 1, collect_message_resources, &slot_mutation_result, &visit_complete,
               &visit_restart_required) == NAOS_IPC_STATUS_OK);
    assert(visit_complete != 0 && slot_mutation_result.count == 1 && slot_mutation_result.values[0] == 60);
    resource_visit_result visited_resource{};
    naos_ipc_message_visit_resources(mutable_resource_message, collect_resource, &visited_resource);
    assert(visited_resource.count == 1 && visited_resource.value == 60);
    naos_ipc_resource_t taken_resource{};
    assert(naos_ipc_message_take_resource(mutable_resource_message, 0, &taken_resource) == NAOS_IPC_STATUS_OK);
    assert(naos_ipc_channel_visit_queued_messages_bounded(channel, 1, &slot_mutation_cursor, 1, collect_message,
                                                          &slot_mutation_result, &visit_complete,
                                                          &visit_restart_required) == NAOS_IPC_STATUS_OK);
    assert(visit_restart_required != 0 && visit_complete == 0);
    assert(naos_ipc_message_restore_resource(mutable_resource_message, 0, &taken_resource) == NAOS_IPC_STATUS_OK);
    assert(!naos_ipc_resource_valid(&taken_resource));
    assert(naos_ipc_channel_visit_queued_messages_bounded(channel, 1, &slot_mutation_cursor, 1, collect_message,
                                                          &slot_mutation_result, &visit_complete,
                                                          &visit_restart_required) == NAOS_IPC_STATUS_OK);
    assert(visit_restart_required != 0 && visit_complete == 0);
    drain_side(channel, 1);
    assert(bounded_releases == 4);

    constexpr unsigned concurrent_messages = 32;
    std::atomic_uint received_count{0};
    std::thread producer([&] {
        for (unsigned i = 0; i < concurrent_messages; i++)
        {
            auto *value = naos_ipc_message_create(channel, 0, 0);
            assert(value != nullptr);
            while (naos_ipc_channel_enqueue(channel, 0, value, nullptr, 0, 0) == NAOS_IPC_STATUS_WOULD_BLOCK)
                std::this_thread::yield();
        }
    });
    std::thread consumer([&] {
        while (received_count.load(std::memory_order_relaxed) != concurrent_messages)
        {
            naos_ipc_message_t *value = nullptr;
            if (naos_ipc_channel_claim_receive(channel, 1, &value) != NAOS_IPC_STATUS_OK)
            {
                std::this_thread::yield();
                continue;
            }
            assert(naos_ipc_channel_commit_receive(channel, 1, value) != 0);
            naos_ipc_message_destroy(value);
            received_count.fetch_add(1, std::memory_order_relaxed);
        }
    });
    producer.join();
    consumer.join();

    const std::uint64_t wait_values[] = {1, 2};
    assert(naos_ipc_validate_wait_set(&handles, wait_values, 2) == NAOS_IPC_STATUS_OK);
    const std::uint64_t invalid_wait_values[] = {0};
    assert(naos_ipc_validate_wait_set(&handles, invalid_wait_values, 1) == NAOS_IPC_STATUS_INVALID_HANDLE);
    naos_ipc_channel_side_reference_released(channel, 0);
    assert((naos_ipc_channel_signals(channel, 1) & NAOS_IPC_SIGNAL_PEER_CLOSED) != 0);
    naos_ipc_channel_side_reference_released(channel, 1);
    naos_ipc_channel_destroy(channel);
    naos_ipc_domain_destroy(domain);
}
