#pragma once
#include "kernel/kobject.hpp"
#include "kernel/lock.hpp"
#include "kernel/resource.hpp"
#include <atomic>

namespace dev::framebuffer
{
/// Kernel-owned framebuffer device service.  It holds the physical display
/// geometry and hands the display memory out as a direct-mapped MemoryObject
/// to exactly one display writer at a time (NA_DISPLAY_RIGHT_WRITER gates the
/// protocol).  It also provides a dedicated single-subscriber ownership event
/// channel for kernel debug console <-> userland display transitions.
class framebuffer_service final : public kobject
{
  public:
    framebuffer_service(phy_addr_t physical_base, void *kernel_view, u64 frame_bytes, u64 width, u64 height, u64 pitch,
                        u64 bpp, u64 type);
    ~framebuffer_service() override;

    static constexpr type_e type_of() { return type_e::framebuffer; }

    bool capability_is_unique() const override { return false; }

    phy_addr_t physical_base() const { return physical_base_; }
    void *kernel_view() const { return kernel_view_; }
    u64 frame_bytes() const { return frame_bytes_; }
    u64 width() const { return width_; }
    u64 height() const { return height_; }
    u64 pitch() const { return pitch_; }
    u64 bpp() const { return bpp_; }
    u64 type() const { return type_; }

    bool subscribe_ownership(khandle &events_receiver, u64 &current_generation, bool &user_enabled);
    bool rollback_ownership_subscription(kobject *receiver);
    void publish_ownership(bool user_enabled);

  private:
    phy_addr_t physical_base_;
    void *kernel_view_;
    u64 frame_bytes_;
    u64 width_;
    u64 height_;
    u64 pitch_;
    u64 bpp_;
    u64 type_;

    lock::spinlock_t lock_;
    khandle ownership_producer_;
    khandle ownership_receiver_;
    bool ownership_reserved_ = false;
    u64 generation_ = 1;
    bool user_enabled_ = true;
};

void set_global_framebuffer_service(framebuffer_service *service);
void publish_ownership_event(bool user_enabled);

} // namespace dev::framebuffer
