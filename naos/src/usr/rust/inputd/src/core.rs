//! Platform-independent inputd core state machine:
//! - Per-device pressed key tracking with cross-device refcounting
//! - Synthetic release on SYN_DROPPED or device disconnect (prevents stuck keys)
//! - Global Lock LED state (ignores key repeat)
//! - Multi-VT Seat/Focus routing and Ctrl+Alt+F1..F11 switching

use naos_idl::input_device::InputDeviceInfo;
use naos_sys::input as abi;
use std::collections::BTreeMap;

pub const MAX_KEYS: usize = 768;
pub const MAX_VTS: u32 = 11;
pub const MAX_SESSIONS: usize = 64;

#[derive(Clone)]
pub struct DeviceState {
    pub device_id: u32,
    pub info: InputDeviceInfo,
    pressed: [u64; MAX_KEYS / 64],
}

impl DeviceState {
    pub fn new(device_id: u32, info: InputDeviceInfo) -> Self {
        Self {
            device_id,
            info,
            pressed: [0; MAX_KEYS / 64],
        }
    }

    pub fn is_pressed(&self, code: u16) -> bool {
        let idx = usize::from(code);
        if idx >= MAX_KEYS {
            return false;
        }
        (self.pressed[idx / 64] & (1u64 << (idx % 64))) != 0
    }

    fn set_pressed(&mut self, code: u16, down: bool) -> bool {
        let idx = usize::from(code);
        if idx >= MAX_KEYS {
            return false;
        }
        let mask = 1u64 << (idx % 64);
        let was = (self.pressed[idx / 64] & mask) != 0;
        if down {
            self.pressed[idx / 64] |= mask;
        } else {
            self.pressed[idx / 64] &= !mask;
        }
        was
    }

    fn drain_pressed(&mut self) -> Vec<u16> {
        let mut out = Vec::new();
        for (word_idx, word) in self.pressed.iter_mut().enumerate() {
            let mut bits = *word;
            *word = 0;
            while bits != 0 {
                let tz = bits.trailing_zeros() as usize;
                out.push((word_idx * 64 + tz) as u16);
                bits &= bits - 1;
            }
        }
        out
    }
}

#[derive(Clone, Debug)]
pub struct SessionRecord {
    pub session_id: u32,
    pub role: u32,
    pub assigned_vt: u32,
    pub client_name: [u8; 64],
    pub client_name_len: u32,
    pub focused: bool,
    pub display_active: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SeatAction {
    ForwardEvents(Vec<abi::InputEvent>),
    SyncLeds(u32),
    ControlToSession {
        session_id: u32,
        frame: abi::InputControlFrame,
    },
    BroadcastControl(abi::InputControlFrame),
}

pub struct InputCore {
    next_device_id: u32,
    next_session_id: u32,
    seat_generation: u64,
    next_switch_token: u64,
    devices: BTreeMap<u32, DeviceState>,
    key_refcount: [u8; MAX_KEYS],
    led_mask: u32,
    sessions: BTreeMap<u32, SessionRecord>,
    active_session_id: Option<u32>,
    pending_vt_switch: Option<(u64, u32)>, // (switch_token, target_session_id)
    kernel_preempted: bool,
}

impl Default for InputCore {
    fn default() -> Self {
        Self::new()
    }
}

impl InputCore {
    pub fn new() -> Self {
        Self {
            next_device_id: 1,
            next_session_id: 1,
            seat_generation: 1,
            next_switch_token: 1,
            devices: BTreeMap::new(),
            key_refcount: [0; MAX_KEYS],
            led_mask: 0,
            sessions: BTreeMap::new(),
            active_session_id: None,
            pending_vt_switch: None,
            kernel_preempted: false,
        }
    }

    pub fn led_mask(&self) -> u32 {
        self.led_mask
    }

    pub fn seat_generation(&self) -> u64 {
        self.seat_generation
    }

    pub fn active_session_id(&self) -> Option<u32> {
        self.active_session_id
    }

    pub fn is_kernel_preempted(&self) -> bool {
        self.kernel_preempted
    }

    pub fn devices(&self) -> impl Iterator<Item = &DeviceState> {
        self.devices.values()
    }

