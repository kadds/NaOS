#include "kernel/dev/framebuffer.hpp"

#include "kernel/ipc/channel.hpp"
#include "kernel/ucontext.hpp"
#include "naos/canonical.hpp"
#include "naos/generated/system/Framebuffer.hpp"
#include "naos/input.h"

namespace dev::framebuffer
{
namespace
{
framebuffer_service *global_fb_service = nullptr;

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
} // namespace

framebuffer_service::framebuffer_service(phy_addr_t physical_base, void *kernel_view, u64 frame_bytes, u64 width,
                                         u64 height, u64 pitch, u64 bpp, u64 type)
    : kobject(kobject::type_e::framebuffer)
    , physical_base_(physical_base)
    , kernel_view_(kernel_view)
    , frame_bytes_(frame_bytes)
    , width_(width)
    , height_(height)
    , pitch_(pitch)
    , bpp_(bpp)
    , type_(type)
{
}

framebuffer_service::~framebuffer_service()
{
    khandle producer;
    khandle receiver;
    {
        uctx::RawSpinLockUninterruptibleContext guard(lock_);
        producer = std::move(ownership_producer_);
        receiver = std::move(ownership_receiver_);
        ownership_reserved_ = false;
    }
    release_kernel_producer(producer);
    receiver.reset();
}

bool framebuffer_service::subscribe_ownership(khandle &events_receiver, u64 &current_generation, bool &user_enabled)
{
    events_receiver.reset();
    khandle stale_producer;
    khandle stale_receiver;
    bool can_reserve = false;
    {
        uctx::RawSpinLockUninterruptibleContext guard(lock_);
        if (!ownership_reserved_)
        {
            if (!ownership_producer_)
            {
                can_reserve = true;
            }
            else
            {
                auto recv = ownership_receiver_.as<naos::ipc::raw_channel_endpoint>();
                auto *ep = recv.operator&();
                if (ep == nullptr || ep->state() == nullptr ||
                    (ep->state()->signals(1 - ep->side()) & NA_SIGNAL_PEER_CLOSED) != 0)
                {
                    stale_producer = std::move(ownership_producer_);
                    stale_receiver = std::move(ownership_receiver_);
                    can_reserve = true;
                }
            }
            if (can_reserve)
                ownership_reserved_ = true;
        }
    }
    release_kernel_producer(stale_producer);
    stale_receiver.reset();
    if (!can_reserve)
        return false;

    khandle producer;
    khandle receiver_object;
    na_channel_options_t options{};
    options.struct_size = sizeof(options);
    options.max_messages = 16;
    options.max_bytes = 16 * 64;
    if (naos::ipc::create_raw_channel_kernel(producer, receiver_object, &options) != NA_STATUS_OK)
    {
        uctx::RawSpinLockUninterruptibleContext guard(lock_);
        ownership_reserved_ = false;
        return false;
    }

    auto prod_ep = producer.as<naos::ipc::raw_channel_endpoint>();
    auto *prod_obj = prod_ep.operator&();
    if (prod_obj == nullptr || prod_obj->state() == nullptr)
    {
        {
            uctx::RawSpinLockUninterruptibleContext guard(lock_);
            ownership_reserved_ = false;
        }
        receiver_object.reset();
        return false;
    }
    prod_obj->state()->kernel_owner_acquired(prod_obj->side());

    khandle published = receiver_object;
    bool committed = false;
    {
        uctx::RawSpinLockUninterruptibleContext guard(lock_);
        if (ownership_reserved_ && !ownership_producer_)
        {
            ownership_producer_ = std::move(producer);
            ownership_receiver_ = std::move(receiver_object);
            ownership_reserved_ = false;
            current_generation = generation_;
            user_enabled = user_enabled_;
            committed = true;
        }
        else
        {
            ownership_reserved_ = false;
        }
    }
    if (!committed)
    {
        release_kernel_producer(producer);
        receiver_object.reset();
        published.reset();
        return false;
    }
    events_receiver = std::move(published);
    return true;
}

bool framebuffer_service::rollback_ownership_subscription(kobject *receiver)
{
    if (receiver == nullptr)
        return false;
    khandle producer;
    khandle receiver_object;
    {
        uctx::RawSpinLockUninterruptibleContext guard(lock_);
        if (ownership_receiver_.operator&() == receiver)
        {
            producer = std::move(ownership_producer_);
            receiver_object = std::move(ownership_receiver_);
        }
    }
    if (!producer && !receiver_object)
        return false;
    release_kernel_producer(producer);
    receiver_object.reset();
    return true;
}

void framebuffer_service::publish_ownership(bool user_enabled)
{
    khandle producer;
    u64 gen = 0;
    {
        uctx::RawSpinLockUninterruptibleContext guard(lock_);
        user_enabled_ = user_enabled;
        gen = ++generation_;
        producer = ownership_producer_;
    }
    if (!producer)
        return;

    std::uint8_t wire[64]{};
    naos::canonical::writer writer(wire, sizeof(wire));
    naos::system::Framebuffer::FramebufferOwnershipEvent ev{};
    ev.generation = gen;
    ev.kind = user_enabled ? NA_FB_OWNERSHIP_KERNEL_RESTORE : NA_FB_OWNERSHIP_KERNEL_PREEMPT;
    ev.reserved = 0;
    naos::system::Framebuffer::FramebufferOwnershipEvent_encode(writer, ev);
    if (!writer.good())
        return;

    const auto status =
        naos::ipc::send_raw_channel_kernel(producer, reinterpret_cast<const byte *>(wire), writer.size());
    if (status == NA_STATUS_PEER_CLOSED)
    {
        khandle stale_producer;
        khandle stale_receiver;
        {
            uctx::RawSpinLockUninterruptibleContext guard(lock_);
            if (ownership_producer_.get_control() == producer.get_control())
            {
                stale_producer = std::move(ownership_producer_);
                stale_receiver = std::move(ownership_receiver_);
            }
        }
        release_kernel_producer(stale_producer);
        stale_receiver.reset();
    }
}

void set_global_framebuffer_service(framebuffer_service *service) { global_fb_service = service; }

void publish_ownership_event(bool user_enabled)
{
    if (global_fb_service != nullptr)
        global_fb_service->publish_ownership(user_enabled);
}

} // namespace dev::framebuffer
