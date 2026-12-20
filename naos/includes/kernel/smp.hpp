#pragma once
#include "cpu.hpp"
#include "kernel/common.hpp"
struct regs_t;
namespace SMP
{

void init();

/// tlb shutdown
void flush_all_tlb();
/// Invalidate a page range on the selected CPUs; zero pages means a full reload.
void flush_tlb(u64 mask, u64 address, u64 pages);

/// Synchronize x86-64 hardware debug registers (DR0-DR3/DR7) on all CPUs.
void sync_all_debug_registers();

void reschedule_cpu(u32 cpuid);

/// call per cpu function
void call_cpu(u32 cpuid, cpu::call_cpu_func_t, u64 user_data);

/// Request other initialized CPUs to save a minimal stop snapshot and halt.
/// This is a fatal-path broadcast and deliberately does not wait for replies.
void panic_stop_other_cpus() noexcept;
/// Read the fatal latch while a CPU is still in the AP startup barrier.
bool panic_stop_requested() noexcept;

/// Synchronize with the LAPIC that owns an MSI vector. The drain IPI has a
/// lower priority class than every allocatable MSI vector, and its handler
/// acknowledges only after the target has serviced any pending instance.
/// Returns false when the target/vector cannot participate; callers must
/// quarantine route resources on failure.
bool drain_msi_vector(u32 cpuid, u8 vector);

/// Called by the architecture interrupt exit path after EOI for the reserved
/// drain IPI. Not a general per-CPU callback interface.
void handle_interrupt_drain_ipi();

} // namespace SMP
