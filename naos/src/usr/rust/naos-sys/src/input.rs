//! Uniform Linux evdev-compatible input ABI, batched channel framing,
//! and shared-memory SPSC ring layout shared across drivers, inputd, and clients.

use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};

pub const INPUT_EVENT_FLAG_SYNTHETIC: u32 = 1 << 0;

pub const INPUT_TRANSPORT_BATCHED_CHANNEL: u32 = 1;
pub const INPUT_TRANSPORT_MEMORY_RING: u32 = 2;

pub const INPUT_BUS_PS2: u32 = 1;
pub const INPUT_BUS_VIRTIO: u32 = 2;
pub const INPUT_BUS_USB: u32 = 3;
pub const INPUT_BUS_VIRTUAL: u32 = 4;

pub const INPUT_ROLE_CONSOLE_VT: u32 = 1;
pub const INPUT_ROLE_COMPOSITOR: u32 = 2;
pub const INPUT_ROLE_MONITOR: u32 = 3;

pub const FB_OWNERSHIP_KERNEL_PREEMPT: u32 = 1;
pub const FB_OWNERSHIP_KERNEL_RESTORE: u32 = 2;

pub const INPUT_BATCH_MAGIC: u32 = 0x4E49_4231; // 'NIB1'
pub const INPUT_FRAME_EVENT_BATCH: u16 = 0;
pub const INPUT_FRAME_CONTROL: u16 = 1;
pub const INPUT_BATCH_MAX_EVENTS: usize = 64;

pub const INPUT_CTRL_WAKE: u32 = 0;
pub const INPUT_CTRL_DEVICE_ADDED: u32 = 1;
pub const INPUT_CTRL_DEVICE_REMOVED: u32 = 2;
pub const INPUT_CTRL_FOCUS_ENTER: u32 = 3;
pub const INPUT_CTRL_FOCUS_LEAVE: u32 = 4;
pub const INPUT_CTRL_DISPLAY_SUSPEND: u32 = 5;
pub const INPUT_CTRL_DISPLAY_RESUME: u32 = 6;
pub const INPUT_CTRL_MAX_PRESSED_KEYS: usize = 16;

pub const INPUT_RING_MAGIC: u32 = 0x4E49_5231; // 'NIR1'
pub const INPUT_RING_VERSION: u16 = 1;
pub const INPUT_RING_HEADER_BYTES: usize = 128;

// Linux evdev event types
pub const EV_SYN: u16 = 0x00;
pub const EV_KEY: u16 = 0x01;
pub const EV_REL: u16 = 0x02;
pub const EV_ABS: u16 = 0x03;
pub const EV_LED: u16 = 0x11;

pub const SYN_REPORT: u16 = 0;
pub const SYN_DROPPED: u16 = 3;

pub const REL_X: u16 = 0x00;
pub const REL_Y: u16 = 0x01;
pub const REL_HWHEEL: u16 = 0x06;
pub const REL_WHEEL: u16 = 0x08;

pub const ABS_X: u16 = 0x00;
pub const ABS_Y: u16 = 0x01;
pub const ABS_PRESSURE: u16 = 0x18;

pub const LED_NUML: u16 = 0x00;
pub const LED_CAPSL: u16 = 0x01;
pub const LED_SCROLLL: u16 = 0x02;

pub const LED_BIT_NUML: u32 = 1 << 0;
pub const LED_BIT_CAPSL: u32 = 1 << 1;
pub const LED_BIT_SCROLLL: u32 = 1 << 2;

pub const KEY_VALUE_RELEASE: i32 = 0;
pub const KEY_VALUE_PRESS: i32 = 1;
pub const KEY_VALUE_REPEAT: i32 = 2;

