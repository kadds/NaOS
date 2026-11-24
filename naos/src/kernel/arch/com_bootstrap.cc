#include "kernel/arch/com.hpp"
#include "kernel/arch/io.hpp"
#include "kernel/mm/kasan.hpp"

namespace arch::device::com
{
NAOS_KASAN_NOSAN void serial::bootstrap_init(u16 control_port)
{
    port = control_port;
    io_out8(port + 1, 0);
    io_out8(port + 3, 0x80);
    io_out8(port + 0, 0x1);
    io_out8(port + 1, 0);
    io_out8(port + 3, 0x03);
}
} // namespace arch::device::com