    pub fn device(&self, device_id: u32) -> Option<&DeviceState> {
        self.devices.get(&device_id)
    }

    pub fn sessions(&self) -> impl Iterator<Item = &SessionRecord> {
        self.sessions.values()
    }

    pub fn session(&self, session_id: u32) -> Option<&SessionRecord> {
        self.sessions.get(&session_id)
    }

    pub fn pressed_keys_snapshot(&self) -> ([u16; abi::INPUT_CTRL_MAX_PRESSED_KEYS], u32) {
        let mut out = [0u16; abi::INPUT_CTRL_MAX_PRESSED_KEYS];
        let mut count = 0usize;
        for (code, &rc) in self.key_refcount.iter().enumerate() {
            if rc > 0 && count < out.len() {
                out[count] = code as u16;
                count += 1;
            }
        }
        (out, count as u32)
    }

    fn ctrl_down(&self) -> bool {
        self.key_refcount[usize::from(abi::KEY_LEFTCTRL)] > 0
            || self.key_refcount[usize::from(abi::KEY_RIGHTCTRL)] > 0
    }

    fn alt_down(&self) -> bool {
        self.key_refcount[usize::from(abi::KEY_LEFTALT)] > 0
            || self.key_refcount[usize::from(abi::KEY_RIGHTALT)] > 0
    }

    pub fn add_device(&mut self, info: InputDeviceInfo) -> (u32, Vec<SeatAction>) {
        let id = self.next_device_id;
        self.next_device_id = self.next_device_id.wrapping_add(1).max(1);
        self.devices.insert(id, DeviceState::new(id, info));
        let mut actions = vec![SeatAction::BroadcastControl(abi::InputControlFrame {
            control_kind: abi::INPUT_CTRL_DEVICE_ADDED,
            device_id: id,
            led_mask: self.led_mask,
            ..Default::default()
        })];
        if (info.ev_bits & (1u64 << abi::EV_LED)) != 0 {
            actions.push(SeatAction::SyncLeds(self.led_mask));
        }
        (id, actions)
    }

    pub fn remove_device(&mut self, device_id: u32, timestamp_ns: u64) -> Vec<SeatAction> {
        let mut actions = Vec::new();
        if let Some(mut dev) = self.devices.remove(&device_id) {
            let released = self.release_device_keys(&mut dev, timestamp_ns);
            if !released.is_empty() {
                actions.push(SeatAction::ForwardEvents(released));
            }
            actions.push(SeatAction::BroadcastControl(abi::InputControlFrame {
                control_kind: abi::INPUT_CTRL_DEVICE_REMOVED,
                device_id,
                ..Default::default()
            }));
        }
        actions
    }

    fn release_device_keys(&mut self, dev: &mut DeviceState, timestamp_ns: u64) -> Vec<abi::InputEvent> {
        let keys = dev.drain_pressed();
        if keys.is_empty() {
            return Vec::new();
        }
        let mut out = Vec::with_capacity(keys.len() + 1);
        for code in keys {
            let idx = usize::from(code);
            if idx < MAX_KEYS && self.key_refcount[idx] > 0 {
                self.key_refcount[idx] -= 1;
            }
            out.push(abi::InputEvent {
                timestamp_ns,
                device_id: dev.device_id,
                event_type: abi::EV_KEY,
                code,
                value: abi::KEY_VALUE_RELEASE,
                flags: abi::INPUT_EVENT_FLAG_SYNTHETIC,
            });
        }
        out.push(abi::InputEvent {
            timestamp_ns,
            device_id: dev.device_id,
            event_type: abi::EV_SYN,
            code: abi::SYN_REPORT,
            value: 0,
            flags: abi::INPUT_EVENT_FLAG_SYNTHETIC,
        });
        out
    }

