#pragma once

#include <cstdint>
#include <naos/input.h>
#include <vterm_keycodes.h>

namespace consoled
{
struct evdev_keymap_state
{
    bool left_ctrl = false;
    bool right_ctrl = false;
    bool left_alt = false;
    bool right_alt = false;
    bool left_shift = false;
    bool right_shift = false;
    bool left_meta = false;
    bool right_meta = false;
    bool capslock = false;
    bool numlock = false;
    bool scrolllock = false;
    bool compose_grave = false;

    void reset_modifiers() noexcept
    {
        left_ctrl = right_ctrl = false;
        left_alt = right_alt = false;
        left_shift = right_shift = false;
        left_meta = right_meta = false;
        compose_grave = false;
    }

    void sync_from_focus(const uint16_t *pressed_keys, uint32_t pressed_count, uint32_t led_mask) noexcept
    {
        reset_modifiers();
        numlock = (led_mask & NA_LED_BIT_NUML) != 0;
        capslock = (led_mask & NA_LED_BIT_CAPSL) != 0;
        scrolllock = (led_mask & NA_LED_BIT_SCROLLL) != 0;
        for (uint32_t i = 0; i < pressed_count && i < NA_INPUT_CTRL_MAX_PRESSED_KEYS; ++i)
            (void)update_modifier(pressed_keys[i], true);
    }

    bool ctrl() const noexcept { return left_ctrl || right_ctrl; }
    bool alt() const noexcept { return left_alt || right_alt; }
    bool shift() const noexcept { return left_shift || right_shift; }

    VTermModifier vterm_modifiers() const noexcept
    {
        VTermModifier mods = VTERM_MOD_NONE;
        if (ctrl())
            mods = static_cast<VTermModifier>(mods | VTERM_MOD_CTRL);
        if (alt())
            mods = static_cast<VTermModifier>(mods | VTERM_MOD_ALT);
        if (shift())
            mods = static_cast<VTermModifier>(mods | VTERM_MOD_SHIFT);
        return mods;
    }

