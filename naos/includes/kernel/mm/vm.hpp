#pragma once
#include "../lock.hpp"
#include "freelibcxx/hash_map.hpp"
#include "freelibcxx/skip_list.hpp"
#include "freelibcxx/vector.hpp"
#include "kernel/arch/paging.hpp"
#include "kernel/common.hpp"
#include "kernel/handle.hpp"
#include "kernel/kobject.hpp"
#include "kernel/mm/executable_map.hpp"
#include "kernel/mm/new.hpp"
#include "kernel/types.hpp"
#include "vm.hpp"
#include <atomic>

namespace naos::data_plane
{
class memory_object;
} // namespace naos::data_plane

/// virtual memory system
namespace memory::vm
{
/// Temporary diagnostic: number of fork/share_to calls.
/// page flags
namespace flags
{
enum flags : u64
{
    readable = 1ul << 0,
    writeable = 1ul << 1,
    executeable = 1ul << 2,
    disable_cache = 1ul << 4,
    expand = 1ul << 11,
    user_mode = 1ul << 12,
    lock = 1ul << 13,
    cow = 1ul << 14,
    populate = 1ul << 15,
    file = 1ul << 16,
    big_page = 1ul << 17,
    huge_page = 1ul << 18,
    shared = 1ul << 19,
    memory_object = 1ul << 20,
    user_stack = 1ul << 21,
    /// The mapper held read access to the complete immutable backing at map time.
    image_source = 1ul << 22,
    /// Private anonymous JIT buffer: starts RW, may publish once to RX across full VMA.
    jit = 1ul << 23,
    /// JIT buffer has already been published RX; no further permission escalation allowed.
    jit_published = 1ul << 24,
    /// Temporary marker during two-phase W^X JIT publish.
    jit_publishing = 1ul << 25,
    /// Excluded from child address space on fork().
    dont_fork = 1ul << 26,
    /// Map physical device/framebuffer pages with PAT Write-Combining (WC).
    write_combining = 1ul << 27,
};
} // namespace flags

/// Translate VM access flags into x86 page-table flags. User mappings are
/// non-executable unless the VMA explicitly requests execute permission.
constexpr u64 to_paging_flags(u64 vm_flags) noexcept
{
    u64 paging_flags = 0;
    if ((vm_flags & flags::writeable) != 0)
        paging_flags |= arch::paging::flags::writable;
    if ((vm_flags & flags::user_mode) != 0)
        paging_flags |= arch::paging::flags::user_mode;
    if ((vm_flags & flags::write_combining) != 0)
        paging_flags |= arch::paging::flags::attribute_ext;
    else if ((vm_flags & flags::disable_cache) != 0)
        paging_flags |= arch::paging::flags::cache_disable;
    if ((vm_flags & flags::executeable) == 0)
        paging_flags |= arch::paging::flags::no_execute;
    return paging_flags;
}

void init();
void listen_page_fault();

struct vm_t;
class vm_allocator;
class info_t;

struct status_t
{
    u64 virtual_pages = 0;
    u64 vma_count = 0;
    u64 mapped_pages = 0;
    u64 rss_pages = 0;
    u64 private_pages = 0;
    u64 shared_pages = 0;
    u64 committed_pages = 0;
    u64 anonymous_pages = 0;
    u64 file_cache_pages = 0;
    u64 page_faults = 0;
    u64 peak_rss_pages = 0;
    u64 user_stack_pages = 0;
    u64 text_pages = 0;
};

enum class page_fault_method
{
    none,
    heap_break,
    common,
    common_with_bss,
    memory_object,
    unmapping,
};

struct fault_history_t
{
    u64 last_offset = ~u64(0);
    u32 sequential_count = 0;
    u16 window_pages = 4;
};

class vm_allocator
{
  public:
    using list_t = freelibcxx::skip_list<vm_t>;

    /// Opaque, move-only capability for modifying one reserved VM span.
    class span_reservation_t
    {
        friend class vm_allocator;
        vm_allocator *owner_ = nullptr;
        u64 id_ = 0;
        u64 start_ = 0;
        u64 end_ = 0;

      public:
        span_reservation_t() = default;
        span_reservation_t(const span_reservation_t &) = delete;
        span_reservation_t &operator=(const span_reservation_t &) = delete;
        span_reservation_t(span_reservation_t &&other) noexcept;
        span_reservation_t &operator=(span_reservation_t &&other) noexcept;
        explicit operator bool() const { return owner_ != nullptr && id_ != 0; }
    };

  private:
    list_t list;
    lock::rw_lock_t list_lock;
    u64 range_top, range_bottom;
    u64 next_reservation_id = 1;
    executable_map executable_;
    bool publish_locked(vm_t &mapping);

  public:
    vm_allocator(u64 top, u64 bottom);
    vm_allocator(u64 top, u64 bottom, arch::paging::bootstrap_tag_t);

    ~vm_allocator();

