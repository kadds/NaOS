#include "kernel/cpu.hpp"
#include "kernel/arch/cpu.hpp"
#include "kernel/log.hpp"
#include "kernel/mm/new.hpp"
#include "kernel/task.hpp"
#include "kernel/timer.hpp"
#include "kernel/ucontext.hpp"
KLOG_MODULE(kernel);
namespace cpu
{
bool cpu_data_t::is_bsp() { return arch::cpu::get(smp_id).is_bsp(); }

u32 cpu_data_t::id() { return smp_id; }

void cpu_data_t::set_task(task::thread_t *task)
{
    arch::cpu::current().set_context(task->kernel_stack_top);
    current_task.store(task, std::memory_order_release);
}

call_cpu_enqueue_result cpu_data_t::enqueue_call_cpu(const call_cpu_operation_t &operation)
{
    uctx::RawSpinLockUninterruptibleContext ctx(call_cpu_queue_lock);
    if (call_cpu_queue_size == call_cpu_queue_capacity)
        return call_cpu_enqueue_result::full;

    const bool needs_ipi = call_cpu_queue_size == 0;
    call_cpu_queue[call_cpu_queue_tail] = operation;
    call_cpu_queue_tail = (call_cpu_queue_tail + 1) % call_cpu_queue_capacity;
    call_cpu_queue_size++;
    return needs_ipi ? call_cpu_enqueue_result::queued_needs_ipi : call_cpu_enqueue_result::queued;
}

bool cpu_data_t::try_dequeue_call_cpu(call_cpu_operation_t &operation)
{
    uctx::RawSpinLockUninterruptibleContext ctx(call_cpu_queue_lock);
    if (call_cpu_queue_size == 0)
        return false;

    operation = call_cpu_queue[call_cpu_queue_head];
    call_cpu_queue_head = (call_cpu_queue_head + 1) % call_cpu_queue_capacity;
    call_cpu_queue_size--;
    return true;
}

std::atomic_bool just_init{false};
DEFINE_STATIC_KEY_FALSE_FALLBACK(cpu_has_init_key);
DEFINE_STATIC_KEY_FALSE_FALLBACK(cpu_all_initialized_key);

NAOS_KASAN_NOSAN bool has_init_slow() noexcept { return just_init.load(std::memory_order_acquire); }

NAOS_KASAN_NOSAN bool current_is_initialized_slow() noexcept
{
    if (!just_init.load(std::memory_order_acquire))
        return false;
    return arch::cpu::current_user_data() != nullptr;
}

void mark_all_initialized() noexcept
{
    kernel::patch::static_key_enable(cpu_has_init_key);
    kernel::patch::static_key_enable(cpu_all_initialized_key);
}

NAOS_KASAN_NOSAN cpu_data_t &current() { return *(cpu_data_t *)arch::cpu::current_user_data(); }

void init()
{
    kassert(arch::cpu::current().get_user_data() == nullptr, "Arch cpu data must be empty");
    cpu_data_t *cpu = memory::New<cpu_data_t>(memory::KernelAllocatorV);
    arch::cpu::current().set_user_data(cpu);
    just_init = true;

    cpu->smp_id = arch::cpu::id();
    cpu->soft_irq_wait_queue = memory::New<task::wait_queue_t>(memory::KernelAllocatorV);
    const auto now_ns = timer::get_high_resolution_time_ns();
    cpu->metrics.last_account_time_ns.store(now_ns, std::memory_order_relaxed);
    cpu->metrics.sample_time_ns.store(now_ns, std::memory_order_relaxed);

    auto &c = arch::cpu::current();
    KLOG_DEBUG("[CPU{}] exception:{} interrupt:{} kernel:{} data: {}", c.get_id(), log::hex(c.get_exception_rsp()),
               log::hex(c.get_interrupt_rsp()), log::hex(c.get_kernel_rsp()), log::hex(cpu));
    cpu->initialized.store(true, std::memory_order_release);
}

u64 count() { return arch::cpu::count(); }

cpu_data_t &get(u32 id) { return *(cpu_data_t *)arch::cpu::get(id).get_user_data(); }

cpu_data_t *get_if_initialized(u32 id)
{
    if (id >= count())
        return nullptr;
    auto *data = static_cast<cpu_data_t *>(arch::cpu::get(id).get_user_data());
    return data && data->initialized.load(std::memory_order_acquire) ? data : nullptr;
}
} // namespace cpu