    pub fn open_session(
        &mut self,
        role: u32,
        preferred_vt: u32,
        client_name: [u8; 64],
        client_name_len: u32,
    ) -> Result<(u32, u32, Vec<SeatAction>), i64> {
        if self.sessions.len() >= MAX_SESSIONS {
            return Err(-12); // ENOMEM
        }
        if role != abi::INPUT_ROLE_CONSOLE_VT
            && role != abi::INPUT_ROLE_COMPOSITOR
            && role != abi::INPUT_ROLE_MONITOR
        {
            return Err(-22); // EINVAL
        }
        let assigned_vt = if role == abi::INPUT_ROLE_MONITOR {
            0
        } else if preferred_vt != 0 {
            if preferred_vt > MAX_VTS {
                return Err(-22);
            }
            if self.sessions.values().any(|s| s.assigned_vt == preferred_vt) {
                return Err(-16); // EBUSY
            }
            preferred_vt
        } else {
            let mut found = None;
            for vt in 1..=MAX_VTS {
                if !self.sessions.values().any(|s| s.assigned_vt == vt) {
                    found = Some(vt);
                    break;
                }
            }
            found.ok_or(-16i64)?
        };

        let session_id = self.next_session_id;
        self.next_session_id = self.next_session_id.wrapping_add(1).max(1);
        let becomes_active = role != abi::INPUT_ROLE_MONITOR && self.active_session_id.is_none();

        let rec = SessionRecord {
            session_id,
            role,
            assigned_vt,
            client_name,
            client_name_len: client_name_len.min(64),
            focused: becomes_active && !self.kernel_preempted,
            display_active: becomes_active && !self.kernel_preempted,
        };
        self.sessions.insert(session_id, rec);

        let mut actions = Vec::new();
        if becomes_active {
            self.active_session_id = Some(session_id);
            self.seat_generation += 1;
            if !self.kernel_preempted {
                let (pressed_keys, pressed_count) = self.pressed_keys_snapshot();
                actions.push(SeatAction::ControlToSession {
                    session_id,
                    frame: abi::InputControlFrame {
                        control_kind: abi::INPUT_CTRL_FOCUS_ENTER,
                        led_mask: self.led_mask,
                        pressed_count,
                        token: self.seat_generation,
                        pressed_keys,
                        ..Default::default()
                    },
                });
            }
        }
        Ok((session_id, assigned_vt, actions))
    }

    pub fn close_session(&mut self, session_id: u32) -> Vec<SeatAction> {
        let mut actions = Vec::new();
        self.sessions.remove(&session_id);
        if self.active_session_id == Some(session_id) {
            self.active_session_id = None;
            self.pending_vt_switch = None;
            // Fallback to lowest-numbered remaining VT session.
            let next = self
                .sessions
                .values()
                .filter(|s| s.assigned_vt != 0)
                .min_by_key(|s| s.assigned_vt)
                .map(|s| s.session_id);
            if let Some(next_id) = next {
                actions.extend(self.activate_session_immediately(next_id));
            }
        }
        actions
    }

    fn activate_session_immediately(&mut self, target_id: u32) -> Vec<SeatAction> {
        let mut actions = Vec::new();
        self.active_session_id = Some(target_id);
        self.seat_generation += 1;
        let generation = self.seat_generation;
        if let Some(sess) = self.sessions.get_mut(&target_id) {
            sess.focused = !self.kernel_preempted;
            sess.display_active = !self.kernel_preempted;
        }
        if !self.kernel_preempted {
            let (pressed_keys, pressed_count) = self.pressed_keys_snapshot();
            actions.push(SeatAction::ControlToSession {
                session_id: target_id,
                frame: abi::InputControlFrame {
                    control_kind: abi::INPUT_CTRL_DISPLAY_RESUME,
                    token: generation,
                    ..Default::default()
                },
            });
            actions.push(SeatAction::ControlToSession {
                session_id: target_id,
                frame: abi::InputControlFrame {
                    control_kind: abi::INPUT_CTRL_FOCUS_ENTER,
                    led_mask: self.led_mask,
                    pressed_count,
                    token: generation,
                    pressed_keys,
                    ..Default::default()
                },
            });
        }
        actions
    }

