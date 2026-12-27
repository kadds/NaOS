//! Shared Linux evdev keymap and modifier state tracker.
//! Tracks left/right modifiers independently so releasing one Shift/Ctrl/Alt/Meta
//! never clears the modifier while the opposite key is still held.

use naos_sys::input as abi;

pub const MOD_CTRL: u8 = 1 << 0;
pub const MOD_ALT: u8 = 1 << 1;
pub const MOD_SHIFT: u8 = 1 << 2;
pub const MOD_META: u8 = 1 << 3;

#[derive(Default, Clone, Copy, Debug)]
pub struct KeymapState {
    left_ctrl: bool,
    right_ctrl: bool,
    left_alt: bool,
    right_alt: bool,
    left_shift: bool,
    right_shift: bool,
    left_meta: bool,
    right_meta: bool,
    pub capslock: bool,
    pub numlock: bool,
    pub scrolllock: bool,
    compose_grave: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MappedKey {
    Char(char),
    Special(u16),
    None,
}

impl KeymapState {
    pub fn reset_modifiers(&mut self) {
        self.left_ctrl = false;
        self.right_ctrl = false;
        self.left_alt = false;
        self.right_alt = false;
        self.left_shift = false;
        self.right_shift = false;
        self.left_meta = false;
        self.right_meta = false;
        self.compose_grave = false;
    }

    pub fn sync_from_focus(&mut self, pressed_keys: &[u16], led_mask: u32) {
        self.reset_modifiers();
        self.numlock = (led_mask & abi::LED_BIT_NUML) != 0;
        self.capslock = (led_mask & abi::LED_BIT_CAPSL) != 0;
        self.scrolllock = (led_mask & abi::LED_BIT_SCROLLL) != 0;
        for &code in pressed_keys {
            self.update_modifier(code, true);
        }
    }

    pub fn modifiers(&self) -> u8 {
        let mut m = 0u8;
        if self.left_ctrl || self.right_ctrl {
            m |= MOD_CTRL;
        }
        if self.left_alt || self.right_alt {
            m |= MOD_ALT;
        }
        if self.left_shift || self.right_shift {
            m |= MOD_SHIFT;
        }
        if self.left_meta || self.right_meta {
            m |= MOD_META;
        }
        m
    }

    pub fn update_modifier(&mut self, code: u16, down: bool) -> bool {
        match code {
            abi::KEY_LEFTCTRL => self.left_ctrl = down,
            abi::KEY_RIGHTCTRL => self.right_ctrl = down,
            abi::KEY_LEFTALT => self.left_alt = down,
            abi::KEY_RIGHTALT => self.right_alt = down,
            abi::KEY_LEFTSHIFT => self.left_shift = down,
            abi::KEY_RIGHTSHIFT => self.right_shift = down,
            abi::KEY_LEFTMETA => self.left_meta = down,
            abi::KEY_RIGHTMETA => self.right_meta = down,
            _ => return false,
        }
        true
    }

