#pragma once

#include "kernel/common.hpp"
#include "naos/input.h"

namespace input
{
enum class terminal_target : u8
{
    none,
    user,
    kernel,
};

// Kernel debug console escape hatch: strictly requires Ctrl+Alt+F12 (enter
// kernel debug console) or Ctrl+Alt+F1 (return to active userland VT), so
// normal applications can freely use Ctrl+F12 / Ctrl+F1.
constexpr terminal_target terminal_shortcut_target(u16 evdev_key, bool control, bool alt) noexcept
{
    if (!control || !alt)
        return terminal_target::none;
    if (evdev_key == NA_KEY_F1)
        return terminal_target::user;
    if (evdev_key == NA_KEY_F12)
        return terminal_target::kernel;
    return terminal_target::none;
}
} // namespace input
