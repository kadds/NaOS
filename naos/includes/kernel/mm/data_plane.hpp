#pragma once

#include "freelibcxx/vector.hpp"
#include "kernel/kobject.hpp"
#include "kernel/lock.hpp"
#include "kernel/mm/data_plane_dma.hpp"
#include "kernel/mm/new.hpp"
#include "kernel/wait.hpp"
#include "naos/abi.h"
#include <atomic>

namespace naos::ipc
{
class protocol_endpoint;
}

namespace task
{
struct process_t;
}

namespace memory::vm
{
struct fault_history_t;
}

namespace naos::data_plane
{

constexpr bool memory_object_device_mmio_mapping_is_allowed(u32 object_flags, u32 mapping_flags) noexcept
{
    if ((object_flags & NA_MEMORY_FLAG_DEVICE_MMIO) == 0)
        return true;
    return (mapping_flags & NA_MEMORY_MAP_SHARED) != 0 && (mapping_flags & NA_MEMORY_MAP_EXEC) == 0;
}

constexpr bool memory_object_scalar_ipc_is_allowed(u32 object_flags) noexcept
{
    return (object_flags & NA_MEMORY_FLAG_DEVICE_MMIO) == 0;
}

enum class page_fault_result : u8
{
    ready,
    blocked,
    failed,
};

class memory_object final : public kobject
{
  public:
    using release_callback = void (*)();
    using context_release_callback = void (*)(u64 context);
    struct page_alias_tag
    {
    };

    memory_object(u64 size, u32 flags);
    /// Non-owning page-backed view used as a pager I/O destination. The page
    /// owner keeps the frames alive until the view is destroyed.
    memory_object(byte *const *pages, u64 page_count, u64 size, page_alias_tag);
    /// Immutable zero-copy view over kernel-owned storage (the
    /// immutable-boot-object backing of USERSPACE_FILESYSTEM_ADR §5.1.3).
    /// Never allocates or copies: the size is not limited by
    /// NA_MEMORY_OBJECT_MAX_BYTES and the bytes are never truncated.
    memory_object(byte *storage, u64 size);
    /// Direct-mapped physical display/device memory (framebuffer service).
    /// `kernel_view` is the kernel's cached mapping of the same physical
    /// range (used by read/write IPC); user mappings fault directly onto the
    /// physical pages with write-through/uncached semantics instead of
    /// copying through a shadow buffer.  The physical base must be
    /// page-aligned; the size is not limited by NA_MEMORY_OBJECT_MAX_BYTES.
    memory_object(phy_addr_t physical, byte *kernel_view, u64 size, release_callback on_release = nullptr,
                  u64 release_context = 0);
    /// Direct physical view with an explicit read-only/writeable object flag.
    memory_object(phy_addr_t physical, byte *kernel_view, u64 size, u32 flags, release_callback on_release = nullptr,
                  u64 release_context = 0);
    memory_object(phy_addr_t physical, byte *kernel_view, u64 size, u32 flags, context_release_callback on_release,
                  u64 release_context);
    ~memory_object() override;

    static constexpr type_e type_of() { return type_e::memory_object; }

    bool readable(u64 offset, u64 size) const;
    bool writable(u64 offset, u64 size) const;
    na_status_t read(u64 offset, byte *destination, u64 size, u64 &actual, const khandle &backing = {}) const;
    na_status_t write(u64 offset, const byte *source, u64 size, u64 &actual);

    u64 size() const;
    na_status_t resize(u64 new_size);
    u32 flags() const { return flags_.load(std::memory_order_acquire); }
    bool immutable() const { return (flags() & NA_MEMORY_FLAG_IMMUTABLE) != 0; }
    bool resizable() const { return (flags() & NA_MEMORY_FLAG_RESIZABLE) != 0; }
    na_status_t seal();
    na_status_t acquire_writable_mapping();
    void release_writable_mapping();
    /// Non-null physical base when this object is direct-mapped device
    /// memory (framebuffer).  The kernel view remains valid for read/write.
    phy_addr_t physical() const { return physical_; }
    /// Kernel ledger identity for a direct physical object, or zero for a
    /// device view that is not backed by the physical-resource ledger.
    u64 physical_resource_id() const
    {
        return physical_.get() != nullptr && ledger_managed_resource_ ? release_context_ : 0;
    }
    /// Account one address-space VMA using this direct physical object.
    bool acquire_physical_mapping();
    /// Drop one VMA after its page table and TLB entries are gone. Returns
    /// true only for the final mapping of the object.
    bool release_physical_mapping();

