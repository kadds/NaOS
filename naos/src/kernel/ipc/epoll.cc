#include "kernel/ipc/epoll.hpp"

#include "kernel/ipc/channel.hpp"
#include "kernel/mm/new.hpp"
#include "kernel/resource.hpp"
#include "kernel/ucontext.hpp"

#include <utility>

namespace naos::ipc
{
constexpr u64 event_mask = NA_EPOLL_EVENT_READABLE | NA_EPOLL_EVENT_WRITABLE;
constexpr u64 allowed_registration_bits =
    event_mask | NA_EPOLL_EVENT_ERROR | NA_EPOLL_EVENT_HANGUP | NA_EPOLL_EVENT_EDGE_TRIGGERED;
constexpr u8 index_empty = 0;
constexpr u8 index_used = 1;
constexpr u8 index_tombstone = 2;
// Synchronous wait helpers commonly create an epoll for a single handle.
// Start small for that case; the open-addressed indexes grow on demand for
// long-lived selectors that watch many handles.
constexpr u64 initial_handle_index_capacity = 8;

u64 handle_hash(na_handle_t handle)
{
    u64 value = static_cast<u64>(handle);
    value ^= value >> 30;
    value *= 0xbf58476d1ce4e5b9ULL;
    value ^= value >> 27;
    value *= 0x94d049bb133111ebULL;
    value ^= value >> 31;
    return value;
}

u64 epoll::observed_events(const khandle &target)
{
    if (!target)
        return NA_EPOLL_EVENT_ERROR | NA_EPOLL_EVENT_HANGUP;
    const auto signals = target->capability_signals();
    u64 events = 0;
    if ((signals & (NA_SIGNAL_READABLE | NA_SIGNAL_COMPLETED)) != 0)
        events |= NA_EPOLL_EVENT_READABLE;
    if ((signals & NA_SIGNAL_WRITABLE) != 0)
        events |= NA_EPOLL_EVENT_WRITABLE;
    if ((signals & NA_SIGNAL_PEER_CLOSED) != 0)
        events |= NA_EPOLL_EVENT_HANGUP;
    if ((signals & NA_SIGNAL_OBJECT_REVOKED) != 0)
        events |= NA_EPOLL_EVENT_ERROR | NA_EPOLL_EVENT_HANGUP;
    if ((signals & NA_SIGNAL_CANCEL_REQUESTED) != 0)
        events |= NA_EPOLL_EVENT_ERROR;
    return events;
}

u64 epoll::visible_events(const registration &registration, u64 observed)
{
    const u64 requested = registration.event.events;
    return (observed & event_mask & requested) | (observed & (NA_EPOLL_EVENT_ERROR | NA_EPOLL_EVENT_HANGUP));
}

bool epoll::target_events(const registration &registration, u64 &events)
{
    events = observed_events(registration.target);
    return true;
}

epoll::epoll()
    : kobject(type_e::epoll)
    , registration_chunks_(memory::MemoryAllocatorV)
{
    // Keep only the chunk directory and first slot chunk resident initially.
    // Further chunks are allocated by EPOLL_CTL_ADD before taking lock_.
    registration_chunks_.ensure(max_registration_chunks);
    if (registration_chunks_.capacity() < max_registration_chunks)
        return;
    registration_chunks_.expand(max_registration_chunks, static_cast<registration_chunk *>(nullptr));
    handle_index_ = memory::MemoryAllocatorV->NewArray<handle_index_entry>(initial_handle_index_capacity);
    if (handle_index_ == nullptr)
        return;
    handle_index_capacity_ = initial_handle_index_capacity;
    watcher_index_ = memory::MemoryAllocatorV->NewArray<handle_index_entry>(initial_handle_index_capacity);
    if (watcher_index_ == nullptr)
        return;
    watcher_index_capacity_ = initial_handle_index_capacity;
    registration_chunk *initial_chunk = allocate_registration_chunk();
    if (initial_chunk == nullptr)
        return;
    registration_chunks_[0] = initial_chunk;
    registration_chunk_count_ = 1;
    registration_count_ = initial_chunk->size();
    for (u64 index = 0; index < registration_count_; index++)
        (*initial_chunk)[index].free_next = index + 1 < registration_count_ ? index + 1 : invalid_slot;
    free_registration_head_ = registration_count_ == 0 ? invalid_slot : 0;
    initialized_ = registration_count_ != 0;
}

epoll::~epoll()
{
    {
        uctx::RawSpinLockUninterruptibleContext guard(lock_);
        for (u64 index = 0; index < registration_count_; index++)
            registration_at_locked(index).in_use = false;
        ready_head_ = invalid_slot;
        ready_tail_ = invalid_slot;
        ready_count_ = 0;
    }

    // Detach one watcher at a time. This needs no temporary storage and keeps
    // every target/token pair intact even when the system is low on memory.
    for (u64 index = 0; index < registration_count_; index++)
    {
        khandle target;
        u64 token = 0;
        {
            uctx::RawSpinLockUninterruptibleContext guard(lock_);
            registration &slot = registration_at_locked(index);
            target = std::move(slot.target);
            token = slot.watcher_token;
            slot.queued = false;
            slot.retiring = false;
        }
        if (target)
            target->remove_readiness_watcher(this, token);
    }
    for (u64 index = 0; index < registration_chunk_count_; index++)
        memory::MemoryAllocatorV->Delete(registration_chunks_[index]);
    registration_chunks_.clear();
    memory::MemoryAllocatorV->DeleteArray(handle_index_capacity_, handle_index_);
    handle_index_ = nullptr;
    handle_index_capacity_ = 0;
    memory::MemoryAllocatorV->DeleteArray(watcher_index_capacity_, watcher_index_);
    watcher_index_ = nullptr;
    watcher_index_capacity_ = 0;
    wait_queue_.do_wake_up();
}

void epoll::notify() { wait_queue_.do_wake_up(); }

u64 epoll::find_registration_locked(na_handle_t handle) const { return find_handle_index(handle); }

u64 epoll::find_handle_index(na_handle_t handle) const
{
    if (handle_index_ == nullptr || handle_index_capacity_ == 0)
        return invalid_slot;
    const u64 mask = handle_index_capacity_ - 1;
    u64 index = handle_hash(handle) & mask;
    for (u64 probe = 0; probe < handle_index_capacity_; probe++)
    {
        const handle_index_entry &entry = handle_index_[index];
        if (entry.state == index_empty)
            return invalid_slot;
        if (entry.state == index_used && entry.key == handle)
            return entry.slot;
        index = (index + 1) & mask;
    }
    return invalid_slot;
}

void epoll::insert_handle_index_locked(na_handle_t handle, u64 slot)
{
    CXXASSERT(handle_index_ != nullptr && handle_index_capacity_ != 0);
    const u64 mask = handle_index_capacity_ - 1;
    u64 index = handle_hash(handle) & mask;
    u64 first_tombstone = invalid_slot;
    for (u64 probe = 0; probe < handle_index_capacity_; probe++)
    {
        handle_index_entry &entry = handle_index_[index];
        if (entry.state == index_used && entry.key == handle)
        {
            entry.slot = slot;
            return;
        }
        if (entry.state == index_tombstone && first_tombstone == invalid_slot)
            first_tombstone = index;
        if (entry.state == index_empty)
        {
            if (first_tombstone != invalid_slot)
            {
                index = first_tombstone;
                CXXASSERT(handle_index_[index].state == index_tombstone);
                handle_index_tombstones_--;
            }
            handle_index_[index] = handle_index_entry{handle, slot, index_used};
            handle_index_size_++;
            return;
        }
        index = (index + 1) & mask;
    }
    CXXASSERT(first_tombstone != invalid_slot);
    if (first_tombstone != invalid_slot)
    {
        handle_index_[first_tombstone] = handle_index_entry{handle, slot, index_used};
        handle_index_size_++;
        handle_index_tombstones_--;
    }
}

void epoll::remove_handle_index_locked(na_handle_t handle)
{
    if (handle_index_ == nullptr || handle_index_capacity_ == 0)
        return;
    const u64 mask = handle_index_capacity_ - 1;
    u64 index = handle_hash(handle) & mask;
    for (u64 probe = 0; probe < handle_index_capacity_; probe++)
    {
        handle_index_entry &entry = handle_index_[index];
        if (entry.state == index_empty)
            return;
        if (entry.state == index_used && entry.key == handle)
        {
            entry.state = index_tombstone;
            entry.slot = invalid_slot;
            handle_index_size_--;
            handle_index_tombstones_++;
            return;
        }
        index = (index + 1) & mask;
    }
}

bool epoll::ensure_handle_index_capacity(na_handle_t handle)
{
    u64 current_count = 0;
    u64 current_capacity = 0;
    bool compact_tombstones = false;
    {
        uctx::RawSpinLockUninterruptibleContext guard(lock_);
        if (find_registration_locked(handle) != invalid_slot)
            return true;
        current_count = handle_index_size_;
        current_capacity = handle_index_capacity_;
        if (current_count == static_cast<u64>(-1))
            return false;
        const u64 required_count = current_count + 1;
        const u64 half_capacity = current_capacity / 2;
        const bool tombstones_fit_without_rehash =
            current_count <= half_capacity && handle_index_tombstones_ < half_capacity - current_count;
        if (current_capacity != 0 && tombstones_fit_without_rehash && required_count <= half_capacity)
            return true;
        compact_tombstones = current_capacity != 0 && required_count <= half_capacity;
    }

    const u64 maximum_capacity = 1ULL << 18;
    u64 new_capacity = current_capacity;
    if (!compact_tombstones)
    {
        new_capacity = current_capacity == 0 ? initial_handle_index_capacity : current_capacity;
        const u64 required_count = current_count + 1;
        while (required_count > new_capacity / 2)
        {
            if (new_capacity >= maximum_capacity)
                return false;
            new_capacity *= 2;
        }
        if (new_capacity > maximum_capacity)
            return false;
    }
    handle_index_entry *candidate = memory::MemoryAllocatorV->NewArray<handle_index_entry>(new_capacity);
    if (candidate == nullptr)
        return false;

    // EPOLL_CTL operations are serialized by registration_growth_lock_. The
    // readiness callback never consults this index, so the existing table is
    // stable while we rehash into the candidate outside lock_.
    for (u64 entry_index = 0; entry_index < current_capacity; entry_index++)
    {
        const handle_index_entry &entry = handle_index_[entry_index];
        if (entry.state != index_used)
            continue;
        const u64 mask = new_capacity - 1;
        u64 index = handle_hash(entry.key) & mask;
        while (candidate[index].state == index_used)
            index = (index + 1) & mask;
        candidate[index] = entry;
    }

    handle_index_entry *old_index = nullptr;
    u64 old_capacity = 0;
    {
        uctx::RawSpinLockUninterruptibleContext guard(lock_);
        old_index = handle_index_;
        old_capacity = handle_index_capacity_;
        handle_index_ = candidate;
        handle_index_capacity_ = new_capacity;
        handle_index_tombstones_ = 0;
    }
    memory::MemoryAllocatorV->DeleteArray(old_capacity, old_index);
    return true;
}

u64 epoll::find_watcher_index(u64 token) const
{
    if (watcher_index_ == nullptr || watcher_index_capacity_ == 0)
        return invalid_slot;
    const u64 mask = watcher_index_capacity_ - 1;
    u64 index = handle_hash(token) & mask;
    for (u64 probe = 0; probe < watcher_index_capacity_; probe++)
    {
        const handle_index_entry &entry = watcher_index_[index];
        if (entry.state == index_empty)
            return invalid_slot;
        if (entry.state == index_used && entry.key == token)
            return entry.slot;
        index = (index + 1) & mask;
    }
    return invalid_slot;
}

void epoll::insert_watcher_index_locked(u64 token, u64 slot)
{
    CXXASSERT(watcher_index_ != nullptr && watcher_index_capacity_ != 0);
    const u64 mask = watcher_index_capacity_ - 1;
    u64 index = handle_hash(token) & mask;
    u64 first_tombstone = invalid_slot;
    for (u64 probe = 0; probe < watcher_index_capacity_; probe++)
    {
        handle_index_entry &entry = watcher_index_[index];
        if (entry.state == index_used && entry.key == token)
        {
            entry.slot = slot;
            return;
        }
        if (entry.state == index_tombstone && first_tombstone == invalid_slot)
            first_tombstone = index;
        if (entry.state == index_empty)
        {
            if (first_tombstone != invalid_slot)
            {
                index = first_tombstone;
                watcher_index_tombstones_--;
            }
            watcher_index_[index] = handle_index_entry{token, slot, index_used};
            watcher_index_size_++;
            return;
        }
        index = (index + 1) & mask;
    }
    CXXASSERT(first_tombstone != invalid_slot);
    if (first_tombstone != invalid_slot)
    {
        watcher_index_[first_tombstone] = handle_index_entry{token, slot, index_used};
        watcher_index_size_++;
        watcher_index_tombstones_--;
    }
}

void epoll::remove_watcher_index_locked(u64 token)
{
    if (watcher_index_ == nullptr || watcher_index_capacity_ == 0)
        return;
    const u64 mask = watcher_index_capacity_ - 1;
    u64 index = handle_hash(token) & mask;
    for (u64 probe = 0; probe < watcher_index_capacity_; probe++)
    {
        handle_index_entry &entry = watcher_index_[index];
        if (entry.state == index_empty)
            return;
        if (entry.state == index_used && entry.key == token)
        {
            entry.state = index_tombstone;
            entry.slot = invalid_slot;
            watcher_index_size_--;
            watcher_index_tombstones_++;
            return;
        }
        index = (index + 1) & mask;
    }
}

bool epoll::ensure_watcher_index_capacity()
{
    u64 current_count = 0;
    u64 current_capacity = 0;
    bool compact_tombstones = false;
    {
        uctx::RawSpinLockUninterruptibleContext guard(lock_);
        current_count = watcher_index_size_;
        current_capacity = watcher_index_capacity_;
        if (current_count == static_cast<u64>(-1))
            return false;
        const u64 required_count = current_count + 1;
        const u64 half_capacity = current_capacity / 2;
        const bool tombstones_fit_without_rehash =
            current_count <= half_capacity && watcher_index_tombstones_ < half_capacity - current_count;
        if (current_capacity != 0 && tombstones_fit_without_rehash && required_count <= half_capacity)
            return true;
        compact_tombstones = current_capacity != 0 && required_count <= half_capacity;
    }

    const u64 maximum_capacity = 1ULL << 18;
    u64 new_capacity = current_capacity;
    if (!compact_tombstones)
    {
        new_capacity = current_capacity == 0 ? initial_handle_index_capacity : current_capacity;
        const u64 required_count = current_count + 1;
        while (required_count > new_capacity / 2)
        {
            if (new_capacity >= maximum_capacity)
                return false;
            new_capacity *= 2;
        }
        if (new_capacity > maximum_capacity)
            return false;
    }
    handle_index_entry *candidate = memory::MemoryAllocatorV->NewArray<handle_index_entry>(new_capacity);
    if (candidate == nullptr)
        return false;

    // Readiness callbacks also use this index, but only while holding lock_.
    // Rehash reads the stable old table and publishes the replacement under
    // the same lock before the old storage is released.
    for (u64 entry_index = 0; entry_index < current_capacity; entry_index++)
    {
        const handle_index_entry &entry = watcher_index_[entry_index];
        if (entry.state != index_used)
            continue;
        const u64 mask = new_capacity - 1;
        u64 index = handle_hash(entry.key) & mask;
        while (candidate[index].state == index_used)
            index = (index + 1) & mask;
        candidate[index] = entry;
    }

    handle_index_entry *old_index = nullptr;
    u64 old_capacity = 0;
    {
        uctx::RawSpinLockUninterruptibleContext guard(lock_);
        old_index = watcher_index_;
        old_capacity = watcher_index_capacity_;
        watcher_index_ = candidate;
        watcher_index_capacity_ = new_capacity;
        watcher_index_tombstones_ = 0;
    }
    memory::MemoryAllocatorV->DeleteArray(old_capacity, old_index);
    return true;
}

epoll::registration &epoll::registration_at_locked(u64 index)
{
    CXXASSERT(index < registration_count_);
    const u64 chunk_index = index / registration_chunk_size;
    const u64 slot_index = index % registration_chunk_size;
    return (*registration_chunks_.at(chunk_index))[slot_index];
}

const epoll::registration &epoll::registration_at_locked(u64 index) const
{
    CXXASSERT(index < registration_count_);
    const u64 chunk_index = index / registration_chunk_size;
    const u64 slot_index = index % registration_chunk_size;
    return (*registration_chunks_.at(chunk_index))[slot_index];
}

bool epoll::has_free_registration_locked() const { return free_registration_head_ != invalid_slot; }

epoll::registration_chunk *epoll::allocate_registration_chunk()
{
    auto *chunk = memory::MemoryAllocatorV->New<registration_chunk>(memory::MemoryAllocatorV);
    if (chunk == nullptr)
        return nullptr;
    chunk->ensure(registration_chunk_size);
    if (chunk->capacity() < registration_chunk_size)
    {
        memory::MemoryAllocatorV->Delete(chunk);
        return nullptr;
    }
    chunk->expand(registration_chunk_size, registration{});
    return chunk;
}

bool epoll::ensure_registration_capacity(na_handle_t target)
{
    {
        uctx::RawSpinLockUninterruptibleContext guard(lock_);
        if (find_registration_locked(target) != invalid_slot || has_free_registration_locked())
            return true;
        if (registration_count_ >= max_registrations)
            return false;
    }

    registration_chunk *candidate = allocate_registration_chunk();
    if (candidate == nullptr)
        return false;

    bool available = false;
    bool attached = false;
    {
        uctx::RawSpinLockUninterruptibleContext guard(lock_);
        if (find_registration_locked(target) != invalid_slot || has_free_registration_locked())
        {
            available = true;
        }
        else if (registration_count_ < max_registrations && registration_chunk_count_ < max_registration_chunks)
        {
            registration_chunks_[registration_chunk_count_++] = candidate;
            const u64 first_new_slot = registration_count_;
            registration_count_ += registration_chunk_size;
            if (registration_count_ > max_registrations)
                registration_count_ = max_registrations;
            for (u64 index = first_new_slot; index < registration_count_; index++)
                registration_at_locked(index).free_next =
                    index + 1 < registration_count_ ? index + 1 : free_registration_head_;
            free_registration_head_ = first_new_slot;
            attached = true;
            available = true;
        }
    }

    if (!attached)
        memory::MemoryAllocatorV->Delete(candidate);
    return available;
}

void epoll::queue_ready_locked(u64 token)
{
    CXXASSERT(token < registration_count_);
    registration &slot = registration_at_locked(token);
    CXXASSERT(slot.queued);
    CXXASSERT(ready_count_ < registration_count_);
    slot.ready_previous = ready_tail_;
    slot.ready_next = invalid_slot;
    if (ready_tail_ == invalid_slot)
        ready_head_ = token;
    else
        registration_at_locked(ready_tail_).ready_next = token;
    ready_tail_ = token;
    ready_count_++;
}

void epoll::unqueue_ready_locked(u64 token)
{
    if (token >= registration_count_)
        return;
    registration &slot = registration_at_locked(token);
    if (!slot.queued)
        return;
    if (slot.ready_previous == invalid_slot)
        ready_head_ = slot.ready_next;
    else
        registration_at_locked(slot.ready_previous).ready_next = slot.ready_next;
    if (slot.ready_next == invalid_slot)
        ready_tail_ = slot.ready_previous;
    else
        registration_at_locked(slot.ready_next).ready_previous = slot.ready_previous;
    slot.ready_previous = invalid_slot;
    slot.ready_next = invalid_slot;
    slot.queued = false;
    CXXASSERT(ready_count_ != 0);
    ready_count_--;
}

bool epoll::take_ready_locked(u64 &token, registration &snapshot)
{
    if (ready_count_ == 0)
        return false;
    token = ready_head_;
    unqueue_ready_locked(token);
    if (token < registration_count_)
    {
        registration &slot = registration_at_locked(token);
        if (slot.in_use)
        {
            snapshot = slot;
            return true;
        }
    }
    // An entry for a slot that was freed (or reused between the notify and this
    // drain) carries no state; report it as consumed but empty.
    token = invalid_slot;
    return true;
}

void epoll::on_readiness_change(u64 token)
{
    {
        uctx::RawSpinLockUninterruptibleContext guard(lock_);
        const u64 index = find_watcher_index(token);
        if (index != invalid_slot && index < registration_count_)
        {
            registration &slot = registration_at_locked(index);
            if (slot.in_use && slot.watcher_token == token && !slot.queued)
            {
                slot.queued = true;
                queue_ready_locked(index);
            }
        }
    }
    // Wake outside the lock: the notifier holds the target's readiness lock and
    // do_wake_up takes the wait queue lock, which must not nest inside lock_.
    wait_queue_.do_wake_up();
}

na_status_t epoll::control(task::resource_table_t &resources, na_handle_t target, u32 operation,
                           const na_epoll_event_t *event)
{
    if (target == NA_HANDLE_INVALID)
        return NA_STATUS_INVALID_HANDLE;
    if (!initialized_)
        return NA_STATUS_RESOURCE_EXHAUSTED;
    // Control operations may allocate a new slot chunk. Serialize them so
    // concurrent ADD calls cannot consume the same final free slot between
    // the capacity check and registration insertion.
    uctx::LockGuard_t<lock::mutex_t> control_guard(registration_growth_lock_);

    capability::entry target_entry;
    if (!resources.lookup_native(target, target_entry) || !target_entry.object)
    {
        // DEL is allowed after the target capability has already been closed;
        // the registration itself is still removable by its handle number.
        if (operation != NA_EPOLL_CTL_DEL)
            return NA_STATUS_INVALID_HANDLE;
    }
    else if ((target_entry.meta.meta_rights & NA_RIGHT_WAIT) == 0)
    {
        return NA_STATUS_ACCESS_DENIED;
    }
    else if (target_entry.object->is<epoll>())
    {
        return NA_STATUS_INVALID_ARGUMENT;
    }

    if (operation == NA_EPOLL_CTL_DEL)
    {
        u64 slot_index = invalid_slot;
        u64 watcher_token = 0;
        khandle removed_target;
        {
            uctx::RawSpinLockUninterruptibleContext guard(lock_);
            const u64 index = find_registration_locked(target);
            if (index != invalid_slot)
            {
                registration &slot = registration_at_locked(index);
                removed_target = slot.target;
                watcher_token = slot.watcher_token;
                remove_handle_index_locked(target);
                remove_watcher_index_locked(slot.watcher_token);
                if (slot.queued)
                    unqueue_ready_locked(index);
                slot.in_use = false;
                slot.queued = false;
                slot.retiring = true;
                // Drop the slot's own reference while the local copy keeps the
                // object alive, so this cannot run a destructor under lock_.
                slot.target.reset();
                slot_index = index;
            }
        }
        if (slot_index == invalid_slot)
            return NA_STATUS_INVALID_HANDLE;
        if (removed_target)
            removed_target->remove_readiness_watcher(this, watcher_token);
        {
            uctx::RawSpinLockUninterruptibleContext guard(lock_);
            registration &slot = registration_at_locked(slot_index);
            slot.retiring = false;
            slot.free_next = free_registration_head_;
            free_registration_head_ = slot_index;
        }
        notify();
        return NA_STATUS_OK;
    }

    if (event == nullptr || event->events == 0 || (event->events & ~allowed_registration_bits) != 0)
        return NA_STATUS_INVALID_ARGUMENT;
    if (operation != NA_EPOLL_CTL_ADD && operation != NA_EPOLL_CTL_MOD)
        return NA_STATUS_INVALID_ARGUMENT;
    if (operation == NA_EPOLL_CTL_ADD && !ensure_registration_capacity(target))
        return NA_STATUS_RESOURCE_EXHAUSTED;
    if (operation == NA_EPOLL_CTL_ADD && !ensure_handle_index_capacity(target))
        return NA_STATUS_RESOURCE_EXHAUSTED;
    if (operation == NA_EPOLL_CTL_ADD && !ensure_watcher_index_capacity())
        return NA_STATUS_RESOURCE_EXHAUSTED;

    na_status_t result = NA_STATUS_OK;
    khandle added_target;
    u64 added_slot = invalid_slot;
    u64 added_token = 0;
    {
        uctx::RawSpinLockUninterruptibleContext guard(lock_);
        const u64 index = find_registration_locked(target);
        if (index != invalid_slot)
        {
            registration &slot = registration_at_locked(index);
            if (operation == NA_EPOLL_CTL_ADD)
                result = NA_STATUS_ALREADY_CONSUMED;
            else if (!target_entry.object || slot.generation != target_entry.generation)
                result = NA_STATUS_INVALID_HANDLE;
            else
            {
                slot.event = *event;
                slot.last_ready = 0;
                slot.last_readiness_epoch = slot.target ? slot.target->readiness_epoch() : 0;
                // A MOD invalidates the previous edge state, so re-examine the
                // slot even without a new target-side notification.
                if (!slot.queued)
                {
                    slot.queued = true;
                    queue_ready_locked(index);
                }
            }
        }
        else if (operation == NA_EPOLL_CTL_MOD || !target_entry.object)
        {
            result = NA_STATUS_INVALID_HANDLE;
        }
        else
        {
            // Reuse a fully retired slot so repeated add/remove cycles do not
            // grow the table; otherwise append a new stable index.
            added_slot = free_registration_head_;
            if (added_slot == invalid_slot)
            {
                if (registration_count_ >= max_registrations)
                {
                    result = NA_STATUS_RESOURCE_EXHAUSTED;
                }
                else
                {
                    // Capacity is prepared outside lock_ before entering this
                    // registration transaction.
                    CXXASSERT(false);
                }
            }
            if (result == NA_STATUS_OK)
            {
                free_registration_head_ = registration_at_locked(added_slot).free_next;
                added_target = target_entry.object;
                registration slot{};
                slot.handle = target;
                slot.watcher_token = next_watcher_token_++;
                if (slot.watcher_token == 0)
                    slot.watcher_token = next_watcher_token_++;
                added_token = slot.watcher_token;
                slot.generation = target_entry.generation;
                slot.event = *event;
                slot.last_ready = 0;
                slot.last_readiness_epoch = added_target->readiness_epoch();
                slot.target = added_target;
                slot.in_use = true;
                slot.queued = false;
                slot.retiring = false;
                slot.free_next = invalid_slot;
                registration_at_locked(added_slot) = std::move(slot);
                insert_handle_index_locked(target, added_slot);
                insert_watcher_index_locked(added_token, added_slot);

                // Queue links live in the stable slot, so enqueue cannot
                // allocate or overflow.
                registration_at_locked(added_slot).queued = true;
                queue_ready_locked(added_slot);
            }
        }
    }
    if (result != NA_STATUS_OK)
        return result;
    if (added_target)
    {
        auto *added_object = added_target.operator->();
        if (!added_target->add_readiness_watcher(this, added_token))
        {
            // The registration was made visible before the target-side
            // watcher could be installed.  Roll it back without invoking an
            // allocator while lock_ is held; the local handle keeps the
            // target object alive until the rollback is complete.
            {
                uctx::RawSpinLockUninterruptibleContext guard(lock_);
                if (added_slot < registration_count_ && registration_at_locked(added_slot).in_use &&
                    registration_at_locked(added_slot).watcher_token == added_token &&
                    registration_at_locked(added_slot).target.operator->() == added_object)
                {
                    if (registration_at_locked(added_slot).queued)
                        unqueue_ready_locked(added_slot);
                    registration_at_locked(added_slot).target.reset();
                    registration_at_locked(added_slot).in_use = false;
                    registration_at_locked(added_slot).queued = false;
                    registration_at_locked(added_slot).retiring = false;
                    remove_handle_index_locked(target);
                    remove_watcher_index_locked(added_token);
                    registration_at_locked(added_slot).free_next = free_registration_head_;
                    free_registration_head_ = added_slot;
                }
            }
            notify();
            return NA_STATUS_RESOURCE_EXHAUSTED;
        }

        // DEL may have retired this slot while the target-side watcher was
        // being installed.  In that interleaving DEL cannot remove a watcher
        // that did not exist yet, so verify the registration after the
        // installation and undo it when the slot no longer names this target.
        // A later ADD may already have reused the slot; compare the target
        // pointer as well as the slot state before treating it as ours.
        bool still_registered = false;
        {
            uctx::RawSpinLockUninterruptibleContext guard(lock_);
            if (added_slot < registration_count_)
            {
                const auto &slot = registration_at_locked(added_slot);
                still_registered = slot.in_use && !slot.retiring && slot.watcher_token == added_token &&
                                   slot.target.operator->() == added_object;
            }
        }
        if (!still_registered)
            added_target->remove_readiness_watcher(this, added_token);
    }
    notify();
    return NA_STATUS_OK;
}

bool epoll::process_ready(freelibcxx::vector<na_epoll_event_t> *events)
{
    const bool predicate = events == nullptr;
    bool produced_any = false;
    u64 drain_count = 0;
    {
        uctx::RawSpinLockUninterruptibleContext guard(lock_);
        drain_count = ready_count_;
    }
    // Only slots queued at entry are examined.  Slots re-queued while visible
    // (level-triggered) are appended behind the drain barrier, so the same slot
    // cannot be reported twice within one collection.
    for (u64 processed = 0; processed < drain_count; processed++)
    {
        if (events != nullptr && events->size() == events->capacity())
            break;

        u64 token = 0;
        registration snapshot{};
        bool have = false;
        {
            uctx::RawSpinLockUninterruptibleContext guard(lock_);
            have = take_ready_locked(token, snapshot);
        }
        if (!have)
            break;
        if (token == invalid_slot)
            continue;

        // No epoll lock is held here: capability_signals() and
        // readiness_epoch() take target locks, and a notifier may call
        // on_readiness_change() concurrently.
        u64 observed = 0;
        (void)target_events(snapshot, observed);
        const u64 visible = visible_events(snapshot, observed);
        const bool edge_triggered = (snapshot.event.events & NA_EPOLL_EVENT_EDGE_TRIGGERED) != 0;

        u64 report = 0;
        u64 next_last_ready = snapshot.last_ready;
        u64 next_last_epoch = snapshot.last_readiness_epoch;
        bool requeue = false;

        if (edge_triggered)
        {
            const u64 readiness_epoch = snapshot.target ? snapshot.target->readiness_epoch() : 0;
            const u64 rising = visible & ~snapshot.last_ready;
            if (visible == 0)
            {
                next_last_ready = 0;
                next_last_epoch = readiness_epoch;
            }
            else if (rising == 0 && readiness_epoch == snapshot.last_readiness_epoch)
            {
                // Nothing new since the last report.
            }
            else
            {
                report = rising == 0 ? visible : rising;
                next_last_ready = visible;
                next_last_epoch = readiness_epoch;
            }
        }
        else if (visible != 0)
        {
            report = visible;
            // Level-triggered registrations stay queued while visible so a
            // later wait reports them again without a new notification.
            requeue = true;
        }

        if (predicate && report != 0)
        {
            // The wait predicate must leave the evidence in place: the
            // collection that follows a successful wait has to observe the same
            // rising edge, so its bookkeeping must not advance here.
            requeue = true;
            next_last_ready = snapshot.last_ready;
            next_last_epoch = snapshot.last_readiness_epoch;
        }

        {
            uctx::RawSpinLockUninterruptibleContext guard(lock_);
            if (token < registration_count_)
            {
                registration &slot = registration_at_locked(token);
                if (slot.in_use && slot.watcher_token == snapshot.watcher_token && slot.handle == snapshot.handle &&
                    slot.generation == snapshot.generation)
                {
                    slot.last_ready = next_last_ready;
                    slot.last_readiness_epoch = next_last_epoch;
                    if (requeue && !slot.queued)
                    {
                        slot.queued = true;
                        queue_ready_locked(token);
                    }
                }
            }
        }

        if (report == 0)
            continue;

        produced_any = true;
        if (predicate)
            return true;
        events->push_back(na_epoll_event_t{report, snapshot.event.data});
    }
    return produced_any;
}

bool epoll::has_ready() { return process_ready(nullptr); }

void epoll::collect_ready(freelibcxx::vector<na_epoll_event_t> &events) { (void)process_ready(&events); }

na_status_t epoll::wait(freelibcxx::vector<na_epoll_event_t> &events, timeclock::microsecond_t deadline,
                        freelibcxx::function_ref<void()> exit_cleanup)
{
    for (;;)
    {
        events.clear();
        collect_ready(events);
        if (!events.empty())
            return NA_STATUS_OK;

        const auto status = wait_for_condition(wait_queue_, [&] { return has_ready(); }, deadline, exit_cleanup);
        if (status != NA_STATUS_OK)
            return status;

        // The wait predicate only establishes that a transition occurred.  A
        // second collection is required after waking; otherwise the syscall
        // can return OK with an empty event array and leave the reactor asleep
        // until an unrelated transition happens.
    }
}

na_signal_t epoll::capability_signals() const
{
    const bool ready = const_cast<epoll *>(this)->has_ready();
    return ready ? NA_SIGNAL_READABLE : 0;
}

} // namespace naos::ipc
