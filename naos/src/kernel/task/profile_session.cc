#include "kernel/task/profile_session.hpp"
#include "kernel/arch/cpu.hpp"
#include "kernel/arch/klib.hpp"
#include "kernel/arch/paging.hpp"
#include "kernel/cpu.hpp"
#include "kernel/mm/memory.hpp"
#include "kernel/mm/new.hpp"
#include "kernel/mm/vm.hpp"
#include "kernel/smp.hpp"
#include "kernel/task.hpp"
#include "kernel/timer.hpp"
#include "kernel/ucontext.hpp"

namespace task
{
namespace
{
std::atomic<u32> active_profile_sessions{0};
byte per_cpu_stack_scratch[arch::cpu::max_cpu_support][NA_PERF_MAX_USER_STACK_BYTES];

void free_profile_ring(byte *ptr) noexcept
{
    if (ptr != nullptr)
        memory::MemoryAllocatorV->deallocate(ptr);
}

inline u64 read_cr3() noexcept
{
    u64 cr3 = 0;
    __asm__ __volatile__("movq %%cr3, %0" : "=r"(cr3));
    return cr3;
}

bool translate_user_va_nofault(u64 cr3_phys, u64 va, const byte *&out_kva, u64 &out_page_remain) noexcept
{
    if (!is_user_space_pointer(va))
        return false;
    auto *pml4 = static_cast<arch::paging::pml4t *>(memory::pa2va(phy_addr_t::from(cr3_phys & ~0xFFFULL)));
    const u64 pml4_idx = (va >> 39) & 0x1FFULL;
    auto &pml4e = (*pml4)[pml4_idx];
    if (!pml4e.is_present() || !pml4e.is_user_mode())
        return false;

    auto &pdpt = pml4e.next();
    const u64 pdpt_idx = (va >> 30) & 0x1FFULL;
    auto &pdpte = pdpt[pdpt_idx];
    if (!pdpte.is_present() || !pdpte.is_user_mode())
        return false;
    if (pdpte.is_big_page())
    {
        const u64 off = va & ((1ULL << 30) - 1);
        out_kva = static_cast<const byte *>(pdpte.get_addr()) + off;
        out_page_remain = (1ULL << 30) - off;
        return true;
    }

    auto &pdt = pdpte.next();
    const u64 pd_idx = (va >> 21) & 0x1FFULL;
    auto &pde = pdt[pd_idx];
    if (!pde.is_present() || !pde.is_user_mode())
        return false;
    if (pde.is_big_page())
    {
        const u64 off = va & ((1ULL << 21) - 1);
        out_kva = static_cast<const byte *>(pde.get_addr()) + off;
        out_page_remain = (1ULL << 21) - off;
        return true;
    }

    auto &pt = pde.next();
    const u64 pt_idx = (va >> 12) & 0x1FFULL;
    auto &pte = pt[pt_idx];
    if (!pte.is_present() || !pte.is_user_mode())
        return false;

    const u64 off = va & 0xFFFULL;
    out_kva = static_cast<const byte *>(pte.get_addr()) + off;
    out_page_remain = memory::page_size - off;
    return true;
}

u16 copy_user_stack_nofault(u64 start_va, u32 max_bytes, byte *dst, bool &truncated) noexcept
{
    truncated = false;
    if (max_bytes == 0 || !is_user_space_pointer(start_va))
        return 0;
    if (max_bytes > NA_PERF_MAX_USER_STACK_BYTES)
        max_bytes = NA_PERF_MAX_USER_STACK_BYTES;

    const u64 cr3 = read_cr3();
    u32 copied = 0;
    while (copied < max_bytes)
    {
        const u64 cur_va = start_va + copied;
        if (cur_va < start_va || !is_user_space_pointer(cur_va))
        {
            truncated = true;
            break;
        }
        const byte *kva = nullptr;
        u64 avail = 0;
        if (!translate_user_va_nofault(cr3, cur_va, kva, avail))
        {
            truncated = true;
            break;
        }
        u64 chunk = max_bytes - copied;
        if (chunk > avail)
            chunk = avail;
        memcpy(dst + copied, kva, chunk);
        copied += static_cast<u32>(chunk);
    }
    return static_cast<u16>(copied);
}

u16 unwind_kernel_fp(const thread_t &thread, const regs_t &regs, u16 max_frames, u64 *out_pcs, bool &truncated) noexcept
{
    truncated = false;
    if (max_frames == 0)
        return 0;
    if (max_frames > NA_PERF_MAX_KERNEL_FRAMES)
        max_frames = NA_PERF_MAX_KERNEL_FRAMES;

    u16 count = 0;
    out_pcs[count++] = regs.rip;

    const u64 stack_top = reinterpret_cast<u64>(thread.kernel_stack_top);
    const u64 stack_bottom = stack_top > memory::kernel_stack_size ? stack_top - memory::kernel_stack_size : 0;
    if (stack_bottom == 0 || stack_top <= stack_bottom + 16)
        return count;

    u64 rbp = regs.rbp;
    while (count < max_frames)
    {
        if ((rbp & 0x7ULL) != 0 || rbp < stack_bottom || rbp > stack_top - 16)
            break;
        const auto *frame = reinterpret_cast<const u64 *>(rbp);
        const u64 next_rbp = frame[0];
        const u64 ret_ip = frame[1];
        if (ret_ip == 0 || is_user_space_pointer(ret_ip))
            break;
        out_pcs[count++] = ret_ip;
        if (next_rbp <= rbp)
            break;
        rbp = next_rbp;
    }
    if (count == max_frames && (rbp & 0x7ULL) == 0 && rbp >= stack_bottom && rbp <= stack_top - 16)
    {
        const auto *frame = reinterpret_cast<const u64 *>(rbp);
        if (frame[0] > rbp && frame[1] != 0 && !is_user_space_pointer(frame[1]))
            truncated = true;
    }
    return count;
}

void write_ring_bytes(byte *ring, u32 cap, u32 &tail, const void *src, u32 len) noexcept
{
    const auto *p = static_cast<const byte *>(src);
    const u32 first = (len <= cap - tail) ? len : (cap - tail);
    memcpy(ring + tail, p, first);
    if (len > first)
        memcpy(ring, p + first, len - first);
    tail = (tail + len) % cap;
}

void read_ring_bytes(const byte *ring, u32 cap, u32 pos, void *dst, u32 len) noexcept
{
    auto *p = static_cast<byte *>(dst);
    const u32 first = (len <= cap - pos) ? len : (cap - pos);
    memcpy(p, ring + pos, first);
    if (len > first)
        memcpy(p + first, ring, len - first);
}
} // namespace

profile_session_state::profile_session_state(handle_t<image_lease> l, u64 pid, u64 exec_gen, u64 map_gen, u32 hz,
                                             u64 deadline, u8 modes, u32 stack_bytes, u16 kframes)
    : lease(std::move(l))
    , target_pid(pid)
    , target_exec(exec_gen)
    , target_mapping_gen(map_gen)
    , sample_hz(hz == 0 ? 99 : (hz > max_sample_hz ? max_sample_hz : hz))
    , period_ns(1'000'000'000ULL / sample_hz)
    , deadline_ns(deadline)
    , mode_mask(modes)
    , user_stack_bytes(stack_bytes > NA_PERF_MAX_USER_STACK_BYTES ? NA_PERF_MAX_USER_STACK_BYTES : stack_bytes)
    , kernel_max_frames(kframes > NA_PERF_MAX_KERNEL_FRAMES ? NA_PERF_MAX_KERNEL_FRAMES : kframes)
{
    ring = static_cast<byte *>(memory::MemoryAllocatorV->allocate(ring_bytes, 64));
    if (ring != nullptr)
        ring_deleter = &free_profile_ring;
}

void profile_session_state::discard_ring_locked() noexcept
{
    ring_head = 0;
    ring_tail = 0;
    ring_used = 0;
    queued_records = 0;
}

u32 profile_session_state::peek_next_record_size_locked() const noexcept
{
    if (ring == nullptr || queued_records == 0 || ring_used < sizeof(u32))
        return 0;
    u32 rec_size = 0;
    read_ring_bytes(ring, ring_bytes, ring_head, &rec_size, sizeof(rec_size));
    return rec_size;
}

bool profile_session_state::push_record_locked(const na_perf_sample_header_v1_t &hdr, const u64 *kernel_pcs,
                                               const byte *user_stack) noexcept
{
    if (ring == nullptr || hdr.record_size > ring_bytes - ring_used)
        return false;
    const u32 hdr_bytes = sizeof(hdr);
    const u32 kpc_bytes = static_cast<u32>(hdr.kernel_frames) * sizeof(u64);
    const u32 ustack_bytes = hdr.user_stack_bytes;
    const u32 payload_bytes = hdr_bytes + kpc_bytes + ustack_bytes;
    if (payload_bytes > hdr.record_size)
        return false;

    write_ring_bytes(ring, ring_bytes, ring_tail, &hdr, hdr_bytes);
    if (kpc_bytes > 0)
        write_ring_bytes(ring, ring_bytes, ring_tail, kernel_pcs, kpc_bytes);
    if (ustack_bytes > 0)
        write_ring_bytes(ring, ring_bytes, ring_tail, user_stack, ustack_bytes);
    const u32 pad = hdr.record_size - payload_bytes;
    if (pad > 0)
    {
        const u64 zero = 0;
        write_ring_bytes(ring, ring_bytes, ring_tail, &zero, pad);
    }
    ring_used += hdr.record_size;
    ++queued_records;
    return true;
}

bool profile_session_state::pop_record_locked(byte *dst, u32 dst_cap, u32 &out_size) noexcept
{
    out_size = 0;
    const u32 rec_size = peek_next_record_size_locked();
    if (rec_size == 0 || rec_size > ring_used)
        return false;
    if (rec_size > dst_cap)
    {
        out_size = rec_size;
        return false;
    }
    read_ring_bytes(ring, ring_bytes, ring_head, dst, rec_size);
    ring_head = (ring_head + rec_size) % ring_bytes;
    ring_used -= rec_size;
    --queued_records;
    out_size = rec_size;
    return true;
}

void profile_session_state::stop_production(u8 terminal_state, u8 reason, bool discard_queue) noexcept
{
    uctx::RawSpinLockUninterruptibleContext guard(lock);
    if (state.load(std::memory_order_acquire) == NA_PERF_STATE_ACTIVE)
    {
        stop_reason.store(reason, std::memory_order_release);
        state.store(terminal_state, std::memory_order_release);
        if (discard_queue)
            discard_ring_locked();
        if (owner_object != nullptr)
            owner_object->notify_readiness();
    }
    else if (terminal_state == NA_PERF_STATE_REVOKED)
    {
        state.store(NA_PERF_STATE_REVOKED, std::memory_order_release);
        if (discard_queue)
            discard_ring_locked();
        if (owner_object != nullptr)
            owner_object->notify_readiness();
    }
}

namespace
{
void profile_update_slot_ipi(u64) noexcept { profile_update_current_cpu_slot(); }
} // namespace

void profile_notify_sessions_changed() noexcept
{
    if (!cpu::current_is_initialized())
        return;
    const u32 current = cpu::current().id();
    const u32 count = static_cast<u32>(cpu::count());
    for (u32 id = 0; id < count && id < arch::cpu::max_cpu_support; ++id)
    {
        if (cpu::get_if_initialized(id) == nullptr)
            continue;
        if (id == current)
            profile_update_current_cpu_slot();
        else
            SMP::call_cpu(id, &profile_update_slot_ipi, 0);
    }
}

void profile_update_current_cpu_slot() noexcept
{
    if (!cpu::current_is_initialized())
        return;
    if (active_profile_sessions.load(std::memory_order_acquire) == 0)
    {
        timer::set_profile_deadline(0, false);
        return;
    }
    auto *thread = task::current();
    if (thread == nullptr || thread->process == nullptr)
    {
        timer::set_profile_deadline(0, false);
        return;
    }
    auto *session = thread->process->profile_session_irq.load(std::memory_order_acquire);
    if (session == nullptr)
    {
        timer::set_profile_deadline(0, false);
        return;
    }
    const u32 cpu_id = arch::cpu::current().get_id();
    if (cpu_id >= arch::cpu::max_cpu_support)
        return;
    if (!session->lock.try_lock())
        return;
    const bool active =
        session->active_for_production() && session->cpu_allowed(cpu_id) && session->tid_allowed(thread->tid);
    u64 next = 0;
    if (active)
    {
        const u64 now = timer::get_high_resolution_time_ns();
        if (session->next_cpu_sample_ns[cpu_id] == 0)
            session->next_cpu_sample_ns[cpu_id] = now + session->period_ns;
        next = session->next_cpu_sample_ns[cpu_id];
    }
    session->lock.unlock();
    timer::set_profile_deadline(next, active && next != 0);
}

void profile_register_active() noexcept
{
    active_profile_sessions.fetch_add(1, std::memory_order_acq_rel);
    profile_notify_sessions_changed();
}

void profile_unregister_active() noexcept
{
    active_profile_sessions.fetch_sub(1, std::memory_order_acq_rel);
    profile_notify_sessions_changed();
}

bool profile_sampling_active() noexcept { return active_profile_sessions.load(std::memory_order_acquire) != 0; }

u64 profile_timer_sample(const regs_t *regs, u64 now_ns) noexcept
{
    if (active_profile_sessions.load(std::memory_order_acquire) == 0 || regs == nullptr)
        return 0;
    if (!arch::cpu::has_init())
        return 0;
    const u32 cpu_id = arch::cpu::current().get_id();
    if (cpu_id >= arch::cpu::max_cpu_support)
        return 0;

    auto *thread = task::current();
    if (thread == nullptr || thread->process == nullptr)
        return 0;
    auto *proc = thread->process;
    auto *session = proc->profile_session_irq.load(std::memory_order_acquire);
    if (session == nullptr)
        return 0;

    if (!session->lock.try_lock())
    {
        session->dropped_samples.fetch_add(1, std::memory_order_relaxed);
        u64 next = session->next_cpu_sample_ns[cpu_id];
        if (next == 0)
            next = now_ns + session->period_ns;
        return next;
    }

    const auto unlock = [&]() { session->lock.unlock(); };

    if (session->state.load(std::memory_order_acquire) != NA_PERF_STATE_ACTIVE)
    {
        unlock();
        return 0;
    }
    if (!session->lease || session->lease->revoked.load(std::memory_order_acquire))
    {
        session->stop_reason.store(NA_PERF_STOP_REVOKED, std::memory_order_release);
        session->state.store(NA_PERF_STATE_REVOKED, std::memory_order_release);
        session->discard_ring_locked();
        if (session->owner_object != nullptr)
            session->owner_object->notify_readiness();
        unlock();
        return 0;
    }
    if (!session->lease->active())
    {
        session->stop_reason.store(NA_PERF_STOP_LEASE_EXPIRED, std::memory_order_release);
        session->state.store(NA_PERF_STATE_REVOKED, std::memory_order_release);
        session->discard_ring_locked();
        if (session->owner_object != nullptr)
            session->owner_object->notify_readiness();
        unlock();
        return 0;
    }
    if (session->deadline_ns != 0 && now_ns >= session->deadline_ns)
    {
        session->stop_reason.store(NA_PERF_STOP_DURATION, std::memory_order_release);
        session->state.store(NA_PERF_STATE_STOPPED, std::memory_order_release);
        if (session->owner_object != nullptr)
            session->owner_object->notify_readiness();
        unlock();
        return 0;
    }
    if (proc->exec_generation.load(std::memory_order_acquire) != session->target_exec)
    {
        session->stop_reason.store(NA_PERF_STOP_EXEC, std::memory_order_release);
        session->state.store(NA_PERF_STATE_STOPPED, std::memory_order_release);
        if (session->owner_object != nullptr)
            session->owner_object->notify_readiness();
        unlock();
        return 0;
    }
    if (proc->mm_info != nullptr)
    {
        auto *vm_info = static_cast<memory::vm::info_t *>(proc->mm_info);
        if (vm_info->vma().mapping_generation_locked() != session->target_mapping_gen)
        {
            session->stop_reason.store(NA_PERF_STOP_MAPPING_CHANGED, std::memory_order_release);
            session->state.store(NA_PERF_STATE_STOPPED, std::memory_order_release);
            if (session->owner_object != nullptr)
                session->owner_object->notify_readiness();
            unlock();
            return 0;
        }
    }

    u64 next = session->next_cpu_sample_ns[cpu_id];
    if (next == 0)
        next = now_ns;
    if (now_ns < next)
    {
        unlock();
        return next;
    }
    // Advance on the absolute period grid; if more than one period was
    // missed, catch up to now + period instead of bursting.
    next += session->period_ns;
    if (next <= now_ns)
        next = now_ns + session->period_ns;
    session->next_cpu_sample_ns[cpu_id] = next;

    const bool is_kernel = (regs->cs & 0x3ULL) == 0;
    const u8 mode_bit = is_kernel ? NA_PERF_MODE_KERNEL : NA_PERF_MODE_USER;
    if ((session->mode_mask & mode_bit) == 0 || !session->cpu_allowed(cpu_id) || !session->tid_allowed(thread->tid))
    {
        unlock();
        return next;
    }

    na_perf_sample_header_v1_t hdr{};
    hdr.version = NA_PERF_SAMPLE_VERSION;
    hdr.time_ns = now_ns;
    hdr.tid = thread->tid;
    hdr.cpu = cpu_id;
    hdr.exec_generation = session->target_exec;
    hdr.mapping_generation = session->target_mapping_gen;

    u64 kernel_pcs[NA_PERF_MAX_KERNEL_FRAMES]{};
    bool k_trunc = false;
    bool u_trunc = false;

    if (!is_kernel)
    {
        hdr.flags |= NA_PERF_SAMPLE_FLAG_HAS_USER_REGS;
        hdr.user_rip = regs->rip;
        hdr.user_rsp = regs->rsp;
        hdr.user_rbp = regs->rbp;
        hdr.user_rbx = regs->rbx;
        hdr.user_r12 = regs->r12;
        hdr.user_r13 = regs->r13;
        hdr.user_r14 = regs->r14;
        hdr.user_r15 = regs->r15;
        hdr.user_stack_addr = regs->rsp;
        if (session->user_stack_bytes > 0)
        {
            hdr.user_stack_bytes =
                copy_user_stack_nofault(regs->rsp, session->user_stack_bytes, per_cpu_stack_scratch[cpu_id], u_trunc);
        }
    }
    else
    {
        hdr.flags |= NA_PERF_SAMPLE_FLAG_KERNEL_MODE;
        if (session->kernel_max_frames > 0)
            hdr.kernel_frames = unwind_kernel_fp(*thread, *regs, session->kernel_max_frames, kernel_pcs, k_trunc);
        else
        {
            kernel_pcs[0] = regs->rip;
            hdr.kernel_frames = 1;
        }

        if (thread->in_syscall.load(std::memory_order_acquire) && thread->kernel_stack_top != nullptr)
        {
            const auto *sregs =
                reinterpret_cast<const regs_t *>(static_cast<const byte *>(thread->kernel_stack_top) - sizeof(regs_t));
            if (sregs->vector == 256 && is_user_space_pointer(sregs->rcx))
            {
                hdr.flags |= NA_PERF_SAMPLE_FLAG_SYSCALL_ANCHOR | NA_PERF_SAMPLE_FLAG_HAS_USER_REGS;
                hdr.user_rip = sregs->rcx;
                hdr.user_rsp = sregs->rsp;
                hdr.user_rbp = sregs->rbp;
                hdr.user_rbx = sregs->rbx;
                hdr.user_r12 = sregs->r12;
                hdr.user_r13 = sregs->r13;
                hdr.user_r14 = sregs->r14;
                hdr.user_r15 = sregs->r15;
                hdr.user_stack_addr = sregs->rsp;
                if (session->user_stack_bytes > 0)
                {
                    hdr.user_stack_bytes = copy_user_stack_nofault(sregs->rsp, session->user_stack_bytes,
                                                                   per_cpu_stack_scratch[cpu_id], u_trunc);
                }
            }
        }
    }

    if (k_trunc)
        hdr.flags |= NA_PERF_SAMPLE_FLAG_KERNEL_TRUNCATED;
    if (u_trunc)
        hdr.flags |= NA_PERF_SAMPLE_FLAG_USER_TRUNCATED;

    const u32 raw_bytes = sizeof(hdr) + static_cast<u32>(hdr.kernel_frames) * sizeof(u64) + hdr.user_stack_bytes;
    hdr.record_size = (raw_bytes + 7u) & ~7u;

    if (session->push_record_locked(hdr, kernel_pcs, per_cpu_stack_scratch[cpu_id]))
    {
        session->samples.fetch_add(1, std::memory_order_relaxed);
        timer::note_sampler_hit();
        if (k_trunc || u_trunc)
            session->truncated_samples.fetch_add(1, std::memory_order_relaxed);
        if (session->owner_object != nullptr)
            session->owner_object->notify_readiness();
    }
    else
    {
        session->dropped_samples.fetch_add(1, std::memory_order_relaxed);
    }
    unlock();
    return next;
}

bool detach_process_profile_session(process_t &process, profile_session_state *session) noexcept
{
    if (session == nullptr)
        return false;
    uctx::RawSpinLockUninterruptibleContext guard(process.thread_list_lock);
    if (process.profile_session_irq.load(std::memory_order_acquire) != session)
        return false;
    process.profile_session_irq.store(nullptr, std::memory_order_release);
    process.profile_session.reset();
    return true;
}

void stop_process_profile_session(process_t &process, u8 terminal_state, u8 reason, bool discard_queue)
{
    handle_t<profile_session_state> session;
    {
        uctx::RawSpinLockUninterruptibleContext guard(process.thread_list_lock);
        session = process.profile_session;
        if (session)
        {
            process.profile_session_irq.store(nullptr, std::memory_order_release);
            process.profile_session.reset();
        }
    }
    if (!session)
        return;
    session->stop_production(terminal_state, reason, discard_queue);
    profile_unregister_active();
}
} // namespace task
