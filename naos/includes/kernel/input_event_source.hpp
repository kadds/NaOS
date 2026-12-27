#pragma once

#include "kernel/kobject.hpp"
#include "kernel/lock.hpp"
#include "kernel/resource.hpp"
#include "naos/abi.h"
#include "naos/generated/system/InputDevice.hpp"
#include "naos/input.h"

namespace dev::input
{
/// Single-consumer kernel PS/2 raw evdev InputDevice published at
/// `naos://kernel/input/ps2`. Supports both BATCHED_CHANNEL and MEMORY_RING
/// transports and hardware LED synchronization.
class ps2_input_device final : public kobject
{
  public:
    static constexpr kobject::type_e type_of() { return kobject::type_e::input_event_source; }

    ps2_input_device();
    ~ps2_input_device() override;

    bool capability_is_unique() const override { return false; }

    void fill_device_info(naos::system::InputDevice::InputDeviceInfo &info) const;
    bool open_channel_stream(khandle &stream_channel, u32 max_frames, u32 &negotiated_frames);
    bool open_ring_stream(khandle &control_channel, khandle &ring_memory, u32 capacity, u32 &negotiated_capacity);
    bool rollback_stream(kobject *channel_receiver);
    bool set_leds(u32 led_mask);

    void publish_frame(const na_input_event_t *events, u32 count);
    void publish_dropped();

  private:
    enum class stream_mode : u8
    {
        none = 0,
        batched_channel = 1,
        memory_ring = 2,
    };

    bool try_reserve_stream_locked(khandle &stale_producer, khandle &stale_receiver, khandle &stale_ring);
    void send_ring_wake(const khandle &producer);

    lock::spinlock_t lock_;
    stream_mode mode_ = stream_mode::none;
    bool reserved_ = false;
    khandle producer_;
    khandle receiver_;
    khandle ring_object_;
    byte *ring_kernel_ptr_ = nullptr;
    u32 capacity_ = 0;
    bool overrun_pending_ = false;
};

ps2_input_device *get_ps2_input_device();
khandle init_ps2_input_device();
} // namespace dev::input
