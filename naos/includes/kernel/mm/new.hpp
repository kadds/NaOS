#pragma once
#include "freelibcxx/allocator.hpp"
#include "kernel/common.hpp"
#include <limits>
#include <new>
#include <utility>

namespace memory
{

template <typename T, typename I, int align = alignof(T), typename... Args> T *New(I allocator, Args &&...args)
{
    T *ptr = (T *)allocator->allocate(sizeof(T), align);
    if (ptr == nullptr)
        return nullptr;
    new (ptr) T(std::forward<Args>(args)...);
    return ptr;
}

template <typename T, typename I, int align = alignof(T), typename... Args> T *BootstrapNew(I allocator, Args &&...args)
{
    T *ptr = (T *)allocator->allocate(sizeof(T), align);
    if (ptr == nullptr)
        return nullptr;
    new (ptr) T(std::forward<Args>(args)...);
    return ptr;
}

template <typename T, typename I> void Delete(I allocator, T *t)
{
    if (t == nullptr)
        return;
    t->~T();
    allocator->deallocate(t);
}

template <typename T, typename I, int align = alignof(T), typename... Args>
T *NewArray(I allocator, u64 count, Args &&...args)
{
    if (count == 0 || count > std::numeric_limits<size_t>::max() / sizeof(T))
        return nullptr;
    T *ptr = (T *)allocator->allocate(sizeof(T) * count, align);
    if (ptr == nullptr)
        return nullptr;
    for (u64 i = 0; i < count; i++)
    {
        new (ptr + i) T(std::forward<Args>(args)...);
    }
    return ptr;
}

template <typename T, typename I> void DeleteArray(I allocator, T *t, u64 count)
{
    if (t == nullptr)
        return;
    T *addr = t;
    for (u64 i = 0; i < count; i++)
    {
        addr->~T();
        addr++;
    }
    allocator->deallocate(t);
}

/// Unified kernel heap allocator (Slab <= 4 KiB -> Buddy <= 128 KiB -> vmalloc > 128 KiB).
class KernelAllocator final : public freelibcxx::Allocator
{
  public:
    KernelAllocator() = default;
    ~KernelAllocator() = default;
    void *allocate(u64 size, u64 align) noexcept override;
    void deallocate(void *p) noexcept override;
};

extern KernelAllocator *KernelAllocatorV;

} // namespace memory