    pub fn request_vt_switch(&mut self, target_vt: u32) -> Result<(Option<u64>, Vec<SeatAction>), i64> {
        if target_vt == 0 || target_vt > MAX_VTS {
            return Err(-22); // EINVAL
        }
        let Some(target_id) = self
            .sessions
            .values()
            .find(|s| s.assigned_vt == target_vt)
            .map(|s| s.session_id)
        else {
            return Err(-2); // ENOENT
        };
        if self.active_session_id == Some(target_id) {
            return Ok((None, Vec::new()));
        }

        let mut actions = Vec::new();
        let token = self.next_switch_token;
        self.next_switch_token += 1;

        if let Some(old_id) = self.active_session_id {
            if let Some(old) = self.sessions.get_mut(&old_id) {
                old.focused = false;
                old.display_active = false;
            }
            self.seat_generation += 1;
            actions.push(SeatAction::ControlToSession {
                session_id: old_id,
                frame: abi::InputControlFrame {
                    control_kind: abi::INPUT_CTRL_FOCUS_LEAVE,
                    token: self.seat_generation,
                    ..Default::default()
                },
            });
            actions.push(SeatAction::ControlToSession {
                session_id: old_id,
                frame: abi::InputControlFrame {
                    control_kind: abi::INPUT_CTRL_DISPLAY_SUSPEND,
                    token,
                    ..Default::default()
                },
            });
            self.pending_vt_switch = Some((token, target_id));
            return Ok((Some(token), actions));
        }

        actions.extend(self.activate_session_immediately(target_id));
        Ok((None, actions))
    }

    pub fn complete_vt_switch(&mut self, token: u64) -> Vec<SeatAction> {
        let Some((pending_token, target_id)) = self.pending_vt_switch else {
            return Vec::new();
        };
        if pending_token != token {
            return Vec::new();
        }
        self.pending_vt_switch = None;
        if !self.sessions.contains_key(&target_id) {
            return Vec::new();
        }
        self.activate_session_immediately(target_id)
    }

    pub fn on_kernel_display_ownership(&mut self, user_enabled: bool) -> Vec<SeatAction> {
        let mut actions = Vec::new();
        self.kernel_preempted = !user_enabled;
        let Some(active_id) = self.active_session_id else {
            return actions;
        };
        self.seat_generation += 1;
        let generation = self.seat_generation;
        if let Some(sess) = self.sessions.get_mut(&active_id) {
            sess.focused = user_enabled;
            sess.display_active = user_enabled;
        }
        if !user_enabled {
            actions.push(SeatAction::ControlToSession {
                session_id: active_id,
                frame: abi::InputControlFrame {
                    control_kind: abi::INPUT_CTRL_FOCUS_LEAVE,
                    token: generation,
                    ..Default::default()
                },
            });
            actions.push(SeatAction::ControlToSession {
                session_id: active_id,
                frame: abi::InputControlFrame {
                    control_kind: abi::INPUT_CTRL_DISPLAY_SUSPEND,
                    token: generation,
                    ..Default::default()
                },
            });
        } else {
            let (pressed_keys, pressed_count) = self.pressed_keys_snapshot();
            actions.push(SeatAction::ControlToSession {
                session_id: active_id,
                frame: abi::InputControlFrame {
                    control_kind: abi::INPUT_CTRL_DISPLAY_RESUME,
                    token: generation,
                    ..Default::default()
                },
            });
            actions.push(SeatAction::ControlToSession {
                session_id: active_id,
                frame: abi::InputControlFrame {
                    control_kind: abi::INPUT_CTRL_FOCUS_ENTER,
                    led_mask: self.led_mask,
                    pressed_count,
                    token: generation,
                    pressed_keys,
                    ..Default::default()
                },
            });
        }
        actions
    }

