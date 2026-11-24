#pragma once
#include "kernel/common.hpp"

namespace arch::device::com
{
inline constexpr u16 base_control_ports[] = {0x3f8, 0x2f8, 0x3e8, 0x2e8};

class serial
{
    /// base serial port
    u16 port;

  public:
    void init(u16 control_port);
    /// COM setup used by the pre-shadow early logger.
    void bootstrap_init(u16 control_port);

    void write(byte data);
    void write(const byte *data, u64 len);
    bool try_write(byte data, u32 budget);

    /// read bytes to buffer
    u64 read(byte *data, u64 len);
    /// read one byte
    byte read();
};

u16 get_control_port(int index);

} // namespace arch::device::com