    void set_range(u64 top, u64 bottom)
    {
        range_top = top;
        range_bottom = bottom;
    }

    const vm_t *allocate_map(u64 size, u64 flags, page_fault_method method, u64 user_data,
                             u64 alignment = memory::page_size);
    void deallocate_map(const vm_t *vm);
    bool deallocate_map(u64 p);

    const vm_t *add_map(u64 start, u64 end, u64 flags, page_fault_method method, u64 user_data);

    bool reserve_span(u64 start, u64 end, span_reservation_t &reservation);
    /// Reserve a persistent span. A zero hint selects the first available
    /// page-aligned span; a nonzero hint must be available exactly. The
    /// globally unique token is scoped to this allocator's VMA entries.
    bool reserve_span_persistent(u64 hint, u64 length, bool inherit, u64 &base_out, u64 &token_out);
    /// Returns whether a live token owns the whole page-aligned interval.
    bool reservation_contains(u64 token, u64 start, u64 end);
    /// Claim exactly [start, end) within a live RAII reservation. Returns
    /// success without exposing the inserted VMA node beyond the write lock.
    bool claim_reserved(const span_reservation_t &reservation, u64 start, u64 end, u64 flags, page_fault_method method,
                        u64 user_data);
    bool finish_reservation(const span_reservation_t &reservation);
    /// Internal token-authorized claim used by info_t's MemoryObject mapper.
    bool claim_persistent(u64 token, u64 start, u64 end, u64 map_flags, page_fault_method method, u64 user_data);

    vm_t *get_vm_area(u64 p);

    /// Callers inspecting a snapshot must hold get_lock() for the whole read.
    u64 mapping_generation_locked() const { return executable_.generation(); }
    const vm_t *executable_at_locked(u64 address);
    list_t &get_list() { return list; }
    lock::rw_lock_t &get_lock() { return list_lock; }
    bool clone_locked(info_t *info, vm_allocator &to, flag_t flag, bool &retry);

  private:
    friend class info_t;
    bool begin_persistent_release(u64 token);
    void abort_persistent_release(u64 token);
    bool finish_persistent_release(u64 token);
};

struct shared_info_t
{
    lock::spinlock_t spin_lock;
    freelibcxx::hash_set<process_id> shared_pid;
    shared_info_t(freelibcxx::Allocator *allocator)
        : shared_pid(allocator)
    {
    }
};

/// virtual memory info struct.
///
/// includes head and VMA
class info_t
{
  public:
    info_t();
    explicit info_t(arch::paging::bootstrap_tag_t);
    info_t(arch::paging::page_table_t paging);

    ~info_t();
    info_t(const info_t &) = delete;
    info_t &operator=(const info_t &) = delete;

    // break offset
    bool init_brk(u64 start);
    bool set_brk(u64 ptr);
    bool set_brk_now(u64 ptr);
    u64 get_brk();

    // mmap virtual address
    const vm_t *map_memory_object(u64 start, khandle backing, naos::data_plane::memory_object *object,
                                  u64 object_offset, u64 data_offset, u64 data_length, u64 map_length,
                                  flag_t page_ext_attr, na_status_t *failure = nullptr,
                                  bool physical_write_authorized = false);
    bool map_memory_object_reserved(u64 start, khandle backing, naos::data_plane::memory_object *object,
                                    u64 object_offset, u64 data_offset, u64 data_length, u64 map_length,
                                    flag_t page_ext_attr, const vm_allocator::span_reservation_t &reservation,
                                    bool physical_write_authorized = false);
    bool map_memory_object_reserved(u64 token, u64 start, khandle backing, naos::data_plane::memory_object *object,
                                    u64 object_offset, u64 data_offset, u64 data_length, u64 map_length,
                                    flag_t page_ext_attr, na_status_t *failure = nullptr,
                                    bool physical_write_authorized = false);
    /// Unmap every segment owned by token and release its remaining gaps.
    /// On a deferred-unmap failure the token remains closed to new maps and
    /// may be retried; no address is made available prematurely.
    bool release_span_persistent(u64 token);
    void prefault_shared_memory_object(u64 start, u64 length);

    bool unmap(u64 addr, u64 size);
    /// Change permissions on a page-aligned range within one VMA without replacing frames.
    bool protect(u64 addr, u64 size, flag_t access_flags, bool jit_authorized = false, na_status_t *failure = nullptr);
    /// Same protection operation, atomically scoped to the persistent token
    /// owning the MemoryObject mapping containing this range.
    bool protect_reserved(u64 token, u64 addr, u64 size, flag_t access_flags);
    /// Release the physical pages in an anonymous VMA without removing the
    /// VMA.  The next access faults in a fresh zero page.
    bool decommit(u64 addr, u64 size);
    /// Validate a previously decommitted anonymous VMA range for recommit.
    /// Pages remain demand-zero and are materialized by the normal fault path.
    bool commit(u64 addr, u64 size);

