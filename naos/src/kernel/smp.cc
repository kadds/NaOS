#include "kernel/smp.hpp"
#include "kernel/arch/cpu.hpp"
#include "kernel/arch/idt.hpp"
#include "kernel/arch/local_apic.hpp"
#include "kernel/arch/paging.hpp"
#include "kernel/arch/smp.hpp"
#include "kernel/cpu.hpp"
#include "kernel/irq.hpp"
#include "kernel/irq/ipi_drain.hpp"
#include "kernel/lock.hpp"
#include "kernel/log.hpp"
#include "kernel/mm/kasan.hpp"
#include "kernel/mm/memory.hpp"
#include "kernel/mm/new.hpp"
#include "kernel/mm/vm.hpp"
#include "kernel/patch.hpp"
#include "kernel/task.hpp"
#include "kernel/task/debug_session.hpp"
#include "kernel/types.hpp"
#include "kernel/ucontext.hpp"
#include <atomic>

KLOG_MODULE(kernel);
namespace SMP
{

irq::registration *tlb_registration;
irq::registration *call_registration;
irq::registration *call_soft_registration;

namespace
{
constexpr u32 max_call_operations_per_softirq_batch = 16;
constexpr u32 max_msi_drain_polls = 1'000'000;
constexpr u32 cache_line_size = 64;
// Requests to one CPU are coalesced while pending. A full reload can
// acknowledge any combination of page-range requests without losing one.
struct alignas(cache_line_size) tlb_request_slot
{
    lock::spinlock_t lock;
    u64 requested = 0;
    std::atomic<u64> acknowledged{0};
    u64 address = 0;
    u64 pages = 0;
    const memory::vm::info_t *target_mm = nullptr;
};
tlb_request_slot tlb_requests[arch::cpu::max_cpu_support]{};
constexpr u64 max_invlpg_pages = 32;

void invalidate_tlb(u64 address, u64 pages, const memory::vm::info_t *target_mm)
{
    auto &owner = cpu::current();
    if (target_mm != nullptr)
    {
        // If this CPU already switched away from target_mm, info_t::load()
        // will observe the incremented tlb_generation_ and flush on re-entry.
        if (owner.active_mm != target_mm)
            return;
        if (pages > 0 && pages <= max_invlpg_pages)
        {
            for (u64 i = 0; i < pages; ++i)
                __asm__ __volatile__("invlpg (%0)" : : "r"(address + i * memory::page_size) : "memory");
            return;
        }
        if (arch::paging::pcid_enabled() && arch::paging::invpcid_enabled())
        {
            const u16 pcid = target_mm->pcid_for_cpu(owner.id(), owner.pcid_generation);
            if (pcid != 0)
            {
                arch::paging::invpcid_single_context(pcid);
                return;
            }
        }
        arch::paging::page_table_t::reload();
        return;
    }

    if (arch::paging::pcid_enabled())
    {
        // Kernel mappings are non-global and may be cached under any PCID.
        if (arch::paging::invpcid_enabled())
        {
            arch::paging::invpcid_all_nonglobal();
        }
        else
        {
            owner.pcid_generation++;
            owner.next_pcid = 1;
            arch::paging::page_table_t::reload();
        }
        return;
    }

    if (pages == 0 || pages > max_invlpg_pages)
    {
        arch::paging::page_table_t::reload();
    }
    else
    {
        for (u64 i = 0; i < pages; ++i)
            __asm__ __volatile__("invlpg (%0)" : : "r"(address + i * memory::page_size) : "memory");
    }
}

void service_tlb_requests()
{
    auto &slot = tlb_requests[cpu::current().id()];
    uctx::RawSpinLockUninterruptibleContext guard(slot.lock);
    if (slot.acknowledged.load(std::memory_order_relaxed) == slot.requested)
        return;
    invalidate_tlb(slot.address, slot.pages, slot.target_mm);
    slot.acknowledged.store(slot.requested, std::memory_order_release);
}

std::atomic<u64> requested_debug_sync_generation{0};
std::atomic<u64> acknowledged_debug_sync_generation[arch::cpu::max_cpu_support]{};
std::atomic_bool panic_stop_ready{false};
std::atomic_bool panic_stop_requested_flag{false};
std::atomic<u64> smp_patch_barrier_arrived{0};
std::atomic_bool smp_patch_barrier_released{false};
static_assert(std::atomic_bool::is_always_lock_free);

[[gnu::noinline]] void ap_wait_patch_barrier() noexcept
{
    const bool irq_enabled = arch::idt::save_and_disable();
    smp_patch_barrier_arrived.fetch_add(1, std::memory_order_release);
    while (!smp_patch_barrier_released.load(std::memory_order_acquire))
    {
        if (panic_stop_requested_flag.load(std::memory_order_acquire))
            for (;;)
                cpu_pause();
        cpu_pause();
    }
    arch::patch::serialize_pipeline();
    if (irq_enabled)
        arch::idt::enable();
}

[[gnu::noinline]] void bsp_run_patch_barrier() noexcept
{
    const u64 expected_aps = arch::cpu::count() > 0 ? arch::cpu::count() - 1 : 0;
    while (smp_patch_barrier_arrived.load(std::memory_order_acquire) < expected_aps)
    {
        if (panic_stop_requested_flag.load(std::memory_order_acquire))
            for (;;)
                cpu_pause();
        cpu_pause();
    }
    const bool irq_enabled = arch::idt::save_and_disable();
    ::cpu::mark_all_initialized();
    kernel::patch::commit_smp_ready();
    smp_patch_barrier_released.store(true, std::memory_order_release);
    if (irq_enabled)
        arch::idt::enable();
}

struct alignas(cache_line_size) panic_stop_snapshot
{
    std::atomic<u64> valid{0};
    std::atomic<u64> cpu_id{0};
    std::atomic<u64> vector{0};
    std::atomic<u64> error_code{0};
    std::atomic<u64> rip{0};
    std::atomic<u64> cs{0};
    std::atomic<u64> rflags{0};
    std::atomic<u64> rsp{0};
};

static_assert(sizeof(panic_stop_snapshot) == cache_line_size);
static_assert(std::atomic<u64>::is_always_lock_free);

panic_stop_snapshot panic_stop_snapshots[arch::cpu::max_cpu_support]{};

/// Keep each target CPU's drain state on its own cache line. Different route
/// teardowns may drain different CPUs concurrently, so packed per-CPU arrays
/// make unrelated requests invalidate one another's cache lines.
struct alignas(cache_line_size) msi_drain_slot
{
    std::atomic<u64> requested_generation{0};
    std::atomic<u64> acknowledged_generation{0};
    std::atomic<u8> requested_vector{0};
    std::atomic<bool> quarantined{false};
    std::atomic_flag operation_lock = ATOMIC_FLAG_INIT;
};

static_assert(alignof(msi_drain_slot) == cache_line_size);
static_assert(sizeof(msi_drain_slot) % cache_line_size == 0);

msi_drain_slot msi_drain_slots[arch::cpu::max_cpu_support]{};

void drain_call_cpu_queue(u64) noexcept
{
    auto &cpu = cpu::current();
    cpu::call_cpu_operation_t operation;
    const bool budget_exhausted = irq::detail::drain_bounded_interrupt_work(
        max_call_operations_per_softirq_batch, operation,
        [&cpu](auto &dequeued) { return cpu.try_dequeue_call_cpu(dequeued); },
        [](const auto &dequeued) { dequeued.func(dequeued.data); });
    if (budget_exhausted)
        irq::raise_soft_irq(irq::soft_vector::high_task);
}

NoReturn NAOS_KASAN_NOSAN __attribute__((noinline)) void stop_cpu_for_fatal_ipi(const regs_t *regs) noexcept
{
    arch::idt::disable();
    const u32 id = arch::cpu::current_kasan_id();
    if (id < arch::cpu::max_cpu_support && regs != nullptr)
    {
        auto &snapshot = panic_stop_snapshots[id];
        snapshot.valid.store(0, std::memory_order_relaxed);
        snapshot.cpu_id.store(id, std::memory_order_relaxed);
        snapshot.vector.store(regs->vector, std::memory_order_relaxed);
        snapshot.error_code.store(regs->error_code, std::memory_order_relaxed);
        snapshot.rip.store(regs->rip, std::memory_order_relaxed);
        snapshot.cs.store(regs->cs, std::memory_order_relaxed);
        snapshot.rflags.store(regs->rflags, std::memory_order_relaxed);
        snapshot.rsp.store((regs->cs & 3) == 3 ? regs->rsp : 0, std::memory_order_relaxed);
        snapshot.valid.store(1, std::memory_order_release);
    }
    arch::APIC::local_EOI(static_cast<u8>(regs == nullptr ? 0 : regs->vector));
    for (;;)
        cpu_pause();
}
} // namespace

irq::request_result flush_tlb_irq(const irq::interrupt_info *, u64) noexcept
{
    const u32 id = cpu::current().id();
    service_tlb_requests();
    const auto debug_gen = requested_debug_sync_generation.load(std::memory_order_acquire);
    if (acknowledged_debug_sync_generation[id].load(std::memory_order_relaxed) < debug_gen)
    {
        task::sync_debug_registers_for_thread(task::current());
        acknowledged_debug_sync_generation[id].store(debug_gen, std::memory_order_release);
    }
    return irq::request_result::ok;
}

NAOS_KASAN_NOSAN __attribute__((noinline)) irq::request_result ipi_call(const irq::interrupt_info *info, u64) noexcept
{
    if (panic_stop_requested_flag.load(std::memory_order_acquire))
        stop_cpu_for_fatal_ipi(info == nullptr ? nullptr : static_cast<const regs_t *>(info->regs));

    // IPI_call is vector 250, above the timer priority class. Keep this hard
    // handler constant-time so a busy cross-CPU queue cannot starve local
    // timer delivery; bounded queue work runs through high_task after EOI.
    irq::raise_soft_irq(irq::soft_vector::high_task);
    return irq::request_result::ok;
}

void init()
{
    if (cpu::current().is_bsp())
    {
        KLOG_INFO("SMP init");
    }
    arch::SMP::init();
    if (!cpu::current().is_bsp())
    {
        ap_wait_patch_barrier();
        while (!panic_stop_ready.load(std::memory_order_acquire))
        {
            if (panic_stop_requested_flag.load(std::memory_order_acquire))
                for (;;)
                    cpu_pause();
            cpu_pause();
        }
    }

    if (cpu::current().is_bsp())
    {
        bsp_run_patch_barrier();
        kernel::patch::log_summary();
        tlb_registration = memory::New<irq::registration>(memory::KernelAllocatorV);
        call_registration = memory::New<irq::registration>(memory::KernelAllocatorV);
        *tlb_registration = irq::register_handler(irq::hard_vector::IPI_tlb, irq::hard_handler::bind<&flush_tlb_irq>());
        *call_registration = irq::register_handler(irq::hard_vector::IPI_call, irq::hard_handler::bind<&ipi_call>());
        call_soft_registration = memory::New<irq::registration>(memory::KernelAllocatorV);
        *call_soft_registration =
            irq::register_soft_handler(irq::soft_vector::high_task, irq::soft_handler::bind<&drain_call_cpu_queue>());
        panic_stop_ready.store(true, std::memory_order_release);
        if (panic_stop_requested_flag.load(std::memory_order_acquire))
        {
            arch::APIC::local_post_IPI_all_notself(irq::hard_vector::IPI_call);
            for (;;)
                cpu_pause();
        }
    }
}

NAOS_KASAN_NOSAN __attribute__((noinline)) void panic_stop_other_cpus() noexcept
{
    panic_stop_requested_flag.store(true, std::memory_order_release);
    if (!panic_stop_ready.load(std::memory_order_acquire))
        return;
    arch::APIC::local_post_IPI_all_notself(irq::hard_vector::IPI_call);
}

NAOS_KASAN_NOSAN bool panic_stop_requested() noexcept
{
    return panic_stop_requested_flag.load(std::memory_order_acquire);
}

void flush_tlb(u64 mask, u64 address, u64 pages, const memory::vm::info_t *target_mm)
{
    if (mask == 0)
        return;
    // Pin the issuing CPU throughout this operation. When faults on two CPUs
    // request shootdowns with interrupts disabled, each can acknowledge the
    // other's pending request directly, without enabling nested IRQ delivery.
    uctx::UninterruptibleContext interrupts;
    const u32 current_id = cpu::current().id();
    u64 generations[arch::cpu::max_cpu_support]{};
    u64 remote_count = 0;
    if (mask & (1ul << current_id))
        invalidate_tlb(address, pages, target_mm);
    for (u32 id = 0; id < cpu::count(); ++id)
    {
        if (id == current_id || !(mask & (1ul << id)))
            continue;
        auto &slot = tlb_requests[id];
        {
            uctx::RawSpinLockContext guard(slot.lock);
            if (slot.requested != slot.acknowledged.load(std::memory_order_acquire))
            {
                slot.pages = 0;
                if (slot.target_mm != target_mm)
                    slot.target_mm = nullptr;
            }
            else
            {
                slot.address = address;
                slot.pages = pages;
                slot.target_mm = target_mm;
            }
            generations[id] = ++slot.requested;
        }
        ++remote_count;
        arch::APIC::local_post_IPI_mask(irq::hard_vector::IPI_tlb, arch::cpu::get(id).get_apic_id());
    }
    memory::record_tlb_shootdown(remote_count);
    for (u32 id = 0; id < cpu::count(); ++id)
    {
        if (generations[id] == 0)
            continue;
        while (tlb_requests[id].acknowledged.load(std::memory_order_acquire) < generations[id])
        {
            service_tlb_requests();
            cpu_pause();
        }
    }
}

void flush_all_tlb() { flush_tlb(~u64{0}, 0, 0, nullptr); }

void sync_all_debug_registers()
{
    const u32 current_id = cpu::current().id();
    {
        uctx::UninterruptibleContext guard;
        task::sync_debug_registers_for_thread(task::current());
    }
    const u64 generation = requested_debug_sync_generation.fetch_add(1, std::memory_order_acq_rel) + 1;
    acknowledged_debug_sync_generation[current_id].store(generation, std::memory_order_release);
    if (cpu::count() <= 1)
        return;
    arch::APIC::local_post_IPI_all_notself(irq::hard_vector::IPI_tlb);
    for (u32 id = 0; id < cpu::count(); ++id)
    {
        if (id == current_id)
            continue;
        while (acknowledged_debug_sync_generation[id].load(std::memory_order_acquire) < generation)
            cpu_pause();
    }
}

void reschedule_cpu(u32 cpuid)
{
    arch::APIC::local_post_IPI_mask(irq::hard_vector::IPI_reschedule, arch::cpu::get(cpuid).get_apic_id());
}

void call_cpu(u32 cpuid, cpu::call_cpu_func_t call_func, u64 user_data)
{
    auto &cpu = cpu::get(cpuid);
    const cpu::call_cpu_operation_t operation{call_func, user_data};
    for (;;)
    {
        const auto result = cpu.enqueue_call_cpu(operation);
        if (result != cpu::call_cpu_enqueue_result::full)
        {
            if (result == cpu::call_cpu_enqueue_result::queued_needs_ipi)
                arch::APIC::local_post_IPI_mask(irq::hard_vector::IPI_call, arch::cpu::get(cpuid).get_apic_id());
            return;
        }
        cpu_pause();
    }
}

bool drain_msi_vector(u32 cpuid, u8 vector)
{
    constexpr u8 first_msi_vector = irq::vector_pool::first_msi_vector;
    if (cpuid >= arch::cpu::count() || vector < first_msi_vector ||
        (cpuid == arch::cpu::id() && !arch::idt::is_enable()))
        return false;
    auto &slot = msi_drain_slots[cpuid];
    if (slot.quarantined.load(std::memory_order_acquire))
        return false;

    auto &operation_lock = slot.operation_lock;
    u32 lock_polls = 0;
    while (operation_lock.test_and_set(std::memory_order_acquire))
    {
        if (++lock_polls == max_msi_drain_polls)
            return false;
        cpu_pause();
    }

    if (slot.quarantined.load(std::memory_order_acquire))
    {
        operation_lock.clear(std::memory_order_release);
        return false;
    }

    const u64 apic_id = arch::cpu::get(cpuid).get_apic_id();
    if (apic_id > 0xff)
    {
        operation_lock.clear(std::memory_order_release);
        return false;
    }

    slot.requested_vector.store(vector, std::memory_order_relaxed);
    u64 generation = slot.requested_generation.load(std::memory_order_relaxed) + 1;
    if (generation == 0)
        generation = 1;
    slot.requested_generation.store(generation, std::memory_order_release);
    arch::APIC::local_post_IPI_mask(irq::hard_vector::interrupt_drain, apic_id);

    u32 acknowledgement_polls = 0;
    while (slot.acknowledged_generation.load(std::memory_order_acquire) != generation)
    {
        if (++acknowledgement_polls == max_msi_drain_polls)
        {
            // An IPI may still arrive later. Never reuse this CPU's generation
            // slot after timing out, or a delayed handler could acknowledge a
            // different vector's drain request.
            slot.quarantined.store(true, std::memory_order_release);
            operation_lock.clear(std::memory_order_release);
            return false;
        }
        cpu_pause();
    }

    operation_lock.clear(std::memory_order_release);
    return true;
}

void handle_interrupt_drain_ipi()
{
    const u32 cpuid = arch::cpu::id();
    if (cpuid >= arch::cpu::max_cpu_support)
        return;
    auto &slot = msi_drain_slots[cpuid];
    const u64 generation = slot.requested_generation.load(std::memory_order_acquire);
    if (generation == 0 || slot.acknowledged_generation.load(std::memory_order_relaxed) == generation)
        return;

    const u8 vector = slot.requested_vector.load(std::memory_order_relaxed);
    for (u32 polls = 0; polls < max_msi_drain_polls; ++polls)
    {
        arch::idt::enable();
        const bool pending = arch::APIC::local_vector_pending_or_in_service(vector);
        arch::idt::disable();
        if (!pending && !arch::APIC::local_vector_pending_or_in_service(vector))
        {
            slot.acknowledged_generation.store(generation, std::memory_order_release);
            return;
        }
        cpu_pause();
    }
}

} // namespace SMP
