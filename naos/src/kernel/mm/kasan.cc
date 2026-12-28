#include "kernel/mm/kasan.hpp"
#include "kernel/arch/cpu.hpp"
#include "kernel/arch/cpu_info.hpp"
#include "kernel/arch/klib.hpp"
#include "kernel/arch/mm.hpp"
#include "kernel/arch/paging.hpp"
#include "kernel/log.hpp"
#include "kernel/mm/memblock.hpp"
#include "kernel/mm/memory.hpp"
#include "kernel/mm/vm.hpp"
#include "kernel/mm/vmemmap.hpp"
#include "kernel/task.hpp"
#include <atomic>
#include <cstddef>

#if defined(NAOS_KASAN_SHADOW) && defined(__GNUC__) && !defined(__clang__)
#define NAOS_KASAN_GCC_FAKE_STACK 1
#else
#define NAOS_KASAN_GCC_FAKE_STACK 0
#endif

#if NAOS_KASAN_GCC_FAKE_STACK
extern "C" int __asan_option_detect_stack_use_after_return;
#endif

extern "C" void *naos_kasan_raw_memset(void *destination, int value, u64 size) noexcept;

KLOG_MODULE(mm);

namespace memory::kasan
{
namespace
{
constexpr u8 partial_poison_max = 7;
constexpr u8 compiler_stack_mid_redzone = 0xF2;
constexpr u64 compiler_dynamic_alloca_redzone_size = 32;
static_assert((compiler_dynamic_alloca_redzone_size & (compiler_dynamic_alloca_redzone_size - 1)) == 0);
constexpr u64 shadow_byte_count_per_page = memory::page_size / (1UL << shadow_scale);
constexpr u64 vmalloc_shadow_granularity = memory::page_size << shadow_scale;
constexpr u64 stack_ranges_per_cpu = 4;
constexpr u64 max_vmemmap_tracked_ranges = 256;
constexpr u64 max_tracked_ranges = memory::max_memory_range_support +
                                   arch::cpu::max_cpu_support * stack_ranges_per_cpu + max_vmemmap_tracked_ranges + 1;
static_assert(static_cast<u8>(poison_reason::freed) != compiler_stack_mid_redzone);
#if defined(NAOS_KASAN_SHADOW)
constexpr u64 max_global_registration_modules = 2048;
constexpr u64 max_global_descriptors = 65536;
#endif
#if NAOS_KASAN_GCC_FAKE_STACK
constexpr u32 fake_stack_class_count = 11;
constexpr u32 fake_stack_slot_counts[fake_stack_class_count] = {1024, 512, 256, 128, 64, 64, 32, 16, 8, 4, 2};
constexpr bool fake_stack_slot_counts_are_powers_of_two()
{
    for (const u32 count : fake_stack_slot_counts)
        if (count == 0 || (count & (count - 1)) != 0)
            return false;
    return true;
}
static_assert(fake_stack_slot_counts_are_powers_of_two());
constexpr u32 fake_stack_slot_offset(u32 class_index)
{
    u32 offset = 0;
    for (u32 index = 0; index < class_index; ++index)
        offset += fake_stack_slot_counts[index];
    return offset;
}
constexpr u32 fake_stack_total_slots = fake_stack_slot_offset(fake_stack_class_count);
struct fake_stack_slot
{
    u8 compiler_in_use = 0;
    std::atomic<u64> owner_stack_top{0};
};
static_assert(offsetof(fake_stack_slot, compiler_in_use) == 0);
static_assert(offsetof(fake_stack_slot, owner_stack_top) == 8);
static_assert(std::atomic<u64>::is_always_lock_free);
void *fake_stack_segments[arch::cpu::max_cpu_support][fake_stack_class_count]{};
fake_stack_slot fake_stack_slots[arch::cpu::max_cpu_support][fake_stack_total_slots]{};
std::atomic<u32> fake_stack_cursors[arch::cpu::max_cpu_support][fake_stack_class_count]{};
bool fake_stack_cpu_ready[arch::cpu::max_cpu_support]{};
u32 fake_stack_cpu_count = 0;
u32 fake_stack_cpu_order[fake_stack_class_count][arch::cpu::max_cpu_support]{};
#endif
#if defined(NAOS_KASAN_SHADOW)
std::atomic<u64> thread_switch_stack_tops[arch::cpu::max_cpu_support]{};
#endif

struct address_range
{
    u64 begin;
    u64 end;
};

#if defined(NAOS_KASAN_SHADOW)
struct global_descriptor
{
    u64 begin;
    u64 size;
    u64 size_with_redzone;
    const char *name;
    const char *module_name;
    u64 has_dynamic_init;
    const void *gcc_location;
    u64 odr_indicator;
};
static_assert(sizeof(global_descriptor) == 64);
static_assert(offsetof(global_descriptor, begin) == 0);
static_assert(offsetof(global_descriptor, size) == 8);
static_assert(offsetof(global_descriptor, size_with_redzone) == 16);
static_assert(offsetof(global_descriptor, name) == 24);
static_assert(offsetof(global_descriptor, module_name) == 32);
static_assert(offsetof(global_descriptor, has_dynamic_init) == 40);
static_assert(offsetof(global_descriptor, gcc_location) == 48);
static_assert(offsetof(global_descriptor, odr_indicator) == 56);

struct global_registration
{
    const global_descriptor *globals;
    u64 count;
};
static_assert(sizeof(global_registration) == 16);
#endif

struct global_report_info
{
    const char *name = nullptr;
    const char *module_name = nullptr;
    u64 begin = 0;
    u64 size = 0;
    u64 size_with_redzone = 0;
};

// Access callbacks stay inert until the last phase. Compiler-generated stack
// redzone prologues are different: they write shadow directly and rely on the
// separately mapped bootstrap stack shadow from the temporary page tables.
enum class runtime_phase : u8
{
    bootstrap,
    initializing,
    shadow_mapped,
    active,
};
static_assert(static_cast<u8>(runtime_phase::bootstrap) == 0, "BSS initialization must select KASAN bootstrap phase");

#if defined(NAOS_KASAN_SHADOW)
global_registration global_registrations[max_global_registration_modules]{};
u64 global_registration_count = 0;
u64 queued_global_descriptor_count = 0;
u64 registered_global_count = 0;
u64 global_redzone_bytes = 0;
bool global_registration_overflow = false;
bool global_registration_sealed = false;
std::atomic<u32> global_dynamic_init_depth{0};
std::atomic<bool> global_dynamic_init_error{false};
static_assert(std::atomic<u32>::is_always_lock_free);
#endif

NAOS_KASAN_NOSAN void store_shadow_byte(u8 *address, u8 value);

runtime_phase current_runtime_phase{runtime_phase::bootstrap};
address_range tracked_ranges[max_tracked_ranges]{};
address_range shadow_ranges[max_tracked_ranges]{};
u64 tracked_range_count = 0;
u64 pending_tracked_range_count = 0;
u64 shadow_range_count = 0;
u64 shadow_bytes_mapped = 0;
u64 shadow_budget_bytes = 0;
std::atomic<u64> vmalloc_tracked_end{memory::kernel_mmap_bottom_address};

bool contains_range_in(const address_range *ranges, u64 range_count, u64 begin, u64 end)
{
    u64 left = 0;
    u64 right = range_count;
    while (left < right)
    {
        const u64 middle = left + (right - left) / 2;
        if (ranges[middle].end <= begin)
            left = middle + 1;
        else
            right = middle;
    }
    return left < range_count && begin >= ranges[left].begin && end <= ranges[left].end;
}

bool contains_prepared_range(u64 begin, u64 end)
{
    u64 range_count = __atomic_load_n(&tracked_range_count, __ATOMIC_ACQUIRE);
    if (range_count == 0)
        range_count = pending_tracked_range_count;
    if (contains_range_in(tracked_ranges, range_count, begin, end))
        return true;

    const u64 vmalloc_end = vmalloc_tracked_end.load(std::memory_order_acquire);
    return begin >= memory::kernel_mmap_bottom_address && begin < end && end <= vmalloc_end;
}

bool shadow_backing_contains(u64 begin, u64 size)
{
    if (size == 0 || size > ~u64{0} - begin)
        return size == 0;
    const u64 end = begin + size;

    // initialize_shadow keeps these ranges sorted and coalesced. This check
    // runs from compiler stack-shadow callbacks, so keep it logarithmic.
    u64 left = 0;
    u64 right = shadow_range_count;
    while (left < right)
    {
        const u64 middle = left + (right - left) / 2;
        if (shadow_ranges[middle].end <= begin)
            left = middle + 1;
        else
            right = middle;
    }
    return left < shadow_range_count && begin >= shadow_ranges[left].begin && end <= shadow_ranges[left].end;
}

bool shadow_backing_overlaps(u64 begin, u64 end)
{
    u64 left = 0;
    u64 right = shadow_range_count;
    while (left < right)
    {
        const u64 middle = left + (right - left) / 2;
        if (shadow_ranges[middle].end <= begin)
            left = middle + 1;
        else
            right = middle;
    }
    return left < shadow_range_count && begin < shadow_ranges[left].end && end > shadow_ranges[left].begin;
}

NoReturn NAOS_KASAN_NOSAN void invalid_compiler_shadow_range()
{
    static constexpr char message[] = "KASAN compiler supplied an invalid shadow range";
    log::detail::kasan_panic(message, sizeof(message) - 1);
}

NAOS_KASAN_NOSAN void set_compiler_shadow_bytes(u64 begin, u64 size, u8 value)
{
    if (size == 0 || !is_shadow_mapped())
        return;
    if (!shadow_backing_contains(begin, size))
        invalid_compiler_shadow_range();

    auto *shadow = reinterpret_cast<u8 *>(begin);
    for (u64 offset = 0; offset < size; ++offset)
        store_shadow_byte(shadow + offset, value);
}

constexpr u64 shadow_address(u64 address) { return (address >> shadow_scale) + shadow_offset; }

bool contains_range(u64 begin, u64 end)
{
    const u64 range_count = __atomic_load_n(&tracked_range_count, __ATOMIC_ACQUIRE);
    if (range_count != 0)
    {
        const auto &first = tracked_ranges[0];
        if (begin >= first.begin && end <= first.end)
            return true;
    }

    u64 left = 0;
    u64 right = range_count;
    while (left < right)
    {
        const u64 middle = left + (right - left) / 2;
        if (tracked_ranges[middle].end <= begin)
            left = middle + 1;
        else
            right = middle;
    }
    if (left < range_count && begin >= tracked_ranges[left].begin && end <= tracked_ranges[left].end)
        return true;

    const u64 vmalloc_end = vmalloc_tracked_end.load(std::memory_order_acquire);
    return begin >= memory::kernel_mmap_bottom_address && end <= vmalloc_end && begin < end;
}

bool overlaps_range(u64 begin, u64 end)
{
    const u64 range_count = __atomic_load_n(&tracked_range_count, __ATOMIC_ACQUIRE);
    u64 left = 0;
    u64 right = range_count;
    while (left < right)
    {
        const u64 middle = left + (right - left) / 2;
        if (tracked_ranges[middle].end <= begin)
            left = middle + 1;
        else
            right = middle;
    }
    if (left < range_count && begin < tracked_ranges[left].end && end > tracked_ranges[left].begin)
        return true;

    const u64 vmalloc_end = vmalloc_tracked_end.load(std::memory_order_acquire);
    return begin < vmalloc_end && end > memory::kernel_mmap_bottom_address;
}

bool overlaps_shadow_address_range(u64 begin, u64 end) { return begin < shadow_top && end > shadow_bottom; }

bool checked_range(u64 address, u64 size, u64 &last)
{
    if (size == 0)
    {
        last = address;
        return true;
    }
    if (size > ~u64{0} - address)
        return false;
    const u64 end = address + size;
    last = end - 1;
    return contains_prepared_range(address, end);
}

u8 *shadow_pointer(u64 address) { return reinterpret_cast<u8 *>(shadow_address(address)); }

#if defined(NAOS_KASAN_SHADOW)
NAOS_KASAN_NOSAN NAOS_ALWAYS_INLINE u32 active_kasan_cpu_id()
{
    u64 cpu_id;
    // KASAN activates after BSP GS setup; AP entry installs a safe GS base
    // before entering instrumented C++. The active fast path can read it
    // directly instead of calling current_kasan_id(), which also checks the
    // pre-init state on every stack access.
    __asm__ __volatile__("movq %%gs:0, %0" : "=r"(cpu_id) : : "memory");
    return cpu_id < arch::cpu::max_cpu_support ? static_cast<u32>(cpu_id) : arch::cpu::max_cpu_support;
}

NAOS_KASAN_NOSAN u64 current_stack_top_for_rsp(u64 stack_pointer, const task::thread_t *thread)
{
    const u32 cpu_id = arch::cpu::current_kasan_id();
    if (cpu_id < arch::cpu::max_cpu_support)
    {
        byte *const stack_bottoms[4] = {
            arch::cpu::get_kernel_stack_bottom(static_cast<arch::cpu::cpuid_t>(cpu_id)),
            arch::cpu::get_exception_stack_bottom(static_cast<arch::cpu::cpuid_t>(cpu_id)),
            arch::cpu::get_interrupt_stack_bottom(static_cast<arch::cpu::cpuid_t>(cpu_id)),
            arch::cpu::get_exception_nmi_stack_bottom(static_cast<arch::cpu::cpuid_t>(cpu_id)),
        };
        const u64 stack_sizes[4] = {memory::kernel_stack_size, memory::exception_stack_size,
                                    memory::interrupt_stack_size, memory::exception_nmi_stack_size};
        for (u32 index = 0; index < 4; ++index)
        {
            const u64 bottom = reinterpret_cast<u64>(stack_bottoms[index]);
            if (bottom > ~u64{0} - stack_sizes[index])
                continue;
            const u64 top = bottom + stack_sizes[index];
            if (stack_pointer >= bottom && stack_pointer < top)
                return top;
        }
    }

    if (thread != nullptr && thread->kernel_stack_top != nullptr)
    {
        const u64 top = reinterpret_cast<u64>(thread->kernel_stack_top);
        if (top >= memory::kernel_stack_size && stack_pointer >= top - memory::kernel_stack_size && stack_pointer < top)
            return top;
    }

    if (cpu_id < arch::cpu::max_cpu_support)
    {
        const u64 top = thread_switch_stack_tops[cpu_id].load(std::memory_order_relaxed);
        if (top >= memory::kernel_stack_size && stack_pointer >= top - memory::kernel_stack_size && stack_pointer < top)
            return top;
    }
    return 0;
}
#endif

#if NAOS_KASAN_GCC_FAKE_STACK
NAOS_KASAN_NOSAN
NAOS_ALWAYS_INLINE u64 fast_fake_stack_owner(u64 stack_pointer, const task::thread_t *thread)
{
    constexpr u64 stack_stride = memory::kernel_stack_size + memory::exception_stack_size +
                                 memory::interrupt_stack_size + memory::exception_nmi_stack_size +
                                 memory::page_size * 4;
    const u64 stack_region_begin = memory::kernel_cpu_stack_bottom_address;
    const u64 stack_region_end = stack_region_begin + stack_stride * arch::cpu::max_cpu_support;
    if (stack_pointer >= stack_region_begin && stack_pointer < stack_region_end)
        return 0;

    if (thread == nullptr || thread->kernel_stack_top == nullptr)
        return 0;
    const u64 top = reinterpret_cast<u64>(thread->kernel_stack_top);
    if (top < memory::kernel_stack_size || stack_pointer < top - memory::kernel_stack_size || stack_pointer >= top)
        return 0;
    return top;
}

NAOS_KASAN_NOSAN NAOS_ALWAYS_INLINE void *fake_stack_claim_slot(u32 class_index, u64 requested_size,
                                                                u64 owner_stack_top, u32 cpu_id, u32 slot_index)
{
    constexpr u64 first_class_size = 64;
    const u64 frame_size = first_class_size << class_index;
    auto *segment = static_cast<byte *>(fake_stack_segments[cpu_id][class_index]);
    auto &slot = fake_stack_slots[cpu_id][fake_stack_slot_offset(class_index) + slot_index];
    auto *frame = segment + frame_size * slot_index;
    if (!unpoison(frame, requested_size))
        invalid_compiler_shadow_range();
    const u64 tail_size = frame_size - requested_size;
    if (tail_size != 0 && !poison(frame + requested_size, tail_size, poison_reason::stack_right_redzone))
        invalid_compiler_shadow_range();
    slot.owner_stack_top.store(owner_stack_top, std::memory_order_release);
#if defined(__GNUC__) && !defined(__clang__)
    // GCC's instrumented epilogue loads this pointer and clears the slot's
    // in-use byte directly. This word is reserved by its fake-stack ABI.
    *reinterpret_cast<u8 **>(frame + frame_size - sizeof(void *)) = &slot.compiler_in_use;
#endif
    return frame;
}

NAOS_KASAN_NOSAN __attribute__((noinline, cold)) void *
fake_stack_allocate_slow(u32 class_index, u64 requested_size, u32 cpu_id, u64 owner_stack_top, u64 stack_pointer,
                         const task::thread_t *thread, u32 first_slot, bool first_checked)
{
    constexpr u64 first_class_size = 64;
    if (class_index >= fake_stack_class_count)
    {
        static constexpr char message[] = "KASAN compiler requested an invalid fake-stack class";
        log::detail::kasan_panic(message, sizeof(message) - 1);
    }
    const u64 frame_size = first_class_size << class_index;
    if (requested_size == 0 || requested_size > frame_size || (requested_size & partial_poison_max) != 0 ||
        cpu_id >= fake_stack_cpu_count || !fake_stack_cpu_ready[cpu_id])
    {
        static constexpr char message[] = "KASAN fake-stack pool is unavailable for this CPU/frame";
        log::detail::kasan_panic(message, sizeof(message) - 1);
    }
    if (owner_stack_top == 0)
        owner_stack_top = current_stack_top_for_rsp(stack_pointer, thread);
    if (owner_stack_top == 0)
    {
        static constexpr char message[] = "KASAN could not identify the owner stack for a fake frame";
        log::detail::kasan_panic(message, sizeof(message) - 1);
    }

    const u32 busy_offset = fake_stack_slot_offset(class_index);
    const u32 slot_count = fake_stack_slot_counts[class_index];
    const u32 slot_mask = slot_count - 1;
    u32 pool_cpu = cpu_id;
    for (u32 pool_scan = 0; pool_scan < fake_stack_cpu_count; ++pool_scan)
    {
        const u32 start =
            pool_scan == 0 && first_checked
                ? first_slot
                : fake_stack_cursors[pool_cpu][class_index].fetch_add(1, std::memory_order_relaxed) & slot_mask;
        for (u32 scan = 0; scan < slot_count; ++scan)
        {
            const u32 slot_index = (start + scan + (pool_scan == 0 && first_checked ? 1 : 0)) & slot_mask;
            auto &slot = fake_stack_slots[pool_cpu][busy_offset + slot_index];
            u8 expected = 0;
            if (!__atomic_compare_exchange_n(&slot.compiler_in_use, &expected, 1, false, __ATOMIC_ACQ_REL,
                                             __ATOMIC_RELAXED))
                continue;
            return fake_stack_claim_slot(class_index, requested_size, owner_stack_top, pool_cpu, slot_index);
        }

        if (++pool_cpu == fake_stack_cpu_count)
            pool_cpu = 0;
    }

    // GCC treats a null fake-stack allocation as a request to use the real
    // stack. Prefer missing UAR coverage for this frame over crashing a valid
    // workload when all per-CPU pools are occupied by suspended threads.
    return nullptr;
}

NAOS_KASAN_NOSAN NAOS_ALWAYS_INLINE void *fake_stack_allocate(u32 class_index, u64 requested_size)
{
    u64 stack_pointer;
    __asm__ __volatile__("mov %%rsp, %0" : "=r"(stack_pointer));
    const u32 cpu_id = active_kasan_cpu_id();
    auto *const thread = task::current();
    const u64 owner_stack_top = fast_fake_stack_owner(stack_pointer, thread);

    if (class_index < fake_stack_class_count && cpu_id < fake_stack_cpu_count && fake_stack_cpu_ready[cpu_id])
    {
        const u64 frame_size = 64UL << class_index;
        if (requested_size != 0 && requested_size <= frame_size && (requested_size & partial_poison_max) == 0 &&
            owner_stack_top != 0)
        {
            const u32 slot_count = fake_stack_slot_counts[class_index];
            const u32 slot_mask = slot_count - 1;
            const u32 slot_index =
                fake_stack_cursors[cpu_id][class_index].fetch_add(1, std::memory_order_relaxed) & slot_mask;
            auto &slot = fake_stack_slots[cpu_id][fake_stack_slot_offset(class_index) + slot_index];
            u8 expected = 0;
            if (__atomic_compare_exchange_n(&slot.compiler_in_use, &expected, 1, false, __ATOMIC_ACQ_REL,
                                            __ATOMIC_RELAXED))
                return fake_stack_claim_slot(class_index, requested_size, owner_stack_top, cpu_id, slot_index);
            return fake_stack_allocate_slow(class_index, requested_size, cpu_id, owner_stack_top, stack_pointer, thread,
                                            slot_index, true);
        }
    }

    return fake_stack_allocate_slow(class_index, requested_size, cpu_id, owner_stack_top, stack_pointer, thread, 0,
                                    false);
}

NAOS_KASAN_NOSAN void fake_stack_release(u32 class_index, void *frame_address, u64 requested_size)
{
    constexpr u64 first_class_size = 64;
    if (class_index >= fake_stack_class_count)
        KLOG_PANIC("KASAN compiler requested an invalid fake-stack class {}", class_index);
    const u32 frame_shift = 6 + class_index;
    const u64 frame_size = first_class_size << class_index;
    const u64 frame = reinterpret_cast<u64>(frame_address);
    if (frame_address == nullptr || requested_size > frame_size || requested_size > ~u64{0} - frame)
        KLOG_PANIC("KASAN compiler supplied an invalid fake-stack extent frame={} size={} class={}", log::hex(frame),
                   requested_size, class_index);

    const u64 segment_size = frame_size * fake_stack_slot_counts[class_index];
    u32 left = 0;
    u32 right = fake_stack_cpu_count;
    while (left < right)
    {
        const u32 middle = left + (right - left) / 2;
        const u32 cpu_id = fake_stack_cpu_order[class_index][middle];
        const u64 segment_begin = reinterpret_cast<u64>(fake_stack_segments[cpu_id][class_index]);
        if (segment_begin <= frame)
            left = middle + 1;
        else
            right = middle;
    }
    if (left == 0)
        KLOG_PANIC("KASAN compiler supplied a frame outside all fake-stack pools {}", log::hex(frame));

    const u32 cpu_id = fake_stack_cpu_order[class_index][left - 1];
    auto *segment = static_cast<byte *>(fake_stack_segments[cpu_id][class_index]);
    const u64 segment_begin = reinterpret_cast<u64>(segment);
    if (frame >= segment_begin + segment_size)
        KLOG_PANIC("KASAN compiler supplied a frame outside all fake-stack pools {}", log::hex(frame));

    const u64 offset = frame - segment_begin;
    if ((offset & (frame_size - 1)) != 0)
        KLOG_PANIC("KASAN compiler supplied an unaligned fake-stack frame {}", log::hex(frame));
    const u32 slot = static_cast<u32>(offset >> frame_shift);
    const u32 busy_index = fake_stack_slot_offset(class_index) + slot;
    auto &slot_metadata = fake_stack_slots[cpu_id][busy_index];
    if (slot >= fake_stack_slot_counts[class_index] ||
        slot_metadata.owner_stack_top.load(std::memory_order_acquire) == 0 ||
        __atomic_load_n(&slot_metadata.compiler_in_use, __ATOMIC_ACQUIRE) == 0)
        KLOG_PANIC("KASAN fake-stack frame metadata is invalid frame={} class={} slot={}", log::hex(frame), class_index,
                   slot);

    if (!poison(frame_address, requested_size, poison_reason::stack_after_return))
        invalid_compiler_shadow_range();
    slot_metadata.owner_stack_top.store(0, std::memory_order_release);
    __atomic_store_n(&slot_metadata.compiler_in_use, 0, __ATOMIC_RELEASE);
}

NAOS_KASAN_NOSAN void fake_stack_release_thread(void *stack_top)
{
    if (stack_top == nullptr)
        KLOG_PANIC("KASAN fake-stack cleanup received a null kernel stack");

    const u64 owner = reinterpret_cast<u64>(stack_top);
    constexpr u64 first_class_size = 64;
    for (u32 cpu_id = 0; cpu_id < fake_stack_cpu_count; ++cpu_id)
    {
        for (u32 class_index = 0; class_index < fake_stack_class_count; ++class_index)
        {
            auto *segment = static_cast<byte *>(fake_stack_segments[cpu_id][class_index]);
            const u64 frame_size = first_class_size << class_index;
            const u32 busy_offset = fake_stack_slot_offset(class_index);
            for (u32 slot_index = 0; slot_index < fake_stack_slot_counts[class_index]; ++slot_index)
            {
                auto &slot = fake_stack_slots[cpu_id][busy_offset + slot_index];
                if (__atomic_load_n(&slot.compiler_in_use, __ATOMIC_ACQUIRE) == 0 ||
                    slot.owner_stack_top.load(std::memory_order_acquire) != owner)
                    continue;
                if (!poison(segment + frame_size * slot_index, frame_size, poison_reason::stack_after_return))
                    invalid_compiler_shadow_range();
                slot.owner_stack_top.store(0, std::memory_order_release);
                __atomic_store_n(&slot.compiler_in_use, 0, __ATOMIC_RELEASE);
            }
        }
    }
}
#endif

#if defined(NAOS_KASAN_SHADOW)
NAOS_KASAN_NOSAN __attribute__((noinline)) void queue_global_registration(const global_descriptor *globals, u64 count)
{
    if (count == 0)
        return;
    if (globals == nullptr)
    {
        global_registration_overflow = true;
        return;
    }
    const auto phase = __atomic_load_n(&current_runtime_phase, __ATOMIC_ACQUIRE);
    if (phase != runtime_phase::bootstrap && phase != runtime_phase::shadow_mapped)
    {
        static constexpr char message[] = "KASAN global registration is only supported before global finalization";
        log::detail::kasan_panic(message, sizeof(message) - 1);
    }
    if (global_registration_count >= max_global_registration_modules)
    {
        global_registration_overflow = true;
        return;
    }
    if (count > max_global_descriptors - queued_global_descriptor_count)
    {
        global_registration_overflow = true;
        return;
    }
    global_registrations[global_registration_count++] = {globals, count};
    queued_global_descriptor_count += count;
}

bool validate_global(const global_descriptor &global, u64 &end, u64 range_count)
{
    if (global.size > global.size_with_redzone || (global.begin & partial_poison_max) != 0 ||
        (global.size_with_redzone & partial_poison_max) != 0 || global.size_with_redzone > ~u64{0} - global.begin)
        return false;
    end = global.begin + global.size_with_redzone;
    return global.size_with_redzone == 0 || contains_range_in(tracked_ranges, range_count, global.begin, end);
}

void poison_registered_globals(u64 range_count)
{
    if (global_registration_overflow)
        KLOG_PANIC("KASAN global registration capacity or ABI validation failed");

    registered_global_count = 0;
    global_redzone_bytes = 0;
    for (u64 module_index = 0; module_index < global_registration_count; ++module_index)
    {
        const auto &registration = global_registrations[module_index];
        for (u64 global_index = 0; global_index < registration.count; ++global_index)
        {
            const auto &global = registration.globals[global_index];
            u64 end = 0;
            if (!validate_global(global, end, range_count))
                KLOG_PANIC("KASAN global range is invalid module={} name={} address={} size={} extent={}",
                           registration.globals[0].module_name == nullptr ? "unknown"
                                                                          : registration.globals[0].module_name,
                           global.name == nullptr ? "unknown" : global.name, log::hex(global.begin), global.size,
                           global.size_with_redzone);
            if (global.size_with_redzone == 0)
                continue;

            auto *shadow = shadow_pointer(global.begin);
            const u64 full_payload_granules = global.size >> shadow_scale;
            const u8 partial_payload_bytes = static_cast<u8>(global.size & partial_poison_max);
            for (u64 granule = 0; granule < full_payload_granules; ++granule)
                store_shadow_byte(shadow + granule, 0);
            if (partial_payload_bytes != 0)
                store_shadow_byte(shadow + full_payload_granules, partial_payload_bytes);

            const u64 first_redzone_granule = full_payload_granules + (partial_payload_bytes != 0 ? 1 : 0);
            const u64 total_granules = global.size_with_redzone >> shadow_scale;
            for (u64 granule = first_redzone_granule; granule < total_granules; ++granule)
                store_shadow_byte(shadow + granule, static_cast<u8>(poison_reason::redzone));

            ++registered_global_count;
            global_redzone_bytes += global.size_with_redzone - global.size;
        }
    }
    if (global_registration_count != 0 && registered_global_count == 0)
        KLOG_PANIC("KASAN compiler registered no global descriptors");
}

global_report_info lookup_global(u64 address)
{
    for (u64 module_index = 0; module_index < global_registration_count; ++module_index)
    {
        const auto &registration = global_registrations[module_index];
        for (u64 global_index = 0; global_index < registration.count; ++global_index)
        {
            const auto &global = registration.globals[global_index];
            if (address >= global.begin + global.size && address < global.begin + global.size_with_redzone)
                return {global.name, global.module_name, global.begin, global.size, global.size_with_redzone};
        }
    }
    return {};
}
#endif

static_assert(__atomic_always_lock_free(sizeof(u8), nullptr), "KASAN shadow byte atomics must be lock-free");

// Outline callbacks and allocator hooks may observe the same shadow byte on
// different CPUs. Atomic byte accesses avoid a C++ data race without adding a
// lock or promising synchronization beyond the object's existing lifecycle.
NAOS_KASAN_NOSAN NAOS_ALWAYS_INLINE u8 load_shadow_byte(const u8 *address)
{
    return __atomic_load_n(address, __ATOMIC_RELAXED);
}

NAOS_KASAN_NOSAN void store_shadow_byte(u8 *address, u8 value) { __atomic_store_n(address, value, __ATOMIC_RELAXED); }

access_result invalid(access_error error, u64 address, u64 size, u8 shadow = 0, u64 first_bad_address = ~u64{0})
{
    if (first_bad_address == ~u64{0})
        first_bad_address = address;
    return {error, address, size, shadow, first_bad_address};
}

const char *access_error_name(access_error error)
{
    switch (error)
    {
        case access_error::none:
            return "none";
        case access_error::not_initialized:
            return "not_initialized";
        case access_error::overflow:
            return "overflow";
        case access_error::unsupported_address:
            return "unsupported_address";
        case access_error::poisoned:
            return "poisoned";
    }
    return "unknown";
}

const char *shadow_reason_name(u8 shadow)
{
    if (shadow == static_cast<u8>(poison_reason::redzone))
        return "redzone";
    if (shadow == compiler_stack_mid_redzone || shadow == static_cast<u8>(poison_reason::stack_right_redzone) ||
        shadow == static_cast<u8>(poison_reason::dynamic_stack_left_redzone) ||
        shadow == static_cast<u8>(poison_reason::dynamic_stack_right_redzone))
        return "stack_redzone";
    if (shadow == static_cast<u8>(poison_reason::freed))
        return "freed";
    if (shadow == static_cast<u8>(poison_reason::stack_after_return))
        return "stack_after_return";
    if (shadow == static_cast<u8>(poison_reason::use_after_scope))
        return "use_after_scope";
    if (shadow >= 1 && shadow <= partial_poison_max)
        return "partial";
    return shadow == 0 ? "none" : "poison";
}

struct access_report_context
{
    access_result result;
    const char *operation;
    u64 access_pc;
};

struct shadow_fault_context
{
    u64 address;
    u64 access_pc;
    u64 error_code;
};

NAOS_KASAN_NOSAN u64 format_shadow_fault(char *output, u64 capacity, const void *opaque) noexcept
{
    const auto &context = *static_cast<const shadow_fault_context *>(opaque);
    const char *kind = (context.error_code & arch::paging::page_fault_flags::present) == 0 ? "missing" : "protection";
    const auto formatted = freelibcxx::format_to(
        freelibcxx::span<char>(output, capacity), "KASAN_SHADOW_FAULT kind={} address={} pc={} error_code={}", kind,
        log::hex(context.address), log::hex(context.access_pc), log::hex(context.error_code));
    return formatted.written;
}

NAOS_KASAN_NOSAN u64 format_access_report(char *output, u64 capacity, const void *opaque) noexcept
{
    const auto &context = *static_cast<const access_report_context *>(opaque);
    global_report_info global{};
#if defined(NAOS_KASAN_SHADOW)
    if (context.result.first_bad_address != ~u64{0})
        global = lookup_global(context.result.first_bad_address);
#endif
    const auto quarantine = get_quarantine_stats();
    const auto formatted = freelibcxx::format_to(
        freelibcxx::span<char>(output, capacity),
        "KASAN {} failure={} reason={} address={} size={} first_bad={} shadow={} pc={} global={} global_module={} "
        "global_address={} global_size={} global_extent={} q={}/{} qslots={} bypass={} drained={}",
        context.operation, access_error_name(context.result.error), shadow_reason_name(context.result.shadow),
        log::hex(context.result.address), context.result.size, log::hex(context.result.first_bad_address),
        log::hex(context.result.shadow), log::hex(context.access_pc), global.name == nullptr ? "none" : global.name,
        global.module_name == nullptr ? "none" : global.module_name, log::hex(global.begin), global.size,
        global.size_with_redzone, quarantine.held_bytes, quarantine.budget_bytes, quarantine.held_slots,
        quarantine.bypassed_slots, quarantine.drained_slots);
    return formatted.written;
}

NoReturn NAOS_KASAN_NOSAN void report(access_result result, const char *operation, u64 access_pc)
{
    access_report_context context{result, operation, access_pc};
    log::detail::kasan_panic(format_access_report, &context);
}

NAOS_KASAN_NOSAN void check_memory_range(const void *address, u64 size, bool write_access, u64 access_pc)
{
    if (size == 0)
        return;
    memory::kasan::check_if_tracked(address, size, write_access, access_pc);
}

} // namespace

#if defined(NAOS_KASAN_SHADOW)
NoReturn NAOS_KASAN_NOSAN void report_shadow_fault(u64 address, u64 access_pc, u64 error_code)
{
    const shadow_fault_context context{address, access_pc, error_code};
    log::detail::kasan_panic(format_shadow_fault, &context);
}

NAOS_KASAN_NOSAN void register_global_descriptors(const void *globals, u64 count)
{
    if (count == 0)
        return;
    if (global_registration_sealed)
        KLOG_PANIC("KASAN global registration occurred after global shadow processing began");
    queue_global_registration(static_cast<const global_descriptor *>(globals), count);
}

NAOS_KASAN_NOSAN void begin_global_dynamic_init(const char *module_name)
{
    (void)module_name;
    u32 depth = global_dynamic_init_depth.load(std::memory_order_relaxed);
    while (true)
    {
        if (depth == ~u32{0})
        {
            global_dynamic_init_error.store(true, std::memory_order_relaxed);
            return;
        }
        if (global_dynamic_init_depth.compare_exchange_weak(depth, depth + 1, std::memory_order_relaxed,
                                                            std::memory_order_relaxed))
            return;
    }
}

NAOS_KASAN_NOSAN void end_global_dynamic_init()
{
    u32 depth = global_dynamic_init_depth.load(std::memory_order_relaxed);
    while (depth != 0)
    {
        if (global_dynamic_init_depth.compare_exchange_weak(depth, depth - 1, std::memory_order_relaxed,
                                                            std::memory_order_relaxed))
            return;
    }
    global_dynamic_init_error.store(true, std::memory_order_relaxed);
}

NAOS_KASAN_NOSAN void unregister_global_descriptors(const void *globals, u64 count)
{
    if (count == 0)
        return;
    if (globals == nullptr)
        KLOG_PANIC("KASAN global unregistration has a null descriptor array count={}", count);

    for (u64 index = 0; index < global_registration_count; ++index)
    {
        auto &registration = global_registrations[index];
        if (registration.globals != globals || registration.count != count)
            continue;

        const bool shadow_ready = is_shadow_mapped();
        for (u64 global_index = 0; global_index < count; ++global_index)
        {
            const auto &global = registration.globals[global_index];
            if (global.size_with_redzone == 0)
                continue;
            if (shadow_ready)
            {
                if (!unpoison(reinterpret_cast<void *>(global.begin), global.size_with_redzone))
                    invalid_compiler_shadow_range();
                if (registered_global_count == 0 || global_redzone_bytes < global.size_with_redzone - global.size)
                    KLOG_PANIC("KASAN global registration accounting underflow");
                --registered_global_count;
                global_redzone_bytes -= global.size_with_redzone - global.size;
            }
        }
        registration.globals = nullptr;
        registration.count = 0;
        return;
    }

    KLOG_PANIC("KASAN global unregistration does not match a registered descriptor array address={} count={}",
               log::hex(reinterpret_cast<u64>(globals)), count);
}
#endif

static_assert(shadow_address(memory::minimum_kernel_addr) == shadow_bottom);
static_assert(shadow_address(~u64{0}) == shadow_top - 1);
static_assert(shadow_byte_count_per_page == 512);

namespace
{
NAOS_KASAN_NOSAN void map_small_shadow_pages_bootstrap(arch::paging::page_table_t &paging, u64 begin, u64 end)
{
    if (begin >= end)
        return;

    const u64 bytes = end - begin;
    void *const backing = memory::memblock_alloc_virt(bytes, memory::page_size, memory::max_memory_support);
    if (backing == nullptr)
        KLOG_PANIC("KASAN small-shadow backing allocation failed bytes={}", bytes);
    paging.bootstrap_map_to(reinterpret_cast<void *>(begin), bytes / memory::page_size, memory::va2pa(backing),
                            arch::paging::flags::writable | arch::paging::flags::no_execute,
                            arch::paging::action_flags::shared_kernel);
}

NAOS_KASAN_NOSAN void map_shadow_range_bootstrap(arch::paging::page_table_t &paging, u64 begin, u64 end,
                                                 u64 *mapped_2m_pages = nullptr)
{
    constexpr u64 page_size = memory::page_size;
    constexpr u64 large_page_size = arch::paging::frame_size::size_2mb;
    constexpr u64 large_page_pages = arch::paging::big_pages;
    constexpr u64 map_flags = arch::paging::flags::writable | arch::paging::flags::no_execute;
    constexpr u64 map_actions = arch::paging::action_flags::shared_kernel;
    if (begin == end)
        return;
    if (begin > end || (begin & (page_size - 1)) != 0 || (end & (page_size - 1)) != 0)
        KLOG_PANIC("KASAN shadow mapping range is invalid begin={} end={}", log::hex(begin), log::hex(end));

    const u64 large_begin = memory::align_up(begin, large_page_size);
    const u64 large_end = memory::align_down(end, large_page_size);
    if (large_begin >= large_end)
    {
        map_small_shadow_pages_bootstrap(paging, begin, end);
        return;
    }

    map_small_shadow_pages_bootstrap(paging, begin, large_begin);
    for (u64 address = large_begin; address < large_end; address += large_page_size)
    {
        void *const backing = memory::memblock_alloc_virt(large_page_size, large_page_size, memory::max_memory_support);
        if (backing == nullptr)
        {
            map_small_shadow_pages_bootstrap(paging, address, address + large_page_size);
            continue;
        }

        const auto physical = memory::va2pa(backing);
        if ((reinterpret_cast<u64>(physical()) & (large_page_size - 1)) != 0)
            KLOG_PANIC("KASAN large-shadow backing is not 2MB aligned address={}", log::hex(backing));

        paging.bootstrap_big_page_map_to(reinterpret_cast<void *>(address), large_page_pages, physical, map_flags,
                                         map_actions);
        if (mapped_2m_pages != nullptr)
            ++*mapped_2m_pages;
    }
    map_small_shadow_pages_bootstrap(paging, large_end, end);
}

NAOS_KASAN_NOSAN void map_small_shadow_pages_runtime(arch::paging::page_table_t &paging, u64 begin, u64 end)
{
    if (begin >= end)
        return;

    const u64 bytes = end - begin;
    void *const backing =
        memory::alloc_pages(memory::pages_to_order(memory::align_up(bytes, memory::page_size) / memory::page_size));
    if (backing == nullptr)
        KLOG_PANIC("KASAN runtime small-shadow backing allocation failed bytes={}", bytes);
    paging.map_to(reinterpret_cast<void *>(begin), bytes / memory::page_size, memory::va2pa(backing),
                  arch::paging::flags::writable | arch::paging::flags::no_execute,
                  arch::paging::action_flags::shared_kernel);
}

NAOS_KASAN_NOSAN void map_shadow_range_runtime(arch::paging::page_table_t &paging, u64 begin, u64 end)
{
    constexpr u64 page_size = memory::page_size;
    constexpr u64 large_page_size = arch::paging::frame_size::size_2mb;
    constexpr u64 large_page_pages = arch::paging::big_pages;
    constexpr u64 map_flags = arch::paging::flags::writable | arch::paging::flags::no_execute;
    constexpr u64 map_actions = arch::paging::action_flags::shared_kernel;
    if (begin == end)
        return;
    if (begin > end || (begin & (page_size - 1)) != 0 || (end & (page_size - 1)) != 0)
        KLOG_PANIC("KASAN runtime shadow mapping range is invalid begin={} end={}", log::hex(begin), log::hex(end));

    const u64 large_begin = memory::align_up(begin, large_page_size);
    const u64 large_end = memory::align_down(end, large_page_size);
    if (large_begin >= large_end)
    {
        map_small_shadow_pages_runtime(paging, begin, end);
        return;
    }

    map_small_shadow_pages_runtime(paging, begin, large_begin);
    for (u64 address = large_begin; address < large_end; address += large_page_size)
    {
        void *const backing = memory::alloc_pages(9);
        if (backing == nullptr)
            KLOG_PANIC("KASAN runtime large-shadow backing allocation failed address={}", log::hex(address));

        const auto physical = memory::va2pa(backing);
        if ((reinterpret_cast<u64>(physical()) & (large_page_size - 1)) != 0)
            KLOG_PANIC("KASAN runtime large-shadow backing is not 2MB aligned address={}", log::hex(backing));

        paging.big_page_map_to(reinterpret_cast<void *>(address), large_page_pages, physical, map_flags, map_actions);
    }
    map_small_shadow_pages_runtime(paging, large_end, end);
}

NAOS_KASAN_NOSAN void map_unmanaged_shadow_range_bootstrap(arch::paging::page_table_t &paging, u64 begin, u64 end,
                                                           phy_addr_t zero_shadow)
{
    constexpr u64 page_size = memory::page_size;
    constexpr u64 large_page_size = arch::paging::frame_size::size_2mb;
    constexpr u64 large_page_pages = arch::paging::big_pages;
    constexpr u64 map_flags = arch::paging::flags::no_execute;
    constexpr u64 map_actions = arch::paging::action_flags::shared_kernel;
    begin = memory::align_down(begin, page_size);
    end = memory::align_up(end, page_size);

    while (begin < end)
    {
        if ((begin & (large_page_size - 1)) == 0 && end - begin >= large_page_size &&
            !shadow_backing_overlaps(begin, begin + large_page_size) &&
            !paging.bootstrap_has_flags(reinterpret_cast<void *>(begin)))
        {
            paging.bootstrap_big_page_map_to(reinterpret_cast<void *>(begin), large_page_pages, zero_shadow, map_flags,
                                             map_actions);
            begin += large_page_size;
            continue;
        }

        if (!shadow_backing_contains(begin, page_size) && !paging.bootstrap_has_flags(reinterpret_cast<void *>(begin)))
            paging.bootstrap_map_to(reinterpret_cast<void *>(begin), 1, zero_shadow, map_flags, map_actions);
        begin += page_size;
    }
}

NAOS_KASAN_NOSAN void map_unmanaged_direct_map_shadow(arch::paging::page_table_t &paging)
{
    if (kernel_args == nullptr || kernel_args->mmap == 0 || kernel_args->mmap_count == 0)
        KLOG_PANIC("KASAN cannot map reserved shadow without a boot memory map");

    void *zero_page = memory::memblock_alloc_virt(arch::paging::frame_size::size_2mb,
                                                  arch::paging::frame_size::size_2mb, memory::max_memory_support);
    if (zero_page == nullptr)
        KLOG_PANIC("KASAN zero-shadow backing allocation failed");
    memset(zero_page, 0, arch::paging::frame_size::size_2mb);
    const phy_addr_t zero_shadow = memory::va2pa(zero_page);

    const auto *map = memory::pa2va<const kernel_memory_map_item *>(phy_addr_t::from(kernel_args->mmap));
    const u64 direct_map_end = memory::get_max_maped_memory();
    for (u64 index = 0; index < kernel_args->mmap_count; ++index)
    {
        const auto &range = map[index];
        if (range.len == 0 || range.addr >= direct_map_end || range.addr > ~u64{0} - range.len)
            continue;

        const u64 physical_end = range.len > direct_map_end - range.addr ? direct_map_end : range.addr + range.len;
        if (physical_end <= range.addr)
            continue;
        const u64 virtual_begin = memory::minimum_kernel_addr + range.addr;
        const u64 virtual_end = memory::minimum_kernel_addr + physical_end;
        const u64 shadow_begin = shadow_address(virtual_begin);
        const u64 shadow_end = shadow_address(virtual_end);
        if (shadow_begin < shadow_bottom || shadow_end > shadow_top || shadow_begin >= shadow_end)
            KLOG_PANIC("KASAN reserved shadow range is invalid begin={} end={}", log::hex(shadow_begin),
                       log::hex(shadow_end));
        map_unmanaged_shadow_range_bootstrap(paging, shadow_begin, shadow_end, zero_shadow);
    }
}

struct vmemmap_track_ctx
{
    u64 *range_count;
    u64 *tracked_vmemmap_bytes;
};

// Runs before shadow exists; must not be a lambda because LTO may instrument
// the lambda's static invoker despite this TU's -fno-sanitize option.
NAOS_KASAN_NOSAN void track_vmemmap_range(const memory::vmemmap_mapped_range &range, void *raw)
{
    auto *const ctx = static_cast<vmemmap_track_ctx *>(raw);
    if (*ctx->range_count >= max_tracked_ranges)
        KLOG_PANIC("KASAN vmemmap tracked range overflow");
    tracked_ranges[(*ctx->range_count)++] = {range.virt_start, range.virt_end};
    *ctx->tracked_vmemmap_bytes += range.virt_end - range.virt_start;
}
} // namespace

void initialize_shadow()
{
    auto expected_phase = runtime_phase::bootstrap;
    if (!__atomic_compare_exchange_n(&current_runtime_phase, &expected_phase, runtime_phase::initializing, false,
                                     __ATOMIC_ACQ_REL, __ATOMIC_ACQUIRE))
    {
        if (expected_phase == runtime_phase::shadow_mapped || expected_phase == runtime_phase::active)
            return;
        KLOG_PANIC("KASAN shadow initialization is already in progress");
    }

    if (!arch::paging::enable_nx())
        KLOG_PANIC("KASAN requires x86 NX support");

    vmalloc_tracked_end.store(memory::kernel_mmap_bottom_address, std::memory_order_relaxed);

    auto &paging = memory::kernel_vm_info->paging();
    const u64 zone_count = static_cast<u64>(memory::global_zones->zone_count());
    if (zone_count == 0 || zone_count > memory::max_memory_range_support)
        KLOG_PANIC("KASAN managed-zone count is invalid count={}", zone_count);

    u64 tracked_ram_bytes = 0;
    u64 tracked_stack_bytes = 0;
    u64 range_count = 0;
    for (u64 index = 0; index < zone_count; ++index)
    {
        const auto *zone = memory::global_zones->at(static_cast<int>(index));
        const u64 physical_begin = reinterpret_cast<u64>(zone->range_beg().get());
        const u64 physical_end = reinterpret_cast<u64>(zone->range_end().get());
        if (physical_begin >= physical_end ||
            physical_end > memory::fixed_memory_top_address - memory::fixed_memory_bottom_address)
            KLOG_PANIC("KASAN managed-zone range is invalid index={} begin={} end={}", index, log::hex(physical_begin),
                       log::hex(physical_end));

        tracked_ranges[range_count++] = {memory::minimum_kernel_addr + physical_begin,
                                         memory::minimum_kernel_addr + physical_end};
        tracked_ram_bytes += physical_end - physical_begin;
    }

    const u64 kernel_image_begin = reinterpret_cast<u64>(__kernel_image_start);
    const u64 kernel_image_end = reinterpret_cast<u64>(__kernel_image_end);
    if (kernel_image_begin >= kernel_image_end || range_count >= max_tracked_ranges)
        KLOG_PANIC("KASAN kernel-image range is invalid begin={} end={}", log::hex(kernel_image_begin),
                   log::hex(kernel_image_end));
    tracked_ranges[range_count++] = {kernel_image_begin, kernel_image_end};

    u64 tracked_vmemmap_bytes = 0;
    vmemmap_track_ctx vctx{&range_count, &tracked_vmemmap_bytes};
    memory::vmemmap::visit_mapped_ranges(&track_vmemmap_range, &vctx);

    for (u64 cpu_id = 0; cpu_id < arch::cpu::max_cpu_support; ++cpu_id)
    {
        byte *stack_bottoms[stack_ranges_per_cpu] = {
            arch::cpu::get_kernel_stack_bottom(static_cast<arch::cpu::cpuid_t>(cpu_id)),
            arch::cpu::get_exception_stack_bottom(static_cast<arch::cpu::cpuid_t>(cpu_id)),
            arch::cpu::get_interrupt_stack_bottom(static_cast<arch::cpu::cpuid_t>(cpu_id)),
            arch::cpu::get_exception_nmi_stack_bottom(static_cast<arch::cpu::cpuid_t>(cpu_id)),
        };
        const u64 stack_sizes[stack_ranges_per_cpu] = {memory::kernel_stack_size, memory::exception_stack_size,
                                                       memory::interrupt_stack_size, memory::exception_nmi_stack_size};
        for (u64 stack_index = 0; stack_index < stack_ranges_per_cpu; ++stack_index)
        {
            const u64 begin = reinterpret_cast<u64>(stack_bottoms[stack_index]);
            const u64 size = stack_sizes[stack_index];
            if (begin < memory::kernel_cpu_stack_bottom_address || begin > ~u64{0} - size ||
                begin + size > memory::kernel_cpu_stack_top_address || range_count >= max_tracked_ranges)
                KLOG_PANIC("KASAN CPU stack range is invalid cpu={} stack={} begin={} size={}", cpu_id, stack_index,
                           log::hex(begin), size);
            tracked_ranges[range_count++] = {begin, begin + size};
            tracked_stack_bytes += size;
        }
    }

    for (u64 index = 1; index < range_count; ++index)
    {
        const address_range current = tracked_ranges[index];
        u64 position = index;
        while (position != 0 && tracked_ranges[position - 1].begin > current.begin)
        {
            tracked_ranges[position] = tracked_ranges[position - 1];
            --position;
        }
        tracked_ranges[position] = current;
    }

    // The hot-path lookup uses the first range whose end is after the queried
    // address. Merge touching or overlapping intervals so that this lookup is
    // unambiguous and a memory-access callback never has to scan the zones.
    u64 merged_range_count = 0;
    for (u64 index = 0; index < range_count; ++index)
    {
        const address_range current = tracked_ranges[index];
        if (merged_range_count != 0 && current.begin <= tracked_ranges[merged_range_count - 1].end)
        {
            if (current.end > tracked_ranges[merged_range_count - 1].end)
                tracked_ranges[merged_range_count - 1].end = current.end;
        }
        else
        {
            tracked_ranges[merged_range_count++] = current;
        }
    }
    range_count = merged_range_count;

    shadow_range_count = 0;
    for (u64 index = 0; index < range_count; ++index)
    {
        const auto &tracked = tracked_ranges[index];
        const u64 first = memory::align_down(shadow_address(tracked.begin), memory::page_size);
        const u64 last = memory::align_up(shadow_address(tracked.end - 1) + 1, memory::page_size);
        if (first < shadow_bottom || last > shadow_top || first >= last)
            KLOG_PANIC("KASAN shadow range is invalid index={} begin={} end={}", index, log::hex(first),
                       log::hex(last));

        if (shadow_range_count != 0 && first <= shadow_ranges[shadow_range_count - 1].end)
        {
            if (last > shadow_ranges[shadow_range_count - 1].end)
                shadow_ranges[shadow_range_count - 1].end = last;
        }
        else
        {
            shadow_ranges[shadow_range_count++] = {first, last};
        }
    }

    shadow_bytes_mapped = 0;
    for (u64 index = 0; index < shadow_range_count; ++index)
        shadow_bytes_mapped += shadow_ranges[index].end - shadow_ranges[index].begin;
    // One shadow byte per eight tracked bytes is the baseline. Cap shadow
    // backing at twice the RAM baseline, then account for stack shadow and
    // one page-rounding allowance per mapped shadow interval.
    shadow_budget_bytes = tracked_ram_bytes / 4 + (tracked_stack_bytes >> shadow_scale) +
                          (tracked_vmemmap_bytes >> shadow_scale) + shadow_range_count * memory::page_size;
    if (shadow_bytes_mapped > shadow_budget_bytes)
        KLOG_PANIC("KASAN shadow budget exceeded ram={} stack={} shadow={} budget={}", tracked_ram_bytes,
                   tracked_stack_bytes, shadow_bytes_mapped, shadow_budget_bytes);

    const u64 early_stack_shadow_page = arch::paging::early_kasan_stack_shadow_page_address();
    const u64 early_stack_shadow_bytes = arch::paging::early_kasan_stack_shadow_page_count() * memory::page_size;
    const u64 early_stack_shadow_end = early_stack_shadow_page + early_stack_shadow_bytes;
    u64 shadow_2m_pages = 0;
    bool early_stack_shadow_found = false;
    for (u64 index = 0; index < shadow_range_count; ++index)
    {
        const auto &range = shadow_ranges[index];
        if (early_stack_shadow_page < range.begin || early_stack_shadow_end > range.end)
        {
            map_shadow_range_bootstrap(paging, range.begin, range.end, &shadow_2m_pages);
            memset(reinterpret_cast<void *>(range.begin), 0, range.end - range.begin);
            continue;
        }

        if (early_stack_shadow_found)
            KLOG_PANIC("KASAN early stack shadow page appears in multiple ranges");
        early_stack_shadow_found = true;
        for (u64 page = early_stack_shadow_page; page < early_stack_shadow_end; page += memory::page_size)
        {
            if (!paging.bootstrap_has_flags(reinterpret_cast<void *>(page)))
                KLOG_PANIC("KASAN early stack shadow page is not mapped in the kernel page table");
        }

        const u64 before_bytes = early_stack_shadow_page - range.begin;
        if (before_bytes != 0)
        {
            map_shadow_range_bootstrap(paging, range.begin, early_stack_shadow_page, &shadow_2m_pages);
            memset(reinterpret_cast<void *>(range.begin), 0, before_bytes);
        }

        const u64 after_begin = early_stack_shadow_end;
        if (after_begin < range.end)
        {
            map_shadow_range_bootstrap(paging, after_begin, range.end, &shadow_2m_pages);
            memset(reinterpret_cast<void *>(after_begin), 0, range.end - after_begin);
        }
    }
    if (!early_stack_shadow_found)
        KLOG_PANIC("KASAN early stack shadow page is outside tracked stack ranges");

    map_unmanaged_direct_map_shadow(paging);
    pending_tracked_range_count = range_count;
    __atomic_store_n(&tracked_range_count, range_count, __ATOMIC_RELEASE);
    __atomic_store_n(&current_runtime_phase, runtime_phase::shadow_mapped, __ATOMIC_RELEASE);

    const auto quarantine = get_quarantine_stats();
    KLOG_INFO("KASAN shadow mapped ram={} stack={} shadow={} shadow_2m_pages={} budget={} quarantine={}/{} "
              "quarantine_slots={} checks=deferred heap=initializing page=tail-redzone+free-poisoning "
              "vmalloc=on-demand memops=tracked-ranges globals=deferred",
              tracked_ram_bytes, tracked_stack_bytes, shadow_bytes_mapped, shadow_2m_pages, shadow_budget_bytes,
              quarantine.held_bytes, quarantine.budget_bytes, quarantine.held_slots);
}

void finalize_global_initialization()
{
    if (!is_shadow_mapped())
        KLOG_PANIC("KASAN global initialization cannot finalize before shadow mapping");

    const u32 active_initializers = global_dynamic_init_depth.load(std::memory_order_acquire);
    if (global_dynamic_init_error.load(std::memory_order_acquire) || active_initializers != 0)
        KLOG_PANIC("KASAN global initialization did not complete cleanly depth={}", active_initializers);

    global_registration_sealed = true;
    poison_registered_globals(__atomic_load_n(&tracked_range_count, __ATOMIC_ACQUIRE));
    KLOG_INFO("KASAN global redzones initialized descriptors={} redzone_bytes={}", registered_global_count,
              global_redzone_bytes);
}

bool is_shadow_mapped()
{
    const auto phase = __atomic_load_n(&current_runtime_phase, __ATOMIC_ACQUIRE);
    return phase == runtime_phase::shadow_mapped || phase == runtime_phase::active;
}

void initialize_use_after_return(u32 cpu_count)
{
#if NAOS_KASAN_GCC_FAKE_STACK
    if (cpu_count == 0 || cpu_count > arch::cpu::max_cpu_support || !is_ready())
        KLOG_PANIC("KASAN use-after-return pool CPU count is invalid count={}", cpu_count);
    if (fake_stack_cpu_count != 0)
        KLOG_PANIC("KASAN use-after-return pools were initialized more than once");

    constexpr u64 first_class_size = 64;
    for (u32 cpu_id = 0; cpu_id < cpu_count; ++cpu_id)
    {
        for (u32 class_index = 0; class_index < fake_stack_class_count; ++class_index)
        {
            const u64 frame_size = first_class_size << class_index;
            const u64 segment_size = frame_size * fake_stack_slot_counts[class_index];
            auto *segment = static_cast<byte *>(memory::try_alloc_pages(
                memory::pages_to_order(memory::align_up(segment_size, memory::page_size) / memory::page_size)));
            if (segment == nullptr)
                KLOG_PANIC("KASAN use-after-return pool allocation failed cpu={} class={} bytes={}", cpu_id,
                           class_index, segment_size);
            if (!unpoison(segment, segment_size))
                KLOG_PANIC("KASAN use-after-return pool is outside tracked RAM cpu={} class={} address={} bytes={}",
                           cpu_id, class_index, log::hex(segment), segment_size);
            fake_stack_segments[cpu_id][class_index] = segment;
        }
        fake_stack_cpu_ready[cpu_id] = true;
    }

    for (u32 class_index = 0; class_index < fake_stack_class_count; ++class_index)
    {
        for (u32 index = 0; index < cpu_count; ++index)
            fake_stack_cpu_order[class_index][index] = index;
        for (u32 index = 1; index < cpu_count; ++index)
        {
            const u32 cpu_id = fake_stack_cpu_order[class_index][index];
            const u64 address = reinterpret_cast<u64>(fake_stack_segments[cpu_id][class_index]);
            u32 position = index;
            while (position != 0)
            {
                const u32 previous_cpu = fake_stack_cpu_order[class_index][position - 1];
                const u64 previous_address = reinterpret_cast<u64>(fake_stack_segments[previous_cpu][class_index]);
                if (previous_address <= address)
                    break;
                fake_stack_cpu_order[class_index][position] = previous_cpu;
                --position;
            }
            fake_stack_cpu_order[class_index][position] = cpu_id;
        }
    }
    fake_stack_cpu_count = cpu_count;
#else
    (void)cpu_count;
#endif
}

void enable_use_after_return()
{
#if NAOS_KASAN_GCC_FAKE_STACK
    if (fake_stack_cpu_count == 0)
        KLOG_PANIC("KASAN use-after-return enabled before fake-stack pools are ready");
    KLOG_INFO("KASAN use-after-return enabled cpus={} fake-stack slots-per-class=1024/512/256/128/64/64/32/16/8/4/2",
              fake_stack_cpu_count);
    __atomic_store_n(&__asan_option_detect_stack_use_after_return, 1, __ATOMIC_RELEASE);
#elif defined(NAOS_KASAN_SHADOW)
    KLOG_INFO("KASAN use-after-return unavailable with this compiler");
#endif
}

void release_thread_fake_stack(void *stack_top)
{
#if NAOS_KASAN_GCC_FAKE_STACK
    fake_stack_release_thread(stack_top);
#else
    (void)stack_top;
#endif
}

void set_thread_switch_stack_top(void *stack_top)
{
#if defined(NAOS_KASAN_SHADOW)
    const u32 cpu_id = arch::cpu::current_kasan_id();
    if (cpu_id < arch::cpu::max_cpu_support)
        thread_switch_stack_tops[cpu_id].store(reinterpret_cast<u64>(stack_top), std::memory_order_relaxed);
#else
    (void)stack_top;
#endif
}

void activate()
{
    const auto phase = __atomic_load_n(&current_runtime_phase, __ATOMIC_ACQUIRE);
    if (phase == runtime_phase::active)
        return;
    if (phase != runtime_phase::shadow_mapped)
        KLOG_PANIC("KASAN access checks cannot activate before shadow and allocator metadata are ready");
    if (pending_tracked_range_count == 0 || pending_tracked_range_count > max_tracked_ranges)
        KLOG_PANIC("KASAN staged tracked-range count is invalid count={}", pending_tracked_range_count);

    auto expected_phase = runtime_phase::shadow_mapped;
    if (!__atomic_compare_exchange_n(&current_runtime_phase, &expected_phase, runtime_phase::active, false,
                                     __ATOMIC_ACQ_REL, __ATOMIC_ACQUIRE))
    {
        if (expected_phase == runtime_phase::active)
            return;
        KLOG_PANIC("KASAN access checks cannot activate before shadow and allocator metadata are ready");
    }
}

bool is_ready() { return __atomic_load_n(&current_runtime_phase, __ATOMIC_ACQUIRE) == runtime_phase::active; }

#if defined(NAOS_KASAN_SHADOW)
void reject_nmi_allocator_use(const char *message, u64 length)
{
    if (!arch::cpu::in_nmi_context())
        return;
    log::detail::kasan_panic(message, length);
}
#endif

bool is_tracked_range(const void *address, u64 size)
{
    if (size == 0)
        return true;
    const u64 begin = reinterpret_cast<u64>(address);
    if (size > ~u64{0} - begin)
        return false;
    return contains_range(begin, begin + size);
}

namespace
{
__attribute__((noinline, cold)) void check_if_tracked_slow(const void *address, u64 size, bool write_access,
                                                           u64 access_pc, u64 begin)
{
    const auto result = check(address, size);
    if (result.error == access_error::none || result.error == access_error::not_initialized)
        return;
    if (result.error == access_error::unsupported_address && size <= ~u64{0} - begin)
    {
        const u64 end = begin + size;
        // Shadow is a reserved writable mapping, not an ordinary untracked
        // MMIO range that instrumentation may ignore.
        if (!overlaps_range(begin, end) && !overlaps_shadow_address_range(begin, end))
            return;
    }

    if (access_pc == ~u64{0})
        access_pc = reinterpret_cast<u64>(__builtin_return_address(0));
    report(result, write_access ? "write" : "read", access_pc);
}

NAOS_KASAN_NOSAN __attribute__((noinline)) bool has_clean_large_shadow_slow(u64 begin, u64 size)
{
    const u64 end = begin + size;
    const u64 first_granule = begin & ~partial_poison_max;
    const u64 last_granule = (end - 1) & ~partial_poison_max;
    const u64 last_granule_offset = ((end - 1) & partial_poison_max) + 1;
    auto *shadow = shadow_pointer(first_granule);
    u64 preceding_granules = (last_granule - first_granule) >> shadow_scale;

    // Keep byte-sized atomic loads: allocator hooks update individual shadow
    // bytes concurrently. Batch clean scans without overlapping wider loads.
    while (preceding_granules >= 8)
    {
        const u8 combined = load_shadow_byte(shadow) | load_shadow_byte(shadow + 1) | load_shadow_byte(shadow + 2) |
                            load_shadow_byte(shadow + 3) | load_shadow_byte(shadow + 4) | load_shadow_byte(shadow + 5) |
                            load_shadow_byte(shadow + 6) | load_shadow_byte(shadow + 7);
        if (combined != 0)
            return false;
        shadow += 8;
        preceding_granules -= 8;
    }

    while (preceding_granules != 0)
    {
        if (load_shadow_byte(shadow++) != 0)
            return false;
        --preceding_granules;
    }

    const u8 last_shadow = load_shadow_byte(shadow);
    return last_shadow == 0 || (last_shadow <= partial_poison_max && last_granule_offset <= last_shadow);
}

template <u64 FixedSize = 0>
NAOS_KASAN_NOSAN NAOS_ALWAYS_INLINE bool has_clean_fast_shadow(u64 begin, u64 dynamic_size = 0)
{
    const u64 size = FixedSize == 0 ? dynamic_size : FixedSize;
    if (size == 0)
        return true;

    const bool direct_map = begin >= memory::fixed_memory_bottom_address &&
                            begin < memory::fixed_memory_available_top_address &&
                            size <= memory::fixed_memory_available_top_address - begin;
    if (!direct_map)
    {
        if (begin < memory::minimum_kernel_addr)
            return true;
        if (size > ~u64{0} - begin)
            return false;
        const u64 end = begin + size;

        const u64 image_begin = reinterpret_cast<u64>(__kernel_image_start);
        const u64 image_end = reinterpret_cast<u64>(__kernel_image_end);
        constexpr u64 cpu_stack_stride = memory::kernel_stack_size + memory::exception_stack_size +
                                         memory::interrupt_stack_size + memory::exception_nmi_stack_size +
                                         memory::page_size * 4;
        constexpr u64 cpu_stack_begin = memory::kernel_cpu_stack_bottom_address;
        constexpr u64 cpu_stack_end = cpu_stack_begin + cpu_stack_stride * arch::cpu::max_cpu_support;
        const bool kernel_image = begin >= image_begin && end <= image_end;
        const bool cpu_stack = begin >= cpu_stack_begin && end <= cpu_stack_end;
        if (!kernel_image && !cpu_stack)
        {
            const u64 vmalloc_end = vmalloc_tracked_end.load(std::memory_order_acquire);
            if (begin < memory::kernel_mmap_bottom_address || end > vmalloc_end)
                return false;
        }
    }

    const u64 first_granule = begin & ~partial_poison_max;
    if constexpr (FixedSize != 0 && FixedSize <= (1UL << shadow_scale))
    {
        const u64 end_offset = (begin & partial_poison_max) + FixedSize;
        const u8 first_shadow = load_shadow_byte(shadow_pointer(first_granule));
        if (end_offset <= (1UL << shadow_scale))
            return first_shadow == 0 || (first_shadow <= partial_poison_max && end_offset <= first_shadow);
        if (first_shadow != 0)
            return false;

        const u8 last_shadow = load_shadow_byte(shadow_pointer(first_granule + (1UL << shadow_scale)));
        const u64 last_end_offset = end_offset - (1UL << shadow_scale);
        return last_shadow == 0 || (last_shadow <= partial_poison_max && last_end_offset <= last_shadow);
    }
    else if constexpr (FixedSize != 0 && FixedSize <= 2 * (1UL << shadow_scale))
    {
        const u64 end_offset = (begin & partial_poison_max) + FixedSize;
        if (load_shadow_byte(shadow_pointer(first_granule)) != 0)
            return false;

        if (end_offset <= 2 * (1UL << shadow_scale))
        {
            const u8 last_shadow = load_shadow_byte(shadow_pointer(first_granule + (1UL << shadow_scale)));
            const u64 last_end_offset = end_offset - (1UL << shadow_scale);
            return last_shadow == 0 || (last_shadow <= partial_poison_max && last_end_offset <= last_shadow);
        }

        if (load_shadow_byte(shadow_pointer(first_granule + (1UL << shadow_scale))) != 0)
            return false;
        const u8 last_shadow = load_shadow_byte(shadow_pointer(first_granule + 2 * (1UL << shadow_scale)));
        const u64 last_end_offset = end_offset - 2 * (1UL << shadow_scale);
        return last_shadow == 0 || (last_shadow <= partial_poison_max && last_end_offset <= last_shadow);
    }
    else if constexpr (FixedSize == 0)
    {
        if (size > 2 * (1UL << shadow_scale))
            return has_clean_large_shadow_slow(begin, size);

        const u64 end_offset = (begin & partial_poison_max) + size;
        const u8 first_shadow = load_shadow_byte(shadow_pointer(first_granule));
        if (size <= (1UL << shadow_scale))
        {
            if (end_offset <= (1UL << shadow_scale))
                return first_shadow == 0 || (first_shadow <= partial_poison_max && end_offset <= first_shadow);
            if (first_shadow != 0)
                return false;

            const u8 last_shadow = load_shadow_byte(shadow_pointer(first_granule + (1UL << shadow_scale)));
            const u64 last_end_offset = end_offset - (1UL << shadow_scale);
            return last_shadow == 0 || (last_shadow <= partial_poison_max && last_end_offset <= last_shadow);
        }

        if (first_shadow != 0)
            return false;
        if (end_offset <= 2 * (1UL << shadow_scale))
        {
            const u8 last_shadow = load_shadow_byte(shadow_pointer(first_granule + (1UL << shadow_scale)));
            const u64 last_end_offset = end_offset - (1UL << shadow_scale);
            return last_shadow == 0 || (last_shadow <= partial_poison_max && last_end_offset <= last_shadow);
        }

        if (load_shadow_byte(shadow_pointer(first_granule + (1UL << shadow_scale))) != 0)
            return false;
        const u8 last_shadow = load_shadow_byte(shadow_pointer(first_granule + 2 * (1UL << shadow_scale)));
        const u64 last_end_offset = end_offset - 2 * (1UL << shadow_scale);
        return last_shadow == 0 || (last_shadow <= partial_poison_max && last_end_offset <= last_shadow);
    }
    else
    {
        return has_clean_large_shadow_slow(begin, size);
    }
}

template <u64 Size> NAOS_KASAN_NOSAN NAOS_ALWAYS_INLINE void load_check(u64 address)
{
    if (has_clean_fast_shadow<Size>(address))
        return;
    check_if_tracked_slow(reinterpret_cast<const void *>(address), Size, false, ~u64{0}, address);
}

template <u64 Size> NAOS_KASAN_NOSAN NAOS_ALWAYS_INLINE void store_check(u64 address)
{
    if (has_clean_fast_shadow<Size>(address))
        return;
    check_if_tracked_slow(reinterpret_cast<const void *>(address), Size, true, ~u64{0}, address);
}
} // namespace

void check_if_tracked(const void *address, u64 size, bool write_access, u64 access_pc)
{
    if (size == 0)
        return;

    // Explicit raw memory operations can run in bootstrap logging before
    // shadow exists. Compiler-instrumented early translation units are kept
    // out of KASAN, so this phase check is needed only for those raw helpers.
    if (!is_shadow_mapped())
        return;

    const u64 begin = reinterpret_cast<u64>(address);
    if (has_clean_fast_shadow(begin, size))
        return;

    if (access_pc == ~u64{0})
        access_pc = reinterpret_cast<u64>(__builtin_return_address(0));
    check_if_tracked_slow(address, size, write_access, access_pc, begin);
}

bool poison(void *address, u64 size, poison_reason reason)
{
    if (size == 0)
        return true;
    if (!is_shadow_mapped())
        return false;

    const u64 start = reinterpret_cast<u64>(address);
    u64 last = 0;
    if ((start & partial_poison_max) != 0 || !checked_range(start, size, last))
        return false;

    const u64 first_granule = start >> shadow_scale;
    const u64 last_granule = last >> shadow_scale;
    const u64 count = last_granule - first_granule + 1;
    u8 *shadow = shadow_pointer(start);
    for (u64 index = 0; index < count; ++index)
        store_shadow_byte(shadow + index, static_cast<u8>(reason));
    return true;
}

bool unpoison(void *address, u64 size)
{
    if (size == 0)
        return true;
    if (!is_shadow_mapped())
        return false;

    const u64 start = reinterpret_cast<u64>(address);
    u64 last = 0;
    if ((start & partial_poison_max) != 0 || !checked_range(start, size, last))
        return false;

    u8 *shadow = shadow_pointer(start);
    const u64 full_granules = size >> shadow_scale;
    for (u64 index = 0; index < full_granules; ++index)
        store_shadow_byte(shadow + index, 0);

    const u8 partial = static_cast<u8>(size & partial_poison_max);
    if (partial != 0)
        store_shadow_byte(shadow + full_granules, partial);
    return true;
}

namespace
{
bool unpoison_owned_kernel_stack(void *address, u64 size)
{
    if (size == 0)
        return true;
    if (!is_shadow_mapped())
        return false;

    const u64 start = reinterpret_cast<u64>(address);
    u64 last = 0;
    if ((start & partial_poison_max) != 0 || !checked_range(start, size, last))
        return false;

    // A kernel thread owns its kernel stack exclusively while it runs. Clear
    // that stack's shadow in wider stores instead of one atomic byte store per
    // granule on every return to user mode.
    const u64 full_granules = size >> shadow_scale;
    naos_kasan_raw_memset(shadow_pointer(start), 0, full_granules);

    const u8 partial = static_cast<u8>(size & partial_poison_max);
    if (partial != 0)
        store_shadow_byte(shadow_pointer(start) + full_granules, partial);
    return true;
}
} // namespace

__attribute__((noinline)) bool reset_kernel_stack_shadow(void *stack_top)
{
    if (!is_ready())
        return true;
    if (stack_top == nullptr)
        return false;

    const u64 top = reinterpret_cast<u64>(stack_top);
    if (top < memory::kernel_stack_size)
        return false;

    const u64 bottom = top - memory::kernel_stack_size;
    u64 stack_pointer;
    __asm__ __volatile__("mov %%rsp, %0" : "=r"(stack_pointer));
    const u64 begin = memory::align_down(stack_pointer, sizeof(u64));
    if (begin < bottom || begin >= top)
    {
        // User-mode interrupt returns run on a per-CPU stack. The thread's
        // kernel stack was already reset before entering user mode.
        if (current_stack_top_for_rsp(stack_pointer, task::current()) != 0)
            return true;
        return unpoison_owned_kernel_stack(reinterpret_cast<void *>(bottom), memory::kernel_stack_size);
    }
    return unpoison_owned_kernel_stack(reinterpret_cast<void *>(begin), top - begin);
}

access_result check(const void *address, u64 size)
{
    const u64 start = reinterpret_cast<u64>(address);
    if (size == 0)
        return {};
    if (__atomic_load_n(&tracked_range_count, __ATOMIC_ACQUIRE) == 0)
        return invalid(access_error::not_initialized, start, size);

    if (size > ~u64{0} - start)
        return invalid(access_error::overflow, start, size);
    const u64 end = start + size;
    const u64 last = end - 1;
    if (!contains_range(start, end))
        return invalid(access_error::unsupported_address, start, size);

    u64 granule = start & ~partial_poison_max;
    const u64 last_granule = last & ~partial_poison_max;
    while (true)
    {
        const u8 value = load_shadow_byte(shadow_pointer(granule));
        if (value != 0)
        {
            const bool poisoned = value >= 0x80 ||
                                  (last < (granule | partial_poison_max) && (last & partial_poison_max) >= value) ||
                                  (last >= (granule | partial_poison_max) && value <= partial_poison_max);
            if (poisoned)
            {
                const u64 first_bad_address = value >= 0x80 ? (start > granule ? start : granule)
                                                            : (start > granule + value ? start : granule + value);
                return invalid(access_error::poisoned, start, size, value, first_bad_address);
            }
        }
        if (granule == last_granule)
            break;
        granule += 1UL << shadow_scale;
    }
    return {};
}

bool prepare_vmalloc_shadow(void *address, u64 mapped_size, u64 requested_size)
{
    if (!is_ready() || mapped_size == 0 || requested_size == 0 || requested_size > mapped_size)
        return false;

    const u64 begin = reinterpret_cast<u64>(address);
    if (begin < memory::kernel_mmap_bottom_address || (begin & (vmalloc_shadow_granularity - 1)) != 0 ||
        (mapped_size & (vmalloc_shadow_granularity - 1)) != 0 || mapped_size > ~u64{0} - begin)
        return false;
    const u64 end = begin + mapped_size;
    if (end > memory::kernel_mmap_top_address)
        return false;

    const u64 high_water = vmalloc_tracked_end.load(std::memory_order_acquire);
    if (end > high_water)
    {
        const u64 shadow_begin = shadow_address(high_water);
        const u64 shadow_end = shadow_address(end);
        if (shadow_begin < shadow_bottom || shadow_end > shadow_top || shadow_begin >= shadow_end ||
            (shadow_begin & (memory::page_size - 1)) != 0 || (shadow_end & (memory::page_size - 1)) != 0)
            return false;

        for (u64 index = 0; index < shadow_range_count; ++index)
            if (shadow_begin < shadow_ranges[index].end && shadow_end > shadow_ranges[index].begin)
                return false;

        const u64 new_shadow_bytes = shadow_end - shadow_begin;
        if (shadow_bytes_mapped > shadow_budget_bytes || new_shadow_bytes > shadow_budget_bytes - shadow_bytes_mapped)
            return false;

        auto &paging = memory::kernel_vm_info->paging();
        map_shadow_range_runtime(paging, shadow_begin, shadow_end);
        // vmalloc owns the outer lock here and drains pending TLB work after
        // releasing it; never wait for shootdowns from this helper.
        auto *shadow = reinterpret_cast<u8 *>(shadow_begin);
        for (u64 offset = 0; offset < new_shadow_bytes; ++offset)
            store_shadow_byte(shadow + offset, static_cast<u8>(poison_reason::redzone));

        shadow_bytes_mapped += new_shadow_bytes;
        vmalloc_tracked_end.store(end, std::memory_order_release);
    }

    if (!poison(address, mapped_size, poison_reason::redzone) || !unpoison(address, requested_size))
        KLOG_PANIC("KASAN failed to initialize vmalloc shadow address={} mapped={} requested={}", log::hex(begin),
                   mapped_size, requested_size);

    const u64 tail_offset = memory::align_up(requested_size, 1UL << shadow_scale);
    if (tail_offset < mapped_size &&
        !poison(reinterpret_cast<byte *>(address) + tail_offset, mapped_size - tail_offset, poison_reason::redzone))
        KLOG_PANIC("KASAN failed to poison vmalloc tail address={} offset={} size={}", log::hex(begin), tail_offset,
                   mapped_size - tail_offset);
    return true;
}

bool release_vmalloc_shadow(void *address, u64 mapped_size)
{
    if (mapped_size == 0)
        return true;
    if (!is_ready())
        return false;
    if (!poison(address, mapped_size, poison_reason::freed))
        KLOG_PANIC("KASAN failed to poison vmalloc release address={} size={}", log::hex(address), mapped_size);
    return true;
}

} // namespace memory::kasan

