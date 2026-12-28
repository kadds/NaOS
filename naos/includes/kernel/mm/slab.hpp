#pragma once

#include "freelibcxx/bit_set.hpp"
#include "kernel/common.hpp"
#include "kernel/lock.hpp"
#include <atomic>
#include <new>
#include <utility>

namespace memory
{
class page;
struct slab_cache_status_t;

struct slab
{
    using bitmap_t = freelibcxx::bit_set_inplace<512>;
    bitmap_t bitmap; // max 512 elements
#if !defined(NAOS_KASAN_SHADOW)
    // A slot can remain reserved in the central bitmap while held in a CPU magazine.
    std::atomic<u64> live_bits[8]{};
#endif
    u32 rest;
    u32 color_offset;
    slab *prev;
    slab *next;
    char *data_ptr;

    slab(slab &) = delete;
    slab(const slab &) = delete;
    slab(slab &&) = delete;
    slab &operator=(const slab &) = delete;
    slab &operator=(slab &&) = delete;

    slab(u32 element_count, u32 color) noexcept
        : rest(element_count)
        , color_offset(color)
        , prev(nullptr)
        , next(nullptr)
    {
    }
};

#if !defined(NAOS_KASAN_SHADOW)
constexpr u32 slab_magazine_capacity = 16;
constexpr u32 slab_magazine_batch = 8;

struct alignas(64) slab_cpu_magazine
{
    void *slots[slab_magazine_capacity]{};
    std::atomic<u32> count{0};
    std::atomic<bool> drain_requested{false};
    std::atomic<u64> allocations{0};
    std::atomic<u64> frees{0};
};
#endif

/// Unified slab cache serving both fixed kmalloc classes and dedicated object caches.
class slab_cache
{
  public:
    slab_cache(const char *name, u64 size, u64 align = 8, u64 flags = 0) noexcept;
    ~slab_cache() = delete;

    const char *name() const noexcept { return name_; }
    u64 object_size() const noexcept { return size_; }
    u64 object_alignment() const noexcept { return slot_alignment_value(); }

    void *try_alloc(u64 requested_size = 0) noexcept;
    void *alloc(u64 requested_size = 0) noexcept;
    void free(void *ptr, page *owner_page = nullptr) noexcept;

    // Non-virtual template-compatible hooks for memory::New / memory::Delete.
    void *allocate(u64 size, u64) noexcept { return alloc(size); }
    void deallocate(void *ptr) noexcept { free(ptr); }

    template <typename T, typename... Args> T *alloc_object(Args &&...args) noexcept
    {
        void *const p = alloc(sizeof(T));
        if (unlikely(p == nullptr))
            return nullptr;
        return new (p) T(std::forward<Args>(args)...);
    }

    template <typename T> void delete_object(T *obj) noexcept
    {
        if (unlikely(obj == nullptr))
            return;
        obj->~T();
        free(obj);
    }

    void snapshot(slab_cache_status_t &result) noexcept;
    /// Release completely empty slabs back to the buddy allocator. Returns reclaimed pages.
    u64 shrink_empty_slabs() noexcept;
    /// Drain per-CPU magazines (local immediately, remote flagged for lazy drain). Returns reclaimed objects.
    u64 drain_magazines() noexcept;

#if defined(NAOS_KASAN_SHADOW)
    void release_quarantined(slab *owner, u64 index) noexcept;
#endif
    void initialize_shadow_tracking() noexcept;

    static slab_cache *from_pointer(void *ptr, page **owner_page = nullptr) noexcept;

  private:
    friend class slab_registry;

    slab *new_memory_node() noexcept;
    void delete_memory_node(slab *s) noexcept;
    void *try_alloc_locked() noexcept;
    void free_locked(void *ptr, page *owner_page) noexcept;
    void free_impl(void *ptr, page *owner_page) noexcept;

#if !defined(NAOS_KASAN_SHADOW)
    void set_slot_live(void *ptr, bool live) noexcept;
    slab_cpu_magazine *local_magazine() noexcept;
    void drain_local_magazine(slab_cpu_magazine *cache) noexcept;
#endif

    u64 slot_alignment_value() const noexcept
    {
#if defined(NAOS_KASAN_SHADOW)
        return slot_alignment_;
#else
        return align_;
#endif
    }

    u64 payload_offset_value() const noexcept
    {
#if defined(NAOS_KASAN_SHADOW)
        return payload_offset_;
#else
        return 0;
#endif
    }

    u64 slot_stride_value() const noexcept
    {
#if defined(NAOS_KASAN_SHADOW)
        return slot_stride_;
#else
        return obj_align_size_;
#endif
    }

    lock::rw_lock_t slab_lock_{};
#if defined(NAOS_KASAN_SHADOW)
    const u64 slot_alignment_;
#endif
    const u64 obj_align_size_;
#if defined(NAOS_KASAN_SHADOW)
    const u64 payload_offset_;
    const u64 slot_stride_;
#endif
    const u64 size_;
    const char *name_;
    u32 color_offset_ = 0;
    u64 flags_;
#if !defined(NAOS_KASAN_SHADOW)
    const u64 align_;
    slab_cpu_magazine *magazines_ = nullptr;
#endif
    u32 node_pre_slab_ = 0;
    u32 page_pre_slab_ = 0;
    u64 all_obj_count_ = 0;
    u64 all_obj_used_ = 0;
    u64 allocation_count_ = 0;
    u64 free_count_ = 0;
    u64 allocation_failure_count_ = 0;
    slab *free_head_ = nullptr;
    slab *used_head_ = nullptr;
    slab_cache *registry_next_ = nullptr;
};

/// Intrusive global registry of all slab caches (fixed kmalloc + dedicated object caches).
class slab_registry
{
  public:
    static void register_cache(slab_cache *cache) noexcept;
    static u32 visit_status(void (*callback)(const slab_cache_status_t &, void *), void *context,
                            u32 capacity) noexcept;
    static u64 shrink_all_empty_slabs() noexcept;
    static u64 drain_all_magazines() noexcept;
    static u64 count_empty_slab_pages() noexcept;
    static u64 count_magazine_objects() noexcept;
#if defined(NAOS_KASAN_SHADOW)
    static u64 drain_kasan_quarantine(u64 target_pages) noexcept;
    static u64 count_kasan_quarantine_pages() noexcept;
#endif
};

/// Create and register a dedicated slab cache with static literal name.
slab_cache *create_slab_cache(const char *name, u64 size, u64 align = 8, u64 flags = 0) noexcept;

} // namespace memory
