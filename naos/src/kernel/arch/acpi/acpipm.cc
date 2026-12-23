#include "kernel/arch/acpi/acpipm.hpp"

#include "kernel/arch/acpi/acpi.hpp"
#include "kernel/arch/io.hpp"
#include "kernel/arch/paging.hpp"
#include "kernel/mm/memory.hpp"
#include "kernel/mm/new.hpp"
#include "kernel/mm/vm.hpp"
#include "kernel/time/unsigned_math.hpp"
#include "kernel/ucontext.hpp"

namespace arch::device::ACPI
{
namespace
{
constexpr u64 input_frequency_hz = 3'579'545;
constexpr u32 counter_mask_24 = (1u << 24) - 1;

u32 read_register_io(u64 port) noexcept { return io_in32(port); }

u32 read_register_mm(u64 address) noexcept
{
    const u32 value = *reinterpret_cast<volatile u32 *>(address);
    _mfence();
    return value;
}
} // namespace

bool clock::start_cpu() noexcept
{
    uctx::RawSpinLockUninterruptibleContext lock_guard(lock_);
    if (started_)
        return true;
    if (!arch::ACPI::has_init())
        return false;
    const auto info = arch::ACPI::get_acpipm_base();
    if (!info.has_value())
        return false;

    const auto &base_info = *info;
    bit32_mode_ = base_info.bit32mode;
    read_register_ = &read_register_io;
    if (base_info.block_base != 0)
    {
        address_ = base_info.block_base;
    }
    else if (base_info.xblock_base != nullptr && base_info.use_io)
    {
        address_ = reinterpret_cast<u64>(base_info.xblock_base);
    }
    else if (base_info.xblock_base != nullptr)
    {
        const u64 map = memory::alloc_io_mmap_address(memory::page_size, memory::page_size);
        memory::kernel_vm_info->paging().map_to(
            reinterpret_cast<void *>(map), 1, phy_addr_t::from(base_info.xblock_base),
            paging::flags::writable | paging::flags::write_through | paging::flags::cache_disable, 0);
        memory::kernel_vm_info->paging().reload();
        paging::page_table_t::flush_pending_tlb();
        address_ = map;
        read_register_ = &read_register_mm;
    }
    else
    {
        return false;
    }
    const u32 counter_mask = bit32_mode_ ? ~u32(0) : counter_mask_24;
    counter_.reset(read_register_(address_), counter_mask);
    started_ = true;
    return true;
}

timeclock::nanosecond_t clock::now_ns() noexcept
{
    uctx::RawSpinLockUninterruptibleContext lock_guard(lock_);
    if (!started_ || read_register_ == nullptr)
        return 0;
    const u32 ticks_raw = read_register_(address_);
    const u64 ticks = counter_.sample(ticks_raw);
    u64 ns = 0;
    if (!timeclock::unsigned_math::try_mul_div_floor(ticks, timeclock::nanoseconds_per_second, input_frequency_hz, ns))
        return static_cast<u64>(-1);
    return ns;
}

clock *make_event_clock() noexcept { return memory::New<clock>(memory::KernelCommonAllocatorV); }

} // namespace arch::device::ACPI