// Common Linux evdev key codes
pub const KEY_ESC: u16 = 1;
pub const KEY_1: u16 = 2;
pub const KEY_2: u16 = 3;
pub const KEY_3: u16 = 4;
pub const KEY_4: u16 = 5;
pub const KEY_5: u16 = 6;
pub const KEY_6: u16 = 7;
pub const KEY_7: u16 = 8;
pub const KEY_8: u16 = 9;
pub const KEY_9: u16 = 10;
pub const KEY_0: u16 = 11;
pub const KEY_MINUS: u16 = 12;
pub const KEY_EQUAL: u16 = 13;
pub const KEY_BACKSPACE: u16 = 14;
pub const KEY_TAB: u16 = 15;
pub const KEY_Q: u16 = 16;
pub const KEY_W: u16 = 17;
pub const KEY_E: u16 = 18;
pub const KEY_R: u16 = 19;
pub const KEY_T: u16 = 20;
pub const KEY_Y: u16 = 21;
pub const KEY_U: u16 = 22;
pub const KEY_I: u16 = 23;
pub const KEY_O: u16 = 24;
pub const KEY_P: u16 = 25;
pub const KEY_LEFTBRACE: u16 = 26;
pub const KEY_RIGHTBRACE: u16 = 27;
pub const KEY_ENTER: u16 = 28;
pub const KEY_LEFTCTRL: u16 = 29;
pub const KEY_A: u16 = 30;
pub const KEY_S: u16 = 31;
pub const KEY_D: u16 = 32;
pub const KEY_F: u16 = 33;
pub const KEY_G: u16 = 34;
pub const KEY_H: u16 = 35;
pub const KEY_J: u16 = 36;
pub const KEY_K: u16 = 37;
pub const KEY_L: u16 = 38;
pub const KEY_SEMICOLON: u16 = 39;
pub const KEY_APOSTROPHE: u16 = 40;
pub const KEY_GRAVE: u16 = 41;
pub const KEY_LEFTSHIFT: u16 = 42;
pub const KEY_BACKSLASH: u16 = 43;
pub const KEY_Z: u16 = 44;
pub const KEY_X: u16 = 45;
pub const KEY_C: u16 = 46;
pub const KEY_V: u16 = 47;
pub const KEY_B: u16 = 48;
pub const KEY_N: u16 = 49;
pub const KEY_M: u16 = 50;
pub const KEY_COMMA: u16 = 51;
pub const KEY_DOT: u16 = 52;
pub const KEY_SLASH: u16 = 53;
pub const KEY_RIGHTSHIFT: u16 = 54;
pub const KEY_KPASTERISK: u16 = 55;
pub const KEY_LEFTALT: u16 = 56;
pub const KEY_SPACE: u16 = 57;
pub const KEY_CAPSLOCK: u16 = 58;
pub const KEY_F1: u16 = 59;
pub const KEY_F2: u16 = 60;
pub const KEY_F3: u16 = 61;
pub const KEY_F4: u16 = 62;
pub const KEY_F5: u16 = 63;
pub const KEY_F6: u16 = 64;
pub const KEY_F7: u16 = 65;
pub const KEY_F8: u16 = 66;
pub const KEY_F9: u16 = 67;
pub const KEY_F10: u16 = 68;
pub const KEY_NUMLOCK: u16 = 69;
pub const KEY_SCROLLLOCK: u16 = 70;
pub const KEY_KP7: u16 = 71;
pub const KEY_KP8: u16 = 72;
pub const KEY_KP9: u16 = 73;
pub const KEY_KPMINUS: u16 = 74;
pub const KEY_KP4: u16 = 75;
pub const KEY_KP5: u16 = 76;
pub const KEY_KP6: u16 = 77;
pub const KEY_KPPLUS: u16 = 78;
pub const KEY_KP1: u16 = 79;
pub const KEY_KP2: u16 = 80;
pub const KEY_KP3: u16 = 81;
pub const KEY_KP0: u16 = 82;
pub const KEY_KPDOT: u16 = 83;
pub const KEY_F11: u16 = 87;
pub const KEY_F12: u16 = 88;
pub const KEY_KPENTER: u16 = 96;
pub const KEY_RIGHTCTRL: u16 = 97;
pub const KEY_KPSLASH: u16 = 98;
pub const KEY_SYSRQ: u16 = 99;
pub const KEY_RIGHTALT: u16 = 100;
pub const KEY_HOME: u16 = 102;
pub const KEY_UP: u16 = 103;
pub const KEY_PAGEUP: u16 = 104;
pub const KEY_LEFT: u16 = 105;
pub const KEY_RIGHT: u16 = 106;
pub const KEY_END: u16 = 107;
pub const KEY_DOWN: u16 = 108;
pub const KEY_PAGEDOWN: u16 = 109;
pub const KEY_INSERT: u16 = 110;
pub const KEY_DELETE: u16 = 111;
pub const KEY_MUTE: u16 = 113;
pub const KEY_VOLUMEDOWN: u16 = 114;
pub const KEY_VOLUMEUP: u16 = 115;
pub const KEY_POWER: u16 = 116;
pub const KEY_PAUSE: u16 = 119;
pub const KEY_LEFTMETA: u16 = 125;
pub const KEY_RIGHTMETA: u16 = 126;
pub const KEY_COMPOSE: u16 = 127;