    bool share_to(process_id from_id, process_id to_id, info_t *info, bool &retry);
    /// Remove direct physical MemoryObject mappings after the owning process
    /// has stopped, then synchronize TLBs before their resource leases revoke.
    void revoke_physical_mappings();
    bool copy_at(u64 vir);

    void load();
    void flush_tlb(u64 address = 0, u64 pages = 0);
    void flush_pending_tlb();

    /// Replace the boot-only VMA list with one backed by the runtime allocator.
    void initialize_runtime_vma();
    arch::paging::page_table_t &paging() { return paging_; }
    vm_allocator &vma() { return vma_; }

    bool expand(page_fault_method method, u64 alignment_page, u64 access_address, vm_t *item);
    status_t status();
    void record_page_fault()
    {
        page_faults_.fetch_add(1, std::memory_order_relaxed);
        invalidate_status_cache();
    }
    void invalidate_status_cache() { status_generation_.fetch_add(1, std::memory_order_release); }

  private:
    bool expand_brk(u64 alignment_page, u64 access_address, vm_t *item);
    bool expand_vm(u64 alignment_page, u64 access_address, vm_t *item);
    bool expand_bss(u64 alignment_page, u64 access_address, vm_t *item);
    bool expand_memory_object(u64 alignment_page, u64 access_address, vm_t *item);
    bool protect_impl(u64 token, u64 addr, u64 size, flag_t access_flags, bool jit_authorized = false,
                      na_status_t *failure = nullptr);

  private:
    memory::vm::vm_allocator vma_;
    arch::paging::page_table_t paging_;

    const vm_t *heap_vm_;
    u64 heap_top_;
    std::atomic<u64> active_cpu_mask{0};
    lock::spinlock_t paging_spin_;
    lock::spinlock_t status_cache_lock_;
    std::atomic_uint32_t deferred_unmap_count_{0};
    std::atomic_uint64_t page_faults_{0};
    std::atomic_uint64_t peak_rss_pages_{0};
    std::atomic_uint64_t status_generation_{1};
    u64 cached_status_generation_ = 0;
    status_t cached_status_{};
    struct cpu_pcid_slot
    {
        u64 generation = 0;
        u16 pcid = 0;
        u64 tlb_gen = 0;
    };
    static constexpr u32 max_pcid_cpus = 64;
    cpu_pcid_slot pcid_slots_[max_pcid_cpus]{};
    std::atomic_uint64_t tlb_generation_{1};
};

/// map struct
struct map_t
{
    naos::data_plane::memory_object *memory_object;
    khandle backing;
    u64 file_offset;
    u64 file_length;
    /// Logical bytes begin at this offset within the page-rounded VMA.
    u64 data_offset;
    u64 data_length;
    u64 mmap_length;
    /// Persistent VM reservation that owns this mapping. Fork preserves
    /// the token only for reservations created with the inherit flag.
    u64 reservation_token = 0;
    bool shared;
    /// True when this mapping faults onto the object's own page frames instead
    /// of private COW pages.  Such mappings observe each other's writes
    /// directly, so they are never written back and never privatized on fork.
    bool pages_shared;
    bool physical_mapping_acquired = false;
    /// Held until the last writable PTE and TLB entry for this VMA are gone.
    bool writable_mapping_acquired = false;
    fault_history_t fault_history;
    info_t *vm_info;
    map_t(khandle backing, naos::data_plane::memory_object *object, u64 object_offset, u64 data_offset, u64 data_length,
          u64 map_length, bool shared, info_t *vmi)
        : memory_object(object)
        , backing(std::move(backing))
        , file_offset(object_offset)
        , file_length(map_length)
        , data_offset(data_offset)
        , data_length(data_length)
        , mmap_length(map_length)
        , shared(shared)
        , pages_shared(false)
        , fault_history()
        , vm_info(vmi) {};
    map_t(const map_t &rhs, info_t *vmi);
    ~map_t();
};

struct vm_t
{
    u64 start;
    u64 end;
    u64 flags;
    page_fault_method method;
    u64 user_data;
    u64 alloc_times = 0;
    u64 mapping_id = 0;

    vm_t fragment(u64 begin, u64 limit) const
    {
        auto part = *this;
        part.start = begin;
        part.end = limit;
        return part;
    }

    bool operator==(const vm_t &rhs) const { return rhs.end == end; }
    bool operator<(const vm_t &rhs) const { return end < rhs.end; }
    bool operator<=(const vm_t &rhs) const { return end <= rhs.end; }
    bool operator>(const vm_t &rhs) const { return end > rhs.end; }
    vm_t(u64 start, u64 end, u64 flags, page_fault_method method, u64 user_data)
        : start(start)
        , end(end)
        , flags(flags)
        , method(method)
        , user_data(user_data) {};
    vm_t(u64 start, u64 end, u64 flags)
        : start(start)
        , end(end)
        , flags(flags)
        , method(page_fault_method::none)
        , user_data(0) {};
};

} // namespace memory::vm