    /// Bind the object's owned bytes to page frames and make those frames the
    /// single source of truth for both the kernel view and every
    /// NA_MEMORY_MAP_SHARED mapping.  Idempotent.  Returns
    /// NA_STATUS_NOT_SUPPORTED for device memory. Immutable external views
    /// only allocate cached frames when explicitly mapped as immutable.
    na_status_t publish_shared_pages(bool cache_immutable_view = false);
    /// Physical frame backing the page holding `object_offset`.  Null when the
    /// object is not page backed or the offset is outside the object, so a
    /// faulting mapping can fall back to a private page.
    phy_addr_t page_frame(u64 object_offset) const;
    /// Resolve one full, owned RAM page for a DMA mapping. The caller must keep
    /// a MemoryObject handle alive until the device mapping is invalidated.
    na_status_t dma_page_frame(u64 object_offset, dma_direction direction, phy_addr_t &frame) const;
    /// True once publish_shared_pages() bound owned bytes to page frames.
    bool page_backed() const;
    /// True when page frames are borrowed from another object and may alias
    /// pages visible through a distinct MemoryObject wrapper.
    bool has_borrowed_page_frames() const { return !pages_owned_; }
    /// True when pages are supplied lazily by a user-space File pager.
    bool pager_backed() const;

    /// Attach the File client used by the existing map/exec boundary as this
    /// object's lazy pager. The caller must have validated the capability.
    na_status_t attach_pager(khandle pager);

    /// Resolve one page through the attached user-space pager. In interrupt
    /// context this registers the current thread and returns blocked; the
    /// pager worker performs the actual IPC and wakes the thread.
    page_fault_result fault_page(u64 object_offset, const khandle &backing = {},
                                 memory::vm::fault_history_t *history = nullptr) const;

    /// Service a page request previously marked as loading. The request may
    /// cover a small aligned prefetch window. This is called by the pager
    /// worker, outside interrupt context.
    bool service_fault_pages(u64 first_page, u64 page_count) const;

  private:
    /// Logical size of the owned storage, without the page-cache rounding.
    u64 owned_size_locked() const;
    /// Page-cache accessors usable from const helpers.
    u64 page_count() const { return pages_.size(); }
    byte *page_at(u64 index) const { return pages_.data()[index]; }
    bool readable_locked(u64 offset, u64 size) const;
    bool writable_locked(u64 offset, u64 size) const;
    void read_locked(u64 offset, byte *destination, u64 size) const;
    void write_locked(u64 offset, const byte *source, u64 size);
    bool pager_backed_locked() const { return static_cast<bool>(pager_); }

    mutable lock::spinlock_t lock_;
    freelibcxx::vector<byte> bytes_;
    std::atomic<u32> flags_;
    u64 writable_mappings_ = 0;
    /// Non-null when this object is an external view over kernel-owned
    /// storage instead of an owned byte vector.  For direct-mapped device
    /// memory this is the kernel's cached view of the physical range.
    byte *view_ = nullptr;
    u64 view_size_ = 0;
    /// Page-aligned kernel view of the owned bytes, populated by
    /// publish_shared_pages().  Once non-empty these frames replace `bytes_`
    /// as the object's storage so a shared user mapping cannot diverge from
    /// the kernel view.
    freelibcxx::vector<byte *> pages_;
    u64 pages_size_ = 0;
    bool pages_owned_ = true;
    khandle pager_;
    freelibcxx::vector<u8> page_states_;
    mutable task::wait_queue_t pager_wait_queue_;
    naos::ipc::protocol_endpoint *pager_endpoint_ = nullptr;
    /// Physical base of direct-mapped device memory; null for heap objects
    /// and immutable boot-archive views.
    phy_addr_t physical_{nullptr};
    release_callback on_release_ = nullptr;
    context_release_callback on_context_release_ = nullptr;
    u64 release_context_ = 0;
    bool ledger_managed_resource_ = false;
};

void init_pager_worker();
} // namespace naos::data_plane
