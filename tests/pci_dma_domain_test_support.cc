#include "freelibcxx/extern.hpp"
#include "kernel/arch/idt.hpp"
#include "kernel/kobject.hpp"
#include "kernel/log.hpp"
#include "kernel/mm/data_plane.hpp"
#include "kernel/mm/dma_metrics.hpp"
#include "kernel/mm/new.hpp"
#include <atomic>
#include <cstdlib>
#include <limits>
#include <utility>

namespace pci_dma_test_support
{
namespace
{
std::atomic_size_t fail_at{std::numeric_limits<size_t>::max()};
std::atomic_size_t attempts{0};
std::atomic_size_t failures{0};
} // namespace

void fail_allocation_at(size_t attempt)
{
    attempts.store(0, std::memory_order_relaxed);
    failures.store(0, std::memory_order_relaxed);
    fail_at.store(attempt, std::memory_order_release);
}

void reset_allocation_failures() { fail_at.store(std::numeric_limits<size_t>::max(), std::memory_order_release); }

size_t allocation_attempts() { return attempts.load(std::memory_order_relaxed); }

size_t allocation_failures() { return failures.load(std::memory_order_relaxed); }

bool should_fail_allocation()
{
    if (fail_at.load(std::memory_order_acquire) == std::numeric_limits<size_t>::max())
        return false;
    const auto current = attempts.fetch_add(1, std::memory_order_relaxed);
    if (current != fail_at.load(std::memory_order_relaxed))
        return false;
    failures.fetch_add(1, std::memory_order_relaxed);
    return true;
}
} // namespace pci_dma_test_support

namespace memory
{
dma_mapping_metrics test_metrics_for_dma_domain;
KernelAllocator allocator;
KernelAllocator *KernelAllocatorV = &allocator;

void *KernelAllocator::allocate(u64 size, u64 alignment) noexcept
{
    if (pci_dma_test_support::should_fail_allocation())
        return nullptr;
    if (alignment < sizeof(void *))
        alignment = sizeof(void *);
    void *allocation = nullptr;
    if (::posix_memalign(&allocation, static_cast<size_t>(alignment), static_cast<size_t>(size)) != 0)
        return nullptr;
    return allocation;
}

void KernelAllocator::deallocate(void *allocation) noexcept { ::free(allocation); }
void *try_vmalloc(u64 size, u64 alignment) noexcept { return allocator.allocate(size, alignment); }
void vfree(void *allocation) noexcept { allocator.deallocate(allocation); }
void record_dma_mapping(u64) { test_metrics_for_dma_domain.record_mapping(true); }
void release_dma_mapping(u64)
{
    if (!test_metrics_for_dma_domain.release_mapping(true))
        std::abort();
}
} // namespace memory

namespace pci_dma_test_support
{
std::pair<u64, u64> dma_metric_snapshot()
{
    return {memory::test_metrics_for_dma_domain.mapped_pages(),
            memory::test_metrics_for_dma_domain.unique_pinned_pages()};
}
} // namespace pci_dma_test_support

namespace log
{
namespace early
{
bool runtime_started() { return true; }
void emit_formatted(level, module, const char *, u32, bool, const char *, u64, const format_arg *, u64)
{
    std::abort();
}
NoReturn void halt() { std::abort(); }
} // namespace early

bool enabled(level, module) { return false; }

namespace detail
{
void emit_message(level, module, const char *, u32, bool, const char *, u64) {}
void emit_panic_message(module, const char *, u32, bool, const char *, u64, const regs_t *) {}
} // namespace detail

[[noreturn]] void keep_panic(const regs_t *) { std::abort(); }
} // namespace log

namespace arch::idt
{
bool save_and_disable() { return false; }
void enable() {}
void disable() {}
} // namespace arch::idt

void get_task_id(u64 &pid, u64 &tid)
{
    pid = 0;
    tid = 0;
}

void kobject::notify_readiness() {}

kobject::kobject(type_e type)
    : ty(type)
    , object_id_(kobject_detail::next_object_id.fetch_add(1, std::memory_order_relaxed))
    , readiness_watchers_(nullptr)
{
}

namespace naos::data_plane
{
memory_object::memory_object(u64 size, u32 flags)
    : kobject(type_of())
    , bytes_(nullptr)
    , flags_(flags)
    , pages_(nullptr)
    , pages_size_(size)
    , pages_owned_(false)
    , page_states_(nullptr)
{
}

memory_object::~memory_object() = default;

na_status_t memory_object::dma_page_frame(u64 object_offset, dma_direction direction, phy_addr_t &frame) const
{
    constexpr u64 test_page_size = 4096;
    frame = nullptr;
    if ((object_offset & (test_page_size - 1)) != 0 || object_offset > pages_size_ ||
        test_page_size > pages_size_ - object_offset)
        return NA_STATUS_INVALID_ARGUMENT;
    if ((flags_ & NA_MEMORY_FLAG_READ_ONLY) != 0 && direction != dma_direction::device_reads)
        return NA_STATUS_ACCESS_DENIED;
    frame = phy_addr_t::from(0x9000'0000ull + object_offset);
    return NA_STATUS_OK;
}
} // namespace naos::data_plane
