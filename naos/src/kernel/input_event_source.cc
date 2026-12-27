#include "kernel/input_event_source.hpp"

#include "kernel/arch/dev/serial/8042.hpp"
#include "kernel/ipc/channel.hpp"
#include "kernel/log.hpp"
#include "kernel/mm/data_plane.hpp"
#include "kernel/mm/memory.hpp"
#include "kernel/mm/new.hpp"
#include "kernel/timer.hpp"
#include "kernel/ucontext.hpp"
#include <atomic>

KLOG_MODULE(dev);
namespace dev::input
{
namespace
{
ps2_input_device *global_ps2_device = nullptr;

void release_kernel_producer(khandle &producer)
{
    if (!producer)
        return;
    auto endpoint = producer.as<naos::ipc::raw_channel_endpoint>();
    auto *object = endpoint.operator&();
    if (object != nullptr && object->state() != nullptr)
        object->state()->kernel_owner_released(object->side());
    producer.reset();
}

void set_bit(std::array<uint8_t, 96> &bits, u16 code)
{
    const u32 idx = code / 8;
    const u32 bit = code % 8;
    if (idx < bits.size())
        bits[idx] |= static_cast<uint8_t>(1u << bit);
}

bool ring_push_kernel(byte *base, const na_input_event_t &ev, bool &should_wake)
{
    auto *hdr = reinterpret_cast<na_input_ring_header_t *>(base);
    auto *write_seq = reinterpret_cast<std::atomic<uint64_t> *>(&hdr->write_seq);
    auto *read_seq = reinterpret_cast<std::atomic<uint64_t> *>(&hdr->read_seq);
    auto *dropped = reinterpret_cast<std::atomic<uint64_t> *>(&hdr->dropped_events);
    auto *notify = reinterpret_cast<std::atomic<uint32_t> *>(&hdr->notify_armed);

    const uint64_t w = write_seq->load(std::memory_order_relaxed);
    const uint64_t r = read_seq->load(std::memory_order_acquire);
    if (w - r >= hdr->capacity)
    {
        dropped->fetch_add(1, std::memory_order_relaxed);
        return false;
    }
    auto *slots = reinterpret_cast<na_input_event_t *>(base + NA_INPUT_RING_HEADER_BYTES);
    slots[static_cast<uint32_t>(w) & hdr->mask] = ev;
    write_seq->store(w + 1, std::memory_order_release);
    if (notify->exchange(0, std::memory_order_acq_rel) != 0)
        should_wake = true;
    return true;
}

} // namespace

ps2_input_device::ps2_input_device()
    : kobject(kobject::type_e::input_event_source)
{
}

ps2_input_device::~ps2_input_device()
{
    khandle producer;
    khandle receiver;
    khandle ring;
    {
        uctx::RawSpinLockUninterruptibleContext guard(lock_);
        producer = std::move(producer_);
        receiver = std::move(receiver_);
        ring = std::move(ring_object_);
        ring_kernel_ptr_ = nullptr;
        mode_ = stream_mode::none;
        capacity_ = 0;
        overrun_pending_ = false;
        reserved_ = false;
    }
    release_kernel_producer(producer);
    receiver.reset();
    ring.reset();
}

void ps2_input_device::fill_device_info(naos::system::InputDevice::InputDeviceInfo &info) const
{
    info = {};
    info.bus_type = NA_INPUT_BUS_PS2;
    info.vendor_id = 0x0001;
    info.product_id = 0x0001;
    info.version = 1;
    static constexpr const char device_name[] = "i8042 PS/2 Keyboard & Mouse";
    const u32 len = sizeof(device_name) - 1;
    memcpy(info.name.data(), device_name, len);
    info.name_len = len;
    info.ev_bits = (1ULL << NA_EV_SYN) | (1ULL << NA_EV_KEY) | (1ULL << NA_EV_REL) | (1ULL << NA_EV_LED);
    for (u16 k = 1; k <= 127; ++k)
        set_bit(info.key_bits, k);
    set_bit(info.key_bits, NA_BTN_LEFT);
    set_bit(info.key_bits, NA_BTN_RIGHT);
    set_bit(info.key_bits, NA_BTN_MIDDLE);
    set_bit(info.key_bits, NA_BTN_SIDE);
    set_bit(info.key_bits, NA_BTN_EXTRA);
    info.rel_bits = (1u << NA_REL_X) | (1u << NA_REL_Y) | (1u << NA_REL_WHEEL);
    info.abs_bits = 0;
    info.led_bits = NA_LED_BIT_NUML | NA_LED_BIT_CAPSL | NA_LED_BIT_SCROLLL;
    info.abs_axis_count = 0;
}

bool ps2_input_device::try_reserve_stream_locked(khandle &stale_producer, khandle &stale_receiver, khandle &stale_ring)
{
    if (reserved_)
        return false;
    if (!producer_)
    {
        reserved_ = true;
        return true;
    }
    auto recv = receiver_.as<naos::ipc::raw_channel_endpoint>();
    auto *ep = recv.operator&();
    if (ep == nullptr || ep->state() == nullptr || (ep->state()->signals(1 - ep->side()) & NA_SIGNAL_PEER_CLOSED) != 0)
    {
        stale_producer = std::move(producer_);
        stale_receiver = std::move(receiver_);
        stale_ring = std::move(ring_object_);
        ring_kernel_ptr_ = nullptr;
        mode_ = stream_mode::none;
        capacity_ = 0;
        overrun_pending_ = false;
        reserved_ = true;
        return true;
    }
    return false;
}

bool ps2_input_device::open_channel_stream(khandle &stream_channel, u32 max_frames, u32 &negotiated_frames)
{
    stream_channel.reset();
    if (max_frames == 0 || max_frames > 128)
        return false;

    khandle stale_producer;
    khandle stale_receiver;
    khandle stale_ring;
    bool reserved = false;
    {
        uctx::RawSpinLockUninterruptibleContext guard(lock_);
        reserved = try_reserve_stream_locked(stale_producer, stale_receiver, stale_ring);
    }
    release_kernel_producer(stale_producer);
    stale_receiver.reset();
    stale_ring.reset();
    if (!reserved)
        return false;

    khandle producer;
    khandle receiver_object;
    na_channel_options_t options{};
    options.struct_size = sizeof(options);
    options.max_messages = max_frames + 1;
    options.max_bytes = static_cast<u64>(max_frames + 1) * 256;
    if (naos::ipc::create_raw_channel_kernel(producer, receiver_object, &options) != NA_STATUS_OK)
    {
        uctx::RawSpinLockUninterruptibleContext guard(lock_);
        reserved_ = false;
        return false;
    }

    auto prod_ep = producer.as<naos::ipc::raw_channel_endpoint>();
    auto *prod_obj = prod_ep.operator&();
    if (prod_obj == nullptr || prod_obj->state() == nullptr)
    {
        {
            uctx::RawSpinLockUninterruptibleContext guard(lock_);
            reserved_ = false;
        }
        receiver_object.reset();
        return false;
    }
    prod_obj->state()->kernel_owner_acquired(prod_obj->side());

    khandle published = receiver_object;
    bool committed = false;
    {
        uctx::RawSpinLockUninterruptibleContext guard(lock_);
        if (reserved_ && !producer_)
        {
            producer_ = std::move(producer);
            receiver_ = std::move(receiver_object);
            ring_object_.reset();
            ring_kernel_ptr_ = nullptr;
            mode_ = stream_mode::batched_channel;
            capacity_ = max_frames;
            overrun_pending_ = false;
            reserved_ = false;
            committed = true;
        }
        else
        {
            reserved_ = false;
        }
    }
    if (!committed)
    {
        release_kernel_producer(producer);
        receiver_object.reset();
        published.reset();
        return false;
    }
    negotiated_frames = max_frames;
    stream_channel = std::move(published);
    return true;
}

bool ps2_input_device::open_ring_stream(khandle &control_channel, khandle &ring_memory, u32 capacity,
                                        u32 &negotiated_capacity)
{
    control_channel.reset();
    ring_memory.reset();
    if (capacity < 64 || capacity > 128 || (capacity & (capacity - 1)) != 0)
    {
        // Kernel PS/2 uses a single contiguous 4 KiB shared page (up to 128 events).
        if (capacity > 128 && (capacity & (capacity - 1)) == 0 && capacity <= 2048)
            capacity = 128;
        else
            return false;
    }

    khandle stale_producer;
    khandle stale_receiver;
    khandle stale_ring;
    bool reserved = false;
    {
        uctx::RawSpinLockUninterruptibleContext guard(lock_);
        reserved = try_reserve_stream_locked(stale_producer, stale_receiver, stale_ring);
    }
    release_kernel_producer(stale_producer);
    stale_receiver.reset();
    stale_ring.reset();
    if (!reserved)
        return false;

    auto mem = handle_t<naos::data_plane::memory_object>::make(memory::page_size, 0);
    if (!mem || mem->publish_shared_pages() != NA_STATUS_OK)
    {
        uctx::RawSpinLockUninterruptibleContext guard(lock_);
        reserved_ = false;
        return false;
    }
    const phy_addr_t frame = mem->page_frame(0);
    if (frame == nullptr)
    {
        uctx::RawSpinLockUninterruptibleContext guard(lock_);
        reserved_ = false;
        return false;
    }
    auto *ring_ptr = static_cast<byte *>(memory::pa2va(frame));
    memset(ring_ptr, 0, memory::page_size);
    auto *hdr = reinterpret_cast<na_input_ring_header_t *>(ring_ptr);
    hdr->magic = NA_INPUT_RING_MAGIC;
    hdr->version = NA_INPUT_RING_VERSION;
    hdr->entry_size = sizeof(na_input_event_t);
    hdr->capacity = capacity;
    hdr->mask = capacity - 1;
    hdr->write_seq = 0;
    hdr->dropped_events = 0;
    hdr->read_seq = 0;
    hdr->notify_armed = 0;

    khandle producer;
    khandle receiver_object;
    na_channel_options_t options{};
    options.struct_size = sizeof(options);
    options.max_messages = 16;
    options.max_bytes = 16 * 128;
    if (naos::ipc::create_raw_channel_kernel(producer, receiver_object, &options) != NA_STATUS_OK)
    {
        uctx::RawSpinLockUninterruptibleContext guard(lock_);
        reserved_ = false;
        return false;
    }

    auto prod_ep = producer.as<naos::ipc::raw_channel_endpoint>();
    auto *prod_obj = prod_ep.operator&();
    if (prod_obj == nullptr || prod_obj->state() == nullptr)
    {
        {
            uctx::RawSpinLockUninterruptibleContext guard(lock_);
            reserved_ = false;
        }
        receiver_object.reset();
        return false;
    }
    prod_obj->state()->kernel_owner_acquired(prod_obj->side());

    khandle published_ctrl = receiver_object;
    khandle published_ring(mem.get_control());
    khandle owned_ring(mem.get_control());
    bool committed = false;
    {
        uctx::RawSpinLockUninterruptibleContext guard(lock_);
        if (reserved_ && !producer_)
        {
            producer_ = std::move(producer);
            receiver_ = std::move(receiver_object);
            ring_object_ = std::move(owned_ring);
            ring_kernel_ptr_ = ring_ptr;
            mode_ = stream_mode::memory_ring;
            capacity_ = capacity;
            overrun_pending_ = false;
            reserved_ = false;
            committed = true;
        }
        else
        {
            reserved_ = false;
        }
    }
    if (!committed)
    {
        release_kernel_producer(producer);
        receiver_object.reset();
        published_ctrl.reset();
        published_ring.reset();
        return false;
    }
    negotiated_capacity = capacity;
    control_channel = std::move(published_ctrl);
    ring_memory = std::move(published_ring);
    return true;
}

bool ps2_input_device::rollback_stream(kobject *channel_receiver)
{
    if (channel_receiver == nullptr)
        return false;
    khandle producer;
    khandle receiver;
    khandle ring;
    {
        uctx::RawSpinLockUninterruptibleContext guard(lock_);
        if (receiver_.operator&() == channel_receiver)
        {
            producer = std::move(producer_);
            receiver = std::move(receiver_);
            ring = std::move(ring_object_);
            ring_kernel_ptr_ = nullptr;
            mode_ = stream_mode::none;
            capacity_ = 0;
            overrun_pending_ = false;
        }
    }
    if (!producer && !receiver && !ring)
        return false;
    release_kernel_producer(producer);
    receiver.reset();
    ring.reset();
    return true;
}

bool ps2_input_device::set_leds(u32 led_mask)
{
    arch::device::chip8042::set_keyboard_leds(led_mask);
    return true;
}

void ps2_input_device::send_ring_wake(const khandle &producer)
{
    struct
    {
        na_input_batch_header_t hdr;
        na_input_control_frame_t ctrl;
    } frame{};
    frame.hdr.magic = NA_INPUT_BATCH_MAGIC;
    frame.hdr.kind = NA_INPUT_FRAME_CONTROL;
    frame.hdr.count = 1;
    frame.ctrl.control_kind = NA_INPUT_CTRL_WAKE;
    (void)naos::ipc::send_raw_channel_kernel(producer, reinterpret_cast<const byte *>(&frame), sizeof(frame));
}

void ps2_input_device::publish_dropped()
{
    na_input_event_t ev{};
    ev.timestamp_ns = timer::get_high_resolution_time() * 1000ULL;
    ev.device_id = 0;
    ev.type = NA_EV_SYN;
    ev.code = NA_SYN_DROPPED;
    ev.value = 0;
    ev.flags = 0;
    publish_frame(&ev, 1);
}

void ps2_input_device::publish_frame(const na_input_event_t *events, u32 count)
{
    if (events == nullptr || count == 0 || count > NA_INPUT_BATCH_MAX_EVENTS)
        return;

    khandle producer;
    khandle receiver;
    khandle ring_ref;
    byte *ring_ptr = nullptr;
    stream_mode mode = stream_mode::none;
    u32 cap = 0;
    bool overrun = false;
    {
        uctx::RawSpinLockUninterruptibleContext guard(lock_);
        mode = mode_;
        producer = producer_;
        receiver = receiver_;
        ring_ref = ring_object_;
        ring_ptr = ring_kernel_ptr_;
        cap = capacity_;
        overrun = overrun_pending_;
    }

    if (mode == stream_mode::none || !producer || !receiver)
        return;

    if (mode == stream_mode::memory_ring && ring_ptr != nullptr)
    {
        bool should_wake = false;
        bool new_overrun = overrun;
        if (new_overrun)
        {
            na_input_event_t drop{};
            drop.timestamp_ns = events[0].timestamp_ns;
            drop.type = NA_EV_SYN;
            drop.code = NA_SYN_DROPPED;
            if (ring_push_kernel(ring_ptr, drop, should_wake))
                new_overrun = false;
        }
        if (!new_overrun)
        {
            for (u32 i = 0; i < count; ++i)
            {
                if (!ring_push_kernel(ring_ptr, events[i], should_wake))
                {
                    new_overrun = true;
                    break;
                }
            }
        }
        if (new_overrun != overrun)
        {
            uctx::RawSpinLockUninterruptibleContext guard(lock_);
            if (producer_.get_control() == producer.get_control())
                overrun_pending_ = new_overrun;
        }
        if (should_wake)
            send_ring_wake(producer);
        return;
    }

    // BATCHED_CHANNEL mode
    auto recv_ep = receiver.as<naos::ipc::raw_channel_endpoint>();
    auto *ep = recv_ep.operator&();
    if (ep == nullptr || ep->state() == nullptr)
        return;

    auto send_batch = [&](const na_input_event_t *evs, u32 n) -> na_status_t {
        byte wire[sizeof(na_input_batch_header_t) + NA_INPUT_BATCH_MAX_EVENTS * sizeof(na_input_event_t)];
        na_input_batch_header_t hdr{NA_INPUT_BATCH_MAGIC, NA_INPUT_FRAME_EVENT_BATCH, static_cast<uint16_t>(n)};
        memcpy(wire, &hdr, sizeof(hdr));
        memcpy(wire + sizeof(hdr), evs, n * sizeof(na_input_event_t));
        return naos::ipc::send_raw_channel_kernel(producer, wire, sizeof(hdr) + n * sizeof(na_input_event_t));
    };

    na_input_event_t drop_ev{};
    drop_ev.timestamp_ns = events[0].timestamp_ns;
    drop_ev.type = NA_EV_SYN;
    drop_ev.code = NA_SYN_DROPPED;

    if (overrun)
    {
        const auto st = send_batch(&drop_ev, 1);
        if (st == NA_STATUS_OK)
            overrun = false;
        else if (st == NA_STATUS_PEER_CLOSED)
            return;
    }

    if (ep->state()->queued_messages(ep->side()) >= cap)
    {
        const auto st = send_batch(&drop_ev, 1);
        uctx::RawSpinLockUninterruptibleContext guard(lock_);
        if (producer_.get_control() == producer.get_control())
            overrun_pending_ = (st != NA_STATUS_OK);
        return;
    }

    const auto status = send_batch(events, count);
    khandle stale_producer;
    khandle stale_receiver;
    {
        uctx::RawSpinLockUninterruptibleContext guard(lock_);
        if (producer_.get_control() == producer.get_control())
        {
            if (status == NA_STATUS_WOULD_BLOCK || status == NA_STATUS_RESOURCE_EXHAUSTED)
            {
                overrun_pending_ = true;
            }
            else if (status == NA_STATUS_PEER_CLOSED)
            {
                stale_producer = std::move(producer_);
                stale_receiver = std::move(receiver_);
                mode_ = stream_mode::none;
                capacity_ = 0;
                overrun_pending_ = false;
            }
            else if (status == NA_STATUS_OK)
            {
                overrun_pending_ = overrun;
            }
        }
    }
    release_kernel_producer(stale_producer);
    stale_receiver.reset();
}

ps2_input_device *get_ps2_input_device() { return global_ps2_device; }

khandle init_ps2_input_device()
{
    auto handle = handle_t<ps2_input_device>::make();
    auto *control = handle.get_control();
    control->ref++;
    global_ps2_device = handle.operator&();
    return handle;
}
} // namespace dev::input