extern "C" {
void *naos_kasan_raw_memcpy(void *destination, const void *source, u64 size) noexcept;
void *naos_kasan_raw_memmove(void *destination, const void *source, u64 size) noexcept;
void *naos_kasan_raw_memset(void *destination, int value, u64 size) noexcept;
}

extern "C" {
#if defined(__GNUC__) && !defined(__clang__)
#define NAOS_KASAN_ABI_ENTRY __attribute__((used, externally_visible, noinline))
#define NAOS_KASAN_ABI_FAST_ENTRY __attribute__((used, externally_visible)) NAOS_ALWAYS_INLINE
#define NAOS_KASAN_ABI_FAST_OPT __attribute__((optimize("O2")))
#else
#define NAOS_KASAN_ABI_ENTRY __attribute__((used, noinline))
#define NAOS_KASAN_ABI_FAST_ENTRY __attribute__((used)) NAOS_ALWAYS_INLINE
#define NAOS_KASAN_ABI_FAST_OPT
#endif

#if defined(NAOS_KASAN_SHADOW)
#if NAOS_KASAN_GCC_FAKE_STACK
__attribute__((used, externally_visible)) int __asan_option_detect_stack_use_after_return = 0;
#define NAOS_KASAN_STACK_MALLOC(class_index)                                                                           \
    NAOS_KASAN_NOSAN NAOS_KASAN_ABI_ENTRY void *__asan_stack_malloc_##class_index(u64 size)                            \
    {                                                                                                                  \
        if (__atomic_load_n(&__asan_option_detect_stack_use_after_return, __ATOMIC_ACQUIRE) == 0)                      \
            return nullptr;                                                                                            \
        return memory::kasan::fake_stack_allocate(class_index, size);                                                  \
    }                                                                                                                  \
    NAOS_KASAN_NOSAN NAOS_KASAN_ABI_ENTRY void *__asan_stack_malloc_always_##class_index(u64 size)                     \
    {                                                                                                                  \
        return memory::kasan::fake_stack_allocate(class_index, size);                                                  \
    }                                                                                                                  \
    NAOS_KASAN_NOSAN NAOS_KASAN_ABI_ENTRY void __asan_stack_free_##class_index(void *frame, u64 size)                  \
    {                                                                                                                  \
        memory::kasan::fake_stack_release(class_index, frame, size);                                                   \
    }
NAOS_KASAN_STACK_MALLOC(0)
NAOS_KASAN_STACK_MALLOC(1)
NAOS_KASAN_STACK_MALLOC(2)
NAOS_KASAN_STACK_MALLOC(3)
NAOS_KASAN_STACK_MALLOC(4)
NAOS_KASAN_STACK_MALLOC(5)
NAOS_KASAN_STACK_MALLOC(6)
NAOS_KASAN_STACK_MALLOC(7)
NAOS_KASAN_STACK_MALLOC(8)
NAOS_KASAN_STACK_MALLOC(9)
NAOS_KASAN_STACK_MALLOC(10)
#undef NAOS_KASAN_STACK_MALLOC
#endif

// The kernel has no dynamic module unload or global initialization-order
// checker. Registrations are staged until shadow backing is ready.
NAOS_KASAN_NOSAN NAOS_KASAN_ABI_ENTRY void __asan_register_globals(void *globals, u64 count)
{
    memory::kasan::register_global_descriptors(globals, count);
}

NAOS_KASAN_NOSAN NAOS_KASAN_ABI_ENTRY void __asan_unregister_globals(void *globals, u64 count)
{
    memory::kasan::unregister_global_descriptors(globals, count);
}

// GCC emits these lifecycle markers even when init-order checking is disabled.
NAOS_KASAN_NOSAN NAOS_KASAN_ABI_ENTRY void __asan_before_dynamic_init(const char *module_name)
{
    memory::kasan::begin_global_dynamic_init(module_name);
}

NAOS_KASAN_NOSAN NAOS_KASAN_ABI_ENTRY void __asan_after_dynamic_init() { memory::kasan::end_global_dynamic_init(); }

// GCC lowers some scope-lifetime transitions through address/size callbacks;
// Clang lowers them through shadow-address/byte-count setters.
NAOS_KASAN_NOSAN NAOS_KASAN_ABI_ENTRY void __asan_poison_stack_memory(void *address, u64 size)
{
    if (!memory::kasan::is_shadow_mapped())
        return;
    if (!memory::kasan::poison(address, size, memory::kasan::poison_reason::use_after_scope))
        memory::kasan::invalid_compiler_shadow_range();
}

NAOS_KASAN_NOSAN NAOS_KASAN_ABI_ENTRY void __asan_unpoison_stack_memory(void *address, u64 size)
{
    if (!memory::kasan::is_shadow_mapped())
        return;
    if (!memory::kasan::unpoison(address, size))
        memory::kasan::invalid_compiler_shadow_range();
}

NAOS_KASAN_NOSAN NAOS_KASAN_ABI_ENTRY void __asan_alloca_poison(u64 address, u64 size)
{
    constexpr u64 alloca_redzone_size = memory::kasan::compiler_dynamic_alloca_redzone_size;
    if (!memory::kasan::is_shadow_mapped())
        return;

    if (address < alloca_redzone_size || (address & (alloca_redzone_size - 1)) != 0 || size > ~u64{0} - address)
        memory::kasan::invalid_compiler_shadow_range();

    const u64 end = address + size;
    if (end > ~u64{0} - (alloca_redzone_size * 2 - 1))
        memory::kasan::invalid_compiler_shadow_range();

    const u64 right_redzone_begin = memory::align_up(end, 1UL << memory::kasan::shadow_scale);
    const u64 right_redzone_end = memory::align_up(end, alloca_redzone_size) + alloca_redzone_size;
    if (!memory::kasan::poison(reinterpret_cast<void *>(address - alloca_redzone_size), alloca_redzone_size,
                               memory::kasan::poison_reason::dynamic_stack_left_redzone) ||
        !memory::kasan::unpoison(reinterpret_cast<void *>(address), size))
        memory::kasan::invalid_compiler_shadow_range();

    if (right_redzone_begin < right_redzone_end &&
        !memory::kasan::poison(reinterpret_cast<void *>(right_redzone_begin), right_redzone_end - right_redzone_begin,
                               memory::kasan::poison_reason::dynamic_stack_right_redzone))
        memory::kasan::invalid_compiler_shadow_range();
}

NAOS_KASAN_NOSAN NAOS_KASAN_ABI_ENTRY void __asan_allocas_unpoison(u64 top, u64 bottom)
{
    if (!memory::kasan::is_shadow_mapped() || top == 0 || top > bottom)
        return;
    if ((top & ((1UL << memory::kasan::shadow_scale) - 1)) != 0 ||
        (bottom & ((1UL << memory::kasan::shadow_scale) - 1)) != 0 ||
        !memory::kasan::unpoison(reinterpret_cast<void *>(top), bottom - top))
        memory::kasan::invalid_compiler_shadow_range();
}

NAOS_KASAN_NOSAN NAOS_KASAN_ABI_ENTRY void __asan_set_shadow_f8(u64 shadow_address, u64 size)
{
    memory::kasan::set_compiler_shadow_bytes(shadow_address, size,
                                             static_cast<u8>(memory::kasan::poison_reason::use_after_scope));
}

NAOS_KASAN_NOSAN NAOS_KASAN_ABI_ENTRY void __asan_set_shadow_00(u64 shadow_address, u64 size)
{
    memory::kasan::set_compiler_shadow_bytes(shadow_address, size, 0);
}
#endif

#define NAOS_KASAN_ABI_WIDTH(width)                                                                                    \
    NAOS_KASAN_NOSAN NAOS_KASAN_ABI_FAST_ENTRY NAOS_KASAN_ABI_FAST_OPT void __asan_load##width##_noabort(u64 address)  \
    {                                                                                                                  \
        memory::kasan::load_check<width>(address);                                                                     \
    }                                                                                                                  \
    NAOS_KASAN_NOSAN NAOS_KASAN_ABI_FAST_ENTRY NAOS_KASAN_ABI_FAST_OPT void __asan_store##width##_noabort(u64 address) \
    {                                                                                                                  \
        memory::kasan::store_check<width>(address);                                                                    \
    }

NAOS_KASAN_ABI_WIDTH(1)
NAOS_KASAN_ABI_WIDTH(2)
NAOS_KASAN_ABI_WIDTH(4)
NAOS_KASAN_ABI_WIDTH(8)
NAOS_KASAN_ABI_WIDTH(16)
#undef NAOS_KASAN_ABI_WIDTH

NAOS_KASAN_NOSAN NAOS_KASAN_ABI_ENTRY void __asan_loadN_noabort(u64 address, u64 size)
{
    memory::kasan::check_if_tracked(reinterpret_cast<const void *>(address), size, false,
                                    reinterpret_cast<u64>(__builtin_return_address(0)));
}

NAOS_KASAN_NOSAN NAOS_KASAN_ABI_ENTRY void __asan_storeN_noabort(u64 address, u64 size)
{
    memory::kasan::check_if_tracked(reinterpret_cast<const void *>(address), size, true,
                                    reinterpret_cast<u64>(__builtin_return_address(0)));
}

NAOS_KASAN_NOSAN NAOS_KASAN_ABI_ENTRY void *__asan_memcpy(void *destination, const void *source, u64 size)
{
    const u64 access_pc = reinterpret_cast<u64>(__builtin_return_address(0));
    memory::kasan::check_memory_range(source, size, false, access_pc);
    memory::kasan::check_memory_range(destination, size, true, access_pc);
    return naos_kasan_raw_memcpy(destination, source, size);
}

NAOS_KASAN_NOSAN NAOS_KASAN_ABI_ENTRY void *__asan_memmove(void *destination, const void *source, u64 size)
{
    const u64 access_pc = reinterpret_cast<u64>(__builtin_return_address(0));
    memory::kasan::check_memory_range(source, size, false, access_pc);
    memory::kasan::check_memory_range(destination, size, true, access_pc);
    return naos_kasan_raw_memmove(destination, source, size);
}

NAOS_KASAN_NOSAN NAOS_KASAN_ABI_ENTRY void *__asan_memset(void *destination, int value, u64 size)
{
    memory::kasan::check_memory_range(destination, size, true, reinterpret_cast<u64>(__builtin_return_address(0)));
    return naos_kasan_raw_memset(destination, value, size);
}

NAOS_KASAN_NOSAN NAOS_KASAN_ABI_ENTRY void __asan_handle_no_return()
{
#if defined(NAOS_KASAN_SHADOW)
    if (!memory::kasan::is_ready())
        return;

    u64 stack_pointer;
    __asm__ __volatile__("mov %%rsp, %0" : "=r"(stack_pointer));
    const u64 stack_top = memory::kasan::current_stack_top_for_rsp(stack_pointer, task::current());

    const u64 begin = memory::align_down(stack_pointer, sizeof(u64));
    if (stack_top > begin && !memory::kasan::unpoison(reinterpret_cast<void *>(begin), stack_top - begin))
        KLOG_PANIC("KASAN could not clear abandoned real stack shadow rsp={} top={}", log::hex(begin),
                   log::hex(stack_top));
#endif
}

#define NAOS_KASAN_REPORT_WIDTH(width)                                                                                 \
    NAOS_KASAN_NOSAN NAOS_KASAN_ABI_ENTRY void __asan_report_load##width##_noabort(u64 address)                        \
    {                                                                                                                  \
        memory::kasan::check_if_tracked(reinterpret_cast<const void *>(address), width, false,                         \
                                        reinterpret_cast<u64>(__builtin_return_address(0)));                           \
    }                                                                                                                  \
    NAOS_KASAN_NOSAN NAOS_KASAN_ABI_ENTRY void __asan_report_store##width##_noabort(u64 address)                       \
    {                                                                                                                  \
        memory::kasan::check_if_tracked(reinterpret_cast<const void *>(address), width, true,                          \
                                        reinterpret_cast<u64>(__builtin_return_address(0)));                           \
    }

NAOS_KASAN_REPORT_WIDTH(1)
NAOS_KASAN_REPORT_WIDTH(2)
NAOS_KASAN_REPORT_WIDTH(4)
NAOS_KASAN_REPORT_WIDTH(8)
NAOS_KASAN_REPORT_WIDTH(16)
#undef NAOS_KASAN_REPORT_WIDTH

NAOS_KASAN_NOSAN NAOS_KASAN_ABI_ENTRY void __asan_report_load_n_noabort(u64 address, u64 size)
{
    memory::kasan::check_if_tracked(reinterpret_cast<const void *>(address), size, false,
                                    reinterpret_cast<u64>(__builtin_return_address(0)));
}

NAOS_KASAN_NOSAN NAOS_KASAN_ABI_ENTRY void __asan_report_store_n_noabort(u64 address, u64 size)
{
    memory::kasan::check_if_tracked(reinterpret_cast<const void *>(address), size, true,
                                    reinterpret_cast<u64>(__builtin_return_address(0)));
}

#undef NAOS_KASAN_ABI_ENTRY
#undef NAOS_KASAN_ABI_FAST_ENTRY
#undef NAOS_KASAN_ABI_FAST_OPT
}

#undef NAOS_KASAN_GCC_FAKE_STACK
