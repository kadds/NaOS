#pragma once

#include "../time/event_source.hpp"
#include "kernel/common.hpp"
#include "kernel/irq.hpp"
#include <atomic>

namespace arch::APIC
{
namespace lvt_index
{
enum lvt_index : u8
{
    cmci,
    timer,
    thermal,
    performance,
    lint0,
    lint1,
    error,
};
} // namespace lvt_index

void local_init();
void local_software_enable();
void local_software_disable();
void local_enable(u8 vector);
void local_irq_setup(u8 index, u8 vector, u8 flags);
void local_disable(u8 vector);
void local_EOI(u8 index);
void local_post_init_IPI();
void local_post_start_up(u64 addr);
void local_post_IPI_all(u64 intr);
void local_post_IPI_all_notself(u64 intr);
void local_post_IPI_self(u64 intr);
void local_post_IPI_mask(u64 intr, u64 mask0);
bool local_vector_pending_or_in_service(u8 vector);

u64 local_ID();
bool local_apic_enabled();
bool local_x2apic_enabled();

enum class lapic_timer_mode : u8
{
    oneshot,
    tsc_deadline,
};

/// Select the timer programming path used for every CPU.  Called once by the
/// BSP after clock selection and before any event source is constructed.
void set_timer_mode(lapic_timer_mode mode) noexcept;
lapic_timer_mode get_timer_mode() noexcept;

class event_source final : public ::timeclock::event_source
{
  public:
    event_source() noexcept = default;
    ~event_source() override { stop_cpu(); }

    bool calibrate(::timeclock::event_clock &reference) noexcept override;
    bool start_cpu() noexcept override;
    void stop_cpu() noexcept override;
    ::timeclock::arm_result arm(const ::timeclock::deadline_request &request) noexcept override;
    void cancel(u64 generation) noexcept override;
    bool is_armed() const noexcept override { return armed_.load(std::memory_order_acquire); }
    u64 armed_generation() const noexcept override { return armed_generation_.load(std::memory_order_acquire); }
    const char *name() const noexcept override { return "local-apic"; }

    u64 bus_frequency_hz() const noexcept { return bus_frequency_; }

  private:
    static constexpr u32 divide_ = 0;
    static constexpr u32 maximum_counter = 0xFFFF'FFFF;

    irq::request_result on_interrupt(const irq::interrupt_info *, u64) noexcept;
    void write_divide_once() noexcept;
    void program_counter(u32 ticks) noexcept;
    void write_lvt(bool masked, bool tsc_deadline) noexcept;
    void refresh_frequency() noexcept;
    bool calibrate_frequency(::timeclock::event_clock &clock) noexcept;

    u64 bus_frequency_ = 0;
    u32 cpu_id_ = 0;
    bool divide_configured_ = false;
    std::atomic_uint64_t generation_{0};
    std::atomic_uint64_t armed_generation_{0};
    std::atomic_bool armed_{false};
    std::atomic_bool started_{false};
    irq::registration irq_registration_;
};

/// TSC-deadline timer event source.  It writes only IA32_TSC_DEADLINE in the
/// arm/cancel path and keeps the LVT timer unmasked in TSC-deadline mode.
class tsc_deadline_event_source final : public ::timeclock::event_source
{
  public:
    tsc_deadline_event_source() noexcept = default;
    ~tsc_deadline_event_source() override { stop_cpu(); }

    bool calibrate(::timeclock::event_clock &reference) noexcept override
    {
        (void)reference;
        return true;
    }
    bool start_cpu() noexcept override;
    void stop_cpu() noexcept override;
    ::timeclock::arm_result arm(const ::timeclock::deadline_request &request) noexcept override;
    void cancel(u64 generation) noexcept override;
    bool is_armed() const noexcept override { return armed_.load(std::memory_order_acquire); }
    u64 armed_generation() const noexcept override { return armed_generation_.load(std::memory_order_acquire); }
    const char *name() const noexcept override { return "local-apic"; }

  private:
    irq::request_result on_interrupt(const irq::interrupt_info *, u64) noexcept;

    u32 cpu_id_ = 0;
    std::atomic_uint64_t generation_{0};
    std::atomic_uint64_t armed_generation_{0};
    std::atomic_bool armed_{false};
    std::atomic_bool started_{false};
    irq::registration irq_registration_;
};

::timeclock::event_source *make_event_source() noexcept;

} // namespace arch::APIC
