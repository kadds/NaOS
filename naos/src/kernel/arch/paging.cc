#include "kernel/arch/paging.hpp"
#include "freelibcxx/optional.hpp"
#include "kernel/arch/cpu.hpp"
#include "kernel/arch/cpu_info.hpp"
#include "kernel/arch/klib.hpp"
#include "kernel/arch/mm.hpp"
#include "kernel/arch/smp.hpp"
#include "kernel/common.hpp"
#include "kernel/kernel.hpp"
#include "kernel/lock.hpp"
#include "kernel/log.hpp"
#include "kernel/mm/kasan.hpp"
#include "kernel/mm/memory.hpp"
#include "kernel/mm/mm.hpp"
#include "kernel/mm/new.hpp"
#include "kernel/mm/vm.hpp"
#include "kernel/mm/zone.hpp"
#include "kernel/smp.hpp"
#include "kernel/ucontext.hpp"
#include <atomic>
#include <limits>
#include <termios.h>
#include <type_traits>
KLOG_MODULE(arch);
namespace arch::paging
{
namespace
{
constexpr u64 deferred_unmap_marker = 1ull << 9;
} // namespace

static_assert(sizeof(pml4t) == 0x1000 && sizeof(pdpt) == 0x1000 && sizeof(pdt) == 0x1000 && sizeof(pt) == 0x1000,
              "sizeof paging struct is not 4KB.");

template <typename T>
concept page_table = requires(T t) {
    t[0];
    t.is_page_table();
};

template <typename PageTable>
    requires page_table<PageTable>
memory::page *page_table2page(PageTable &base)
{
    return memory::global_zones->get_page(&base);
}

template <typename T>
    requires page_table<T>
T *new_page_table()
{
    static_assert(sizeof(T) == 0x1000, "type _T must be a page table");
    void *storage = memory::alloc_pages(0, memory::alloc_flags::no_fail, memory::physical_page_category::page_tables);
    auto *p = new (storage) T();
    memory::pt_page_view(memory::va_to_page(p)).init(0);
    return p;
}

template <typename T>
    requires page_table<T>
T *try_new_page_table()
{
    static_assert(sizeof(T) == 0x1000, "type _T must be a page table");
    void *storage = memory::try_alloc_pages(0, memory::alloc_flags::none, memory::physical_page_category::page_tables);
    if (storage == nullptr)
        return nullptr;
    auto *table = new (storage) T();
    memory::pt_page_view(memory::va_to_page(table)).init(0);
    return table;
}

template <typename T>
    requires page_table<T>
void delete_page_table(T *addr)
{
    static_assert(sizeof(T) == 0x1000, "type _T must be a page table");
    if (addr == nullptr)
        return;
    memory::page *const p = memory::va_to_page(addr);
    if (p != nullptr && p->ref_count() == 1 && p->type() == memory::page_type::page_table)
        memory::pt_page_view(p).release();
    addr->~T();
    memory::free_pages(addr);
}

void *base_entry::get_addr() const { return memory::pa2va(phy_addr_t::from((u64)data & 0xF'FFFF'FFFF'F000UL)); }

phy_addr_t base_entry::get_phy_addr() const { return phy_addr_t::from((void *)((u64)data & 0xF'FFFF'FFFF'F000UL)); }

void base_entry::set_addr(void *ptr)
{
    data = (data & ~0xF'FFFF'FFFF'F000UL) | (((u64)memory::va2pa(ptr)()) & 0xF'FFFF'FFFF'F000UL);
}

void base_entry::set_phy_addr(void *ptr)
{
    data = (data & ~0xF'FFFF'FFFF'F000UL) | (((u64)ptr) & 0xF'FFFF'FFFF'F000UL);
}

// Splitting a user large page preserves a reference to the original buddy
// block for each 4 KiB mapping. A subpage is never passed to the buddy free.
void *leaf_reference_frame(const base_entry &entry)
{
    auto *frame = entry.get_addr();
    if (entry.flags() & flags::compound_2m)
        return memory::align_down(frame, frame_size::size_2mb);
    return frame;
}

inline int get_bits(u64 addr, u8 start_bit, u8 bit_count) { return (addr >> start_bit) & ((1 << (bit_count + 1)) - 1); }

lock::spinlock_t share_spin;

void flush_tlb_permission_changes(u64 old_flags, u64 new_flags, std::atomic_bool &tlb_flush_pending)
{
    constexpr u64 permission_bits = flags::present | flags::writable | flags::user_mode | flags::no_execute;
    if ((old_flags ^ new_flags) & permission_bits)
    {
        // The current CPU must observe the stricter permission before leaving
        // the map operation; remote CPUs are shot down after the VM paging lock
        // is released to avoid waiting on CPUs that cannot take IPIs yet.
        page_table_t::reload();
        tlb_flush_pending.store(true, std::memory_order_release);
    }
}

template <typename PageTable, typename PageEntry>
    requires page_table<PageTable>
bool share_page_entry(PageTable &base, PageEntry &entry, u64 flags, u64 actions, std::atomic_bool &tlb_flush_pending)
{
    if (actions & action_flags::shared_kernel)
    {
        // Kernel virtual mappings are intentionally visible in every address
        // space.  COW-cloning a lower kernel table would make a later vmalloc
        // invisible to the currently running user process.
        const u64 old_flags = entry.flags();
        const u64 new_flags = old_flags | flags;
        entry.set_flags(new_flags);
        flush_tlb_permission_changes(old_flags, new_flags, tlb_flush_pending);
        return false;
    }
    auto readonly_flags = flags & ~flags::writable;
    if (readonly_flags == flags && !(actions & action_flags::copy_all))
    {
        // nothing to share
        return false;
    }
    auto &next = entry.next();
    if (memory::global_zones->get_page_reference(&next) == 1)
    {
        const u64 old_flags = entry.flags();
        entry.set_flags(flags);
        flush_tlb_permission_changes(old_flags, flags, tlb_flush_pending);
        return false;
    }

    // Most mappings are private to one address space. Avoid taking the
    // global sharing lock for that common case; it is only needed while
    // cloning a page-table node that is actually shared. Keep TLB shootdown
    // outside the lock so remote CPUs can always service their IPI handlers.
    bool tlb_change = false;
    const bool cloned = [&]() {
        uctx::RawSpinLockUninterruptibleContext icu(share_spin);
        if (memory::global_zones->get_page_reference(&next) == 1)
        {
            const u64 old_flags = entry.flags();
            entry.set_flags(flags);
            tlb_change =
                ((old_flags ^ flags) & (flags::present | flags::writable | flags::user_mode | flags::no_execute)) != 0;
            return false;
        }

        using NextPageTable = std::remove_reference_t<decltype(entry.next())>;

        int old_counter = memory::pt_page_view(page_table2page(next)).entries();
        const int observed_counter = counter(next);
        if (old_counter != observed_counter)
        {
            // Kernel page-table entries are shared with every user address space.
            // A stale cached child count must not turn a harmless first mapping
            // into a kernel panic (and, worse, make the copy loop omit entries).
            // Reconcile from the authoritative present-bit scan before cloning.
            KLOG_WARN("reconciling page-table counter {} -> {}", old_counter, observed_counter);
            old_counter = observed_counter;
            memory::pt_page_view(page_table2page(next)).set_entries(static_cast<u16>(observed_counter));
        }

        auto p = new_page_table<NextPageTable>();

        // Copy the next-level page entries. Preserve each child's execute and
        // user permissions while making writable mappings fault through COW.
        int new_counter = 0;
        for (int i = 0; i < 512 && new_counter < old_counter; i++)
        {
            if (next[i].is_present())
            {
                using ChildEntry = std::remove_cvref_t<decltype(next[i])>;
                if constexpr (std::is_same_v<ChildEntry, pdpt_entry> || std::is_same_v<ChildEntry, pd_entry>)
                {
                    // Large-page COW needs range-aware reference accounting and
                    // splitting. Reject rather than pretending the base frame
                    // represents the entire mapping.
                    if (next[i].is_big_page())
                        KLOG_PANIC("Large-page COW clone is unsupported");
                }
                memory::page *page = memory::va_to_page(leaf_reference_frame(next[i]));
                if (unlikely(page == nullptr || !page->try_get_ref()))
                    KLOG_PANIC("COW clone failed to reference page");
                next[i].set_flags(next[i].flags() & ~flags::writable);
                (*p)[i] = next[i];
                new_counter++;
            }
        }
        kassert(new_counter == old_counter, "{} != {}", new_counter, old_counter);

        delete_page_table(&next);
        memory::pt_page_view(page_table2page(*p)).set_entries(static_cast<u16>(new_counter));
        entry.set_next(p);
        entry.set_flags(flags);
        tlb_change = true;
        return true;
    }();

    if (tlb_change)
    {
        page_table_t::reload();
        tlb_flush_pending.store(true, std::memory_order_release);
    }
    return cloned;
}

template <typename PageTable>
    requires page_table<PageTable>
int counter(PageTable &base)
{
    int n = 0;
    for (int i = 0; i < 512; i++)
    {
        if (base[i].is_present())
        {
            n++;
        }
    }
    return n;
}

bool split_huge_page(pdpt_entry &entry)
{
    if (!entry.is_present() || !entry.is_big_page())
        return false;

    auto *directory = try_new_page_table<pdt>();
    if (directory == nullptr)
        return false;

    const u64 old_flags = entry.flags();
    const bool huge_page_pat = (entry.data & (1ull << 12)) != 0;
    const u64 physical_base = reinterpret_cast<u64>(entry.get_phy_addr().get()) & ~(frame_size::size_1gb - 1);
    for (u64 index = 0; index < 512; ++index)
    {
        auto &child = (*directory)[index];
        child.set_phy_addr(reinterpret_cast<void *>(physical_base + index * frame_size::size_2mb));
        child.set_flags(old_flags);
        if (huge_page_pat)
            child.data |= 1ull << 12;
    }
    memory::pt_page_view(page_table2page(*directory)).set_entries(512);

    entry.set_next(directory);
    entry.set_flags(flags::present | flags::writable);
    return true;
}

bool split_big_page(pd_entry &entry)
{
    if (!entry.is_present() || !entry.is_big_page())
        return false;

    auto *table = try_new_page_table<pt>();
    if (table == nullptr)
        return false;

    const u64 old_flags = entry.flags();
    const bool large_page_pat = (entry.data & (1ull << 12)) != 0;
    const u64 physical_base = reinterpret_cast<u64>(entry.get_phy_addr().get()) & ~(frame_size::size_2mb - 1);
    u64 leaf_flags = old_flags & ~flags::big_page;
    if (large_page_pat)
        leaf_flags |= flags::attribute_ext;
    for (u64 index = 0; index < 512; ++index)
    {
        auto &child = (*table)[index];
        child.set_phy_addr(reinterpret_cast<void *>(physical_base + index * frame_size::size_4kb));
        child.set_flags(leaf_flags);
    }
    memory::pt_page_view(page_table2page(*table)).set_entries(512);

    entry.set_next(table);
    entry.set_flags(flags::present | flags::writable);
    return true;
}

// Turn a user 2 MiB mapping into ordinary PTEs without copying data or
// changing its virtual address. Owned mappings retain one reference per
// subpage to the compound buddy allocation until it is no longer mapped.
bool split_user_big_page(pd_entry &entry, bool borrowed)
{
    if (!entry.is_present() || !entry.is_big_page() || !entry.is_user_mode())
        return false;
    const auto physical = memory::align_down(reinterpret_cast<u64>(entry.get_phy_addr().get()), frame_size::size_2mb);
    auto *head = memory::pa_to_page(phy_addr_t::from(physical));
    if (!borrowed &&
        (head == nullptr ||
         (head->type() != memory::page_type::allocated_buddy && head->type() != memory::page_type::user_page) ||
         head->buddy_order() != 9 || head->ref_count() == 0))
        return false;
    auto *table = try_new_page_table<pt>();
    if (table == nullptr)
        return false;
    const u64 old_flags = entry.flags();
    u64 permissions = old_flags & ~flags::big_page;
    if (entry.data & (1ull << 12))
        permissions |= flags::attribute_ext;
    if (!borrowed)
    {
        permissions |= flags::compound_2m;
        if (unlikely(!head->try_add_ref(big_pages - 1)))
            KLOG_PANIC("split_user_big_page failed to reference compound head");
    }
    for (u64 index = 0; index < big_pages; ++index)
    {
        auto &leaf = (*table)[index];
        leaf.set_phy_addr(reinterpret_cast<void *>(physical + index * frame_size::size_4kb));
        leaf.set_flags(permissions);
    }
    memory::pt_page_view(page_table2page(*table)).set_entries(big_pages);
    entry.set_next(table);
    entry.set_flags(flags::present | flags::writable | flags::user_mode);
    return true;
}

namespace
{
bool configure_non_available_physical_aliases_uncacheable(page_table_t &paging, u64 mapped_bytes)
{
    if (kernel_args == nullptr || kernel_args->mmap == 0 || kernel_args->mmap_count == 0)
        return false;
    const auto *map = memory::pa2va<const kernel_memory_map_item *>(phy_addr_t::from(kernel_args->mmap));
    if (map == nullptr)
        return false;

    constexpr u64 uncacheable_flags = flags::write_through | flags::cache_disable;
    const auto set_uncacheable_bytes = [&](u64 base, u64 end) {
        if (base >= end)
            return true;
        if (end > ~u64{0} - (memory::page_size - 1))
            return false;
        const u64 page_base = base & ~(memory::page_size - 1);
        const u64 page_end = (end + memory::page_size - 1) & ~(memory::page_size - 1);
        return page_end <= mapped_bytes && page_end >= page_base &&
               paging.set_linear_cache_flags(phy_addr_t::from(page_base),
                                             static_cast<size_t>((page_end - page_base) / memory::page_size),
                                             uncacheable_flags);
    };

    for (u64 index = 0; index < kernel_args->mmap_count; ++index)
    {
        const auto &left = map[index];
        if (left.len == 0)
            continue;
        if (left.addr > ~u64{0} - left.len)
            return false;
        if (left.addr >= mapped_bytes)
            continue;
        const u64 left_end = left.addr + (left.len > mapped_bytes - left.addr ? mapped_bytes - left.addr : left.len);
        for (u64 other_index = index + 1; other_index < kernel_args->mmap_count; ++other_index)
        {
            const auto &right = map[other_index];
            if (right.len == 0)
                continue;
            if (right.addr > ~u64{0} - right.len)
                return false;
            if (right.addr >= mapped_bytes)
                continue;
            const u64 right_end =
                right.addr + (right.len > mapped_bytes - right.addr ? mapped_bytes - right.addr : right.len);
            if (left.addr < right_end && right.addr < left_end &&
                (left.map_type == map_type_t::available || right.map_type == map_type_t::available))
                return false;
        }
    }

    u64 available_ranges = 0;
    for (u64 index = 0; index < kernel_args->mmap_count; ++index)
    {
        const auto &item = map[index];
        if (item.len == 0 || item.map_type != map_type_t::available || item.addr >= mapped_bytes)
            continue;
        if (item.addr > ~u64{0} - item.len)
            return false;
        available_ranges++;
    }

    u64 cursor = 0;
    u64 visited_ranges = 0;
    while (visited_ranges < available_ranges)
    {
        const kernel_memory_map_item *next_range = nullptr;
        for (u64 index = 0; index < kernel_args->mmap_count; ++index)
        {
            const auto &item = map[index];
            if (item.len == 0 || item.map_type != map_type_t::available || item.addr < cursor ||
                item.addr >= mapped_bytes)
                continue;
            if (next_range == nullptr || item.addr < next_range->addr)
                next_range = &item;
        }
        if (next_range == nullptr)
            return false;

        if (!set_uncacheable_bytes(cursor, next_range->addr))
            return false;
        const u64 available_length =
            next_range->len > mapped_bytes - next_range->addr ? mapped_bytes - next_range->addr : next_range->len;
        cursor = next_range->addr + available_length;
        visited_ranges++;
    }
    return set_uncacheable_bytes(cursor, mapped_bytes);
}
} // namespace

void flush_caches_for_kernel_mapping_transition() { __asm__ __volatile__("mfence\n\twbinvd\n\tmfence" : : : "memory"); }

void initialize_non_available_aliases()
{
    const u64 mapped_bytes = memory::align_up(memory::get_max_maped_memory(), frame_size::size_2mb);
    if (!configure_non_available_physical_aliases_uncacheable(memory::kernel_vm_info->paging(), mapped_bytes))
        KLOG_PANIC("Unable to establish consistent cache types for reserved physical aliases");
}

NoReturn void error_map()
{
    KLOG_PANIC("Unsupported operation at virtual address map. A virtual address has been mapped, out of range or "
               "not aligned.");
}

NoReturn void error_unmap()
{
    KLOG_PANIC("Unsupported operation at virtual address unmap. A virtual address hasn't been mapped, out of range "
               "or not aligned.");
}

pml4t *current()
{
    u64 v;
    __asm__ __volatile__("movq %%cr3, %0	\n\t" : "=r"(v) : :);
    return memory::pa2va<pml4t *>(phy_addr_t::from(v));
}

page_table_t::page_table_t()
    : self_(true)
{
    base_ = new_page_table<pml4t>();
}
page_table_t &page_table_t::operator=(page_table_t &&rhs)
{
    if (&rhs == this)
    {
        return *this;
    }
    if (base_ != nullptr && self_)
    {
        delete_page_table<pml4t>(base_);
    }

    base_ = rhs.base_;
    self_ = rhs.self_;

    rhs.base_ = nullptr;

    return *this;
}

page_table_t::~page_table_t()
{
    if (base_ != nullptr && self_)
    {
        delete_page_table<pml4t>(base_);
    }
}

namespace
{
std::atomic_bool pcid_active_flag{false};
std::atomic_bool invpcid_active_flag{false};
} // namespace

bool enable_pcid()
{
    if (!arch::cpu_info::has_feature(arch::cpu_info::feature::pcid))
        return false;
    const bool has_invpcid = arch::cpu_info::has_feature(arch::cpu_info::feature::invpcid);

    u64 cr4 = 0;
    __asm__ __volatile__("movq %%cr4, %0" : "=r"(cr4));
    cr4 |= (1ULL << 17); // CR4.PCIDE
    __asm__ __volatile__("movq %0, %%cr4" : : "r"(cr4) : "memory");

    pcid_active_flag.store(true, std::memory_order_release);
    if (has_invpcid)
        invpcid_active_flag.store(true, std::memory_order_release);
    return true;
}

bool pcid_enabled() { return pcid_active_flag.load(std::memory_order_acquire); }

bool invpcid_enabled() { return invpcid_active_flag.load(std::memory_order_acquire); }

void invpcid_single_context(u16 pcid)
{
    if (!invpcid_enabled())
        return;
    struct
    {
        u64 pcid;
        u64 addr;
    } desc{static_cast<u64>(pcid & 0xFFFU), 0};
    constexpr u64 type_single_context = 1;
    __asm__ __volatile__("invpcid %1, %0" : : "r"(type_single_context), "m"(desc) : "memory");
}

void invpcid_all_nonglobal()
{
    if (!invpcid_enabled())
        return;
    struct
    {
        u64 pcid;
        u64 addr;
    } desc{0, 0};
    constexpr u64 type_all_nonglobal = 3;
    __asm__ __volatile__("invpcid %1, %0" : : "r"(type_all_nonglobal), "m"(desc) : "memory");
}

void page_table_t::load()
{
    const u64 physical_base = reinterpret_cast<u64>(base_) - memory::linear_addr_offset;
    __asm__ __volatile__("movq %0, %%cr3\t\n\t" : : "r"(physical_base) : "memory");
}

void page_table_t::load_pcid(u16 pcid, bool noflush)
{
    const u64 physical_base = reinterpret_cast<u64>(base_) - memory::linear_addr_offset;
    const u64 cr3_value = physical_base | static_cast<u64>(pcid & 0xFFFU) | (noflush ? (1ULL << 63) : 0ULL);
    __asm__ __volatile__("movq %0, %%cr3\t\n\t" : : "r"(cr3_value) : "memory");
}

void page_table_t::reload()
{
    u64 c = 0;
    __asm__ __volatile__("movq %%cr3, %0	\n\t"
                         "btrq $63, %0	\n\t"
                         "movq %0, %%cr3	\n\t"
                         : "+r"(c)
                         :
                         : "memory");
}

void page_table_t::flush_tlb()
{
    if (memory::kernel_vm_info)
        memory::kernel_vm_info->paging().take_pending_tlb();
    ::SMP::flush_all_tlb();
}

void page_table_t::flush_pending_tlb()
{
    if (memory::kernel_vm_info && memory::kernel_vm_info->paging().take_pending_tlb())
        ::SMP::flush_all_tlb();
}

bool page_table_t::set_linear_cache_flags(phy_addr_t physical_base, size_t pages, u64 cache_flags)
{
    constexpr u64 cache_mask = flags::write_through | flags::cache_disable;
    u64 physical = reinterpret_cast<u64>(physical_base());
    if ((physical & (frame_size::size_4kb - 1)) != 0 || (cache_flags & ~cache_mask) != 0 ||
        pages > (~u64{0} - physical) / frame_size::size_4kb || physical > ~u64{0} - memory::minimum_kernel_addr)
        return false;

    size_t remaining_pages = pages;
    while (remaining_pages != 0)
    {
        const u64 virtual_address = memory::minimum_kernel_addr + physical;
        auto index = from_virt_addr(virtual_address);
        auto [pml4e_index, pdpe_index, pde_index, pte_index] = index.unpack();
        auto &pml4e = (*base_)[pml4e_index];
        if (!pml4e.is_present())
            return false;
        auto &pdpe = pml4e[pdpe_index];
        if (!pdpe.is_present())
            return false;

        if (pdpe.is_big_page())
        {
            const u64 huge_base = reinterpret_cast<u64>(pdpe.get_phy_addr().get()) & ~(frame_size::size_1gb - 1);
            const u64 huge_offset = virtual_address & (frame_size::size_1gb - 1);
            if (huge_base > ~u64{0} - huge_offset || huge_base + huge_offset != physical)
                return false;
            if (huge_offset == 0 && remaining_pages >= huge_pages)
            {
                pdpe.set_flags((pdpe.flags() & ~cache_mask) | cache_flags);
                physical += frame_size::size_1gb;
                remaining_pages -= huge_pages;
                continue;
            }
            if (!split_huge_page(pdpe))
                return false;
            continue;
        }

        auto &pde = pdpe[pde_index];
        if (!pde.is_present())
            return false;
        if (pde.is_big_page())
        {
            const u64 big_base = reinterpret_cast<u64>(pde.get_phy_addr().get()) & ~(frame_size::size_2mb - 1);
            const u64 big_offset = virtual_address & (frame_size::size_2mb - 1);
            if (big_base > ~u64{0} - big_offset || big_base + big_offset != physical)
                return false;
            if (big_offset == 0 && remaining_pages >= big_pages)
            {
                pde.set_flags((pde.flags() & ~cache_mask) | cache_flags);
                physical += frame_size::size_2mb;
                remaining_pages -= big_pages;
                continue;
            }
            if (!split_big_page(pde))
                return false;
            continue;
        }

        auto &pte = pde[pte_index];
        if (!pte.is_present() || reinterpret_cast<u64>(pte.get_phy_addr().get()) != physical)
            return false;
        pte.set_flags((pte.flags() & ~cache_mask) | cache_flags);
        physical += frame_size::size_4kb;
        remaining_pages--;
    }
    return true;
}

void page_table_t::map(void *virt_start, size_t pages, u64 flags, u64 actions, memory::physical_page_category category)
{
    // virtual address doesn't align of 4kb
    auto p = reinterpret_cast<uintptr_t>(virt_start);
    if (p & (frame_size::size_4kb - 1))
    {
        error_map();
    }
    flags |= flags::present;
    if ((flags & flags::user_mode) != 0)
        category = memory::physical_page_category::user_anonymous;

    auto index = from_virt_addr(p);
    auto [pml4e_index, pdpe_index, pde_index, pte_index] = index.unpack();

    ensure(pml4e_index, pdpe_index, pde_index, flags, actions);

    for (size_t i = 0; i < pages; i++, pte_index++)
    {
        if (normalize_index(pml4e_index, pdpe_index, pde_index, pte_index))
        {
            ensure(pml4e_index, pdpe_index, pde_index, flags, actions);
        }

        auto &pe = (*base_)[pml4e_index][pdpe_index][pde_index][pte_index];

        auto old_addr = pe.get_addr();
        void *target_addr = old_addr;

        if (pe.is_present())
        {
            if (!(actions & action_flags::override))
            {
                error_map();
            }
            auto page = memory::va_to_page(leaf_reference_frame(pe));
            if (page != nullptr && page->ref_count() >= 1)
            {
                // if (page->get_ref_count() != 1)
                // {
                target_addr = memory::alloc_pages(0, memory::alloc_flags::no_fail, category);
                memcpy(target_addr, old_addr, frame_size::size_4kb);
                memory::free_pages(leaf_reference_frame(pe));
                // }
            }
            else
            {
                error_map();
            }
        }
        else
        {
            if (actions & action_flags::cow)
            {
                error_map();
            }

            target_addr = memory::alloc_pages(0, memory::alloc_flags::no_fail, category);
            memory::pt_page_view(page_table2page((*base_)[pml4e_index][pdpe_index][pde_index].next())).inc_entries();
        }

        pe.set_addr(target_addr);
        pe.set_flags(flags);
    }
}

void page_table_t::map_to(void *virt_start, size_t pages, phy_addr_t phy_start, u64 flags, u64 actions)
{
    auto p = reinterpret_cast<uintptr_t>(virt_start);
    if (p & (frame_size::size_4kb - 1))
    {
        error_map();
    }
    flags |= flags::present;

    auto index = from_virt_addr(p);
    auto [pml4e_index, pdpe_index, pde_index, pte_index] = index.unpack();

    ensure(pml4e_index, pdpe_index, pde_index, flags, actions);

    for (size_t i = 0; i < pages; i++, pte_index++)
    {
        if (normalize_index(pml4e_index, pdpe_index, pde_index, pte_index))
        {
            ensure(pml4e_index, pdpe_index, pde_index, flags, actions);
        }
        auto &pe = (*base_)[pml4e_index][pdpe_index][pde_index][pte_index];

        if (!pe.is_present())
        {
            memory::pt_page_view(page_table2page((*base_)[pml4e_index][pdpe_index][pde_index].next())).inc_entries();
        }
        pe.set_phy_addr(phy_start());
        pe.set_flags(flags);

        phy_start += frame_size::size_4kb;
    }
}

void page_table_t::big_page_map_to(void *virt_start, size_t pages, phy_addr_t phy_start, u64 flags, u64 actions)
{
    auto p = reinterpret_cast<uintptr_t>(virt_start);
    if (p & (frame_size::size_2mb - 1))
    {
        error_map();
    }
    if (pages & (big_pages - 1))
    {
        error_map();
    }

    flags |= flags::present;

    auto index = from_virt_addr(p);
    auto [pml4e_index, pdpe_index, pde_index, pte_index] = index.unpack();

    ensure(pml4e_index, pdpe_index, flags, actions);

    for (size_t i = 0; i < pages; i += big_pages, pde_index++)
    {
        if (normalize_index(pml4e_index, pdpe_index, pde_index, pte_index))
        {
            ensure(pml4e_index, pdpe_index, flags, actions);
        }
        auto &pde = (*base_)[pml4e_index][pdpe_index][pde_index];

        if (!pde.is_present())
        {
            memory::pt_page_view(page_table2page((*base_)[pml4e_index][pdpe_index].next())).inc_entries();
        }
        pde.set_phy_addr(phy_start());
        pde.set_flags(flags | flags::big_page);

        phy_start += frame_size::size_2mb;
    }
}

void page_table_t::huge_page_map_to(void *virt_start, size_t pages, phy_addr_t phy_start, u64 flags, u64 actions)
{
    auto p = reinterpret_cast<uintptr_t>(virt_start);
    if (p & (frame_size::size_1gb - 1))
    {
        error_map();
    }
    if (pages & (huge_pages - 1))
    {
        error_map();
    }

    flags |= flags::present;

    auto index = from_virt_addr(p);
    auto [pml4e_index, pdpe_index, pde_index, pte_index] = index.unpack();

    ensure(pml4e_index, flags, actions);

    for (size_t i = 0; i < pages; i += huge_pages, pdpe_index++)
    {
        if (normalize_index(pml4e_index, pdpe_index, pde_index, pte_index))
        {
            ensure(pml4e_index, flags, actions);
        }

        auto &pdpe = (*base_)[pml4e_index][pdpe_index];

        if (!pdpe.is_present())
        {
            memory::pt_page_view(page_table2page((*base_)[pml4e_index].next())).inc_entries();
        }
        pdpe.set_phy_addr(phy_start());
        pdpe.set_flags(flags | flags::huge_page);

        phy_start += frame_size::size_1gb;
    }
}

void page_table_t::prepare_kernel_space()
{
    for (int pml4e_index = 256; pml4e_index < 512; pml4e_index++)
    {
        auto &pml4e = (*base_)[pml4e_index];
        if (pml4e.is_present())
        {
            continue;
        }
        memory::pt_page_view(page_table2page(*base_)).inc_entries();
        pml4e.set_next(new_page_table<pdpt>());
        pml4e.set_flags(flags::writable | flags::present);
    }
}

void page_table_t::map_kernel_space()
{
    // Always copy from the canonical kernel page table.  Using CR3 here is
    // incorrect when a user process is currently running: a vmalloc update
    // would copy that process's already-stale kernel half back over itself.
    if (memory::kernel_vm_info == nullptr || &memory::kernel_vm_info->paging() == this)
        return;
    auto &kernel_paging = memory::kernel_vm_info->paging();
    for (int pml4e_index = 256; pml4e_index < 512; pml4e_index++)
    {
        auto &src = (*kernel_paging.base_)[pml4e_index];
        auto &dst = (*base_)[pml4e_index];
        const bool was_present = dst.is_present();
        (*base_)[pml4e_index] = src;
        if (src.is_present() && !was_present)
        {
            memory::pt_page_view(page_table2page(*base_)).inc_entries();
        }
    }
}

void page_table_t::unmap(void *virt_start, size_t pages, bool release_frames)
{
    unmap_impl(virt_start, pages, release_frames, false, false, false);
}

void page_table_t::unmap_preserve_page_tables(void *virt_start, size_t pages, bool release_frames)
{
    unmap_impl(virt_start, pages, release_frames, false, false, true);
}

void page_table_t::unmap_deferred_reclaim(void *virt_start, size_t pages, bool release_frames)
{
    unmap_impl(virt_start, pages, release_frames, true, false, false);
}

void page_table_t::reclaim_unmapped(void *virt_start, size_t pages, bool release_frames)
{
    unmap_impl(virt_start, pages, release_frames, false, true, false);
}

void page_table_t::unmap_impl(void *virt_start, size_t pages, bool release_frames, bool defer_reclaim,
                              bool reclaim_deferred, bool preserve_page_tables)
{
    auto p = reinterpret_cast<uintptr_t>(virt_start);
    if (p & (frame_size::size_4kb - 1))
    {
        error_unmap();
    }

    auto index = from_virt_addr(p);
    auto [pml4e_index, pdpe_index, pde_index, pte_index] = index.unpack();

    auto *pml4e = &(*base_)[pml4e_index];
    pdpt_entry *pdpe = nullptr;
    pd_entry *pde = nullptr;
    pt_entry *pte = nullptr;
    bool need_check = true;
    int skip_level = 1;

    for (size_t i = 0; i < pages;)
    {
        if (normalize_index(pml4e_index, pdpe_index, pde_index, pte_index))
        {
            pml4e = &(*base_)[pml4e_index];
            need_check = true;
        }
        skip_level = 3;
        bool skip = false;

        while (need_check)
        {
            if (!pml4e->is_present())
            {
                skip_level = 0;
                skip = true;
                break;
            }

            pdpe = &(*pml4e)[pdpe_index];
            if (!pdpe->is_present())
            {
                skip_level = 1;
                skip = true;
                break;
            }

            pde = &(*pdpe)[pde_index];
            if (!pde->is_present())
            {
                skip_level = 2;
                skip = true;
                break;
            }
            break;
        }
        if (!skip)
        {
            // auto rest = pages - i;
            // if (pte_index == 0 && rest >= 512)
            // {
            //     if (pde_index == 0 && rest >= 512 * 512)
            //     {
            //         if (pdpe_index == 0 && rest >= 512 * 512 * 512)
            //         {
            //             // remove pml4 entry;
            //             delete_page_table(&pml4e->next());
            //             skip_level = 0;
            //             skip = true;
            //         }
            //         else
            //         {
            //             delete_page_table(&pdpe->next());
            //             skip_level = 1;
            //             skip = true;
            //         }
            //     }
            //     else
            //     {
            //         delete_page_table(&pde->next());
            //         skip_level = 2;
            //         skip = true;
            //     }
            // }
        }
        if (!skip)
        {
            if (pde->is_big_page())
            {
                if (!split_user_big_page(*pde, !release_frames))
                    error_unmap();
                tlb_flush_pending.store(true, std::memory_order_release);
            }
            pte = &(*pde)[pte_index];
            const bool deferred_leaf = (pte->data & deferred_unmap_marker) != 0;
            if ((reclaim_deferred && deferred_leaf) || (!reclaim_deferred && pte->is_present()))
            {
                if (!reclaim_deferred)
                {
                    // An upper-level x86 page-table entry may be writable
                    // even when this leaf is read-only; the leaf is the
                    // authority for the access. Preserve that invariant when
                    // making a shared path private for removal.
                    u64 ancestor_flags = pte->flags();
                    if (pml4e_index < 256)
                        ancestor_flags |= flags::writable;
                    const bool shared_path = memory::global_zones->get_page_reference(pml4e->get_addr()) > 1 ||
                                             memory::global_zones->get_page_reference(pdpe->get_addr()) > 1 ||
                                             memory::global_zones->get_page_reference(pde->get_addr()) > 1;
                    if (shared_path)
                    {
                        ensure(pml4e_index, pdpe_index, pde_index, ancestor_flags,
                               action_flags::cow | action_flags::override | action_flags::copy_all);

                        pml4e = &(*base_)[pml4e_index];
                        pdpe = &(*pml4e)[pdpe_index];
                        pde = &(*pdpe)[pde_index];
                        pte = &(*pde)[pte_index];
                        need_check = true;
                    }
                }

                auto addr = to_virt_addr(index_t::from_pack(pml4e_index, pdpe_index, pde_index, pte_index));
                kassert(memory::global_zones->get_page_reference(pml4e->get_addr()) == 1,
                        "pml4e {} check status fail {}", pml4e_index, log::hex(addr));
                kassert(memory::global_zones->get_page_reference(pdpe->get_addr()) == 1,
                        "pml4e {} pdpe {} check status fail {}", pml4e_index, pdpe_index, log::hex(addr));
                kassert(memory::global_zones->get_page_reference(pde->get_addr()) == 1,
                        "pml4e {} pdpe {} pde {} check status fail {}", pml4e_index, pdpe_index, pde_index,
                        log::hex(addr));

                const phy_addr_t leaf_physical = memory::va2pa(pte->get_addr());
                if (defer_reclaim)
                {
                    // Keep the data frame and every page-table page alive
                    // until remote CPUs have acknowledged the TLB shootdown.
                    pte->clear_present();
                    pte->data |= deferred_unmap_marker;
                }
                else
                {
                    if (release_frames)
                    {
                        memory::page *const lp = memory::pa_to_page(leaf_physical);
                        if (lp != nullptr && lp->type() != memory::page_type::reserved)
                            memory::free_pages(leaf_reference_frame(*pte));
                    }
                    pte->set_flags(0);

                    auto pde_view = memory::pt_page_view(page_table2page(pde->next()));
                    auto pdpe_view = memory::pt_page_view(page_table2page(pdpe->next()));
                    auto pml4e_view = memory::pt_page_view(page_table2page(pml4e->next()));

                    kassert(pde_view.entries() > 0, "invalid status");
                    pde_view.dec_entries();
                    if (!preserve_page_tables && pde_view.entries() == 0)
                    {
                        delete_page_table(&pde->next());
                        pde->set_flags(0);

                        kassert(pdpe_view.entries() > 0, "invalid status");
                        pdpe_view.dec_entries();
                    }

                    if (!preserve_page_tables && pdpe_view.entries() == 0)
                    {
                        delete_page_table(&pdpe->next());
                        pdpe->set_flags(0);

                        kassert(pml4e_view.entries() > 0, "invalid status");
                        pml4e_view.dec_entries();
                    }

                    if (!preserve_page_tables && pml4e_index < 256 && pml4e_view.entries() == 0)
                    {
                        delete_page_table(&pml4e->next());
                        pml4e->set_flags(0);
                    }
                }
            }
        }

        switch (skip_level)
        {
            case 0:
                pml4e_index++;
                i += (512 - pdpe_index) * 512 * 512 + (512 - pde_index) * 512 + (512 - pte_index);
                pdpe_index = 0;
                pde_index = 0;
                pte_index = 0;
                need_check = true;
                break;
            case 1:
                pdpe_index++;
                i += (512 - pde_index) * 512 + (512 - pte_index);
                pde_index = 0;
                pte_index = 0;
                need_check = true;
                break;
            case 2:
                pde_index++;
                i += 512 - pte_index;
                pte_index = 0;
                need_check = true;
                break;
            case 3:
                pte_index++;
                i++;
                break;
        }
    }
}

// return need add counter
template <typename PageTable>
    requires page_table<PageTable>
bool ensure_single(PageTable &base, int index, u64 flags, u64 actions, std::atomic_bool &tlb_flush_pending)
{
    // NX is a leaf permission. Setting it on an intermediate entry also
    // disables executable siblings that share the same page-table subtree.
    flags &= ~(flags::no_execute | flags::compound_2m);
    auto &entry = base[index];
    using Entry = std::remove_cvref_t<decltype(entry)>;
    using NextPageTable = std::remove_reference_t<decltype(entry.next())>;

    if constexpr (std::is_same_v<Entry, pdpt_entry> || std::is_same_v<Entry, pd_entry>)
    {
        // A large-page entry is a leaf, not a page-table pointer. This path
        // requires a lower-level table, so reject overlap rather than treating
        // the mapped physical page as a page-table allocation.
        if (entry.is_present() && entry.is_big_page())
            error_map();
    }

    if (entry.is_present())
    {
        // Normalize an ancestor created by an earlier non-executable mapping.
        // Leaf entries retain the actual execute policy. Shared page-table
        // branches can be active on another CPU, so flush after changing NX.
        if (entry.flags() & flags::no_execute)
        {
            const u64 old_flags = entry.flags();
            const u64 new_flags = old_flags & ~flags::no_execute;
            entry.set_flags(new_flags);
            flush_tlb_permission_changes(old_flags, new_flags, tlb_flush_pending);
        }
        if (actions & action_flags::shared_kernel)
        {
            const u64 old_flags = entry.flags();
            const u64 new_flags = old_flags | flags;
            entry.set_flags(new_flags);
            flush_tlb_permission_changes(old_flags, new_flags, tlb_flush_pending);
            return false;
        }
        if ((entry.flags() | flags) != entry.flags() && actions & (action_flags::cow | action_flags::override))
        {
            flags |= entry.flags();
        }
        flags &= ~(flags::accessed | flags::dirty | flags::no_execute);

        return share_page_entry(base, entry, flags, actions, tlb_flush_pending);
    }
    else
    {
        auto p = new_page_table<NextPageTable>();
        auto base_view = memory::pt_page_view(page_table2page(base));
        base_view.inc_entries();
        entry.set_next(p);
        entry.set_flags(flags);

        const auto observed_counter = counter(base);
        if (observed_counter != base_view.entries())
            base_view.set_entries(static_cast<u16>(observed_counter));
    }

    return true;
}

void page_table_t::ensure(int pml4e_index, int pdpe_index, int pde_index, u64 flags, u64 actions)
{
    if (pml4e_index >= 256)
        actions |= action_flags::shared_kernel;
    else
    {
        actions |= action_flags::copy_all;
        flags |= flags::writable;
    }
    ensure(pml4e_index, pdpe_index, flags, actions);
    ensure_single((*base_)[pml4e_index][pdpe_index].next(), pde_index, flags, actions, tlb_flush_pending);
}

void page_table_t::ensure(int pml4e_index, int pdpe_index, u64 flags, u64 actions)
{
    if (pml4e_index >= 256)
        actions |= action_flags::shared_kernel;
    else
    {
        actions |= action_flags::copy_all;
        flags |= flags::writable;
    }
    ensure(pml4e_index, flags, actions);
    ensure_single((*base_)[pml4e_index].next(), pdpe_index, flags, actions, tlb_flush_pending);
}

void page_table_t::ensure(int pml4e_index, u64 flags, u64 actions)
{
    if (pml4e_index >= 256)
        actions |= action_flags::shared_kernel;
    else
    {
        actions |= action_flags::copy_all;
        flags |= flags::writable;
    }
    ensure_single(*base_, pml4e_index, flags, actions, tlb_flush_pending);
}

bool page_table_t::resolve_cow(void *virt_addr, u64 permissions, void *&retired_frame)
{
    retired_frame = nullptr;
    auto [pml4_index, pdpt_index, pd_index, pt_index] = from_virt_addr(reinterpret_cast<u64>(virt_addr)).unpack();
    auto &pml4e = (*base_)[pml4_index];
    if (!pml4e.is_present())
        return false;
    auto &pdpe = pml4e[pdpt_index];
    if (!pdpe.is_present() || pdpe.is_big_page())
        return false;
    auto &pde = pdpe[pd_index];
    if (!pde.is_present())
        return false;
    if (pde.is_big_page())
    {
        if (!split_user_big_page(pde, false))
            return false;
        tlb_flush_pending.store(true, std::memory_order_release);
    }
    if (!pde[pt_index].is_present())
        return false;
    constexpr auto writable = flags::writable;
    if ((pml4e.flags() & pdpe.flags() & pde.flags() & pde[pt_index].flags() & writable) != 0)
        return true; // Another thread already resolved the same fault.

    ensure(pml4_index, pdpt_index, pd_index, permissions | flags::present,
           action_flags::cow | action_flags::override | action_flags::copy_all);
    auto &leaf = (*base_)[pml4_index][pdpt_index][pd_index][pt_index];
    auto *old_frame = leaf.get_addr();
    if ((leaf.flags() & flags::compound_2m) || memory::global_zones->get_page_reference(leaf_reference_frame(leaf)) > 1)
    {
        auto *new_frame =
            memory::alloc_pages(0, memory::alloc_flags::no_fail, memory::physical_page_category::user_anonymous);
        memcpy(new_frame, old_frame, memory::page_size);
        retired_frame = leaf_reference_frame(leaf);
        leaf.set_addr(new_frame);
    }
    leaf.set_flags(permissions | flags::present);
    return true;
}

bool page_table_t::protect_range(void *virt_start, size_t pages, u64 permissions, bool preserve_cow,
                                 bool borrowed_pages)
{
    const u64 start = reinterpret_cast<u64>(virt_start);
    if ((start & (frame_size::size_4kb - 1)) != 0 || pages == 0 ||
        pages > (std::numeric_limits<u64>::max() - start) / frame_size::size_4kb)
        return false;

    for (size_t page = 0; page < pages; ++page)
    {
        const u64 address = start + page * frame_size::size_4kb;
        auto index = from_virt_addr(address);
        auto [pml4e_index, pdpe_index, pde_index, pte_index] = index.unpack();
        auto &pml4e = (*base_)[pml4e_index];
        if (!pml4e.is_present())
            continue;
        auto &pdpe = pml4e[pdpe_index];
        if (!pdpe.is_present())
            continue;
        if (pdpe.is_big_page())
            return false;
        auto &pde = pdpe[pde_index];
        if (!pde.is_present())
            continue;
        if (pde.is_big_page())
        {
            if (!split_user_big_page(pde, borrowed_pages))
                return false;
            tlb_flush_pending.store(true, std::memory_order_release);
        }
        auto &pte = pde[pte_index];
        if (!pte.is_present())
            continue;

        if (pml4e_index < 256)
            ensure(pml4e_index, pdpe_index, pde_index, pte.flags() | flags::writable,
                   action_flags::cow | action_flags::override | action_flags::copy_all);
        auto &leaf = (*base_)[pml4e_index][pdpe_index][pde_index][pte_index];

        u64 leaf_flags = leaf.flags() & ~(flags::writable | flags::no_execute);
        if ((permissions & flags::writable) != 0 &&
            (!preserve_cow || memory::global_zones->get_page_reference(leaf_reference_frame(leaf)) == 1))
            leaf_flags |= flags::writable;
        if ((permissions & flags::no_execute) != 0)
            leaf_flags |= flags::no_execute;
        leaf.set_flags(leaf_flags);
    }
    return true;
}

bool page_table_t::can_map_big_page(u64 address)
{
    auto [l4, l3, l2, l1] = from_virt_addr(address).unpack();
    (void)l1;
    auto &pml4e = (*base_)[l4];
    if (!pml4e.is_present())
        return true;
    auto &pdpe = pml4e[l3];
    if (!pdpe.is_present())
        return true;
    return !pdpe.is_big_page() && !pdpe[l2].is_present();
}

bool page_table_t::has_flags(void *virt_start, u64 flags)
{
    auto p = memory::align_down(reinterpret_cast<u64>(virt_start), memory::page_size);

    auto index = from_virt_addr(p);
    auto [pml4e_index, pdpe_index, pde_index, pte_index] = index.unpack();
    flags |= flags::present;

    auto &pml4e = (*base_)[pml4e_index];
    if (!(pml4e.flags() & flags))
    {
        return false;
    }

    auto &pdpe = pml4e[pdpe_index];
    if (!(pdpe.flags() & flags))
    {
        return false;
    }
    if (pdpe.is_big_page())
    {
        return true;
    }

    auto &pde = pdpe[pde_index];
    if (!(pde.flags() & flags))
    {
        return false;
    }
    if (pde.is_big_page())
    {
        return true;
    }

    auto &pte = pde[pte_index];
    return pte.flags() & flags;
}

freelibcxx::optional<phy_addr_t> page_table_t::get_map(void *virt_start)
{
    auto p = memory::align_down(reinterpret_cast<u64>(virt_start), memory::page_size);

    auto index = from_virt_addr(p);
    auto [pml4e_index, pdpe_index, pde_index, pte_index] = index.unpack();

    auto &pml4e = (*base_)[pml4e_index];
    if (!pml4e.is_present())
    {
        return freelibcxx::nullopt;
    }
    auto &pdpe = pml4e[pdpe_index];
    if (!pdpe.is_present())
    {
        return freelibcxx::nullopt;
    }
    if (pdpe.is_big_page())
    {
        return phy_addr_t::from(
            memory::align_down(reinterpret_cast<u64>(pdpe.get_phy_addr().get()), frame_size::size_1gb) +
            (p & (frame_size::size_1gb - 1)));
    }
    auto &pde = pdpe[pde_index];
    if (!pde.is_present())
    {
        return freelibcxx::nullopt;
    }
    if (pde.is_big_page())
    {
        return phy_addr_t::from(
            memory::align_down(reinterpret_cast<u64>(pde.get_phy_addr().get()), frame_size::size_2mb) +
            (p & (frame_size::size_2mb - 1)));
    }
    auto &pte = pde[pte_index];
    if (!pte.is_present())
    {
        return freelibcxx::nullopt;
    }
    return pte.get_phy_addr();
}

user_mapping_statistics page_table_t::user_mappings(u64 start, u64 end)
{
    user_mapping_statistics result{};
    if (start >= end || start >= (1ULL << 47))
        return result;
    end = end > (1ULL << 47) ? (1ULL << 47) : end;

    auto overlap_pages = [start, end](u64 base, u64 span) -> u64 {
        const u64 limit = base + span;
        const u64 first = start > base ? start : base;
        const u64 last = end < limit ? end : limit;
        return last > first ? (last - first) / memory::page_size : 0;
    };

    for (u64 pml4_index = 0; pml4_index < 256; pml4_index++)
    {
        auto &pml4e = (*base_)[pml4_index];
        const u64 pml4_base = pml4_index << 39;
        if (!pml4e.is_present() || overlap_pages(pml4_base, 1ULL << 39) == 0)
            continue;

        auto &pdpt = pml4e.next();
        for (u64 pdpt_index = 0; pdpt_index < 512; pdpt_index++)
        {
            auto &pdpe = pdpt[pdpt_index];
            const u64 pdpt_base = pml4_base + (pdpt_index << 30);
            if (!pdpe.is_present() || overlap_pages(pdpt_base, 1ULL << 30) == 0 || !pdpe.is_user_mode())
                continue;
            if (pdpe.is_big_page())
            {
                result.mapped_pages += overlap_pages(pdpt_base, 1ULL << 30);
                continue;
            }

            auto &pdt = pdpe.next();
            for (u64 pdt_index = 0; pdt_index < 512; pdt_index++)
            {
                auto &pde = pdt[pdt_index];
                const u64 pdt_base = pdpt_base + (pdt_index << 21);
                if (!pde.is_present() || overlap_pages(pdt_base, 1ULL << 21) == 0 || !pde.is_user_mode())
                    continue;
                if (pde.is_big_page())
                {
                    result.mapped_pages += overlap_pages(pdt_base, 1ULL << 21);
                    continue;
                }

                auto &pt = pde.next();
                for (u64 pt_index = 0; pt_index < 512; pt_index++)
                {
                    auto &pte = pt[pt_index];
                    if (pte.is_present() && pte.is_user_mode())
                        result.mapped_pages += overlap_pages(pdt_base + (pt_index << 12), 1ULL << 12);
                }
            }
        }
    }
    return result;
}

bool page_table_t::clone_user_range_to(u64 start, u64 end, page_table_t &to, bool borrowed_pages)
{
    // Keep the page-table hierarchy private to each address space. Sharing
    // intermediate tables lets another fork/exit retire a table while a CPU
    // can still have a paging-structure cache entry for it. Share only the
    // owned leaf frames and write-protect them for COW.
    for (u64 address = start; address < end;)
    {
        auto [l4, l3, l2, l1] = from_virt_addr(address).unpack();
        auto &pml4e = (*base_)[l4];
        if (!pml4e.is_present())
        {
            address = memory::align_down(address, 1ul << 39) + (1ul << 39);
            continue;
        }
        auto &pdpe = pml4e[l3];
        if (!pdpe.is_present())
        {
            address = memory::align_down(address, 1ul << 30) + (1ul << 30);
            continue;
        }
        if (pdpe.is_big_page())
            return false;
        auto &pde = pdpe[l2];
        if (!pde.is_present())
        {
            address = memory::align_down(address, 1ul << 21) + (1ul << 21);
            continue;
        }
        if (pde.is_big_page())
        {
            if (!split_user_big_page(pde, borrowed_pages))
                return false;
            tlb_flush_pending.store(true, std::memory_order_release);
        }
        auto &pte = pde[l1];
        if (pte.is_present())
        {
            auto permissions = pte.flags();
            if (!borrowed_pages)
            {
                memory::global_zones->page_add_reference(leaf_reference_frame(pte));
                permissions &= ~flags::writable;
                pte.set_flags(permissions);
                tlb_flush_pending.store(true, std::memory_order_release);
            }
            to.map_to(reinterpret_cast<void *>(address), 1, pte.get_phy_addr(), permissions, 0);
        }
        address += memory::page_size;
    }
    return true;
}

} // namespace arch::paging
