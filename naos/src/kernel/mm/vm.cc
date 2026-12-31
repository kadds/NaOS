#include "kernel/mm/vm.hpp"
#include "kernel/arch/acpi/acpi.hpp"
#include "kernel/arch/exception.hpp"
#include "kernel/arch/idt.hpp"
#include "kernel/arch/mm.hpp"
#include "kernel/arch/paging.hpp"
#include "kernel/common.hpp"
#include "kernel/cpu.hpp"
#include "kernel/irq.hpp"
#include "kernel/log.hpp"
#include "kernel/mm/data_plane.hpp"
#include "kernel/mm/fork_mapping_policy.hpp"
#include "kernel/mm/kasan.hpp"
#include "kernel/mm/memory.hpp"
#include "kernel/mm/new.hpp"
#include "kernel/signal.hpp"
#include "kernel/smp.hpp"
#include "kernel/task.hpp"
#include "kernel/types.hpp"
#include "kernel/ucontext.hpp"
#include "kernel/usercopy.hpp"
#include <limits>
#include <new>

KLOG_MODULE(mm);
namespace memory::vm
{

struct map_t;
bool write_back_memory_object(arch::paging::page_table_t &paging, const vm_t &vm, map_t &mapping);

namespace
{
using paging_lock_guard = uctx::RawSpinLockUninterruptibleContext;

info_t *record_page_fault(task::thread_t *thread, const irq::interrupt_info *inter, u64 address)
{
    const auto *regs = inter == nullptr ? nullptr : static_cast<const regs_t *>(inter->regs);
    if (thread == nullptr || thread->process == nullptr)
        KLOG_PANIC_STACK(regs, "page fault without a current process thread={} at {}", log::hex(thread),
                         log::hex(address));

    auto *const process = thread->process;
    auto *const info = static_cast<info_t *>(process->mm_info);
    if (info == nullptr)
    {
        // The address space may already be released while a pending kernel
        // user copy still targets this process (for example a reply to a
        // dying process). Treat it as an unhandled fault so the usercopy
        // fixup can fail the copy instead of panicking the kernel.
        return nullptr;
    }

    info->record_page_fault();
    return info;
}
} // namespace

void release_physical_mapping(map_t &mapping)
{
    if (!mapping.physical_mapping_acquired || mapping.memory_object == nullptr)
        return;
    if (!mapping.memory_object->release_physical_mapping())
        KLOG_WARN("physical memory object mapping lease release failed");
    mapping.physical_mapping_acquired = false;
}

irq::request_result _ctx_interrupt_ page_fault_cow(const irq::interrupt_info *inter, u64 extra_data)
{
    auto *thread = cpu::current().get_task();
    if (thread != nullptr)
    {
        auto *const info = record_page_fault(thread, inter, extra_data);
        if (info == nullptr)
            return irq::request_result::no_handled;

        if (is_kernel_space_pointer(extra_data))
        {
            if (!inter->kernel_space)
            {
                KLOG_WARN("process {} using kernel space pointer {}", thread->process->pid, log::hex(extra_data));
                auto &pack = thread->process->signal_pack;
                pack.send(thread->process, ::task::signal::sigstkflt, extra_data, 0, 0);
                return irq::request_result::ok;
            }
            else
            {
                KLOG_PANIC("kernel space cow");
            }
        }
        if (info->copy_at(extra_data))
        {
            memory::record_cow_fault();
            arch::paging::page_table_t::reload();
            return irq::request_result::ok;
        }
    }
    return irq::request_result::no_handled;
}

irq::request_result _ctx_interrupt_ page_fault_present(const irq::interrupt_info *inter, u64 extra_data)
{
    auto *thread = cpu::current().get_task();
    if (thread != nullptr)
    {
        auto *info = record_page_fault(thread, inter, extra_data);
        if (info == nullptr)
            return irq::request_result::no_handled;
        if (extra_data == 0)
        {
            KLOG_WARN("null pointer access pid {} tid {}", thread->process->pid, thread->tid);
        }

        if (is_kernel_space_pointer(extra_data))
        {
            if (!inter->kernel_space)
            {
                KLOG_WARN("process {} using kernel space pointer {}", thread->process->pid, log::hex(extra_data));
                auto &pack = thread->process->signal_pack;
                pack.send(thread->process, ::task::signal::sigsegv, extra_data, 0, 0);
                return irq::request_result::ok;
            }
            info = (info_t *)memory::kernel_vm_info;
        }

        bool handled = false;
        {
            // Keep the VMA read lock across the lookup and the fault expansion.
            // get_vm_area() returns a raw node pointer after releasing its lock;
            // partial unmap can replace that node while expand() is waiting for
            // paging_spin_, leaving the page-fault path with a stale VMA.
            uctx::RawReadLockUninterruptibleContext vma_context(info->vma().get_lock());
            auto &vma_list = info->vma().get_list();
            vm_t lookup(extra_data, extra_data, 0);
            auto vm_it = vma_list.upper_find(lookup);
            if (vm_it != vma_list.end() && vm_it->start <= extra_data && vm_it->end > extra_data)
            {
                // if (vm->flags & flags::cow) {
                //     return irq::request_result::no_handled;
                // }
                u64 alignment_page = memory::align_down(extra_data, page_size);
                handled = info->expand(vm_it->method, alignment_page, extra_data, &vm_it);
                if (handled)
                    arch::paging::page_table_t::reload();
            }
            else
            {
                KLOG_INFO("vm area not found {} at process {} by {}", log::hex(extra_data), thread->process->pid,
                          log::hex(inter->at));
                for (auto item : vma_list)
                {
                    KLOG_WARN("{}-{} {}", log::hex(item.start), log::hex(item.end), log::hex(item.flags));
                }
            }
        }
        info->flush_pending_tlb();
        if (handled)
            return irq::request_result::ok;

        // Waits interrupted by process teardown return into this fault path.
        // Exit only after the VMA guard above has been destroyed; exiting from
        // inside expand() would strand the read lock and deadlock address-space
        // cleanup when it tries to revoke mappings.
        if (thread->process != nullptr &&
            (thread->process->attributes.load(std::memory_order_acquire) & task::process_attributes::exiting) != 0)
            task::do_exit_thread(0);
    }
    return irq::request_result::no_handled;
}

irq::request_result _ctx_interrupt_ page_fault_func(const irq::interrupt_info *inter, u64 extra_data) noexcept
{
    using flags = arch::paging::page_fault_flags;
#if defined(NAOS_KASAN_SHADOW)
    if (inter->kernel_space && memory::kasan::is_shadow_address(extra_data))
        memory::kasan::report_shadow_fault(extra_data, reinterpret_cast<u64>(inter->at), inter->error_code);
#endif
    kassert(!(inter->error_code & flags::reserved_write), "{}", inter->error_code);
    if (inter->error_code & flags::user)
    {
    }
    if (inter->error_code & flags::write)
    {
        // if (inter->kernel_space)
        // {
        //     KLOG_PANIC("page {} is not writeable. code {}", log::hex(extra_data), inter->error_code);
        // }
        // is COW page?
        if (inter->error_code & flags::present)
        {
            // KLOG_WARN("page {} is not writeable", log::hex(extra_data));
            return page_fault_cow(inter, extra_data);
        }
    }
    if (!(inter->error_code & flags::present))
    {
        const auto result = page_fault_present(inter, extra_data);
        if (result == irq::request_result::no_handled &&
            naos::usercopy::recover_page_fault(static_cast<regs_t *>(inter->regs), extra_data))
            return irq::request_result::ok;
        return result;
    }
    if (inter->error_code & flags::instruction_fetch)
    {
        if (inter->kernel_space)
        {
            KLOG_PANIC("kernel space execute fail at page {}", log::hex(extra_data));
        }
    }
    if (naos::usercopy::recover_page_fault(static_cast<regs_t *>(inter->regs), extra_data))
        return irq::request_result::ok;
    return irq::request_result::no_handled;
}

namespace
{
constexpr u64 reservation_flag = 1ull << 63;
constexpr u64 persistent_reservation_flag = 1ull << 62;
constexpr u64 reservation_closing_flag = 1ull << 61;
constexpr u64 reservation_releasing_flag = 1ull << 60;
constexpr u64 reservation_inherit_flag = 1ull << 59;
std::atomic<u64> next_persistent_reservation_token{1};

u64 allocate_persistent_reservation_token()
{
    u64 token = next_persistent_reservation_token.load(std::memory_order_relaxed);
    while (token != 0)
    {
        const u64 next = token == std::numeric_limits<u64>::max() ? 0 : token + 1;
        if (next_persistent_reservation_token.compare_exchange_weak(token, next, std::memory_order_relaxed))
            return token;
    }
    return 0;
}

bool has_persistent_token(const vm_t &vm, u64 token)
{
    if ((vm.flags & persistent_reservation_flag) != 0 && vm.user_data == token)
        return true;
    if ((vm.flags & flags::memory_object) != 0 && vm.method == page_fault_method::memory_object && vm.user_data != 0)
    {
        const auto *mapping = reinterpret_cast<const map_t *>(vm.user_data);
        return mapping->reservation_token == token;
    }
    if (vm.method == page_fault_method::unmapping && vm.user_data != 0)
    {
        const auto *mapping = reinterpret_cast<const map_t *>(vm.user_data);
        return mapping->reservation_token == token;
    }
    return false;
}
} // namespace

vm_allocator::span_reservation_t::span_reservation_t(span_reservation_t &&other) noexcept
    : owner_(other.owner_)
    , id_(other.id_)
    , start_(other.start_)
    , end_(other.end_)
{
    other.owner_ = nullptr;
    other.id_ = other.start_ = other.end_ = 0;
}

vm_allocator::span_reservation_t &vm_allocator::span_reservation_t::operator=(span_reservation_t &&other) noexcept
{
    if (this != &other)
    {
        owner_ = other.owner_;
        id_ = other.id_;
        start_ = other.start_;
        end_ = other.end_;
        other.owner_ = nullptr;
        other.id_ = other.start_ = other.end_ = 0;
    }
    return *this;
}

vm_allocator::vm_allocator(u64 top, u64 bottom)
    : list(memory::KernelAllocatorV)
    , range_top(top)
    , range_bottom(bottom)
{
}

void init() {}

void listen_page_fault()
{
    static irq::registration *page_fault_registration;
    page_fault_registration = memory::New<irq::registration>(memory::KernelAllocatorV);
    *page_fault_registration =
        irq::register_handler(arch::exception::vector::page_fault, irq::hard_handler::bind<&page_fault_func>());
}

template <typename _T> _T *new_page_table()
{
    static_assert(sizeof(_T) == memory::page_size, "type _T must be a page table");
    void *const mem = memory::alloc_pages(0, memory::alloc_flags::no_fail, memory::physical_page_category::page_tables);
    return new (mem) _T();
}

template <typename _T> void delete_page_table(_T *addr)
{
    static_assert(sizeof(_T) == memory::page_size, "type _T must be a page table");
    if (addr == nullptr)
        return;
    addr->~_T();
    memory::free_pages(addr);
}

int search_vma(const vm_t &vm, u64 p)
{
    if (p >= vm.end)
        return 1;
    else if (p < vm.start)
        return -1;
    return 0;
}

bool shared_object_ranges_alias(const naos::data_plane::memory_object *lhs_object, bool lhs_shared, u64 lhs_file_offset,
                                u64 lhs_length, const naos::data_plane::memory_object *rhs_object, bool rhs_shared,
                                u64 rhs_file_offset, u64 rhs_length)
{
    if (lhs_object == nullptr || rhs_object == nullptr)
        return false;

    const auto lhs_physical = lhs_object->physical();
    const auto rhs_physical = rhs_object->physical();
    u64 lhs_start = 0;
    u64 rhs_start = 0;
    if (lhs_physical.get() != nullptr && rhs_physical.get() != nullptr)
    {
        const u64 lhs_base = reinterpret_cast<u64>(lhs_physical.get());
        const u64 rhs_base = reinterpret_cast<u64>(rhs_physical.get());
        if (lhs_file_offset > ~u64{0} - lhs_base || rhs_file_offset > ~u64{0} - rhs_base)
            return true;
        lhs_start = lhs_base + lhs_file_offset;
        rhs_start = rhs_base + rhs_file_offset;
    }
    else if (lhs_shared && rhs_shared)
    {
        if (lhs_object == rhs_object)
        {
            lhs_start = lhs_file_offset;
            rhs_start = rhs_file_offset;
        }
        else if (lhs_object->has_borrowed_page_frames() || rhs_object->has_borrowed_page_frames())
        {
            // page_alias_tag objects can expose the same frame through a
            // distinct MemoryObject. Without stable per-frame permission
            // tracking, conservatively treat cross-wrapper borrowed pages as
            // aliased for W^X admission.
            return true;
        }
        else
            return false;
    }
    else
        return false;

    constexpr u64 page_mask = memory::page_size - 1;
    lhs_start &= ~page_mask;
    rhs_start &= ~page_mask;
    if (lhs_length > ~u64{0} - lhs_start || rhs_length > ~u64{0} - rhs_start)
        return true;
    const u64 lhs_raw_end = lhs_start + lhs_length;
    const u64 rhs_raw_end = rhs_start + rhs_length;
    if (lhs_raw_end > ~u64{0} - page_mask || rhs_raw_end > ~u64{0} - page_mask)
        return true;
    const u64 lhs_end = (lhs_raw_end + page_mask) & ~page_mask;
    const u64 rhs_end = (rhs_raw_end + page_mask) & ~page_mask;
    return lhs_start < rhs_end && rhs_start < lhs_end;
}

bool shared_object_pages_alias(const map_t &lhs, const map_t &rhs)
{
    return shared_object_ranges_alias(lhs.memory_object, lhs.pages_shared, lhs.file_offset, lhs.mmap_length,
                                      rhs.memory_object, rhs.pages_shared, rhs.file_offset, rhs.mmap_length);
}

bool conflicts_with_wx_object_alias(const vm_t &existing, const map_t &candidate, u64 candidate_flags)
{
    const bool retains_memory_object =
        existing.method == page_fault_method::memory_object ||
        (existing.method == page_fault_method::unmapping && (existing.flags & flags::memory_object) != 0);
    if (!retains_memory_object || existing.user_data == 0)
        return false;
    const bool conflicts = ((candidate_flags & flags::writeable) != 0 && (existing.flags & flags::executeable) != 0) ||
                           ((candidate_flags & flags::executeable) != 0 && (existing.flags & flags::writeable) != 0);
    return conflicts && shared_object_pages_alias(*reinterpret_cast<const map_t *>(existing.user_data), candidate);
}

bool conflicts_with_wx_object_alias_range(const vm_t &existing, const map_t &candidate, u64 offset, u64 length,
                                          u64 candidate_flags)
{
    const bool retains_memory_object =
        existing.method == page_fault_method::memory_object ||
        (existing.method == page_fault_method::unmapping && (existing.flags & flags::memory_object) != 0);
    if (!retains_memory_object || existing.user_data == 0)
        return false;
    const bool conflicts = ((candidate_flags & flags::writeable) != 0 && (existing.flags & flags::executeable) != 0) ||
                           ((candidate_flags & flags::executeable) != 0 && (existing.flags & flags::writeable) != 0);
    if (!conflicts)
        return false;

    const auto &mapping = *reinterpret_cast<const map_t *>(existing.user_data);
    return shared_object_ranges_alias(mapping.memory_object, mapping.pages_shared, mapping.file_offset,
                                      mapping.mmap_length, candidate.memory_object, candidate.pages_shared,
                                      candidate.file_offset + offset, length);
}

void destroy_mapping_copy(map_t *mapping)
{
    if (mapping == nullptr)
        return;
    release_physical_mapping(*mapping);
    memory::Delete<>(memory::KernelAllocatorV, mapping);
}

bool set_mapping_slice(map_t &target, const map_t &source, u64 offset, u64 length)
{
    if (length == 0 || offset > source.mmap_length || length > source.mmap_length - offset ||
        offset > source.file_length || length > source.file_length - offset ||
        source.data_offset > std::numeric_limits<u64>::max() - source.data_length ||
        offset > std::numeric_limits<u64>::max() - length ||
        source.file_offset > std::numeric_limits<u64>::max() - offset)
        return false;

    const u64 end = offset + length;
    const u64 data_end = source.data_offset + source.data_length;
    const u64 data_start = source.data_offset > offset ? source.data_offset : offset;
    const u64 data_limit = data_end < end ? data_end : end;
    const u64 file_offset = source.file_offset + offset;
    const u64 data_offset = data_start < data_limit ? data_start - offset : 0;
    const u64 data_length = data_start < data_limit ? data_limit - data_start : 0;
    target.file_offset = file_offset;
    target.file_length = length;
    target.mmap_length = length;
    target.data_offset = data_offset;
    target.data_length = data_length;
    target.reservation_token = source.reservation_token;
    return true;
}

bool slice_mapping(const map_t &source, info_t *vm_info, u64 offset, u64 length, map_t *&result)
{
    result = nullptr;
    auto *slice = memory::New<map_t>(memory::KernelAllocatorV, source, vm_info);
    if (slice == nullptr)
        return false;
    if ((source.memory_object != nullptr && source.memory_object->physical().get() != nullptr &&
         !slice->physical_mapping_acquired) ||
        (source.writable_mapping_acquired && !slice->writable_mapping_acquired) ||
        !set_mapping_slice(*slice, source, offset, length))
    {
        destroy_mapping_copy(slice);
        return false;
    }
    result = slice;
    return true;
}

bool vm_allocator::publish_locked(vm_t &mapping)
{
    constexpr u64 text = flags::user_mode | flags::executeable;
    return (mapping.flags & text) != text || executable_.publish(mapping.mapping_id);
}

const vm_t *vm_allocator::allocate_map(u64 size, u64 flags, page_fault_method method, u64 user_data, u64 alignment)
{
    if ((flags & (flags::writeable | flags::executeable)) == (flags::writeable | flags::executeable))
        return nullptr;
    if (alignment == 0)
        alignment = memory::page_size;
    if ((alignment & (alignment - 1)) != 0 || size > ~u64{0} - (memory::page_size - 1))
        return nullptr;
    alignment = alignment < memory::page_size ? memory::page_size : alignment;
    size = (size + memory::page_size - 1) & ~(memory::page_size - 1);

    const auto fit = [this, size, alignment](u64 low, u64 high, u64 &start) {
        const u64 alignment_mask = alignment - 1;
        if (low > ~u64{0} - alignment_mask)
            return false;
        start = (low + alignment_mask) & ~alignment_mask;
        return start <= high && size <= high - start;
    };

    uctx::RawWriteLockUninterruptibleContext ctx(list_lock);
    if (method == page_fault_method::memory_object && user_data != 0)
    {
        const auto &candidate = *reinterpret_cast<const map_t *>(user_data);
        for (auto it = list.begin(); it != list.end(); ++it)
        {
            const vm_t *existing = &it;
            if (conflicts_with_wx_object_alias(*existing, candidate, flags))
                return nullptr;
        }
    }

    auto insert = [&](u64 start) -> const vm_t * {
        vm_t mapping(start, start + size, flags, method, user_data);
        return publish_locked(mapping) ? &list.insert(mapping) : nullptr;
    };
    u64 low_bound = range_bottom;

    if (!list.empty())
    {
        // allocate first fit
        for (auto it = list.begin(); it != list.end(); ++it)
        {
            vm_t *vm = &it;
            u64 start = 0;
            if (fit(low_bound, vm->start, start))
            {
                return insert(start);
            }
            low_bound = vm->end;
        }
    }
    u64 start = 0;
    if (!fit(low_bound, range_top, start))
    {
        return nullptr;
    }
    return insert(start);
}

void vm_allocator::deallocate_map(const vm_t *vm)
{
    uctx::RawWriteLockUninterruptibleContext ctx(list_lock);
    // Raw deallocation is only for kernel allocator metadata. User text
    // must go through info_t::unmap and the deferred TLB shootdown.
    if (vm->mapping_id == 0)
        list.remove(*vm);
}

bool vm_allocator::deallocate_map(u64 p)
{
    uctx::RawWriteLockUninterruptibleContext ctx(list_lock);
    vm_t vm(p, p, 0);
    auto it = list.upper_find(vm);
    if (it != list.end())
    {
        if (it->start == p && it->mapping_id == 0)
        {
            list.remove(it);
            return true;
        }
    }
    return false;
}

vm_allocator::~vm_allocator() {}

bool vm_allocator::reserve_span(u64 start, u64 end, span_reservation_t &reservation)
{
    if (reservation || start >= end || (start & (memory::page_size - 1)) != 0 || (end & (memory::page_size - 1)) != 0 ||
        start < range_bottom || end > range_top)
        return false;

    uctx::RawWriteLockUninterruptibleContext ctx(list_lock);
    for (auto it = list.begin(); it != list.end(); ++it)
    {
        if (start < it->end && it->start < end)
            return false;
    }

    u64 id = next_reservation_id++;
    if (id == 0)
        id = next_reservation_id++;
    // A live ID collision is only possible after integer wraparound. Avoid
    // reusing it because old fragments still carry their ID in user_data.
    for (;;)
    {
        bool used = false;
        for (auto it = list.begin(); it != list.end(); ++it)
            used |= (it->flags & reservation_flag) != 0 && it->user_data == id;
        if (!used)
            break;
        id = next_reservation_id++;
        if (id == 0)
            id = next_reservation_id++;
    }

    list.insert(vm_t(start, end, flags::lock | reservation_flag, page_fault_method::none, id));
    reservation.owner_ = this;
    reservation.id_ = id;
    reservation.start_ = start;
    reservation.end_ = end;
    return true;
}

bool vm_allocator::reserve_span_persistent(u64 hint, u64 length, bool inherit, u64 &base_out, u64 &token_out)
{
    base_out = 0;
    token_out = 0;
    constexpr u64 page_mask = memory::page_size - 1;
    if (length == 0 || (length & page_mask) != 0 || range_bottom >= range_top)
        return false;
    if (hint != 0 && (hint & page_mask) != 0)
        return false;

    uctx::RawWriteLockUninterruptibleContext ctx(list_lock);
    u64 start = hint;
    const auto fits = [length](u64 low, u64 high, u64 &candidate) {
        constexpr u64 alignment_mask = memory::page_size - 1;
        if (low > std::numeric_limits<u64>::max() - alignment_mask)
            return false;
        candidate = (low + alignment_mask) & ~alignment_mask;
        return candidate <= high && length <= high - candidate;
    };

    if (hint != 0)
    {
        if (hint < range_bottom || hint > range_top || length > range_top - hint)
            return false;
        const u64 end = hint + length;
        for (auto it = list.begin(); it != list.end(); ++it)
        {
            if (hint < it->end && it->start < end)
                return false;
        }
    }
    else
    {
        u64 low = range_bottom;
        bool found = false;
        for (auto it = list.begin(); it != list.end(); ++it)
        {
            if (fits(low, it->start, start))
            {
                found = true;
                break;
            }
            if (it->end > low)
                low = it->end;
        }
        if (!found && !fits(low, range_top, start))
            return false;
        if (start > range_top || length > range_top - start)
            return false;
    }

    const u64 token = allocate_persistent_reservation_token();
    if (token == 0)
        return false;
    u64 reservation_flags = flags::lock | reservation_flag | persistent_reservation_flag;
    if (inherit)
        reservation_flags |= reservation_inherit_flag;
    list.insert(vm_t(start, start + length, reservation_flags, page_fault_method::none, token));
    base_out = start;
    token_out = token;
    return true;
}

bool vm_allocator::reservation_contains(u64 token, u64 start, u64 end)
{
    if (token == 0 || start >= end || (start & (memory::page_size - 1)) != 0 || (end & (memory::page_size - 1)) != 0)
        return false;
    uctx::RawReadLockUninterruptibleContext ctx(list_lock);
    for (auto it = list.begin(); it != list.end(); ++it)
    {
        if (!has_persistent_token(*it, token) || (it->flags & reservation_releasing_flag) != 0 ||
            it->method != page_fault_method::memory_object)
            continue;
        if (it->start <= start && end <= it->end)
            return true;
    }
    return false;
}

bool vm_allocator::claim_persistent(u64 token, u64 start, u64 end, u64 map_flags, page_fault_method method,
                                    u64 user_data)
{
    constexpr u64 internal_flags = reservation_flag | persistent_reservation_flag | reservation_closing_flag |
                                   reservation_releasing_flag | reservation_inherit_flag;
    if (token == 0 || start >= end || (start & (memory::page_size - 1)) != 0 || (end & (memory::page_size - 1)) != 0 ||
        (map_flags & internal_flags) != 0 ||
        (map_flags & (flags::writeable | flags::executeable)) == (flags::writeable | flags::executeable) ||
        method != page_fault_method::memory_object || user_data == 0)
        return false;

    uctx::RawWriteLockUninterruptibleContext ctx(list_lock);
    const auto &candidate = *reinterpret_cast<const map_t *>(user_data);
    if (candidate.reservation_token != token)
        return false;
    for (auto it = list.begin(); it != list.end(); ++it)
    {
        const vm_t *existing = &it;
        if (conflicts_with_wx_object_alias(*existing, candidate, map_flags))
            return false;
    }
    for (auto it = list.begin(); it != list.end(); ++it)
    {
        if ((it->flags & (reservation_flag | persistent_reservation_flag | reservation_closing_flag |
                          reservation_releasing_flag)) != (reservation_flag | persistent_reservation_flag) ||
            it->user_data != token || it->start > start || it->end < end)
            continue;

        const vm_t original = *it;
        vm_t mapping(start, end, map_flags | (original.flags & reservation_inherit_flag), method, user_data);
        if (!publish_locked(mapping))
            return false;
        list.remove(it);
        if (original.start < start)
            list.insert(original.fragment(original.start, start));
        list.insert(mapping);
        if (end < original.end)
            list.insert(original.fragment(end, original.end));
        return true;
    }
    return false;
}

bool vm_allocator::begin_persistent_release(u64 token)
{
    if (token == 0)
        return false;
    uctx::RawWriteLockUninterruptibleContext ctx(list_lock);
    bool found = false;
    for (auto it = list.begin(); it != list.end(); ++it)
    {
        if (!has_persistent_token(*it, token))
            continue;
        found = true;
        if ((it->flags & reservation_releasing_flag) != 0 || it->method == page_fault_method::unmapping)
            return false;
    }
    if (!found)
        return false;
    for (auto it = list.begin(); it != list.end(); ++it)
    {
        if (!has_persistent_token(*it, token))
            continue;
        it->flags |= reservation_releasing_flag;
        if ((it->flags & persistent_reservation_flag) != 0)
            it->flags |= reservation_closing_flag;
    }
    return true;
}

void vm_allocator::abort_persistent_release(u64 token)
{
    if (token == 0)
        return;
    uctx::RawWriteLockUninterruptibleContext ctx(list_lock);
    for (auto it = list.begin(); it != list.end(); ++it)
    {
        if (has_persistent_token(*it, token))
            it->flags &= ~reservation_releasing_flag;
    }
}

bool vm_allocator::finish_persistent_release(u64 token)
{
    if (token == 0)
        return false;
    uctx::RawWriteLockUninterruptibleContext ctx(list_lock);
    auto it = list.begin();
    while (it != list.end())
    {
        if ((it->flags & persistent_reservation_flag) != 0 && it->user_data == token)
        {
            if ((it->flags & reservation_releasing_flag) == 0)
                return false;
            it = list.remove(it);
            continue;
        }
        if (has_persistent_token(*it, token))
            return false;
        ++it;
    }
    return true;
}

bool vm_allocator::claim_reserved(const span_reservation_t &reservation, u64 start, u64 end, u64 map_flags,
                                  page_fault_method method, u64 user_data)
{
    if (reservation.owner_ != this || reservation.id_ == 0 || start >= end || start < reservation.start_ ||
        end > reservation.end_ || (start & (memory::page_size - 1)) != 0 || (end & (memory::page_size - 1)) != 0 ||
        (map_flags & reservation_flag) != 0 ||
        (map_flags & (flags::writeable | flags::executeable)) == (flags::writeable | flags::executeable))
        return false;

    uctx::RawWriteLockUninterruptibleContext ctx(list_lock);
    if (method == page_fault_method::memory_object && user_data != 0)
    {
        const auto &candidate = *reinterpret_cast<const map_t *>(user_data);
        for (auto it = list.begin(); it != list.end(); ++it)
        {
            const vm_t *existing = &it;
            if (conflicts_with_wx_object_alias(*existing, candidate, map_flags))
                return false;
        }
    }
    for (auto it = list.begin(); it != list.end(); ++it)
    {
        if ((it->flags & reservation_flag) == 0 || (it->flags & persistent_reservation_flag) != 0 ||
            it->user_data != reservation.id_ || it->start > start || it->end < end)
            continue;

        const vm_t original = *it;
        vm_t mapping(start, end, map_flags, method, user_data);
        if (!publish_locked(mapping))
            return false;
        list.remove(it);
        if (original.start < start)
            list.insert(original.fragment(original.start, start));
        list.insert(mapping);
        if (end < original.end)
            list.insert(original.fragment(end, original.end));
        return true;
    }
    return false;
}

bool vm_allocator::finish_reservation(const span_reservation_t &reservation)
{
    if (reservation.owner_ != this || reservation.id_ == 0)
        return false;
    uctx::RawWriteLockUninterruptibleContext ctx(list_lock);
    auto it = list.begin();
    while (it != list.end())
    {
        if ((it->flags & reservation_flag) != 0 && (it->flags & persistent_reservation_flag) == 0 &&
            it->user_data == reservation.id_)
            it = list.remove(it);
        else
            ++it;
    }
    return true;
}

const vm_t *vm_allocator::add_map(u64 start, u64 end, u64 flags, page_fault_method func, u64 user_data)
{
    kassert((char *)start < (char *)end, "parameter start must < parameter end");
    kassert((u64)start == ((u64)start & ~(memory::page_size - 1)), "parameter start must aligned");
    kassert((u64)end == ((u64)end & ~(memory::page_size - 1)), "parameter end must aligned");
    if (unlikely(start < range_bottom))
        return nullptr;
    if (unlikely(end > range_top))
        return nullptr;

    uctx::RawWriteLockUninterruptibleContext ctx(list_lock);
    if (func == page_fault_method::memory_object && user_data != 0)
    {
        const auto &candidate = *reinterpret_cast<const map_t *>(user_data);
        for (auto it = list.begin(); it != list.end(); ++it)
        {
            const vm_t *existing = &it;
            if (conflicts_with_wx_object_alias(*existing, candidate, flags))
                return nullptr;
        }
    }

    // The VMA list is ordered by end address, but a fixed mapping must be
    // checked against the whole interval: matching only a start or end permits
    // partial overlaps that corrupt lookups and page-fault ownership.
    for (auto it = list.begin(); it != list.end(); ++it)
    {
        if (start < it->end && it->start < end)
            return nullptr;
    }

    vm_t mapping(start, end, flags, func, user_data);
    return publish_locked(mapping) ? &list.insert(mapping) : nullptr;
}

const vm_t *vm_allocator::executable_at_locked(u64 address)
{
    const auto it = list.upper_find(vm_t(address, address, 0));
    constexpr u64 required = flags::executeable | flags::user_mode;
    constexpr u64 forbidden = flags::writeable | reservation_releasing_flag | reservation_closing_flag;
    if (it == list.end() || it->start > address || it->end <= address || !it->mapping_id ||
        it->method == page_fault_method::unmapping || (it->flags & required) != required || (it->flags & forbidden))
        return nullptr;
    return &it;
}

vm_t *vm_allocator::get_vm_area(u64 p)
{
    uctx::RawReadLockUninterruptibleContext ctx(list_lock);

    vm_t vm(p, p, 0);
    auto it = list.upper_find(vm);
    if (it == list.end())
    {
        return nullptr;
    }
    if (it->start <= p && it->end > p)
    {
        return &it;
    }
    // KLOG_INFO("not find {} {}-{}", log::hex(p), log::hex(it->start), log::hex(it->end));
    return nullptr;
}
bool vm_allocator::clone_locked(info_t *info, vm_allocator &to, flag_t flag, bool &retry)
{
    // Owned source leaf mappings are made read-only by share_to().  Both address
    // spaces therefore need the COW VMA marker so a write in either process
    // can be resolved by copy_at().
    for (const auto &item : list)
    {
        if (item.method == page_fault_method::unmapping)
        {
            retry = true;
            return false;
        }
        if ((item.flags & (reservation_closing_flag | reservation_releasing_flag)) != 0)
            return false;
    }
    to.executable_ = executable_.fork_child();
    to.range_bottom = this->range_bottom;
    to.range_top = this->range_top;
    const auto rollback = [&]() {
        auto iter = to.list.begin();
        while (iter != to.list.end())
        {
            const vm_t copied = *iter;
            iter = to.list.remove(iter);
            if ((copied.flags & flags::memory_object) == 0)
                continue;
            auto *mapping = reinterpret_cast<map_t *>(copied.user_data);
            if (mapping != nullptr)
            {
                release_physical_mapping(*mapping);
                memory::Delete<>(memory::KernelAllocatorV, mapping);
            }
        }
    };
    for (auto &item : list)
    {
        if ((item.flags & flags::dont_fork) != 0)
            continue;
        auto new_item = item;
        new_item.flags |= flag;
        if ((item.flags & persistent_reservation_flag) != 0)
        {
            if ((item.flags & reservation_inherit_flag) == 0)
            {
                new_item.flags = flags::lock | flag;
                new_item.method = page_fault_method::none;
                new_item.user_data = reinterpret_cast<u64>(info);
            }
            to.list.insert(new_item);
            continue;
        }
        if (item.flags & flags::memory_object)
        {
            map_t *mt = (map_t *)item.user_data;
            if (mt == nullptr || mt->memory_object == nullptr ||
                !fork_policy::can_inherit_mapping(mt->memory_object->physical().get() != nullptr))
            {
                rollback();
                return false;
            }
            new_item.user_data = (u64)memory::New<map_t>(memory::KernelAllocatorV, *mt, info);
            auto *cloned_mapping = reinterpret_cast<map_t *>(new_item.user_data);
            if (cloned_mapping == nullptr ||
                (mt->memory_object->physical().get() != nullptr && !cloned_mapping->physical_mapping_acquired) ||
                (mt->writable_mapping_acquired && !cloned_mapping->writable_mapping_acquired))
            {
                if (cloned_mapping != nullptr)
                {
                    release_physical_mapping(*cloned_mapping);
                    memory::Delete<>(memory::KernelAllocatorV, cloned_mapping);
                }
                rollback();
                return false;
            }
            if ((item.flags & reservation_inherit_flag) != 0)
                cloned_mapping->reservation_token = mt->reservation_token;
        }
        else
        {
            new_item.user_data = (u64)info;
        }
        to.list.insert(new_item);
    }
    for (auto &item : list)
        item.flags |= flag;
    return true;
}

info_t::info_t()
    : vma_(memory::user_mmap_top_address, memory::user_code_bottom_address)
    , heap_vm_(nullptr)
    , heap_top_(0)
{
}

info_t::info_t(arch::paging::page_table_t paging)
    : vma_(memory::user_mmap_top_address, memory::user_code_bottom_address)
    , paging_(std::move(paging))
    , heap_vm_(nullptr)
    , heap_top_(0)
{
}

void info_t::initialize_runtime_vma()
{
    vma_.~vm_allocator();
    new (&vma_) vm_allocator(memory::kernel_mmap_top_address, memory::kernel_mmap_bottom_address);
    invalidate_status_cache();
}

void info_t::load()
{
    uctx::UninterruptibleContext interrupts;
    auto &owner = cpu::current();
    auto *previous = owner.active_mm;
    const u32 cpu_id = owner.id();
    const u64 bit = 1ul << cpu_id;
    // Publish entry before loading CR3; remove the old bit only after CR3
    // has switched away from the previous address space.
    active_cpu_mask.fetch_or(bit, std::memory_order_seq_cst);
    if (likely(arch::paging::pcid_enabled() && this != memory::kernel_vm_info && cpu_id < max_pcid_cpus))
    {
        const u64 mm_tlb_gen = tlb_generation_.load(std::memory_order_acquire);
        auto &slot = pcid_slots_[cpu_id];
        if (likely(slot.generation == owner.pcid_generation && slot.pcid != 0))
        {
            const bool noflush = (slot.tlb_gen == mm_tlb_gen);
            paging_.load_pcid(slot.pcid, noflush);
            if (!noflush)
                slot.tlb_gen = mm_tlb_gen;
        }
        else
        {
            u16 assigned = owner.next_pcid++;
            if (unlikely(assigned == 0 || assigned >= 4096))
            {
                owner.pcid_generation++;
                owner.next_pcid = 2;
                assigned = 1;
                if (arch::paging::invpcid_enabled())
                    arch::paging::invpcid_all_nonglobal();
            }
            slot.generation = owner.pcid_generation;
            slot.pcid = assigned;
            slot.tlb_gen = mm_tlb_gen;
            paging_.load_pcid(assigned, false);
        }
    }
    else
    {
        paging_.load();
    }
    owner.active_mm = this;
    if (previous && previous != this)
        previous->active_cpu_mask.fetch_and(~bit, std::memory_order_seq_cst);
}

void info_t::flush_tlb(u64 address, u64 pages)
{
    // Advance tlb_generation_ before sampling active_cpu_mask so any remote CPU
    // that switches into this address space later flushes its cached PCID.
    tlb_generation_.fetch_add(1, std::memory_order_seq_cst);
    // A copied page-table ancestor can affect more than the modified leaf.
    if (paging_.take_pending_tlb())
        pages = 0;
    if (this == memory::kernel_vm_info)
        SMP::flush_tlb(~u64{0}, address, pages);
    else
        SMP::flush_tlb(active_cpu_mask.load(std::memory_order_seq_cst), address, pages);
}

void info_t::flush_pending_tlb()
{
    if (paging_.has_pending_tlb())
        flush_tlb();
}

info_t::~info_t()
{
    // Process address spaces are destroyed only after their threads have
    // exited. Flush any translations they left on remote CPUs once, before
    // taking uninterruptible VMA/page-table locks; flushing once per VMA
    // while interrupts are disabled can deadlock two concurrent teardowns.
    flush_tlb();
    {
        uctx::RawWriteLockUninterruptibleContext ctx(vma_.get_lock());
        paging_lock_guard icu(paging_spin_);
        auto &list = vma_.get_list();
        for (auto it = list.begin(); it != list.end(); ++it)
        {
            // KLOG_INFO("umap {}-{}", log::hex(it->start), log::hex(it->end));
            bool release_frames = true;
            if (it->flags & flags::memory_object)
            {
                auto *mapping = reinterpret_cast<map_t *>(it->user_data);
                if ((it->flags & flags::writeable) != 0 && !write_back_memory_object(paging_, *it, *mapping))
                    KLOG_WARN("memory object write-back failed during address-space teardown");
                // Shared-page mappings point straight at the object's page cache;
                // those frames belong to the object, not to this address space.
                // A direct physical view borrows device/firmware frames and must
                // never return them to the buddy allocator during teardown.
                release_frames = !mapping->pages_shared && mapping->memory_object->physical().get() == nullptr;
                paging_.unmap(reinterpret_cast<void *>(it->start), (it->end - it->start) / page_size, release_frames);
                arch::paging::page_table_t::reload();
                release_physical_mapping(*mapping);
                memory::Delete<>(memory::KernelAllocatorV, mapping);
                continue;
            }
            paging_.unmap(reinterpret_cast<void *>(it->start), (it->end - it->start) / page_size, release_frames);
            arch::paging::page_table_t::reload();
        }
    }
    // unmap() may clone shared page-table paths and downgrade permissions;
    // drain that deferred shootdown only after the VMA and paging locks drop.
    flush_pending_tlb();
}

bool head_expand_vm(vm_allocator &vma, u64 page_addr, vm_t *item);

bool write_back_memory_object(arch::paging::page_table_t &paging, const vm_t &vm, map_t &mapping)
{
    // Direct-mapped device memory is written through; there is no shadow
    // buffer to flush back to the object.
    if (mapping.memory_object->physical().get() != nullptr)
        return true;
    // A mapping that faults onto the object's own page frames has no private
    // pages: every write already landed in the object.
    if (mapping.pages_shared)
        return true;
    if (!mapping.shared)
        return true;
    const u64 logical_end = mapping.data_offset + mapping.data_length;
    for (u64 page_relative = mapping.data_offset & ~(page_size - 1); page_relative < logical_end;
         page_relative += page_size)
    {
        const auto physical = paging.get_map(reinterpret_cast<void *>(vm.start + page_relative));
        if (!physical.has_value())
            continue;
        const u64 begin = mapping.data_offset > page_relative ? mapping.data_offset : page_relative;
        const u64 page_end = page_relative + page_size;
        const u64 end = logical_end < page_end ? logical_end : page_end;
        const u64 amount = end - begin;
        u64 actual = 0;
        if (mapping.memory_object->write(mapping.file_offset + begin,
                                         reinterpret_cast<const byte *>(memory::pa2va(*physical)) +
                                             (begin - page_relative),
                                         amount, actual) != NA_STATUS_OK ||
            actual != amount)
        {
            KLOG_WARN("memory object write-back page failed at {}", log::hex(mapping.file_offset + begin));
            return false;
        }
    }
    return true;
}

map_t::map_t(const map_t &rhs, info_t *vmi)
    : memory_object(rhs.memory_object)
    , backing(rhs.backing)
    , file_offset(rhs.file_offset)
    , file_length(rhs.file_length)
    , data_offset(rhs.data_offset)
    , data_length(rhs.data_length)
    , mmap_length(rhs.mmap_length)
    , shared(rhs.shared)
    , pages_shared(rhs.pages_shared)
    , fault_history(rhs.fault_history)
    , vm_info(vmi)
{
    if (memory_object != nullptr && memory_object->physical().get() != nullptr)
        physical_mapping_acquired = memory_object->acquire_physical_mapping();
    if (rhs.writable_mapping_acquired)
        writable_mapping_acquired = memory_object->acquire_writable_mapping() == NA_STATUS_OK;
}

map_t::~map_t()
{
    if (writable_mapping_acquired)
        memory_object->release_writable_mapping();
}

bool info_t::init_brk(u64 start)
{
    heap_vm_ = vma_.add_map(start, start + memory::user_head_size,
                            memory::vm::flags::readable | memory::vm::flags::writeable | memory::vm::flags::expand |
                                memory::vm::flags::user_mode,
                            page_fault_method::heap_break, 0);
    if (heap_vm_ == nullptr)
    {
        return false;
    }
    heap_top_ = heap_vm_->start;
    invalidate_status_cache();
    return true;
}

bool info_t::set_brk(u64 ptr)
{
    ptr = (ptr + memory::page_size - 1) & ~(memory::page_size - 1);

    if (ptr > heap_vm_->end || ptr < heap_vm_->start)
    {
        return false;
    }

    if (ptr > heap_top_)
    {
        /// add page
        /// \see head_expand_vm
    }
    else
    {
        paging_lock_guard icu(paging_spin_);
        /// remove pages
        paging_.unmap(reinterpret_cast<void *>(ptr), (heap_top_ - ptr) / page_size);
    }
    heap_top_ = ptr;
    invalidate_status_cache();
    return true;
}

bool info_t::set_brk_now(u64 ptr)
{
    ptr = (ptr + memory::page_size - 1) & ~(memory::page_size - 1);

    if (ptr > heap_vm_->end || ptr < heap_vm_->start)
    {
        return false;
    }

    if (ptr > heap_top_)
    {
        /// add page
        auto current_map = heap_top_;
        while (ptr < current_map)
        {
            paging_lock_guard icu(paging_spin_);
            u64 page_flags = to_paging_flags(heap_vm_->flags);
            paging_.map(reinterpret_cast<void *>(current_map), 1, page_flags, 0);
        }
    }
    else
    {
        paging_lock_guard icu(paging_spin_);
        /// remove pages
        paging_.unmap(reinterpret_cast<void *>(ptr), (heap_top_ - ptr) / page_size);
    }
    heap_top_ = ptr;
    invalidate_status_cache();
    return true;
}

u64 info_t::get_brk() { return heap_top_; }

bool info_t::expand(page_fault_method method, u64 alignment_page, u64 access_address, vm_t *item)
{
    bool expanded = false;
    switch (method)
    {
        case page_fault_method::none:
            break;
        case page_fault_method::common:
            expanded = expand_vm(alignment_page, access_address, item);
            break;
        case page_fault_method::common_with_bss:
            expanded = expand_bss(alignment_page, access_address, item);
            break;
        case page_fault_method::heap_break:
            expanded = expand_brk(alignment_page, access_address, item);
            break;
        case page_fault_method::memory_object:
            expanded = expand_memory_object(alignment_page, access_address, item);
            break;
        default:
            break;
    }
    if (expanded)
        invalidate_status_cache();
    return expanded;
}

bool info_t::expand_brk(u64 alignment_page, u64 access_address, vm_t *item)
{
    if (access_address < heap_top_)
    {
        u64 page_flags = to_paging_flags(item->flags);
        {
            paging_lock_guard icu(paging_spin_);
            if (paging_.get_map(reinterpret_cast<void *>(alignment_page)).has_value())
                return true;
            auto *frame =
                memory::alloc_pages(0, memory::alloc_flags::no_fail | memory::alloc_flags::zero,
                                    (item->flags & flags::user_mode) ? memory::physical_page_category::user_anonymous
                                                                     : memory::physical_page_category::kernel_other);
            paging_.map_to(reinterpret_cast<void *>(alignment_page), 1, memory::va2pa(frame), page_flags, 0);
        }
        return true;
    }
    return false;
}

bool info_t::expand_vm(u64 alignment_page, u64 access_address, vm_t *item)
{
    (void)access_address;
    if (!(item->flags & flags::expand))
    {
        return false;
    }
    u64 page_flags = to_paging_flags(item->flags);
    {
        paging_lock_guard icu(paging_spin_);
        if (paging_.get_map(reinterpret_cast<void *>(alignment_page)).has_value())
            return true;
        if ((item->flags & flags::big_page) && item->end - item->start == arch::paging::frame_size::size_2mb &&
            (item->start & (arch::paging::frame_size::size_2mb - 1)) == 0 && paging_.can_map_big_page(item->start))
        {
            auto *large_frame =
                memory::try_alloc_pages(9, memory::alloc_flags::zero, memory::physical_page_category::user_anonymous);
            if (large_frame != nullptr)
            {
                paging_.big_page_map_to(reinterpret_cast<void *>(item->start), arch::paging::big_pages,
                                        memory::va2pa(large_frame), page_flags, 0);
                return true;
            }
        }
        auto *frame = memory::alloc_pages(0, memory::alloc_flags::no_fail | memory::alloc_flags::zero,
                                          memory::physical_page_category::user_anonymous);
        paging_.map_to(reinterpret_cast<void *>(alignment_page), 1, memory::va2pa(frame), page_flags, 0);
    }
    return true;
}

bool info_t::expand_bss(u64 alignment_page, u64 access_address, vm_t *item)
{
    if (!(item->flags & flags::expand))
    {
        return false;
    }
    u64 page_flags = to_paging_flags(item->flags);

    {
        paging_lock_guard icu(paging_spin_);
        if (paging_.get_map(reinterpret_cast<void *>(alignment_page)).has_value())
            return true;
        auto *frame = memory::alloc_pages(0, memory::alloc_flags::no_fail | memory::alloc_flags::zero,
                                          memory::physical_page_category::user_anonymous);
        paging_.map_to(reinterpret_cast<void *>(alignment_page), 1, memory::va2pa(frame), page_flags, 0);
    }

    return true;
}

bool info_t::expand_memory_object(u64 alignment_page, u64 access_address, vm_t *item)
{
    (void)access_address;
    auto *mapping = reinterpret_cast<map_t *>(item->user_data);
    if (mapping == nullptr || mapping->memory_object == nullptr)
        return false;

    // Direct-mapped device memory (framebuffer): fault the physical page
    // straight into the user page table with write-through/uncached
    // semantics.  No shadow buffer, no read-back, no write-back -- the
    // display memory itself is the mapping target.
    const phy_addr_t physical = mapping->memory_object->physical();
    if (physical.get() != nullptr)
    {
        const u64 relative = alignment_page - item->start;
        if (relative >= mapping->file_length)
            return false;
        if (mapping->file_offset > std::numeric_limits<u64>::max() - relative)
            return false;
        const u64 cache_flags = (item->flags & flags::write_combining) != 0
                                    ? arch::paging::flags::attribute_ext
                                    : (arch::paging::flags::write_through | arch::paging::flags::cache_disable);
        const u64 page_flags = to_paging_flags(item->flags) | cache_flags;
        paging_lock_guard icu(paging_spin_);
        paging_.map_to(reinterpret_cast<void *>(alignment_page), 1, physical + mapping->file_offset + relative,
                       page_flags, arch::paging::action_flags::override);
        return true;
    }

    const u64 relative = alignment_page - item->start;

    // A NA_MEMORY_MAP_SHARED mapping of a page-backed object faults the
    // object's own frame into the user page table.  Both the kernel view and
    // every other shared mapping then observe the same bytes, so no page is
    // copied in on fault and none is copied back on unmap.  map_memory_object
    // only marks a mapping pages_shared when the object covers the whole
    // range, so a missing frame here is an invariant violation: fault rather
    // than quietly handing out a private page that would not alias.
    if (mapping->pages_shared)
    {
        if (cpu::current_is_initialized())
            cpu::current().edit_metrics().memory_object_shared_faults.fetch_add(1, std::memory_order_relaxed);
        if (relative >= mapping->file_length)
            return false;
        const auto object_offset = mapping->file_offset + relative;
        auto frame = mapping->memory_object->page_frame(object_offset);
        if (frame.get() == nullptr)
        {
            auto *history = (item->flags & flags::executeable) != 0 ? nullptr : &mapping->fault_history;
            const auto fault = mapping->memory_object->fault_page(object_offset, mapping->backing, history);
            if (fault == naos::data_plane::page_fault_result::blocked)
                return true;
            if (fault != naos::data_plane::page_fault_result::ready)
                return false;
        }
        frame = mapping->memory_object->page_frame(object_offset);
        if (frame.get() == nullptr)
            return false;
        const u64 page_flags = to_paging_flags(item->flags);
        paging_lock_guard icu(paging_spin_);
        paging_.map_to(reinterpret_cast<void *>(alignment_page), 1, frame, page_flags,
                       arch::paging::action_flags::override);
        return true;
    }

    byte *buffer = nullptr;
    const u64 page_flags = to_paging_flags(item->flags);
    const u64 logical_end = mapping->data_offset + mapping->data_length;
    const u64 page_end = relative + memory::page_size;
    const u64 begin = relative < mapping->data_offset ? mapping->data_offset : relative;
    const u64 end = logical_end < page_end ? logical_end : page_end;
    if (begin < end && mapping->memory_object->pager_backed())
    {
        auto *history = (item->flags & flags::executeable) != 0 ? nullptr : &mapping->fault_history;
        const auto fault = mapping->memory_object->fault_page(mapping->file_offset + begin, mapping->backing, history);
        if (fault == naos::data_plane::page_fault_result::blocked)
            return true;
        if (fault != naos::data_plane::page_fault_result::ready)
            return false;
    }
    {
        paging_lock_guard icu(paging_spin_);
        if (paging_.get_map(reinterpret_cast<void *>(alignment_page)).has_value())
            return true;
    }
    buffer = static_cast<byte *>(memory::alloc_pages(0, memory::alloc_flags::no_fail | memory::alloc_flags::zero,
                                                     memory::physical_page_category::user_anonymous));
    if (relative < mapping->file_length && begin < end)
    {
        u64 actual = 0;
        const u64 amount = end - begin;
        if (mapping->memory_object->read(mapping->file_offset + begin, buffer + (begin - relative), amount, actual,
                                         mapping->backing) != NA_STATUS_OK ||
            actual != amount)
        {
            memory::free_pages(buffer);
            return false;
        }
    }
    {
        paging_lock_guard icu(paging_spin_);
        if (paging_.get_map(reinterpret_cast<void *>(alignment_page)).has_value())
            memory::free_pages(buffer);
        else
            paging_.map_to(reinterpret_cast<void *>(alignment_page), 1, memory::va2pa(buffer), page_flags,
                           arch::paging::action_flags::override);
    }
    return true;
}

namespace
{
bool install_memory_object_mapping(info_t &info, u64 start, khandle backing, naos::data_plane::memory_object *object,
                                   u64 object_offset, u64 data_offset, u64 data_length, u64 map_length,
                                   flag_t page_ext_attr, const vm_allocator::span_reservation_t *reservation,
                                   const vm_t **installed_vm, u64 persistent_token = 0, na_status_t *failure = nullptr,
                                   bool physical_write_authorized = false)
{
    if (installed_vm != nullptr)
        *installed_vm = nullptr;
    if (!backing || object == nullptr || map_length == 0 ||
        (page_ext_attr & (flags::writeable | flags::executeable)) == (flags::writeable | flags::executeable) ||
        map_length > std::numeric_limits<u64>::max() - (memory::page_size - 1))
        return false;
    if ((page_ext_attr & flags::writeable) != 0 && object->physical().get() != nullptr && !physical_write_authorized)
    {
        if (failure != nullptr)
            *failure = NA_STATUS_ACCESS_DENIED;
        return false;
    }
    if (data_offset > map_length || data_length > map_length - data_offset || object_offset > object->size() ||
        data_offset > object->size() - object_offset || data_length > object->size() - object_offset - data_offset)
        return false;
    if (is_kernel_space_pointer(start))
        return false;

    const u64 aligned_length = (map_length + memory::page_size - 1) & ~(memory::page_size - 1);
    if (reservation == nullptr && persistent_token == 0 && start != 0 &&
        (start > std::numeric_limits<u64>::max() - aligned_length ||
         !is_user_space_range(reinterpret_cast<void *>(start), aligned_length)))
        return false;
    if ((reservation != nullptr || persistent_token != 0) &&
        (start == 0 || start > std::numeric_limits<u64>::max() - aligned_length ||
         !is_user_space_range(reinterpret_cast<void *>(start), aligned_length)))
        return false;
    if (reservation != nullptr && persistent_token != 0)
        return false;
    const bool shared = (page_ext_attr & flags::shared) != 0;
    // SHARED mappings see each other's writes, so the object's pages must be
    // the mapping target rather than per-process private pages.  The object
    // commits to page frames once, on the first such mapping.  A logical
    // object or request may end in the middle of a page; the page cache still
    // owns that tail frame, while file_length prevents access beyond the
    // logical extent.
    bool pages_shared = false;
    if (shared)
    {
        const auto publish_status = object->publish_shared_pages();
        if (publish_status != NA_STATUS_OK && publish_status != NA_STATUS_NOT_SUPPORTED)
            return false;
        const u64 object_span = object->size() - object_offset;
        if (object_span > std::numeric_limits<u64>::max() - (memory::page_size - 1))
            return false;
        const u64 object_map_length = (object_span + memory::page_size - 1) & ~(memory::page_size - 1);
        // Share full pages and the zero-padded end of the object. A short
        // interior view must not expose the rest of the backing page.
        const bool covers_frames =
            data_length == aligned_length || (data_length == object_span && data_length == map_length);
        pages_shared = data_offset == 0 && (object_offset & (memory::page_size - 1)) == 0 && object->page_backed() &&
                       covers_frames && aligned_length <= object_map_length;
    }
    const u64 mapping_flags = flags::lock | flags::user_mode | flags::expand | flags::memory_object | page_ext_attr;
    auto *mapping = memory::KernelAllocatorV->New<map_t>(std::move(backing), object, object_offset, data_offset,
                                                         data_length, map_length, shared, &info);
    if (mapping == nullptr)
        return false;
    mapping->pages_shared = pages_shared;
    mapping->reservation_token = persistent_token;
    if ((page_ext_attr & flags::writeable) != 0 && (shared || object->physical().get() != nullptr))
    {
        const u32 object_flags = object->flags();
        const bool track_writer = (object_flags & NA_MEMORY_FLAG_SEALABLE) != 0;
        na_status_t status = NA_STATUS_OK;
        if (track_writer)
            status = object->acquire_writable_mapping();
        else if ((object_flags & NA_MEMORY_FLAG_READ_ONLY) != 0)
            status = NA_STATUS_ACCESS_DENIED;
        if (status != NA_STATUS_OK)
        {
            if (failure != nullptr)
                *failure = status;
            memory::Delete<>(memory::KernelAllocatorV, mapping);
            return false;
        }
        mapping->writable_mapping_acquired = track_writer;
    }
    if (object->physical().get() != nullptr)
    {
        if (!object->acquire_physical_mapping())
        {
            memory::Delete<>(memory::KernelAllocatorV, mapping);
            return false;
        }
        mapping->physical_mapping_acquired = true;
    }

    const vm_t *vm = nullptr;
    bool installed = false;
    if (persistent_token != 0)
    {
        installed = info.vma().claim_persistent(persistent_token, start, start + aligned_length, mapping_flags,
                                                page_fault_method::memory_object, reinterpret_cast<u64>(mapping));
    }
    else if (reservation != nullptr)
    {
        installed = info.vma().claim_reserved(*reservation, start, start + aligned_length, mapping_flags,
                                              page_fault_method::memory_object, reinterpret_cast<u64>(mapping));
    }
    else if (start == 0)
    {
        vm = info.vma().allocate_map(aligned_length, mapping_flags, page_fault_method::memory_object,
                                     reinterpret_cast<u64>(mapping));
        installed = vm != nullptr;
    }
    else
    {
        vm = info.vma().add_map(start, start + aligned_length, mapping_flags, page_fault_method::memory_object,
                                reinterpret_cast<u64>(mapping));
        installed = vm != nullptr;
    }
    if (!installed)
    {
        release_physical_mapping(*mapping);
        memory::Delete<>(memory::KernelAllocatorV, mapping);
        return false;
    }
    if (installed_vm != nullptr)
        *installed_vm = vm;
    return true;
}
} // namespace

void info_t::prefault_shared_memory_object(u64 start, u64 length)
{
    constexpr u64 max_prefault_bytes = 1024ULL * 1024;
    if (length == 0 || length > max_prefault_bytes || (start & (memory::page_size - 1)) != 0)
        return;

    uctx::RawReadLockUninterruptibleContext vma_context(vma_.get_lock());
    auto &vma_list = vma_.get_list();
    vm_t lookup(start, start, 0);
    auto vm_it = vma_list.upper_find(lookup);
    if (vm_it == vma_list.end() || vm_it->start > start || vm_it->end <= start)
        return;
    if ((vm_it->flags & flags::memory_object) == 0 || vm_it->method != page_fault_method::memory_object ||
        vm_it->user_data == 0)
        return;
    auto *mapping = reinterpret_cast<map_t *>(vm_it->user_data);
    if (mapping == nullptr || !mapping->pages_shared || mapping->memory_object == nullptr)
        return;

    const u64 page_flags = to_paging_flags(vm_it->flags);
    const u64 map_end = (start + length) < vm_it->end ? (start + length) : vm_it->end;
    constexpr u64 batch_pages = 16;
    u64 addr = start;
    while (addr < map_end)
    {
        paging_lock_guard icu(paging_spin_);
        for (u64 n = 0; n < batch_pages && addr < map_end; ++n, addr += memory::page_size)
        {
            const u64 relative = addr - vm_it->start;
            if (relative >= mapping->file_length)
                return;
            const u64 object_offset = mapping->file_offset + relative;
            auto frame = mapping->memory_object->page_frame(object_offset);
            if (frame.get() == nullptr)
                continue;
            paging_.map_to(reinterpret_cast<void *>(addr), 1, frame, page_flags, arch::paging::action_flags::override);
        }
    }
}

const vm_t *info_t::map_memory_object(u64 start, khandle backing, naos::data_plane::memory_object *object,
                                      u64 object_offset, u64 data_offset, u64 data_length, u64 map_length,
                                      flag_t page_ext_attr, na_status_t *failure, bool physical_write_authorized)
{
    const vm_t *vm = nullptr;
    if (!install_memory_object_mapping(*this, start, std::move(backing), object, object_offset, data_offset,
                                       data_length, map_length, page_ext_attr, nullptr, &vm, 0, failure,
                                       physical_write_authorized))
        return nullptr;
    invalidate_status_cache();
    return vm;
}

bool info_t::map_memory_object_reserved(u64 start, khandle backing, naos::data_plane::memory_object *object,
                                        u64 object_offset, u64 data_offset, u64 data_length, u64 map_length,
                                        flag_t page_ext_attr, const vm_allocator::span_reservation_t &reservation,
                                        bool physical_write_authorized)
{
    const bool installed = install_memory_object_mapping(*this, start, std::move(backing), object, object_offset,
                                                         data_offset, data_length, map_length, page_ext_attr,
                                                         &reservation, nullptr, 0, nullptr, physical_write_authorized);
    if (installed)
        invalidate_status_cache();
    return installed;
}

bool info_t::map_memory_object_reserved(u64 token, u64 start, khandle backing, naos::data_plane::memory_object *object,
                                        u64 object_offset, u64 data_offset, u64 data_length, u64 map_length,
                                        flag_t page_ext_attr, na_status_t *failure, bool physical_write_authorized)
{
    if (token == 0)
        return false;
    const bool installed = install_memory_object_mapping(*this, start, std::move(backing), object, object_offset,
                                                         data_offset, data_length, map_length, page_ext_attr, nullptr,
                                                         nullptr, token, failure, physical_write_authorized);
    if (installed)
        invalidate_status_cache();
    return installed;
}

bool info_t::release_span_persistent(u64 token)
{
    if (!vma_.begin_persistent_release(token))
        return false;

    for (;;)
    {
        u64 address = 0;
        u64 length = 0;
        bool found_mapping = false;
        {
            uctx::RawReadLockUninterruptibleContext vma_guard(vma_.get_lock());
            auto &list = vma_.get_list();
            for (auto it = list.begin(); it != list.end(); ++it)
            {
                if (!has_persistent_token(*it, token) || it->method != page_fault_method::memory_object)
                    continue;
                address = it->start;
                length = it->end - it->start;
                found_mapping = true;
                break;
            }
        }
        if (!found_mapping)
            break;
        if (unmap(address, length))
            continue;

        // Another thread may have completed a simultaneous ordinary unmap
        // after the lookup. Retry if its VMA is gone; otherwise retain the
        // closing reservation so no address can be reused after partial work.
        bool still_mapped = false;
        {
            uctx::RawReadLockUninterruptibleContext vma_guard(vma_.get_lock());
            for (auto it = vma_.get_list().begin(); it != vma_.get_list().end(); ++it)
            {
                if (it->start == address && has_persistent_token(*it, token))
                {
                    still_mapped = true;
                    break;
                }
            }
        }
        if (still_mapped)
        {
            vma_.abort_persistent_release(token);
            return false;
        }
    }

    if (vma_.finish_persistent_release(token))
    {
        invalidate_status_cache();
        return true;
    }
    vma_.abort_persistent_release(token);
    return false;
}

bool info_t::protect(u64 addr, u64 size, flag_t access_flags, bool jit_authorized, na_status_t *failure)
{
    return protect_impl(0, addr, size, access_flags, jit_authorized, failure);
}

bool info_t::protect_reserved(u64 token, u64 addr, u64 size, flag_t access_flags)
{
    if (token == 0)
        return false;
    return protect_impl(token, addr, size, access_flags, false, nullptr);
}

bool info_t::protect_impl(u64 token, u64 addr, u64 size, flag_t access_flags, bool jit_authorized, na_status_t *failure)
{
    const auto fail = [&](na_status_t status) {
        if (failure != nullptr)
            *failure = status;
        return false;
    };
    constexpr flag_t permission_mask = flags::readable | flags::writeable | flags::executeable;
    if (size == 0 || (addr & (memory::page_size - 1)) != 0 || (size & (memory::page_size - 1)) != 0 ||
        (access_flags & ~permission_mask) != 0 || access_flags == 0 ||
        (access_flags & (flags::writeable | flags::executeable)) == (flags::writeable | flags::executeable))
        return fail(NA_STATUS_INVALID_ARGUMENT);
    if (addr > std::numeric_limits<u64>::max() - size)
        return fail(NA_STATUS_INVALID_ARGUMENT);
    const u64 end = addr + size;
    bool jit_publish_phase = false;
    {
        uctx::RawWriteLockUninterruptibleContext vma_guard(vma_.get_lock());
        auto &list = vma_.get_list();
        vm_t lookup(addr, addr, 0);
        auto vm = list.upper_find(lookup);
        if (vm != list.end() && vm->start <= addr && vm->end >= end && (vm->flags & flags::jit) != 0 &&
            (access_flags & flags::executeable) != 0)
        {
            if (token != 0 || vm->method != page_fault_method::common || vm->start != addr || vm->end != end ||
                access_flags != (flags::readable | flags::executeable) ||
                (vm->flags & (flags::jit_published | flags::jit_publishing)) != 0 ||
                (vm->flags & permission_mask) != (flags::readable | flags::writeable))
                return fail(NA_STATUS_INVALID_ARGUMENT);
            if (!jit_authorized)
                return fail(NA_STATUS_ACCESS_DENIED);
            // Phase 1: strip write permission while keeping NX, then flush all
            // CPUs' TLBs outside the uninterruptible locks before granting X.
            paging_lock_guard paging_guard(paging_spin_);
            if (!paging_.protect_range(reinterpret_cast<void *>(addr), size / memory::page_size,
                                       to_paging_flags((vm->flags & ~permission_mask) | flags::readable)))
                return fail(NA_STATUS_INVALID_ARGUMENT);
            vm->flags = (vm->flags & ~permission_mask) | flags::readable | flags::jit_publishing;
            jit_publish_phase = true;
        }
    }
    if (jit_publish_phase)
    {
        flush_tlb(addr, size / page_size);
        bool published = false;
        {
            uctx::RawWriteLockUninterruptibleContext vma_guard(vma_.get_lock());
            auto &list = vma_.get_list();
            vm_t lookup(addr, addr, 0);
            auto vm = list.upper_find(lookup);
            if (vm == list.end() || vm->start != addr || vm->end != end || (vm->flags & flags::jit) == 0 ||
                (vm->flags & flags::jit_publishing) == 0 || (vm->flags & flags::jit_published) != 0)
                return fail(NA_STATUS_INVALID_ARGUMENT);
            if (!jit_authorized)
            {
                vm->flags &= ~flags::jit_publishing;
                return fail(NA_STATUS_ACCESS_DENIED);
            }
            const u64 published_flags =
                (vm->flags & ~(permission_mask | flags::jit_publishing)) | access_flags | flags::jit_published;
            paging_lock_guard paging_guard(paging_spin_);
            if (!paging_.protect_range(reinterpret_cast<void *>(addr), size / memory::page_size,
                                       to_paging_flags(published_flags)))
            {
                vm->flags &= ~flags::jit_publishing;
                return fail(NA_STATUS_INVALID_ARGUMENT);
            }
            vm->flags = published_flags;
            published = true;
        }
        if (published)
        {
            flush_tlb(addr, size / page_size);
            invalidate_status_cache();
        }
        return published;
    }

    bool protected_range = false;
    map_t *left_mapping = nullptr;
    map_t *right_mapping = nullptr;
    {
        uctx::RawWriteLockUninterruptibleContext vma_guard(vma_.get_lock());
        auto &list = vma_.get_list();
        vm_t lookup(addr, addr, 0);
        auto vm = list.upper_find(lookup);
        if (vm == list.end() || vm->start > addr || vm->end < end ||
            (vm->method != page_fault_method::common && vm->method != page_fault_method::memory_object))
            return fail(NA_STATUS_INVALID_ARGUMENT);
        if ((vm->flags & flags::jit_publishing) != 0)
            return fail(NA_STATUS_INVALID_ARGUMENT);
        if (token != 0 && (vm->method != page_fault_method::memory_object || !has_persistent_token(*vm, token) ||
                           (vm->flags & reservation_releasing_flag) != 0))
            return fail(NA_STATUS_INVALID_ARGUMENT);

        // The initial mapping permissions are the authorization ceiling until
        // each mapping carries an explicit maximum-permissions record. This
        // permits sealing (notably RELRO) without allowing capability-free
        // permission escalation.
        if ((access_flags & ~vm->flags) != 0)
            return fail(NA_STATUS_INVALID_ARGUMENT);
        if ((vm->flags & permission_mask) == access_flags)
            return true;

        const vm_t original = *vm;
        const bool split = original.start != addr || original.end != end;
        if (original.mapping_id && !vma_.executable_.can_change())
            return false;
        auto *mapping =
            (original.flags & flags::memory_object) != 0 ? reinterpret_cast<map_t *>(original.user_data) : nullptr;
        if ((original.flags & flags::memory_object) != 0 && mapping == nullptr)
            return false;

        if (split && mapping != nullptr)
        {
            const u64 left_length = addr - original.start;
            const u64 right_offset = end - original.start;
            if (left_length != 0 && !slice_mapping(*mapping, this, 0, left_length, left_mapping))
                return false;
            if (end < original.end && !slice_mapping(*mapping, this, right_offset, original.end - end, right_mapping))
            {
                destroy_mapping_copy(left_mapping);
                return false;
            }
        }

        if (mapping != nullptr && mapping->file_offset > std::numeric_limits<u64>::max() - (addr - original.start))
        {
            destroy_mapping_copy(left_mapping);
            destroy_mapping_copy(right_mapping);
            return false;
        }
        if (mapping != nullptr)
        {
            const u64 target_offset = addr - original.start;
            for (auto &existing : list)
            {
                if (&existing == &*vm)
                    continue;
                if (conflicts_with_wx_object_alias_range(existing, *mapping, target_offset, size, access_flags))
                {
                    destroy_mapping_copy(left_mapping);
                    destroy_mapping_copy(right_mapping);
                    return false;
                }
            }
        }

        paging_lock_guard paging_guard(paging_spin_);
        if (!paging_.protect_range(
                reinterpret_cast<void *>(addr), size / memory::page_size, to_paging_flags(access_flags),
                (original.flags & flags::cow) && (mapping == nullptr || !mapping->pages_shared),
                mapping && (mapping->pages_shared || mapping->memory_object->physical().get() != nullptr)))
        {
            destroy_mapping_copy(left_mapping);
            destroy_mapping_copy(right_mapping);
            return false;
        }

        const u64 protected_flags = (original.flags & ~permission_mask) | access_flags;
        if (original.mapping_id)
            vma_.executable_.invalidate();
        const u64 protected_id = (access_flags & flags::executeable) ? original.mapping_id : 0;
        if (!split)
        {
            vm->flags = protected_flags;
            vm->mapping_id = protected_id;
        }
        else
        {
            const u64 target_offset = addr - original.start;
            if (mapping != nullptr && !set_mapping_slice(*mapping, *mapping, target_offset, size))
                KLOG_PANIC("validated MemoryObject protection slice became invalid");

            list.remove(*vm);
            if (original.start < addr)
            {
                vm_t left(original.start, addr, original.flags, original.method,
                          left_mapping == nullptr ? original.user_data : reinterpret_cast<u64>(left_mapping));
                left.alloc_times = original.alloc_times;
                left.mapping_id = original.mapping_id;
                list.insert(left);
                left_mapping = nullptr;
            }
            vm_t middle(addr, end, protected_flags, original.method, original.user_data);
            middle.alloc_times = original.alloc_times;
            middle.mapping_id = protected_id;
            list.insert(middle);
            if (end < original.end)
            {
                vm_t right(end, original.end, original.flags, original.method,
                           right_mapping == nullptr ? original.user_data : reinterpret_cast<u64>(right_mapping));
                right.alloc_times = original.alloc_times;
                right.mapping_id = original.mapping_id;
                list.insert(right);
                right_mapping = nullptr;
            }
        }
        protected_range = true;
    }
    destroy_mapping_copy(left_mapping);
    destroy_mapping_copy(right_mapping);
    if (protected_range)
    {
        flush_tlb(addr, size / page_size);
        invalidate_status_cache();
    }
    return protected_range;
}

bool info_t::unmap(u64 addr, u64 size)
{
    if (size == 0 || (addr & (memory::page_size - 1)) != 0 || (size & (memory::page_size - 1)) != 0)
        return false;
    const u64 end = addr > std::numeric_limits<u64>::max() - size ? 0 : addr + size;
    if (end == 0)
        return false;

    vm_t vm_snapshot(0, 0, 0);
    map_t *map_data = nullptr;
    u64 vm_pages = 0;
    u64 persistent_token = 0;
    flag_t vm_flags = 0;
    bool release_frames = false;
    {
        // Keep the VMA stable from lookup through the first-phase PTE removal.
        // The unmapping VMA remains as a reservation until remote TLBs are
        // flushed and deferred frames/page tables can safely be reclaimed.
        uctx::RawWriteLockUninterruptibleContext vma_context(vma_.get_lock());
        auto &vma_list = vma_.get_list();
        vm_t lookup(addr, addr, 0);
        auto vm = vma_list.upper_find(lookup);
        if (vm == vma_list.end() || vm->start > addr || vm->end <= addr || vm->method == page_fault_method::unmapping)
            return false;
        if (vm->method == page_fault_method::memory_object && (vm->flags & flags::memory_object) != 0 &&
            vm->user_data != 0)
        {
            const auto *mapping = reinterpret_cast<const map_t *>(vm->user_data);
            if (mapping->reservation_token != 0 && (vm->flags & reservation_releasing_flag) == 0)
                return false;
        }
        if ((vm->start & (memory::page_size - 1)) != 0 || vm->end <= vm->start ||
            (vm->end - vm->start) % memory::page_size != 0)
            return false;

        bool removes_text = vm->mapping_id != 0;
        if (removes_text && !vma_.executable_.can_change())
            return false;
        if (addr != vm->start || end != vm->end)
        {
            if ((vm->flags & flags::memory_object) != 0 && vm->method == page_fault_method::memory_object)
            {
                if (end > vm->end || vm->user_data == 0)
                    return false;
                map_data = reinterpret_cast<map_t *>(vm->user_data);
                const vm_t original = *vm;
                const u64 left_length = addr - original.start;
                const u64 right_offset = end - original.start;
                map_t *left_mapping = nullptr;
                map_t *right_mapping = nullptr;
                if (left_length != 0 && !slice_mapping(*map_data, this, 0, left_length, left_mapping))
                    return false;
                if (end < original.end &&
                    !slice_mapping(*map_data, this, right_offset, original.end - end, right_mapping))
                {
                    destroy_mapping_copy(left_mapping);
                    return false;
                }
                if ((original.flags & flags::writeable) != 0 && !write_back_memory_object(paging_, original, *map_data))
                {
                    destroy_mapping_copy(left_mapping);
                    destroy_mapping_copy(right_mapping);
                    return false;
                }

                vm_pages = size / page_size;
                vm_flags = original.flags;
                if ((original.flags & reservation_releasing_flag) != 0)
                    persistent_token = map_data->reservation_token;
                release_frames = !map_data->pages_shared && map_data->memory_object->physical().get() == nullptr;
                {
                    paging_lock_guard paging_context(paging_spin_);
                    paging_.unmap_deferred_reclaim(reinterpret_cast<void *>(addr), vm_pages, release_frames);
                }
                vma_list.remove(*vm);
                if (left_length != 0)
                {
                    vm_t left(original.start, addr, original.flags, original.method,
                              reinterpret_cast<u64>(left_mapping));
                    left.alloc_times = original.alloc_times;
                    left.mapping_id = original.mapping_id;
                    vma_list.insert(left);
                    left_mapping = nullptr;
                }
                if (end < original.end)
                {
                    vm_t right(end, original.end, original.flags, original.method,
                               reinterpret_cast<u64>(right_mapping));
                    right.alloc_times = original.alloc_times;
                    right.mapping_id = original.mapping_id;
                    vma_list.insert(right);
                    right_mapping = nullptr;
                }
                // Keep the original mapping metadata alive as a tombstone
                // until remote TLB entries are gone. The retained backing is
                // also needed by alias checks during that interval.
                vma_list.insert(
                    vm_t(addr, end, original.flags, page_fault_method::unmapping, reinterpret_cast<u64>(map_data)));
                deferred_unmap_count_.fetch_add(1, std::memory_order_release);
            }
            else
            {
                // MemoryObject mappings carry backing metadata and write-back
                // state; split their metadata above when a range is cut out.
                // Other non-common VMAs still have no safe partial-unmap rule.
                if (vm->method != page_fault_method::common)
                    return false;

                // Keep the page-table and VMA mutation atomic with respect to page
                // faults. Match page_fault_present()'s VMA -> page-table lock order.
                paging_lock_guard paging_context(paging_spin_);
                bool found = false;
                for (auto &item : vma_list)
                {
                    if (item.end <= addr || item.start >= end)
                        continue;
                    found = true;
                    removes_text |= item.mapping_id != 0;
                    if ((item.flags & flags::memory_object) != 0 || item.method != page_fault_method::common)
                        return false;
                }
                if (!found || (removes_text && !vma_.executable_.can_change()))
                    return false;

                paging_.unmap_deferred_reclaim(reinterpret_cast<void *>(addr), size / page_size);
                while (true)
                {
                    vm_t *overlap = nullptr;
                    for (auto &item : vma_list)
                    {
                        if (item.end > addr && item.start < end)
                        {
                            overlap = &item;
                            break;
                        }
                    }
                    if (overlap == nullptr)
                        break;
                    const vm_t original = *overlap;
                    vma_list.remove(*overlap);
                    if (original.start < addr)
                        vma_list.insert(original.fragment(original.start, addr));
                    if (end < original.end)
                        vma_list.insert(original.fragment(end, original.end));
                }
                vma_list.insert(vm_t(addr, end, flags::lock, page_fault_method::unmapping, 0));
                deferred_unmap_count_.fetch_add(1, std::memory_order_release);
                release_frames = true;
                vm_pages = size / page_size;
            }
        }
        else
        {
            vm_snapshot = *vm;
            vm_pages = (vm_snapshot.end - vm_snapshot.start) / page_size;
            vm_flags = vm_snapshot.flags;
            map_data = reinterpret_cast<map_t *>(vm_snapshot.user_data);
            if (map_data != nullptr && (vm_flags & reservation_releasing_flag) != 0)
                persistent_token = map_data->reservation_token;
            if ((vm_flags & flags::memory_object) != 0 && (vm_flags & flags::writeable) != 0 &&
                !write_back_memory_object(paging_, vm_snapshot, *map_data))
                return false;

            // A shared-page mapping only borrows the object's frames; the
            // object's page cache frees them when the last capability closes.
            release_frames = (vm_flags & flags::memory_object) == 0 ||
                             (!map_data->pages_shared && map_data->memory_object->physical().get() == nullptr);
            {
                paging_lock_guard paging_context(paging_spin_);
                paging_.unmap_deferred_reclaim(reinterpret_cast<void *>(vm_snapshot.start), vm_pages, release_frames);
            }
            // Keep the MemoryObject metadata on the unmapping tombstone until
            // remote TLB invalidation completes. Alias admission must continue
            // to see these backing frames during that window.
            vm->method = page_fault_method::unmapping;
            vm->mapping_id = 0;
            deferred_unmap_count_.fetch_add(1, std::memory_order_release);
        }
        if (removes_text)
            vma_.executable_.invalidate();
    }

    flush_tlb(addr, size / page_size);

    {
        uctx::RawWriteLockUninterruptibleContext vma_context(vma_.get_lock());
        paging_lock_guard paging_context(paging_spin_);
        paging_.reclaim_unmapped(reinterpret_cast<void *>(addr), vm_pages, release_frames);
        vm_t tombstone_lookup(addr, addr, 0);
        auto &vma_list = vma_.get_list();
        auto tombstone = vma_list.upper_find(tombstone_lookup);
        if (tombstone == vma_list.end() || tombstone->start != addr || tombstone->end != end ||
            tombstone->method != page_fault_method::unmapping)
            KLOG_PANIC("deferred VM unmap lost its VMA reservation");
        vma_list.remove(*tombstone);
        if (persistent_token != 0)
            vma_list.insert(vm_t(addr, end,
                                 flags::lock | reservation_flag | persistent_reservation_flag |
                                     reservation_closing_flag | reservation_releasing_flag |
                                     (vm_flags & reservation_inherit_flag),
                                 page_fault_method::none, persistent_token));
    }

    if ((vm_flags & flags::memory_object) != 0 && map_data != nullptr)
        release_physical_mapping(*map_data);
    if ((vm_flags & flags::memory_object) != 0)
        memory::Delete<>(memory::KernelAllocatorV, map_data);
    deferred_unmap_count_.fetch_sub(1, std::memory_order_release);
    invalidate_status_cache();
    return true;
}

bool info_t::decommit(u64 addr, u64 size)
{
    if (size == 0 || (addr & (memory::page_size - 1)) != 0 || (size & (memory::page_size - 1)) != 0 ||
        addr > std::numeric_limits<u64>::max() - size)
        return false;
    const u64 end = addr + size;

    vm_t original(0, 0, 0);
    {
        // Decommit is restricted to anonymous mappings. Reserve the range as
        // temporarily non-faultable while its old frames await remote TLB
        // acknowledgement; then restore the original VMA metadata.
        uctx::RawWriteLockUninterruptibleContext vma_context(vma_.get_lock());
        auto &vma_list = vma_.get_list();
        vm_t lookup(addr, addr, 0);
        auto item = vma_list.upper_find(lookup);
        if (item == vma_list.end() || item->start > addr || item->end < end ||
            item->method != page_fault_method::common || (item->flags & flags::memory_object) != 0)
            return false;

        original = *item;
        if (original.mapping_id && !vma_.executable_.invalidate())
            return false;
        {
            paging_lock_guard paging_context(paging_spin_);
            paging_.unmap_deferred_reclaim(reinterpret_cast<void *>(addr), size / memory::page_size);
        }
        vma_list.remove(*item);
        if (original.start < addr)
            vma_list.insert(original.fragment(original.start, addr));
        vma_list.insert(vm_t(addr, end, flags::lock, page_fault_method::unmapping, 0));
        if (end < original.end)
            vma_list.insert(original.fragment(end, original.end));
        deferred_unmap_count_.fetch_add(1, std::memory_order_release);
    }

    flush_tlb(addr, size / page_size);

    {
        uctx::RawWriteLockUninterruptibleContext vma_context(vma_.get_lock());
        paging_lock_guard paging_context(paging_spin_);
        paging_.reclaim_unmapped(reinterpret_cast<void *>(addr), size / memory::page_size, true);
        auto &vma_list = vma_.get_list();
        vm_t tombstone_lookup(addr, addr, 0);
        auto tombstone = vma_list.upper_find(tombstone_lookup);
        if (tombstone == vma_list.end() || tombstone->start != addr || tombstone->end != end ||
            tombstone->method != page_fault_method::unmapping)
            KLOG_PANIC("deferred VM decommit lost its VMA reservation");
        vma_list.remove(*tombstone);
        vma_list.insert(original.fragment(addr, end));
    }
    deferred_unmap_count_.fetch_sub(1, std::memory_order_release);
    invalidate_status_cache();
    return true;
}

bool info_t::commit(u64 addr, u64 size)
{
    if (size == 0 || (addr & (memory::page_size - 1)) != 0 || (size & (memory::page_size - 1)) != 0 ||
        addr > std::numeric_limits<u64>::max() - size)
        return false;
    const u64 end = addr + size;

    // There is no VMA mutation here.  The common anonymous fault handler is
    // already the commit mechanism: an absent page is allocated and zeroed on
    // first access.  Only accept a range wholly inside one such VMA so the
    // syscall cannot turn an arbitrary address into a valid mapping.
    uctx::RawReadLockUninterruptibleContext vma_context(vma_.get_lock());
    vm_t lookup(addr, addr, 0);
    auto item = vma_.get_list().upper_find(lookup);
    return item != vma_.get_list().end() && item->start <= addr && item->end >= end &&
           item->method == page_fault_method::common && (item->flags & flags::memory_object) == 0;
}

bool info_t::share_to(process_id from_id, process_id to_id, info_t *info, bool &retry)
{
    (void)from_id;
    (void)to_id;
    // Thread exit can be reclaiming its user stack while another CPU enters
    // fork. Wait outside process_list_lock for an in-flight unmap instead of
    // publishing a child with a half-cloned VMA/page table.
    {
        uctx::RawWriteLockUninterruptibleContext vma_guard(vma_.get_lock());
        if (deferred_unmap_count_.load(std::memory_order_acquire) != 0)
        {
            retry = true;
            return false;
        }
        if (!vma_.clone_locked(info, info->vma_, flags::cow, retry))
            return false;
        paging_lock_guard icu(paging_spin_);
        for (auto &item : info->vma_.get_list())
        {
            if (item.method == page_fault_method::none)
                continue;
            bool borrowed = false;
            if ((item.flags & flags::memory_object) != 0)
            {
                const auto *mapping = reinterpret_cast<const map_t *>(item.user_data);
                borrowed = mapping->pages_shared || mapping->memory_object->physical().get() != nullptr;
            }
            if (!paging_.clone_user_range_to(item.start, item.end, info->paging_, borrowed))
                return false;
            if (item.method == page_fault_method::heap_break)
            {
                info->heap_top_ = heap_top_;
                info->heap_vm_ = &item;
            }
        }
        arch::paging::page_table_t::reload();
    }
    invalidate_status_cache();
    info->invalidate_status_cache();
    return true;
}

void info_t::revoke_physical_mappings()
{
    for (;;)
    {
        map_t *mapping = nullptr;
        {
            uctx::RawWriteLockUninterruptibleContext vma_guard(vma_.get_lock());
            paging_lock_guard paging_guard(paging_spin_);
            auto &list = vma_.get_list();
            for (auto iter = list.begin(); iter != list.end(); ++iter)
            {
                if ((iter->flags & flags::memory_object) == 0)
                    continue;
                auto *candidate = reinterpret_cast<map_t *>(iter->user_data);
                if (candidate == nullptr || candidate->memory_object == nullptr ||
                    candidate->memory_object->physical().get() == nullptr)
                    continue;

                const u64 pages = (iter->end - iter->start) / page_size;
                paging_.unmap(reinterpret_cast<void *>(iter->start), pages, false);
                mapping = candidate;
                // Exit teardown cannot fail. No new observation may be
                // admitted once the address space is exiting.
                if (iter->mapping_id)
                    vma_.executable_.invalidate();
                list.remove(iter);
                break;
            }
        }
        if (mapping == nullptr)
            return;

        // The VMA is no longer discoverable before the shootdown starts, so
        // no new access can race the physical mapping release.
        flush_tlb();
        release_physical_mapping(*mapping);
        memory::Delete<>(memory::KernelAllocatorV, mapping);
        invalidate_status_cache();
    }
}

bool info_t::copy_at(u64 virt_addr)
{
    const u64 address = align_down(virt_addr, page_size);
    void *retired_frame = nullptr;
    {
        uctx::RawReadLockUninterruptibleContext vma_guard(vma_.get_lock());
        auto &list = vma_.get_list();
        auto vm = list.upper_find(vm_t(virt_addr, virt_addr, 0));
        if (vm == list.end() || vm->start > virt_addr || vm->end <= virt_addr || !(vm->flags & flags::writeable) ||
            vm->method == page_fault_method::unmapping)
            return false;
        paging_lock_guard paging_guard(paging_spin_);
        if (vm->flags & flags::memory_object)
        {
            auto *mapping = reinterpret_cast<map_t *>(vm->user_data);
            if (mapping != nullptr && mapping->pages_shared)
                return false;
            if (mapping != nullptr && mapping->memory_object != nullptr &&
                mapping->memory_object->physical().get() != nullptr)
            {
                const u64 relative = address - vm->start;
                if (relative >= mapping->file_length || mapping->file_offset > ~u64{0} - relative)
                    return false;
                const u64 cache_flags = (vm->flags & flags::write_combining) != 0
                                            ? arch::paging::flags::attribute_ext
                                            : (arch::paging::flags::write_through | arch::paging::flags::cache_disable);
                const u64 page_flags = to_paging_flags(vm->flags) | cache_flags;
                paging_.map_to(reinterpret_cast<void *>(address), 1,
                               mapping->memory_object->physical() + mapping->file_offset + relative, page_flags,
                               arch::paging::action_flags::override);
            }
            else if (!(vm->flags & flags::cow) ||
                     !paging_.resolve_cow(reinterpret_cast<void *>(address), to_paging_flags(vm->flags), retired_frame))
                return false;
        }
        else if (!(vm->flags & flags::cow) ||
                 !paging_.resolve_cow(reinterpret_cast<void *>(address), to_paging_flags(vm->flags), retired_frame))
            return false;
    }
    flush_tlb(address, 1);
    if (retired_frame)
        memory::free_pages(retired_frame);
    return true;
}

status_t info_t::status()
{
    uctx::RawReadLockUninterruptibleContext vma_guard(vma_.get_lock());
    paging_lock_guard paging_guard(paging_spin_);
    const auto generation = status_generation_.load(std::memory_order_acquire);
    uctx::RawSpinLockUninterruptibleContext cache_guard(status_cache_lock_);
    if (cached_status_generation_ == generation)
        return cached_status_;

    status_t result{};

    for (auto &item : vma_.get_list())
    {
        if (item.end <= item.start)
            continue;
        result.vma_count++;
        result.virtual_pages += (item.end - item.start) / memory::page_size;
        const u64 mapped = paging_.user_mappings(item.start, item.end).mapped_pages;
        if ((item.flags & flags::user_stack) != 0)
            result.user_stack_pages += mapped;
        if ((item.flags & flags::executeable) != 0)
            result.text_pages += mapped;
        result.mapped_pages += mapped;
        if ((item.flags & flags::memory_object) != 0)
        {
            auto *mapping = reinterpret_cast<map_t *>(item.user_data);
            if (mapping != nullptr && mapping->shared)
            {
                result.shared_pages += mapped;
            }
            else
            {
                result.anonymous_pages += mapped;
            }
        }
        else
        {
            result.anonymous_pages += mapped;
        }
    }

    result.rss_pages = result.mapped_pages;
    result.private_pages = result.rss_pages > result.shared_pages ? result.rss_pages - result.shared_pages : 0;
    result.committed_pages = result.rss_pages;
    result.page_faults = page_faults_.load(std::memory_order_relaxed);
    const u64 previous_peak = peak_rss_pages_.load(std::memory_order_relaxed);
    if (result.rss_pages > previous_peak)
        peak_rss_pages_.store(result.rss_pages, std::memory_order_relaxed);
    result.peak_rss_pages = result.rss_pages > previous_peak ? result.rss_pages : previous_peak;
    cached_status_ = result;
    cached_status_generation_ = generation;
    return result;
}

} // namespace memory::vm