pub const BTN_LEFT: u16 = 0x110;
pub const BTN_RIGHT: u16 = 0x111;
pub const BTN_MIDDLE: u16 = 0x112;
pub const BTN_SIDE: u16 = 0x113;
pub const BTN_EXTRA: u16 = 0x114;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct InputEvent {
    pub timestamp_ns: u64,
    pub device_id: u32,
    pub event_type: u16,
    pub code: u16,
    pub value: i32,
    pub flags: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct InputBatchHeader {
    pub magic: u32,
    pub kind: u16,
    pub count: u16,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct InputControlFrame {
    pub control_kind: u32,
    pub device_id: u32,
    pub led_mask: u32,
    pub pressed_count: u32,
    pub token: u64,
    pub pressed_keys: [u16; INPUT_CTRL_MAX_PRESSED_KEYS],
}

#[repr(C)]
pub struct InputRingHeader {
    // Cacheline 0: metadata + producer atomics
    pub magic: u32,
    pub version: u16,
    pub entry_size: u16,
    pub capacity: u32,
    pub mask: u32,
    pub write_seq: AtomicU64,
    pub dropped_events: AtomicU64,
    pub pad0: [u8; 32],

    // Cacheline 1: consumer atomics
    pub read_seq: AtomicU64,
    pub notify_armed: AtomicU32,
    pub pad1: u32,
    pub pad2: [u8; 48],
}

const _: () = {
    assert!(core::mem::size_of::<InputEvent>() == 24);
    assert!(core::mem::size_of::<InputBatchHeader>() == 8);
    assert!(core::mem::size_of::<InputRingHeader>() == INPUT_RING_HEADER_BYTES);
};

/// Compute the page-aligned byte size required for a shared-memory input ring
/// with `capacity` (must be power of two, 64..=2048).
pub const fn ring_byte_size(capacity: u32) -> Option<usize> {
    if capacity < 64 || capacity > 2048 || !capacity.is_power_of_two() {
        return None;
    }
    let raw = INPUT_RING_HEADER_BYTES + (capacity as usize) * core::mem::size_of::<InputEvent>();
    Some((raw + 4095) & !4095)
}

/// Initialize a shared-memory SPSC input ring at `base` (must be 8-byte aligned
/// and at least `ring_byte_size(capacity)` bytes long).
///
/// # Safety
/// Caller must ensure `base` points to valid, exclusively-owned writable memory
/// of at least `ring_byte_size(capacity)` bytes.
pub unsafe fn ring_init(base: *mut u8, capacity: u32) -> bool {
    let Some(bytes) = ring_byte_size(capacity) else {
        return false;
    };
    unsafe {
        core::ptr::write_bytes(base, 0, bytes);
        let hdr = &mut *(base as *mut InputRingHeader);
        hdr.magic = INPUT_RING_MAGIC;
        hdr.version = INPUT_RING_VERSION;
        hdr.entry_size = core::mem::size_of::<InputEvent>() as u16;
        hdr.capacity = capacity;
        hdr.mask = capacity - 1;
        hdr.write_seq = AtomicU64::new(0);
        hdr.dropped_events = AtomicU64::new(0);
        hdr.read_seq = AtomicU64::new(0);
        hdr.notify_armed = AtomicU32::new(0);
    }
    true
}

/// Validate a mapped shared-memory input ring header.
///
/// # Safety
/// `base` must point to at least `len` readable bytes.
pub unsafe fn ring_validate(base: *const u8, len: usize) -> Option<u32> {
    if len < INPUT_RING_HEADER_BYTES || (base as usize) % 8 != 0 {
        return None;
    }
    let hdr = unsafe { &*(base as *const InputRingHeader) };
    if hdr.magic != INPUT_RING_MAGIC
        || hdr.version != INPUT_RING_VERSION
        || usize::from(hdr.entry_size) != core::mem::size_of::<InputEvent>()
    {
        return None;
    }
    let needed = ring_byte_size(hdr.capacity)?;
    if len < needed || hdr.mask != hdr.capacity - 1 {
        return None;
    }
    Some(hdr.capacity)
}

/// Push a single event into the SPSC ring. Returns `Ok(should_wake)` on success,
/// or `Err(())` if full (incrementing `dropped_events`).
///
/// # Safety
/// `base` must point to a validated ring mapping and there must be only one producer.
pub unsafe fn ring_push(base: *mut u8, event: InputEvent) -> Result<bool, ()> {
    let hdr = unsafe { &*(base as *const InputRingHeader) };
    let w = hdr.write_seq.load(Ordering::Relaxed);
    let r = hdr.read_seq.load(Ordering::Acquire);
    if w.wrapping_sub(r) >= u64::from(hdr.capacity) {
        hdr.dropped_events.fetch_add(1, Ordering::Relaxed);
        return Err(());
    }
    let slot_idx = (w as u32 & hdr.mask) as usize;
    let slots = unsafe { base.add(INPUT_RING_HEADER_BYTES) as *mut InputEvent };
    unsafe {
        core::ptr::write(slots.add(slot_idx), event);
    }
    hdr.write_seq.store(w.wrapping_add(1), Ordering::Release);
    let wake = hdr.notify_armed.swap(0, Ordering::AcqRel) != 0;
    Ok(wake)
}

/// Pop up to `out.len()` events from the SPSC ring.
///
/// # Safety
/// `base` must point to a validated ring mapping and there must be only one consumer.
pub unsafe fn ring_pop_batch(base: *mut u8, out: &mut [InputEvent]) -> usize {
    let hdr = unsafe { &*(base as *const InputRingHeader) };
    let r = hdr.read_seq.load(Ordering::Relaxed);
    let w = hdr.write_seq.load(Ordering::Acquire);
    let avail = w.wrapping_sub(r).min(u64::from(hdr.capacity)) as usize;
    let count = avail.min(out.len());
    if count == 0 {
        return 0;
    }
    let slots = unsafe { base.add(INPUT_RING_HEADER_BYTES) as *const InputEvent };
    let mask = hdr.mask;
    for (i, dst) in out.iter_mut().take(count).enumerate() {
        let idx = ((r.wrapping_add(i as u64)) as u32 & mask) as usize;
        *dst = unsafe { core::ptr::read(slots.add(idx)) };
    }
    hdr.read_seq
        .store(r.wrapping_add(count as u64), Ordering::Release);
    count
}

/// Arm wakeup notification before sleeping on the control channel.
/// Returns `true` if the ring is still empty and it is safe to sleep,
/// or `false` if new events arrived (caller should drain again instead of sleeping).
///
/// # Safety
/// `base` must point to a validated ring mapping and there must be only one consumer.
pub unsafe fn ring_arm_notify(base: *mut u8) -> bool {
    let hdr = unsafe { &*(base as *const InputRingHeader) };
    hdr.notify_armed.store(1, Ordering::Release);
    core::sync::atomic::fence(Ordering::SeqCst);
    let r = hdr.read_seq.load(Ordering::Relaxed);
    let w = hdr.write_seq.load(Ordering::Acquire);
    if w != r {
        hdr.notify_armed.store(0, Ordering::Relaxed);
        return false;
    }
    true
}

/// Encode a batch of events into a wire buffer. Returns total encoded bytes.
pub fn encode_event_batch(events: &[InputEvent], dst: &mut [u8]) -> Option<usize> {
    if events.is_empty() || events.len() > INPUT_BATCH_MAX_EVENTS {
        return None;
    }
    let header_len = core::mem::size_of::<InputBatchHeader>();
    let payload_len = events.len() * core::mem::size_of::<InputEvent>();
    let total = header_len + payload_len;
    if dst.len() < total {
        return None;
    }
    let hdr = InputBatchHeader {
        magic: INPUT_BATCH_MAGIC,
        kind: INPUT_FRAME_EVENT_BATCH,
        count: events.len() as u16,
    };
    unsafe {
        core::ptr::copy_nonoverlapping(
            (&hdr as *const InputBatchHeader).cast::<u8>(),
            dst.as_mut_ptr(),
            header_len,
        );
        core::ptr::copy_nonoverlapping(
            events.as_ptr().cast::<u8>(),
            dst.as_mut_ptr().add(header_len),
            payload_len,
        );
    }
    Some(total)
}

/// Encode a control frame into a wire buffer. Returns total encoded bytes.
pub fn encode_control_frame(ctrl: &InputControlFrame, dst: &mut [u8]) -> Option<usize> {
    let header_len = core::mem::size_of::<InputBatchHeader>();
    let payload_len = core::mem::size_of::<InputControlFrame>();
    let total = header_len + payload_len;
    if dst.len() < total {
        return None;
    }
    let hdr = InputBatchHeader {
        magic: INPUT_BATCH_MAGIC,
        kind: INPUT_FRAME_CONTROL,
        count: 1,
    };
    unsafe {
        core::ptr::copy_nonoverlapping(
            (&hdr as *const InputBatchHeader).cast::<u8>(),
            dst.as_mut_ptr(),
            header_len,
        );
        core::ptr::copy_nonoverlapping(
            (ctrl as *const InputControlFrame).cast::<u8>(),
            dst.as_mut_ptr().add(header_len),
            payload_len,
        );
    }
    Some(total)
}

pub enum DecodedFrame {
    Events(usize),
    Control(InputControlFrame),
}

/// Decode a channel wire frame into either `events_out` or a `InputControlFrame`.
pub fn decode_wire_frame(src: &[u8], events_out: &mut [InputEvent]) -> Option<DecodedFrame> {
    let header_len = core::mem::size_of::<InputBatchHeader>();
    if src.len() < header_len {
        return None;
    }
    let mut hdr = InputBatchHeader::default();
    unsafe {
        core::ptr::copy_nonoverlapping(
            src.as_ptr(),
            (&mut hdr as *mut InputBatchHeader).cast::<u8>(),
            header_len,
        );
    }
    if hdr.magic != INPUT_BATCH_MAGIC {
        return None;
    }
    match hdr.kind {
        INPUT_FRAME_EVENT_BATCH => {
            let count = usize::from(hdr.count);
            if count == 0 || count > INPUT_BATCH_MAX_EVENTS || count > events_out.len() {
                return None;
            }
            let payload_len = count * core::mem::size_of::<InputEvent>();
            if src.len() < header_len + payload_len {
                return None;
            }
            unsafe {
                core::ptr::copy_nonoverlapping(
                    src.as_ptr().add(header_len),
                    events_out.as_mut_ptr().cast::<u8>(),
                    payload_len,
                );
            }
            Some(DecodedFrame::Events(count))
        }
        INPUT_FRAME_CONTROL => {
            let payload_len = core::mem::size_of::<InputControlFrame>();
            if src.len() < header_len + payload_len {
                return None;
            }
            let mut ctrl = InputControlFrame::default();
            unsafe {
                core::ptr::copy_nonoverlapping(
                    src.as_ptr().add(header_len),
                    (&mut ctrl as *mut InputControlFrame).cast::<u8>(),
                    payload_len,
                );
            }
            Some(DecodedFrame::Control(ctrl))
        }
        _ => None,
    }
}
