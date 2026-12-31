#include "kernel/kobject.hpp"

#include "kernel/cpu.hpp"
#include "kernel/mm/memory.hpp"
#include "kernel/mutex.hpp"
#include "kernel/ucontext.hpp"

namespace
{
constexpr u64 readiness_bucket_count = 64;
constexpr u64 kobject_id_batch_size = 1024;

lock::mutex_t *readiness_bucket_lock(const void *obj)
{
    alignas(lock::mutex_t) static unsigned char storage[readiness_bucket_count][sizeof(lock::mutex_t)];
    static std::atomic<bool> initialized{false};
    static std::atomic_flag initializing = ATOMIC_FLAG_INIT;
    if (unlikely(!initialized.load(std::memory_order_acquire)))
    {
        while (initializing.test_and_set(std::memory_order_acquire))
        {
            if (initialized.load(std::memory_order_acquire))
                break;
        }
        if (!initialized.load(std::memory_order_relaxed))
        {
            for (u64 i = 0; i < readiness_bucket_count; ++i)
                new (storage[i]) lock::mutex_t();
            initialized.store(true, std::memory_order_release);
        }
        initializing.clear(std::memory_order_release);
    }
    const u64 h = (reinterpret_cast<u64>(obj) >> 6) ^ (reinterpret_cast<u64>(obj) >> 13);
    return reinterpret_cast<lock::mutex_t *>(storage[h & (readiness_bucket_count - 1)]);
}

u64 allocate_kobject_id()
{
    if (likely(cpu::current_is_initialized()))
    {
        uctx::UninterruptibleContext guard;
        auto &cache = cpu::current().ipc_budget;
        if (likely(cache.next_kobject_id < cache.end_kobject_id))
            return cache.next_kobject_id++;
        const u64 base = kobject_detail::next_object_id.fetch_add(kobject_id_batch_size, std::memory_order_relaxed);
        cache.next_kobject_id = base + 1;
        cache.end_kobject_id = base + kobject_id_batch_size;
        return base;
    }
    return kobject_detail::next_object_id.fetch_add(1, std::memory_order_relaxed);
}
} // namespace

namespace kobject_detail
{
void readiness_allocation_lock::lock() { readiness_bucket_lock(this)->lock(); }

void readiness_allocation_lock::unlock() { readiness_bucket_lock(this)->unlock(); }
} // namespace kobject_detail

kobject::kobject(type_e ty)
    : ty(ty)
    , object_id_(allocate_kobject_id())
    , readiness_watchers_(memory::KernelAllocatorV)
{
}

bool kobject::add_readiness_watcher(readiness_sink *sink, u64 token)
{
    auto &source = const_cast<kobject &>(readiness_source());
    if (&source != this)
        return source.add_readiness_watcher(sink, token);
    if (sink == nullptr)
        return false;

    // Fast path: inline watcher slots (<= 2 watchers, covers >99.9% of objects)
    // require zero heap allocation and zero global mutex contention.
    {
        uctx::RawSpinLockUninterruptibleContext guard(readiness_lock_);
        for (u8 i = 0; i < inline_watcher_count_; ++i)
        {
            if (inline_watchers_[i].sink == sink && inline_watchers_[i].token == token)
                return true;
        }
        if (likely(!overflow_watchers_active_))
        {
            if (likely(inline_watcher_count_ < inline_readiness_watcher_capacity))
            {
                inline_watchers_[inline_watcher_count_++] = readiness_watcher{sink, token};
                return true;
            }
        }
        else
        {
            for (auto &current : readiness_watchers_)
            {
                if (current.sink == sink && current.token == token)
                    return true;
            }
        }
    }

    // Slow path (> 2 watchers): serialize growth with 64-bucket sharded mutex.
    auto *bucket_lock = readiness_bucket_lock(this);
    uctx::LockGuard_t<lock::mutex_t> allocation_guard(*bucket_lock);
    u64 required_capacity = 0;
    {
        uctx::RawSpinLockUninterruptibleContext guard(readiness_lock_);
        for (u8 i = 0; i < inline_watcher_count_; ++i)
        {
            if (inline_watchers_[i].sink == sink && inline_watchers_[i].token == token)
                return true;
        }
        if (!overflow_watchers_active_)
        {
            if (inline_watcher_count_ < inline_readiness_watcher_capacity)
            {
                inline_watchers_[inline_watcher_count_++] = readiness_watcher{sink, token};
                return true;
            }
            required_capacity = static_cast<u64>(inline_watcher_count_) + 1;
        }
        else
        {
            for (auto &current : readiness_watchers_)
            {
                if (current.sink == sink && current.token == token)
                    return true;
            }
            if (readiness_watchers_.size() < readiness_watchers_.capacity())
            {
                readiness_watchers_.push_back(readiness_watcher{sink, token});
                return true;
            }
            required_capacity = readiness_watchers_.size() + 1;
        }
    }

    freelibcxx::vector<readiness_watcher> prepared(memory::KernelAllocatorV);
    if (!prepared.ensure(required_capacity))
        return false;
    freelibcxx::vector<readiness_watcher> retired(memory::KernelAllocatorV);
    {
        uctx::RawSpinLockUninterruptibleContext guard(readiness_lock_);
        if (!overflow_watchers_active_)
        {
            for (u8 i = 0; i < inline_watcher_count_; ++i)
                prepared.push_back(inline_watchers_[i]);
            inline_watcher_count_ = 0;
            overflow_watchers_active_ = true;
        }
        else
        {
            for (const auto &current : readiness_watchers_)
                prepared.push_back(current);
        }
        prepared.push_back(readiness_watcher{sink, token});
        retired = std::move(readiness_watchers_);
        readiness_watchers_ = std::move(prepared);
    }

    return true;
}

void kobject::remove_readiness_watcher(readiness_sink *sink, u64 token)
{
    auto &source = const_cast<kobject &>(readiness_source());
    if (&source != this)
    {
        source.remove_readiness_watcher(sink, token);
        return;
    }
    uctx::RawSpinLockUninterruptibleContext guard(readiness_lock_);
    if (likely(!overflow_watchers_active_))
    {
        for (u8 i = 0; i < inline_watcher_count_; ++i)
        {
            if (inline_watchers_[i].sink == sink && inline_watchers_[i].token == token)
            {
                inline_watchers_[i] = inline_watchers_[--inline_watcher_count_];
                inline_watchers_[inline_watcher_count_] = {};
                return;
            }
        }
        return;
    }
    for (u64 index = 0; index < readiness_watchers_.size(); index++)
    {
        if (readiness_watchers_[index].sink == sink && readiness_watchers_[index].token == token)
        {
            readiness_watchers_.remove(readiness_watchers_.begin() + index);
            return;
        }
    }
}

void kobject::notify_readiness()
{
    auto &source = const_cast<kobject &>(readiness_source());
    if (&source != this)
    {
        source.notify_readiness();
        return;
    }
    readiness_epoch_.fetch_add(1, std::memory_order_release);
    uctx::RawSpinLockUninterruptibleContext guard(readiness_lock_);
    if (likely(!overflow_watchers_active_))
    {
        for (u8 i = 0; i < inline_watcher_count_; ++i)
        {
            if (inline_watchers_[i].sink != nullptr)
                inline_watchers_[i].sink->on_readiness_change(inline_watchers_[i].token);
        }
        return;
    }
    for (auto &watcher : readiness_watchers_)
    {
        if (watcher.sink != nullptr)
            watcher.sink->on_readiness_change(watcher.token);
    }
}
