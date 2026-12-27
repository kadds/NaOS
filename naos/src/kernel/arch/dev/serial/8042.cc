#include "kernel/arch/dev/serial/8042.hpp"
#include "freelibcxx/vector.hpp"
#include "kernel/arch/acpi/acpi.hpp"
#include "kernel/arch/io.hpp"
#include "kernel/arch/io_apic.hpp"
#include "kernel/arch/local_apic.hpp"
#include "kernel/dev/device.hpp"
#include "kernel/input/terminal_shortcut.hpp"
#include "kernel/input_event_source.hpp"
#include "kernel/io/io_manager.hpp"
#include "kernel/irq.hpp"
#include "kernel/log.hpp"
#include "kernel/mm/new.hpp"
#include "kernel/terminal.hpp"
#include "kernel/timer.hpp"
#include "kernel/types.hpp"
#include "kernel/ucontext.hpp"
#include "naos/input.h"

KLOG_MODULE(dev);
namespace arch::device::chip8042
{

constexpr io_port data_port = 0x60;
constexpr io_port cmd_port = 0x64;
constexpr io_port cmd_status_port = 0x64;

enum class chip8042_device_clazz
{
    unknown,
    mouse,
    keyboard,
};

struct chip8042_scan_device_info_t
{
    chip8042_device_clazz clazz = chip8042_device_clazz::unknown;
    u32 id = 0;
};

struct chip8042_scan_info_t
{
    chip8042_scan_device_info_t devices[2];
};

chip8042_scan_info_t system_chip8042;
kb_device *active_kb_device = nullptr;
lock::spinlock_t controller_io_lock;

chip8042_scan_info_t try_scan_8042();

// Standard PS/2 Set 1 (make code 0x00..0x7F) -> Linux evdev KEY_*
constexpr u16 ps2_set1_to_evdev[128] = {
    0,
    NA_KEY_ESC,
    NA_KEY_1,
    NA_KEY_2,
    NA_KEY_3,
    NA_KEY_4,
    NA_KEY_5,
    NA_KEY_6,
    NA_KEY_7,
    NA_KEY_8,
    NA_KEY_9,
    NA_KEY_0,
    NA_KEY_MINUS,
    NA_KEY_EQUAL,
    NA_KEY_BACKSPACE,
    NA_KEY_TAB,
    NA_KEY_Q,
    NA_KEY_W,
    NA_KEY_E,
    NA_KEY_R,
    NA_KEY_T,
    NA_KEY_Y,
    NA_KEY_U,
    NA_KEY_I,
    NA_KEY_O,
    NA_KEY_P,
    NA_KEY_LEFTBRACE,
    NA_KEY_RIGHTBRACE,
    NA_KEY_ENTER,
    NA_KEY_LEFTCTRL,
    NA_KEY_A,
    NA_KEY_S,
    NA_KEY_D,
    NA_KEY_F,
    NA_KEY_G,
    NA_KEY_H,
    NA_KEY_J,
    NA_KEY_K,
    NA_KEY_L,
    NA_KEY_SEMICOLON,
    NA_KEY_APOSTROPHE,
    NA_KEY_GRAVE,
    NA_KEY_LEFTSHIFT,
    NA_KEY_BACKSLASH,
    NA_KEY_Z,
    NA_KEY_X,
    NA_KEY_C,
    NA_KEY_V,
    NA_KEY_B,
    NA_KEY_N,
    NA_KEY_M,
    NA_KEY_COMMA,
    NA_KEY_DOT,
    NA_KEY_SLASH,
    NA_KEY_RIGHTSHIFT,
    NA_KEY_KPASTERISK,
    NA_KEY_LEFTALT,
    NA_KEY_SPACE,
    NA_KEY_CAPSLOCK,
    NA_KEY_F1,
    NA_KEY_F2,
    NA_KEY_F3,
    NA_KEY_F4,
    NA_KEY_F5,
    NA_KEY_F6,
    NA_KEY_F7,
    NA_KEY_F8,
    NA_KEY_F9,
    NA_KEY_F10,
    NA_KEY_NUMLOCK,
    NA_KEY_SCROLLLOCK,
    NA_KEY_KP7,
    NA_KEY_KP8,
    NA_KEY_KP9,
    NA_KEY_KPMINUS,
    NA_KEY_KP4,
    NA_KEY_KP5,
    NA_KEY_KP6,
    NA_KEY_KPPLUS,
    NA_KEY_KP1,
    NA_KEY_KP2,
    NA_KEY_KP3,
    NA_KEY_KP0,
    NA_KEY_KPDOT,
    0,
    0,
    0,
    NA_KEY_F11,
    NA_KEY_F12,
    0,
};

u16 map_ps2_e0_to_evdev(u8 code) noexcept
{
    switch (code)
    {
        case 0x1C:
            return NA_KEY_KPENTER;
        case 0x1D:
            return NA_KEY_RIGHTCTRL;
        case 0x20:
            return NA_KEY_MUTE;
        case 0x21:
            return NA_KEY_CALC;
        case 0x22:
            return NA_KEY_PLAYPAUSE;
        case 0x24:
            return NA_KEY_STOPCD;
        case 0x2E:
            return NA_KEY_VOLUMEDOWN;
        case 0x30:
            return NA_KEY_VOLUMEUP;
        case 0x35:
            return NA_KEY_KPSLASH;
        case 0x37:
            return NA_KEY_SYSRQ;
        case 0x38:
            return NA_KEY_RIGHTALT;
        case 0x47:
            return NA_KEY_HOME;
        case 0x48:
            return NA_KEY_UP;
        case 0x49:
            return NA_KEY_PAGEUP;
        case 0x4B:
            return NA_KEY_LEFT;
        case 0x4D:
            return NA_KEY_RIGHT;
        case 0x4F:
            return NA_KEY_END;
        case 0x50:
            return NA_KEY_DOWN;
        case 0x51:
            return NA_KEY_PAGEDOWN;
        case 0x52:
            return NA_KEY_INSERT;
        case 0x53:
            return NA_KEY_DELETE;
        case 0x5B:
            return NA_KEY_LEFTMETA;
        case 0x5C:
            return NA_KEY_RIGHTMETA;
        case 0x5D:
            return NA_KEY_COMPOSE;
        case 0x5E:
            return NA_KEY_POWER;
        default:
            return 0;
    }
}

void init()
{
    system_chip8042 = try_scan_8042();
    kb_device_class dc;
    if (dev::enum_device(&dc))
    {
        KLOG_INFO("8042 keyboard device is available. Loading driver");
        auto driver = memory::New<kb_driver>(memory::KernelCommonAllocatorV);
        auto dev = dev::add_driver(driver);
        if (dev == ::dev::null_num)
        {
            KLOG_WARN("Loading 8042 keyboard driver failed");
            memory::Delete<>(memory::KernelCommonAllocatorV, driver);
        }
        io::attach_request_chain_device(dev, 0, io::chain_number::keyboard);
    }

    mouse_device_class ds;
    if (dev::enum_device(&ds) > 0)
    {
        KLOG_INFO("8042 mouse device is available. Loading driver");
        auto driver = memory::New<mouse_driver>(memory::KernelCommonAllocatorV);
        auto dev = dev::add_driver(driver);
        if (dev == ::dev::null_num)
        {
            KLOG_WARN("Loading 8042 mouse driver failed");
            memory::Delete<>(memory::KernelCommonAllocatorV, driver);
        }
        io::attach_request_chain_device(dev, 0, io::chain_number::mouse);
    }
}

void delay()
{
    u64 target = 80 + timer::get_high_resolution_time();
    volatile int val = 0;

    while (target > timer::get_high_resolution_time())
    {
        for (int i = 0; i < 1000; i++)
        {
            val = val * i;
        }
    }
}

void flush()
{
    uctx::UninterruptibleContext icu;
    int i = 0;
    while ((io_in8(cmd_status_port) & 0x1) && i < 100)
    {
        delay();
        auto d = io_in8(data_port);
        KLOG_DEBUG("8042 flush: read {}", log::hex((u64)d));
        i++;
    }
}

void wait_for_write()
{
    int i = 0;
    while ((io_in8(cmd_status_port) & 0x2) && i < 100)
    {
        delay();
        i++;
    }
}

void wait_for_read()
{
    int i = 0;

    while (!((io_in8(cmd_status_port)) & 0x1) && i < 100)
    {
        delay();
        i++;
    }
}

bool wait_for_read_us(u32 us)
{
    u64 target = us + timer::get_high_resolution_time();
    volatile int val = 0;

    while (target > timer::get_high_resolution_time() && !((io_in8(cmd_status_port)) & 0x1))
    {
        for (int i = 0; i < 1000; i++)
        {
            val = val * i;
        }
    }
    return io_in8(cmd_status_port) & 0x1;
}

void write_controller(u8 command_byte)
{
    wait_for_write();
    io_out8(cmd_port, command_byte);
    delay();
}

void write_controller_data(u8 data_byte)
{
    wait_for_write();
    io_out8(data_port, data_byte);
    delay();
}

u8 read_controller()
{
    wait_for_read();
    return io_in8(data_port);
}

void write_first_ps2(u8 data_byte)
{
    wait_for_write();
    io_out8(data_port, data_byte);
    delay();
}

void write_second_ps2(u8 data_byte)
{
    wait_for_write();
    io_out8(cmd_port, 0xD4);
    wait_for_write();
    io_out8(data_port, data_byte);
    delay();
}

void write_ps2(int index, u8 data_byte)
{
    if (index == 0)
        write_first_ps2(data_byte);
    else
        write_second_ps2(data_byte);
}

u8 read_ps2()
{
    wait_for_read();
    return io_in8(data_port);
}

bool ack()
{
    wait_for_read();
    return io_in8(data_port) == 0xFA;
}

u8 read_ps2_fast() { return io_in8(data_port); }

u8 read_ps2_optional()
{
    wait_for_read_us(100);
    return io_in8(data_port);
}

bool self_test_8042()
{
    write_controller(0xAA);

    if (read_controller() != 0x55)
    {
        KLOG_DEBUG("8042 self check failed");
        return false;
    }
    return true;
}

u16 get_device_id(int index)
{
    write_ps2(index, 0xF5);
    if (!ack())
    {
        KLOG_WARN("8042 disable scan fail");
        return 0xFFFF;
    }

    write_ps2(index, 0xF2);
    if (!ack())
    {
        KLOG_WARN("get device id failed");
        return 0xFFFF;
    }

    u16 id = read_ps2();
    u16 id2 = 0;
    if (wait_for_read_us(100))
    {
        id2 = read_ps2();
        write_ps2(index, 0xF4);
        read_ps2_optional();
        return (id << 8) | id2;
    }
    write_ps2(index, 0xF4);
    read_ps2_optional();
    return id;
}

bool test_device_8042(int index)
{
    u8 device = index == 0 ? 0xAB : 0xA9;

    write_controller(device);
    if (read_controller() != 0x00)
    {
        KLOG_DEBUG("8042 device check failed index={}", index);
        return false;
    }
    return true;
}

bool config_8042(u8 clear_flags, u8 set_flags)
{
    write_controller(0x20);
    u8 old_status = read_controller();
    bool has_dual_channel = old_status & 0b10000;
    old_status &= ~clear_flags;
    old_status |= set_flags;

    write_controller(0x60);
    write_controller_data(old_status);
    return has_dual_channel;
}

void fill_device_type(chip8042_scan_device_info_t &dev)
{
    if (dev.id != 0xFFFF && dev.id != 0xFF)
    {
        if ((dev.id >> 8) == 0xAB)
        {
            dev.clazz = chip8042_device_clazz::keyboard;
            KLOG_INFO("keyboard id {}", log::hex(dev.id));
        }
        else
        {
            dev.clazz = chip8042_device_clazz::mouse;
            KLOG_INFO("mouse id {}", log::hex(dev.id));
        }
    }
}

chip8042_scan_info_t try_scan_8042()
{
    chip8042_scan_info_t info;
    if (!ACPI::is_8042_device_exists())
    {
        KLOG_WARN("8042 not exists");
        return info;
    }

    write_controller(0xAD);
    write_controller(0xA7);

    (void)config_8042(0b01000011, 0);
    flush();

    if (!self_test_8042())
        return info;

    // Fix: pass port indices 0 and 1 (not raw controller test opcodes 0xAB / 0xA9).
    if (test_device_8042(0))
    {
        info.devices[0].id = get_device_id(0);
        fill_device_type(info.devices[0]);
    }
    if (test_device_8042(1))
    {
        info.devices[1].id = get_device_id(1);
        fill_device_type(info.devices[1]);
    }

    write_controller(0xAE);
    write_controller(0xA8);
    flush();

    config_8042(0, 0b11);
    return info;
}

freelibcxx::vector<::dev::device *> kb_device_class::try_scan()
{
    freelibcxx::vector<::dev::device *> devs(memory::KernelCommonAllocatorV);
    for (int i = 0; i < 2; i++)
    {
        if (system_chip8042.devices[i].clazz == chip8042_device_clazz::keyboard)
            devs.push_back(memory::New<kb_device>(memory::KernelCommonAllocatorV, i));
    }
    if (devs.empty())
        KLOG_WARN("no keyboard found");
    return devs;
}

freelibcxx::vector<::dev::device *> mouse_device_class::try_scan()
{
    freelibcxx::vector<::dev::device *> devs(memory::KernelCommonAllocatorV);
    for (int i = 0; i < 2; i++)
    {
        if (system_chip8042.devices[i].clazz == chip8042_device_clazz::mouse)
            devs.push_back(memory::New<mouse_device>(memory::KernelCommonAllocatorV, i));
    }
    if (devs.empty())
        KLOG_WARN("no mouse found");
    return devs;
}

namespace
{
struct decoded_key_t
{
    u16 code = 0;
    bool release = false;
    u64 timestamp_us = 0;
    bool overflow = false;
};

bool decode_next_key(kb_device *dev, decoded_key_t &out)
{
    uctx::RawSpinLockUninterruptibleContext ctx(dev->buffer_lock);
    kb_data_t kb_data;

    if (dev->buffer_overflow)
    {
        while (dev->buffer.read(&kb_data))
        {
        }
        dev->last_prefix_count = 0;
        dev->buffer_overflow = false;
        out.overflow = true;
        return true;
    }

    while (dev->buffer.read(&kb_data))
    {
        u8 k = kb_data.get_key();
        if (dev->last_prefix_count == 0)
        {
            if (k < 0x80)
            {
                const u16 evdev = ps2_set1_to_evdev[k];
                if (evdev != 0)
                {
                    out.code = evdev;
                    out.release = false;
                    out.timestamp_us = kb_data.get_timestamp(timer::get_high_resolution_time());
                    return true;
                }
            }
            else if (k > 0x80 && k < 0xD9)
            {
                const u16 evdev = ps2_set1_to_evdev[k - 0x80];
                if (evdev != 0)
                {
                    out.code = evdev;
                    out.release = true;
                    out.timestamp_us = kb_data.get_timestamp(timer::get_high_resolution_time());
                    return true;
                }
            }
            else if (k == 0xE0 || k == 0xE1)
            {
                dev->last_prefix[dev->last_prefix_count++] = k;
            }
            else
            {
                KLOG_DEBUG("Unknown PS/2 scan code {}", log::hex((u64)k));
            }
        }
        else if (dev->last_prefix_count == 1)
        {
            if (dev->last_prefix[0] == 0xE0)
            {
                dev->last_prefix_count = 0;
                const bool release = (k & 0x80) != 0;
                const u8 make = k & 0x7F;
                // Ignore fake shift bytes emitted around PrintScreen / Pause
                if (make == 0x2A || make == 0x36)
                    continue;
                const u16 evdev = map_ps2_e0_to_evdev(make);
                if (evdev != 0)
                {
                    out.code = evdev;
                    out.release = release;
                    out.timestamp_us = kb_data.get_timestamp(timer::get_high_resolution_time());
                    return true;
                }
            }
            else if (dev->last_prefix[0] == 0xE1)
            {
                dev->last_prefix[dev->last_prefix_count++] = k;
            }
            else
            {
                dev->last_prefix_count = 0;
            }
        }
        else if (dev->last_prefix_count == 2)
        {
            dev->last_prefix_count = 0;
            if ((k == 0x45 && dev->last_prefix[1] == 0x1D) || (k == 0xC5 && dev->last_prefix[1] == 0x9D))
            {
                out.code = NA_KEY_PAUSE;
                out.release = (k == 0xC5);
                out.timestamp_us = kb_data.get_timestamp(timer::get_high_resolution_time());
                return true;
            }
        }
        else
        {
            dev->last_prefix_count = 0;
        }
    }
    return false;
}

bool handle_kernel_debug_shortcut(kb_device *dev, u16 evdev_code)
{
    const bool ctrl = dev->pressed_keys.get_bit(NA_KEY_LEFTCTRL) || dev->pressed_keys.get_bit(NA_KEY_RIGHTCTRL);
    const bool alt = dev->pressed_keys.get_bit(NA_KEY_LEFTALT) || dev->pressed_keys.get_bit(NA_KEY_RIGHTALT);
    const auto target = ::input::terminal_shortcut_target(evdev_code, ctrl, alt);
    int terminal_index = -1;
    switch (target)
    {
        case ::input::terminal_target::user:
            terminal_index = term::terminal_manager::user_terminal_index;
            break;
        case ::input::terminal_target::kernel:
            terminal_index = term::terminal_manager::kernel_console_index;
            break;
        case ::input::terminal_target::none:
            return false;
    }

    auto *terms = term::get_terms();
    if (terms != nullptr && terms->valid_index(terminal_index))
        (void)terms->switch_term(terminal_index);

    if (target == ::input::terminal_target::kernel)
    {
        if (auto *ps2 = dev::input::get_ps2_input_device(); ps2 != nullptr)
            ps2->publish_dropped();
    }
    return true;
}
} // namespace

irq::request_result kb_device::on_interrupt(const irq::interrupt_info *, u64) noexcept
{
    u8 data = read_ps2_fast();
    kb_data_t kb_data;
    kb_data.set(timer::get_high_resolution_time(), data);
    {
        uctx::RawSpinLockUninterruptibleContext ctx(buffer_lock);
        if (!buffer.write(kb_data))
            buffer_overflow = true;
    }

    irq::raise_tasklet(&tasklet);
    return irq::request_result::ok;
}

void kb_device::run_tasklet() noexcept
{
    decoded_key_t decoded{};
    while (decode_next_key(this, decoded))
    {
        if (decoded.overflow)
        {
            pressed_keys.reset_all();
            if (auto *ps2 = dev::input::get_ps2_input_device(); ps2 != nullptr)
                ps2->publish_dropped();
            decoded = {};
            continue;
        }

        i32 ev_value = NA_KEY_VALUE_RELEASE;
        if (decoded.release)
        {
            if (decoded.code < 256)
                pressed_keys.reset_bit(decoded.code);
            ev_value = NA_KEY_VALUE_RELEASE;
        }
        else
        {
            const bool already_down = decoded.code < 256 && pressed_keys.get_bit(decoded.code);
            ev_value = already_down ? NA_KEY_VALUE_REPEAT : NA_KEY_VALUE_PRESS;
            if (!already_down && handle_kernel_debug_shortcut(this, decoded.code))
            {
                if (decoded.code < 256)
                    pressed_keys.set_bit(decoded.code);
                decoded = {};
                continue;
            }
            if (decoded.code < 256)
                pressed_keys.set_bit(decoded.code);
        }

        // Only forward events to userland while user display/input domain is active.
        if (term::framebuffer_user_enabled())
        {
            if (auto *ps2 = dev::input::get_ps2_input_device(); ps2 != nullptr)
            {
                const u64 ts_ns = decoded.timestamp_us * 1000ULL;
                na_input_event_t frame[2]{};
                frame[0].timestamp_ns = ts_ns;
                frame[0].device_id = 0;
                frame[0].type = NA_EV_KEY;
                frame[0].code = decoded.code;
                frame[0].value = ev_value;
                frame[0].flags = 0;

                frame[1].timestamp_ns = ts_ns;
                frame[1].device_id = 0;
                frame[1].type = NA_EV_SYN;
                frame[1].code = NA_SYN_REPORT;
                frame[1].value = 0;
                frame[1].flags = 0;

                ps2->publish_frame(frame, 2);
            }
        }
        decoded = {};
    }
}

bool set_led(int index, u8 s)
{
    uctx::RawSpinLockUninterruptibleContext guard(controller_io_lock);
    write_ps2(index, 0xED);
    if (!ack())
    {
        KLOG_WARN("set led (no ACK) failed");
        return false;
    }
    write_ps2(index, s);
    (void)ack();
    return true;
}

void set_keyboard_leds(u32 led_mask)
{
    if (active_kb_device == nullptr)
        return;
    // PS/2 0xED bit layout: bit 0 = ScrollLock, bit 1 = NumLock, bit 2 = CapsLock
    u8 hw = 0;
    if ((led_mask & NA_LED_BIT_SCROLLL) != 0)
        hw |= 0b001;
    if ((led_mask & NA_LED_BIT_NUML) != 0)
        hw |= 0b010;
    if ((led_mask & NA_LED_BIT_CAPSL) != 0)
        hw |= 0b100;
    active_kb_device->led_status = hw;
    (void)set_led(active_kb_device->port_index, hw);
}

void blink_led(int index)
{
    set_led(index, 0b111);
    delay();
    set_led(index, 0b000);
}

bool kb_driver::setup(::dev::device *dev)
{
    kb_device *kb_dev = reinterpret_cast<kb_device *>(dev);
    uctx::UninterruptibleContext icu;

    blink_led(kb_dev->port_index);
    kb_dev->led_status = 0;
    active_kb_device = kb_dev;

    // Select scan code set 1
    write_ps2(kb_dev->port_index, 0xF0);
    write_ps2(kb_dev->port_index, 0x1);
    if (!ack())
        KLOG_WARN("set keyboard codeset fail");

    flush();

    APIC::io_entry entry;
    entry.dest_apic_id = APIC::local_ID();
    entry.is_level_trigger_mode = false;
    entry.is_logic_mode = false;
    entry.is_disable = true;
    entry.low_level_polarity = false;
    entry.delivery_mode = APIC::io_entry::mode_t::fixed;

    auto intr = APIC::io_irq_setup(0x1, &entry);
    if (intr == 0)
    {
        KLOG_ERROR("unable to assign an interrupt vector to keyboard GSI");
        return false;
    }
    kb_dev->irq_registration = irq::register_handler(intr, irq::hard_handler::bind<&kb_device::on_interrupt>(*kb_dev));
    if (!kb_dev->irq_registration)
    {
        KLOG_ERROR("unable to register keyboard interrupt handler vector {}", intr);
        return false;
    }
    kb_dev->tasklet.func = irq::tasklet_func::bind<&kb_device::run_tasklet>(*kb_dev);
    irq::add_tasklet(&kb_dev->tasklet);
    APIC::io_enable(0x1);
    return true;
}

void kb_driver::cleanup(::dev::device *dev)
{
    auto *kb_dev = reinterpret_cast<kb_device *>(dev);
    if (active_kb_device == kb_dev)
        active_kb_device = nullptr;
    kb_dev->irq_registration.reset();
}

void kb_driver::on_io_request(io::request_t *request)
{
    kassert(request->type == io::chain_number::keyboard, "Error driver state");
    io::keyboard_request_t *req = reinterpret_cast<io::keyboard_request_t *>(request);
    io::status_t &status = req->status;
    kb_device *dev = reinterpret_cast<kb_device *>(req->get_current_device());

    switch (req->cmd_type)
    {
        case io::keyboard_request_t::command::set_led_cas:
            if (req->cmd_param)
                dev->led_status |= 0b100;
            else
                dev->led_status &= ~(0b100);
            set_led(dev->port_index, dev->led_status);
            status.failed_code = 0;
            status.io_is_completion = true;
            break;
        case io::keyboard_request_t::command::set_led_scroll:
            if (req->cmd_param)
                dev->led_status |= 0b001;
            else
                dev->led_status &= ~(0b001);
            set_led(dev->port_index, dev->led_status);
            status.failed_code = 0;
            status.io_is_completion = true;
            break;
        case io::keyboard_request_t::command::set_led_num:
            if (req->cmd_param)
                dev->led_status |= 0b010;
            else
                dev->led_status &= ~(0b010);
            set_led(dev->port_index, dev->led_status);
            status.failed_code = 0;
            status.io_is_completion = true;
            break;
        default:
            status.failed_code = 1;
            status.io_is_completion = true;
            break;
    }
}

//===============================
bool mouse_get(mouse_device *dev, io::mouse_data *data, bool &overflow);

irq::request_result mouse_device::on_interrupt(const irq::interrupt_info *, u64) noexcept
{
    auto data = read_ps2_fast();
    mouse_data_t md;
    md.set(timer::get_high_resolution_time(), data);
    {
        uctx::RawSpinLockUninterruptibleContext ctx(buffer_lock);
        if (!buffer.write(md))
            buffer_overflow = true;
    }
    irq::raise_tasklet(&tasklet);
    return irq::request_result::ok;
}

void mouse_device::run_tasklet() noexcept
{
    io::mouse_data md{};
    bool overflow = false;
    while (mouse_get(this, &md, overflow))
    {
        if (overflow)
        {
            if (auto *ps2 = dev::input::get_ps2_input_device(); ps2 != nullptr)
                ps2->publish_dropped();
            overflow = false;
            continue;
        }

        // Complete any legacy IO requests safely outside io_list_lock.
        freelibcxx::vector<io::mouse_request_t *> pending(memory::KernelCommonAllocatorV);
        {
            uctx::RawSpinLockUninterruptibleContext ctx(io_list_lock);
            if (!io_list.empty())
            {
                for (io::mouse_request_t *it : io_list)
                    pending.push_back(it);
                io_list.clear();
            }
        }
        for (io::mouse_request_t *it : pending)
        {
            it->result.get = md;
            it->status.failed_code = 0;
            it->status.io_is_completion = true;
            io::completion(it);
        }

        if (!term::framebuffer_user_enabled())
            continue;

        auto *ps2 = dev::input::get_ps2_input_device();
        if (ps2 == nullptr)
            continue;

        na_input_event_t frame[10]{};
        u32 n = 0;
        const u64 ts_ns = md.timestamp * 1000ULL;
        auto push_ev = [&](u16 type, u16 code, i32 value) {
            if (n < 9)
            {
                frame[n].timestamp_ns = ts_ns;
                frame[n].device_id = 0;
                frame[n].type = type;
                frame[n].code = code;
                frame[n].value = value;
                frame[n].flags = 0;
                n++;
            }
        };

        if (md.movement_x != 0)
            push_ev(NA_EV_REL, NA_REL_X, md.movement_x);
        // PS/2 Y axis is positive upward; Linux evdev REL_Y is positive downward.
        if (md.movement_y != 0)
            push_ev(NA_EV_REL, NA_REL_Y, -md.movement_y);
        // PS/2 Z wheel: positive is scroll down in Intellimouse; Linux evdev REL_WHEEL
        // is positive scroll up.
        if (md.movement_z != 0)
            push_ev(NA_EV_REL, NA_REL_WHEEL, -md.movement_z);

        const u8 buttons = (md.down_x ? 0x01 : 0) | (md.down_y ? 0x02 : 0) | (md.down_z ? 0x04 : 0) |
                           (md.down_a ? 0x08 : 0) | (md.down_b ? 0x10 : 0);
        const u8 diff = buttons ^ prev_buttons;
        prev_buttons = buttons;
        if (diff & 0x01)
            push_ev(NA_EV_KEY, NA_BTN_LEFT, (buttons & 0x01) ? 1 : 0);
        if (diff & 0x02)
            push_ev(NA_EV_KEY, NA_BTN_RIGHT, (buttons & 0x02) ? 1 : 0);
        if (diff & 0x04)
            push_ev(NA_EV_KEY, NA_BTN_MIDDLE, (buttons & 0x04) ? 1 : 0);
        if (diff & 0x08)
            push_ev(NA_EV_KEY, NA_BTN_SIDE, (buttons & 0x08) ? 1 : 0);
        if (diff & 0x10)
            push_ev(NA_EV_KEY, NA_BTN_EXTRA, (buttons & 0x10) ? 1 : 0);

        if (n > 0)
        {
            frame[n].timestamp_ns = ts_ns;
            frame[n].device_id = 0;
            frame[n].type = NA_EV_SYN;
            frame[n].code = NA_SYN_REPORT;
            frame[n].value = 0;
            frame[n].flags = 0;
            n++;
            ps2->publish_frame(frame, n);
        }
    }
}

bool set_mouse_rate(int port_index, u8 rate)
{
    write_ps2(port_index, 0xF3);
    if (!ack())
    {
        KLOG_WARN("set mouse rate (no ACK) failed");
        return false;
    }
    write_ps2(port_index, rate);
    if (!ack())
    {
        KLOG_WARN("set mouse rate (no ACK) failed");
        return false;
    }
    return true;
}

bool mouse_driver::setup(::dev::device *dev)
{
    mouse_device *ms_dev = reinterpret_cast<mouse_device *>(dev);
    auto &info = system_chip8042.devices[ms_dev->port_index];

    if (info.id == 0)
    {
        set_mouse_rate(ms_dev->port_index, 200);
        set_mouse_rate(ms_dev->port_index, 100);
        set_mouse_rate(ms_dev->port_index, 80);
        delay();
        u16 id = get_device_id(ms_dev->port_index);
        if (id == 0x3)
        {
            info.id = id;
            KLOG_INFO("mouse extension id {}", log::hex(id));
            ms_dev->extension_z = true;
            set_mouse_rate(ms_dev->port_index, 200);
            set_mouse_rate(ms_dev->port_index, 200);
            set_mouse_rate(ms_dev->port_index, 80);
            delay();
            id = get_device_id(ms_dev->port_index);
            if (id == 0x4)
            {
                info.id = id;
                KLOG_INFO("mouse extension id {}", log::hex(id));
                ms_dev->extension_buttons = true;
            }
        }
    }
    set_mouse_rate(ms_dev->port_index, 100);

    APIC::io_entry entry;
    entry.dest_apic_id = APIC::local_ID();
    entry.is_level_trigger_mode = false;
    entry.is_logic_mode = false;
    entry.is_disable = true;
    entry.low_level_polarity = false;
    entry.delivery_mode = APIC::io_entry::mode_t::fixed;

    auto intr = APIC::io_irq_setup(12, &entry);
    if (intr == 0)
    {
        KLOG_ERROR("unable to assign an interrupt vector to mouse GSI");
        return false;
    }
    ms_dev->irq_registration =
        irq::register_handler(intr, irq::hard_handler::bind<&mouse_device::on_interrupt>(*ms_dev));
    if (!ms_dev->irq_registration)
    {
        KLOG_ERROR("unable to register mouse interrupt handler vector {}", intr);
        return false;
    }
    ms_dev->tasklet.func = irq::tasklet_func::bind<&mouse_device::run_tasklet>(*ms_dev);
    irq::add_tasklet(&ms_dev->tasklet);

    write_ps2(ms_dev->port_index, 0xF4);
    if (!ack())
        KLOG_WARN("enable mouse report fail(no ACK)");

    flush();
    APIC::io_enable(12);
    return true;
}

void mouse_driver::cleanup(::dev::device *dev)
{
    auto *mouse_dev = reinterpret_cast<mouse_device *>(dev);
    mouse_dev->irq_registration.reset();
}

bool mouse_get(mouse_device *dev, io::mouse_data *data, bool &overflow)
{
    uctx::RawSpinLockUninterruptibleContext ctx(dev->buffer_lock);
    mouse_data_t dt;
    auto &buffer = dev->buffer;
    auto &last_data = dev->last_data;
    auto &last_index = dev->last_index;

    if (dev->buffer_overflow)
    {
        while (buffer.read(&dt))
        {
        }
        last_index = 0;
        dev->buffer_overflow = false;
        overflow = true;
        return true;
    }

    while (buffer.read(&dt))
    {
        switch (last_index)
        {
            case 0:
                last_data[last_index++] = dt.data;
                if (!(dt.data & 0b1000))
                {
                    KLOG_DEBUG("Unknown mouse packet header {}", log::hex(dt.data));
                    last_index = 0;
                }
                break;
            case 1:
                last_data[last_index++] = dt.data;
                break;
            case 2:
                last_data[last_index++] = dt.data;
                if (!dev->extension_z)
                {
                    data->movement_x = static_cast<i16>(static_cast<u16>(last_data[1]) - ((last_data[0] << 4) & 0x100));
                    data->movement_y = static_cast<i16>(static_cast<u16>(last_data[2]) - ((last_data[0] << 3) & 0x100));
                    data->down_x = (last_data[0] & 0b1) != 0;
                    data->down_y = (last_data[0] & 0b10) != 0;
                    data->down_z = (last_data[0] & 0b100) != 0;
                    data->down_a = false;
                    data->down_b = false;
                    data->movement_z = 0;
                    data->timestamp = dt.get_timestamp(timer::get_high_resolution_time());
                    last_index = 0;
                    return true;
                }
                break;
            case 3:
                last_data[last_index] = dt.data;
                last_index = 0;

                data->movement_x = static_cast<i16>(static_cast<u16>(last_data[1]) - ((last_data[0] << 4) & 0x100));
                data->movement_y = static_cast<i16>(static_cast<u16>(last_data[2]) - ((last_data[0] << 3) & 0x100));
                if (!dev->extension_buttons)
                {
                    data->movement_z = static_cast<i8>(last_data[3]);
                }
                else
                {
                    // 4-bit two's complement in bits 0..3
                    i8 z = static_cast<i8>(last_data[3] & 0x0F);
                    if (z & 0x08)
                        z |= static_cast<i8>(0xF0);
                    data->movement_z = z;
                }

                data->down_x = (last_data[0] & 0b1) != 0;
                data->down_y = (last_data[0] & 0b10) != 0;
                data->down_z = (last_data[0] & 0b100) != 0;
                data->down_a = (last_data[3] & 0b10000) != 0;
                data->down_b = (last_data[3] & 0b100000) != 0;
                data->timestamp = dt.get_timestamp(timer::get_high_resolution_time());
                return true;
        }
    }
    return false;
}

void mouse_driver::on_io_request(io::request_t *request)
{
    kassert(request->type == io::chain_number::mouse, "Error driver state");
    io::mouse_request_t *req = reinterpret_cast<io::mouse_request_t *>(request);
    io::status_t &status = req->status;
    mouse_device *dev = reinterpret_cast<mouse_device *>(req->get_current_device());

    switch (req->cmd_type)
    {
        case io::mouse_request_t::command::get: {
            bool overflow = false;
            if (mouse_get(dev, &req->result.get, overflow) && !overflow)
            {
                if (request->poll)
                    status.poll_status = 0;
                else
                    status.failed_code = 0;
                status.io_is_completion = true;
            }
            else
            {
                {
                    uctx::RawSpinLockUninterruptibleContext ctx(dev->io_list_lock);
                    dev->io_list.push_back(req);
                }
                if (request->poll)
                    status.poll_status = 1;
                status.io_is_completion = false;
            }
            break;
        }
        case io::mouse_request_t::command::set_speed:
            status.failed_code = 0;
            status.io_is_completion = true;
            break;
        default:
            status.failed_code = 1;
            status.io_is_completion = true;
            break;
    }
}

} // namespace arch::device::chip8042
