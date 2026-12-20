#pragma once
#include "../lock.hpp"
#include "freelibcxx/bit_set.hpp"
#include "freelibcxx/hash_map.hpp"
#include "freelibcxx/linked_list.hpp"
#include "freelibcxx/string.hpp"
#include "kernel/common.hpp"
#include "list_node_cache.hpp"

#define NewSlabGroup(domain, struct, align, flags)                                                                     \
    domain->create_new_slab_group(sizeof(struct), freelibcxx::string(memory::KernelCommonAllocatorV, #struct), align,  \
                                  flags)

namespace memory
{
class page;
struct slab_cache_status_t;

struct slab
{
    using bitmap_t = freelibcxx::bit_set_inplace<512>;
    bitmap_t bitmap; // max 512 element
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

    slab(u32 element_count, u32 color)
        : rest(element_count)
        , color_offset(color)
        , prev(nullptr)
        , next(nullptr) {};
};

/// A same slab list set
class slab_group
{
  private:
    lock::rw_lock_t slab_lock;
#if defined(NAOS_KASAN_SHADOW)
    const u64 slot_alignment;
#endif
    const u64 obj_align_size;
#if defined(NAOS_KASAN_SHADOW)
    const u64 payload_offset;
    const u64 slot_stride;
#endif
    const u64 size;
    freelibcxx::string name;
    u32 color_offset;
    u64 flags;
#if !defined(NAOS_KASAN_SHADOW)
    const u64 align;
#endif
    u32 node_pre_slab;
    u32 page_pre_slab;
    u64 all_obj_count;
    u64 all_obj_used;
    u64 allocation_count = 0;
    u64 free_count = 0;
    u64 allocation_failure_count = 0;
    slab *free_head, *used_head;
#if !defined(NAOS_KASAN_SHADOW)
    u32 magazine_index;
    void set_slot_live(void *ptr, bool live);
#endif

  private:
    slab *new_memory_node();
    void delete_memory_node(slab *s);
    void free_impl(void *ptr, page *owner_page);
    void *alloc_locked();
    void free_locked(void *ptr, page *owner_page);
    u64 slot_alignment_value() const
    {
#if defined(NAOS_KASAN_SHADOW)
        return slot_alignment;
#else
        return align;
#endif
    }
    u64 payload_offset_value() const
    {
#if defined(NAOS_KASAN_SHADOW)
        return payload_offset;
#else
        return 0;
#endif
    }
    u64 slot_stride_value() const
    {
#if defined(NAOS_KASAN_SHADOW)
        return slot_stride;
#else
        return obj_align_size;
#endif
    }

  public:
    slab_group(u64 size, const char *name, u64 align, u64 flags, bool static_name = false,
               u32 magazine_index = ~u32{0});

    const freelibcxx::string &get_name() const { return name; }
    u64 get_size() const { return size; }
    void snapshot(slab_cache_status_t &result);
    void *alloc();
    void free(void *ptr);
#if defined(NAOS_KASAN_SHADOW)
    void free_with_owner_page(void *ptr, page *owner_page);
    void release_quarantined(slab *owner, u64 index);
#endif
    /// Initialize shadow state for slabs created before KASAN shadow setup.
    void initialize_shadow_tracking();
    int shrink();
    static slab_group *get_group_from(void *ptr, page **owner_page = nullptr);
};

/// The slab_group collection of the specified domain
struct slab_cache_pool
{
  private:
    lock::rw_lock_t group_lock;
    freelibcxx::hash_map<freelibcxx::string, slab_group *> map;

  public:
    slab_group *find_slab_group(const freelibcxx::string &name);

    u32 visit_status(void (*callback)(const slab_cache_status_t &, void *), void *context, u32 capacity);

    slab_group *create_new_slab_group(u64 size, freelibcxx::string name, u64 align, u64 flags);
    void remove_slab_group(slab_group *group);

    slab_cache_pool();
};

extern slab_cache_pool *global_kmalloc_slab_domain;
extern slab_cache_pool *global_dma_slab_domain;
extern slab_cache_pool *global_object_slab_domain;
extern slab_cache_pool *global_acpi_slab_domain;

/// An object allocator
struct SlabObjectAllocator : freelibcxx::Allocator
{
  private:
    slab_group *slab_obj;

  public:
    SlabObjectAllocator(slab_group *obj)
        : slab_obj(obj) {};

    void *allocate(u64 size, u64 align) noexcept override;
    void deallocate(void *ptr) noexcept override;
};

} // namespace memory