    pub fn process_key(&mut self, code: u16, value: i32) -> (MappedKey, u8) {
        let down = value != abi::KEY_VALUE_RELEASE;
        if self.update_modifier(code, down) {
            return (MappedKey::None, self.modifiers());
        }
        if !down {
            return (MappedKey::None, self.modifiers());
        }
        if value == abi::KEY_VALUE_PRESS {
            match code {
                abi::KEY_CAPSLOCK => {
                    self.capslock = !self.capslock;
                    return (MappedKey::None, self.modifiers());
                }
                abi::KEY_NUMLOCK => {
                    self.numlock = !self.numlock;
                    return (MappedKey::None, self.modifiers());
                }
                abi::KEY_SCROLLLOCK => {
                    self.scrolllock = !self.scrolllock;
                    return (MappedKey::None, self.modifiers());
                }
                _ => {}
            }
        }
        let mods = self.modifiers();
        let shift = (mods & MOD_SHIFT) != 0;
        let ctrl = (mods & MOD_CTRL) != 0;
        let alt = (mods & MOD_ALT) != 0;

        if !self.numlock {
            let nav = match code {
                abi::KEY_KP8 => Some(abi::KEY_UP),
                abi::KEY_KP2 => Some(abi::KEY_DOWN),
                abi::KEY_KP4 => Some(abi::KEY_LEFT),
                abi::KEY_KP6 => Some(abi::KEY_RIGHT),
                abi::KEY_KP7 => Some(abi::KEY_HOME),
                abi::KEY_KP1 => Some(abi::KEY_END),
                abi::KEY_KP9 => Some(abi::KEY_PAGEUP),
                abi::KEY_KP3 => Some(abi::KEY_PAGEDOWN),
                abi::KEY_KP0 => Some(abi::KEY_INSERT),
                abi::KEY_KPDOT => Some(abi::KEY_DELETE),
                _ => None,
            };
            if let Some(sp) = nav {
                return (MappedKey::Special(sp), mods);
            }
        }

        let ch = match code {
            abi::KEY_1 => Some(if shift { '!' } else { '1' }),
            abi::KEY_2 => Some(if shift { '@' } else { '2' }),
            abi::KEY_3 => Some(if shift { '#' } else { '3' }),
            abi::KEY_4 => Some(if shift { '$' } else { '4' }),
            abi::KEY_5 => Some(if shift { '%' } else { '5' }),
            abi::KEY_6 => Some(if shift { '^' } else { '6' }),
            abi::KEY_7 => Some(if shift { '&' } else { '7' }),
            abi::KEY_8 => Some(if shift { '*' } else { '8' }),
            abi::KEY_9 => Some(if shift { '(' } else { '9' }),
            abi::KEY_0 => Some(if shift { ')' } else { '0' }),
            abi::KEY_MINUS => Some(if shift { '_' } else { '-' }),
            abi::KEY_EQUAL => Some(if shift { '+' } else { '=' }),
            abi::KEY_Q => Some('q'),
            abi::KEY_W => Some('w'),
            abi::KEY_E => Some('e'),
            abi::KEY_R => Some('r'),
            abi::KEY_T => Some('t'),
            abi::KEY_Y => Some('y'),
            abi::KEY_U => Some('u'),
            abi::KEY_I => Some('i'),
            abi::KEY_O => Some('o'),
            abi::KEY_P => Some('p'),
            abi::KEY_LEFTBRACE => Some(if shift { '{' } else { '[' }),
            abi::KEY_RIGHTBRACE => Some(if shift { '}' } else { ']' }),
            abi::KEY_A => Some('a'),
            abi::KEY_S => Some('s'),
            abi::KEY_D => Some('d'),
            abi::KEY_F => Some('f'),
            abi::KEY_G => Some('g'),
            abi::KEY_H => Some('h'),
            abi::KEY_J => Some('j'),
            abi::KEY_K => Some('k'),
            abi::KEY_L => Some('l'),
            abi::KEY_SEMICOLON => Some(if shift { ':' } else { ';' }),
            abi::KEY_APOSTROPHE => Some(if shift { '"' } else { '\'' }),
            abi::KEY_GRAVE => Some(if shift { '~' } else { '`' }),
            abi::KEY_BACKSLASH => Some(if shift { '|' } else { '\\' }),
            abi::KEY_Z => Some('z'),
            abi::KEY_X => Some('x'),
            abi::KEY_C => Some('c'),
            abi::KEY_V => Some('v'),
            abi::KEY_B => Some('b'),
            abi::KEY_N => Some('n'),
            abi::KEY_M => Some('m'),
            abi::KEY_COMMA => Some(if shift { '<' } else { ',' }),
            abi::KEY_DOT => Some(if shift { '>' } else { '.' }),
            abi::KEY_SLASH => Some(if shift { '?' } else { '/' }),
            abi::KEY_SPACE => Some(' '),
            abi::KEY_KPASTERISK => Some('*'),
            abi::KEY_KPMINUS => Some('-'),
            abi::KEY_KPPLUS => Some('+'),
            abi::KEY_KPSLASH => Some('/'),
            abi::KEY_KP0 => Some('0'),
            abi::KEY_KP1 => Some('1'),
            abi::KEY_KP2 => Some('2'),
            abi::KEY_KP3 => Some('3'),
            abi::KEY_KP4 => Some('4'),
            abi::KEY_KP5 => Some('5'),
            abi::KEY_KP6 => Some('6'),
            abi::KEY_KP7 => Some('7'),
            abi::KEY_KP8 => Some('8'),
            abi::KEY_KP9 => Some('9'),
            abi::KEY_KPDOT => Some('.'),
            _ => None,
        };

        if let Some(mut c) = ch {
            if c.is_ascii_lowercase() && (shift ^ self.capslock) {
                c = c.to_ascii_uppercase();
            }
            if code == abi::KEY_GRAVE && !ctrl && !alt && !shift {
                self.compose_grave = true;
                return (MappedKey::None, mods);
            }
            if self.compose_grave {
                self.compose_grave = false;
                if c == 'a' {
                    c = '\u{00e0}';
                }
            }
            return (MappedKey::Char(c), mods);
        }

        (MappedKey::Special(code), mods)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn independent_left_right_shift_and_capslock() {
        let mut km = KeymapState::default();
        km.process_key(abi::KEY_LEFTSHIFT, abi::KEY_VALUE_PRESS);
        km.process_key(abi::KEY_RIGHTSHIFT, abi::KEY_VALUE_PRESS);
        km.process_key(abi::KEY_LEFTSHIFT, abi::KEY_VALUE_RELEASE);
        assert_eq!(km.modifiers(), MOD_SHIFT);
        assert_eq!(
            km.process_key(abi::KEY_A, abi::KEY_VALUE_PRESS).0,
            MappedKey::Char('A')
        );
        km.process_key(abi::KEY_RIGHTSHIFT, abi::KEY_VALUE_RELEASE);
        assert_eq!(km.modifiers(), 0);

        // Repeat on CapsLock must not toggle.
        km.process_key(abi::KEY_CAPSLOCK, abi::KEY_VALUE_PRESS);
        assert!(km.capslock);
        km.process_key(abi::KEY_CAPSLOCK, abi::KEY_VALUE_REPEAT);
        assert!(km.capslock);
        assert_eq!(
            km.process_key(abi::KEY_A, abi::KEY_VALUE_PRESS).0,
            MappedKey::Char('A')
        );
    }
}