    pub fn process_events(
        &mut self,
        device_id: u32,
        events: &[abi::InputEvent],
    ) -> (Option<u64>, Vec<SeatAction>) {
        let mut actions = Vec::new();
        let mut forward = Vec::with_capacity(events.len());
        let mut switch_token = None;
        let mut led_changed = false;

        for &raw in events {
            let mut ev = raw;
            ev.device_id = device_id;

            if ev.event_type == abi::EV_SYN && ev.code == abi::SYN_DROPPED {
                if let Some(mut dev) = self.devices.remove(&device_id) {
                    let released = self.release_device_keys(&mut dev, ev.timestamp_ns);
                    self.devices.insert(device_id, dev);
                    forward.extend(released);
                }
                forward.push(ev);
                continue;
            }

            if ev.event_type == abi::EV_KEY {
                let code = ev.code;
                let idx = usize::from(code);
                if ev.value == abi::KEY_VALUE_PRESS {
                    let was_down = self
                        .devices
                        .get_mut(&device_id)
                        .map(|d| d.set_pressed(code, true))
                        .unwrap_or(false);
                    if !was_down && idx < MAX_KEYS {
                        self.key_refcount[idx] = self.key_refcount[idx].saturating_add(1);
                    }

                    // Intercept Ctrl+Alt+F1..F11 for userland multi-VT seat switching.
                    if !was_down && self.ctrl_down() && self.alt_down() {
                        let target_vt = match code {
                            abi::KEY_F1..=abi::KEY_F10 => Some(u32::from(code - abi::KEY_F1 + 1)),
                            abi::KEY_F11 => Some(11),
                            _ => None,
                        };
                        if let Some(vt) = target_vt {
                            if let Ok((tok, sw_actions)) = self.request_vt_switch(vt) {
                                switch_token = tok.or(switch_token);
                                actions.extend(sw_actions);
                                continue;
                            }
                        }
                    }

                    // Toggle global Lock LEDs strictly on fresh Press (never on Repeat).
                    if !was_down {
                        match code {
                            abi::KEY_NUMLOCK => {
                                self.led_mask ^= abi::LED_BIT_NUML;
                                led_changed = true;
                            }
                            abi::KEY_CAPSLOCK => {
                                self.led_mask ^= abi::LED_BIT_CAPSL;
                                led_changed = true;
                            }
                            abi::KEY_SCROLLLOCK => {
                                self.led_mask ^= abi::LED_BIT_SCROLLL;
                                led_changed = true;
                            }
                            _ => {}
                        }
                    }
                } else if ev.value == abi::KEY_VALUE_RELEASE {
                    let was_down = self
                        .devices
                        .get_mut(&device_id)
                        .map(|d| d.set_pressed(code, false))
                        .unwrap_or(false);
                    if was_down && idx < MAX_KEYS && self.key_refcount[idx] > 0 {
                        self.key_refcount[idx] -= 1;
                    }
                }
            }

            forward.push(ev);
        }

        if !forward.is_empty() && !self.kernel_preempted {
            actions.push(SeatAction::ForwardEvents(forward));
        }
        if led_changed {
            actions.push(SeatAction::SyncLeds(self.led_mask));
        }
        (switch_token, actions)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dummy_kbd() -> InputDeviceInfo {
        let mut info = InputDeviceInfo::default();
        info.bus_type = abi::INPUT_BUS_VIRTIO;
        info.ev_bits = (1u64 << abi::EV_SYN) | (1u64 << abi::EV_KEY) | (1u64 << abi::EV_LED);
        info
    }

    fn key_ev(code: u16, value: i32) -> abi::InputEvent {
        abi::InputEvent {
            timestamp_ns: 1000,
            device_id: 0,
            event_type: abi::EV_KEY,
            code,
            value,
            flags: 0,
        }
    }

    #[test]
    fn cross_device_shift_refcount_and_disconnect_synthetic_release() {
        let mut core = InputCore::new();
        let (d1, _) = core.add_device(dummy_kbd());
        let (d2, _) = core.add_device(dummy_kbd());

        core.process_events(d1, &[key_ev(abi::KEY_LEFTSHIFT, 1)]);
        core.process_events(d2, &[key_ev(abi::KEY_LEFTSHIFT, 1)]);
        // Disconnect d1: d1's shift is released synthetically, but d2 still holds shift.
        let actions = core.remove_device(d1, 2000);
        let has_synth = actions.iter().any(|a| match a {
            SeatAction::ForwardEvents(evs) => evs.iter().any(|e| {
                e.code == abi::KEY_LEFTSHIFT
                    && e.value == 0
                    && (e.flags & abi::INPUT_EVENT_FLAG_SYNTHETIC) != 0
            }),
            _ => false,
        });
        assert!(has_synth);
        let (snap, cnt) = core.pressed_keys_snapshot();
        assert_eq!(cnt, 1);
        assert_eq!(snap[0], abi::KEY_LEFTSHIFT);
    }

    #[test]
    fn capslock_repeat_does_not_toggle_led() {
        let mut core = InputCore::new();
        let (d1, _) = core.add_device(dummy_kbd());
        let (_, a1) = core.process_events(d1, &[key_ev(abi::KEY_CAPSLOCK, 1)]);
        assert!(a1.contains(&SeatAction::SyncLeds(abi::LED_BIT_CAPSL)));
        let (_, a2) = core.process_events(d1, &[key_ev(abi::KEY_CAPSLOCK, 2)]);
        assert!(!a2.iter().any(|a| matches!(a, SeatAction::SyncLeds(_))));
        assert_eq!(core.led_mask(), abi::LED_BIT_CAPSL);
    }

    #[test]
    fn ctrl_alt_f2_triggers_vt_switch_handshake() {
        let mut core = InputCore::new();
        let (d1, _) = core.add_device(dummy_kbd());
        let (s1, vt1, _) = core.open_session(abi::INPUT_ROLE_CONSOLE_VT, 1, [0; 64], 0).unwrap();
        let (s2, vt2, _) = core.open_session(abi::INPUT_ROLE_COMPOSITOR, 2, [0; 64], 0).unwrap();
        assert_eq!(vt1, 1);
        assert_eq!(vt2, 2);
        assert_eq!(core.active_session_id(), Some(s1));

        core.process_events(d1, &[key_ev(abi::KEY_LEFTCTRL, 1), key_ev(abi::KEY_LEFTALT, 1)]);
        let (tok, actions) = core.process_events(d1, &[key_ev(abi::KEY_F2, 1)]);
        let tok = tok.expect("expected VT switch token");
        assert!(actions.iter().any(|a| matches!(
            a,
            SeatAction::ControlToSession {
                session_id,
                frame: abi::InputControlFrame { control_kind: abi::INPUT_CTRL_DISPLAY_SUSPEND, .. }
            } if *session_id == s1
        )));

        let resume_actions = core.complete_vt_switch(tok);
        assert_eq!(core.active_session_id(), Some(s2));
        assert!(resume_actions.iter().any(|a| matches!(
            a,
            SeatAction::ControlToSession {
                session_id,
                frame: abi::InputControlFrame { control_kind: abi::INPUT_CTRL_FOCUS_ENTER, .. }
            } if *session_id == s2
        )));
    }

    #[test]
    fn spsc_memory_ring_wraparound_overflow_and_wakeup() {
        let cap = 64u32;
        let bytes = abi::ring_byte_size(cap).unwrap();
        let mut backing = vec![0u64; bytes / 8];
        let ptr = backing.as_mut_ptr().cast::<u8>();
        assert!(unsafe { abi::ring_init(ptr, cap) });
        assert_eq!(unsafe { abi::ring_validate(ptr, bytes) }, Some(cap));
        assert!(unsafe { abi::ring_arm_notify(ptr) });

        // First push after arming must request wakeup; subsequent pushes must not.
        assert_eq!(unsafe { abi::ring_push(ptr, key_ev(abi::KEY_A, 1)) }, Ok(true));
        for i in 1..cap {
            assert_eq!(
                unsafe { abi::ring_push(ptr, key_ev(abi::KEY_A + (i as u16 % 10), 1)) },
                Ok(false)
            );
        }
        // Full ring rejects push and records drop.
        assert_eq!(unsafe { abi::ring_push(ptr, key_ev(abi::KEY_Z, 1)) }, Err(()));

        // Drain all 64 events and push another 40 to test wraparound.
        let mut out = [abi::InputEvent::default(); 64];
        assert_eq!(unsafe { abi::ring_pop_batch(ptr, &mut out) }, 64);
        assert_eq!(out[0].code, abi::KEY_A);
        for i in 0..40u16 {
            assert_eq!(unsafe { abi::ring_push(ptr, key_ev(i + 1, 1)) }, Ok(false));
        }
        assert!(!unsafe { abi::ring_arm_notify(ptr) });
        assert_eq!(unsafe { abi::ring_pop_batch(ptr, &mut out) }, 40);
        assert_eq!(out[39].code, 40);
        assert!(unsafe { abi::ring_arm_notify(ptr) });
    }
}