    bool update_modifier(uint16_t code, bool down) noexcept
    {
        switch (code)
        {
            case NA_KEY_LEFTCTRL:
                left_ctrl = down;
                return true;
            case NA_KEY_RIGHTCTRL:
                right_ctrl = down;
                return true;
            case NA_KEY_LEFTALT:
                left_alt = down;
                return true;
            case NA_KEY_RIGHTALT:
                right_alt = down;
                return true;
            case NA_KEY_LEFTSHIFT:
                left_shift = down;
                return true;
            case NA_KEY_RIGHTSHIFT:
                right_shift = down;
                return true;
            case NA_KEY_LEFTMETA:
                left_meta = down;
                return true;
            case NA_KEY_RIGHTMETA:
                right_meta = down;
                return true;
            default:
                return false;
        }
    }
};

constexpr bool evdev_key_to_vterm(uint16_t code, VTermKey &result) noexcept
{
    switch (code)
    {
        case NA_KEY_ENTER:
        case NA_KEY_KPENTER:
            result = VTERM_KEY_ENTER;
            return true;
        case NA_KEY_TAB:
            result = VTERM_KEY_TAB;
            return true;
        case NA_KEY_BACKSPACE:
            result = VTERM_KEY_BACKSPACE;
            return true;
        case NA_KEY_ESC:
            result = VTERM_KEY_ESCAPE;
            return true;
        case NA_KEY_UP:
            result = VTERM_KEY_UP;
            return true;
        case NA_KEY_DOWN:
            result = VTERM_KEY_DOWN;
            return true;
        case NA_KEY_LEFT:
            result = VTERM_KEY_LEFT;
            return true;
        case NA_KEY_RIGHT:
            result = VTERM_KEY_RIGHT;
            return true;
        case NA_KEY_HOME:
            result = VTERM_KEY_HOME;
            return true;
        case NA_KEY_END:
            result = VTERM_KEY_END;
            return true;
        case NA_KEY_INSERT:
            result = VTERM_KEY_INS;
            return true;
        case NA_KEY_DELETE:
            result = VTERM_KEY_DEL;
            return true;
        case NA_KEY_PAGEUP:
            result = VTERM_KEY_PAGEUP;
            return true;
        case NA_KEY_PAGEDOWN:
            result = VTERM_KEY_PAGEDOWN;
            return true;
        default:
            return false;
    }
}

constexpr uint32_t evdev_key_to_char(uint16_t code, bool shift, bool capslock) noexcept
{
    uint32_t ch = 0;
    switch (code)
    {
        case NA_KEY_1:
            ch = shift ? '!' : '1';
            break;
        case NA_KEY_2:
            ch = shift ? '@' : '2';
            break;
        case NA_KEY_3:
            ch = shift ? '#' : '3';
            break;
        case NA_KEY_4:
            ch = shift ? '$' : '4';
            break;
        case NA_KEY_5:
            ch = shift ? '%' : '5';
            break;
        case NA_KEY_6:
            ch = shift ? '^' : '6';
            break;
        case NA_KEY_7:
            ch = shift ? '&' : '7';
            break;
        case NA_KEY_8:
            ch = shift ? '*' : '8';
            break;
        case NA_KEY_9:
            ch = shift ? '(' : '9';
            break;
        case NA_KEY_0:
            ch = shift ? ')' : '0';
            break;
        case NA_KEY_MINUS:
            ch = shift ? '_' : '-';
            break;
        case NA_KEY_EQUAL:
            ch = shift ? '+' : '=';
            break;
        case NA_KEY_Q:
            ch = 'q';
            break;
        case NA_KEY_W:
            ch = 'w';
            break;
        case NA_KEY_E:
            ch = 'e';
            break;
        case NA_KEY_R:
            ch = 'r';
            break;
        case NA_KEY_T:
            ch = 't';
            break;
        case NA_KEY_Y:
            ch = 'y';
            break;
        case NA_KEY_U:
            ch = 'u';
            break;
        case NA_KEY_I:
            ch = 'i';
            break;
        case NA_KEY_O:
            ch = 'o';
            break;
        case NA_KEY_P:
            ch = 'p';
            break;
        case NA_KEY_LEFTBRACE:
            ch = shift ? '{' : '[';
            break;
        case NA_KEY_RIGHTBRACE:
            ch = shift ? '}' : ']';
            break;
        case NA_KEY_A:
            ch = 'a';
            break;
        case NA_KEY_S:
            ch = 's';
            break;
        case NA_KEY_D:
            ch = 'd';
            break;
        case NA_KEY_F:
            ch = 'f';
            break;
        case NA_KEY_G:
            ch = 'g';
            break;
        case NA_KEY_H:
            ch = 'h';
            break;
        case NA_KEY_J:
            ch = 'j';
            break;
        case NA_KEY_K:
            ch = 'k';
            break;
        case NA_KEY_L:
            ch = 'l';
            break;
        case NA_KEY_SEMICOLON:
            ch = shift ? ':' : ';';
            break;
        case NA_KEY_APOSTROPHE:
            ch = shift ? '"' : '\'';
            break;
        case NA_KEY_GRAVE:
            ch = shift ? '~' : '`';
            break;
        case NA_KEY_BACKSLASH:
            ch = shift ? '|' : '\\';
            break;
        case NA_KEY_Z:
            ch = 'z';
            break;
        case NA_KEY_X:
            ch = 'x';
            break;
        case NA_KEY_C:
            ch = 'c';
            break;
        case NA_KEY_V:
            ch = 'v';
            break;
        case NA_KEY_B:
            ch = 'b';
            break;
        case NA_KEY_N:
            ch = 'n';
            break;
        case NA_KEY_M:
            ch = 'm';
            break;
        case NA_KEY_COMMA:
            ch = shift ? '<' : ',';
            break;
        case NA_KEY_DOT:
            ch = shift ? '>' : '.';
            break;
        case NA_KEY_SLASH:
            ch = shift ? '?' : '/';
            break;
        case NA_KEY_SPACE:
            ch = ' ';
            break;
        case NA_KEY_KPASTERISK:
            ch = '*';
            break;
        case NA_KEY_KPMINUS:
            ch = '-';
            break;
        case NA_KEY_KPPLUS:
            ch = '+';
            break;
        case NA_KEY_KPSLASH:
            ch = '/';
            break;
        case NA_KEY_KP0:
            ch = '0';
            break;
        case NA_KEY_KP1:
            ch = '1';
            break;
        case NA_KEY_KP2:
            ch = '2';
            break;
        case NA_KEY_KP3:
            ch = '3';
            break;
        case NA_KEY_KP4:
            ch = '4';
            break;
        case NA_KEY_KP5:
            ch = '5';
            break;
        case NA_KEY_KP6:
            ch = '6';
            break;
        case NA_KEY_KP7:
            ch = '7';
            break;
        case NA_KEY_KP8:
            ch = '8';
            break;
        case NA_KEY_KP9:
            ch = '9';
            break;
        case NA_KEY_KPDOT:
            ch = '.';
            break;
        default:
            return 0;
    }
    if (ch >= 'a' && ch <= 'z' && (shift ^ capslock))
        ch = ch - 'a' + 'A';
    return ch;
}
} // namespace consoled
