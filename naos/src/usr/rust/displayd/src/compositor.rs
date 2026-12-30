//! Pure-Rust 2D compositor core: scene graph, Z-order, damage tracking,
//! buffer lifecycle, hit-testing, pointer/keyboard focus, clipboard, and
//! software 2D renderer with mouse cursor support.

use crate::cursor::{
    DEFAULT_CURSOR_HEIGHT, DEFAULT_CURSOR_HOTSPOT_X, DEFAULT_CURSOR_HOTSPOT_Y,
    DEFAULT_CURSOR_WIDTH, blend_argb_over_xrgb, blit_cursor_argb, default_cursor_argb,
};
use naos_idl::display_compositor as comp_idl;
use naos_idl::display_surface as surf_idl;
use std::collections::BTreeMap;

pub const TITLEBAR_HEIGHT: i32 = 24;
pub const TOPBAR_HEIGHT: i32 = 26;
pub const BORDER_WIDTH: i32 = 1;

pub const MAX_SURFACES_PER_CLIENT: usize = 16;
pub const MAX_BUFFERS_PER_CLIENT: usize = 32;
pub const MAX_SURFACE_DIM: u32 = 4096;
pub const MAX_BUFFER_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_CLIPBOARD_BYTES: usize = 256 * 1024;

// SurfaceEvent::kind values (matching idl/system/fragments/display_types.naidl)
pub const EV_CONFIGURE: u32 = 1;
pub const EV_FRAME_DONE: u32 = 2;
pub const EV_BUFFER_RELEASE: u32 = 3;
pub const EV_CLOSE: u32 = 4;
pub const EV_POINTER_ENTER: u32 = 10;
pub const EV_POINTER_LEAVE: u32 = 11;
pub const EV_POINTER_MOTION: u32 = 12;
pub const EV_POINTER_BUTTON: u32 = 13;
pub const EV_POINTER_AXIS: u32 = 14;
pub const EV_KEY_ENTER: u32 = 20;
pub const EV_KEY_LEAVE: u32 = 21;
pub const EV_KEY_EVENT: u32 = 22;

// Linux evdev mouse buttons
pub const BTN_LEFT: u16 = 0x110;
pub const BTN_RIGHT: u16 = 0x111;
pub const BTN_MIDDLE: u16 = 0x112;

pub const SURFACE_EVENT_WIRE_BYTES: usize = 40;

pub fn encode_surface_event(ev: &comp_idl::SurfaceEvent) -> [u8; SURFACE_EVENT_WIRE_BYTES] {
    let mut out = [0u8; SURFACE_EVENT_WIRE_BYTES];
    out[0..4].copy_from_slice(&ev.kind.to_le_bytes());
    out[4..8].copy_from_slice(&ev.surface_id.to_le_bytes());
    out[8..16].copy_from_slice(&ev.serial.to_le_bytes());
    out[16..24].copy_from_slice(&ev.timestamp_ns.to_le_bytes());
    out[24..28].copy_from_slice(&ev.arg0.to_le_bytes());
    out[28..32].copy_from_slice(&ev.arg1.to_le_bytes());
    out[32..36].copy_from_slice(&ev.arg2.to_le_bytes());
    out[36..40].copy_from_slice(&ev.arg3.to_le_bytes());
    out
}

pub fn decode_surface_event(buf: &[u8]) -> Option<comp_idl::SurfaceEvent> {
    if buf.len() < SURFACE_EVENT_WIRE_BYTES {
        return None;
    }
    Some(comp_idl::SurfaceEvent {
        kind: u32::from_le_bytes(buf[0..4].try_into().ok()?),
        surface_id: u32::from_le_bytes(buf[4..8].try_into().ok()?),
        serial: u64::from_le_bytes(buf[8..16].try_into().ok()?),
        timestamp_ns: u64::from_le_bytes(buf[16..24].try_into().ok()?),
        arg0: i32::from_le_bytes(buf[24..28].try_into().ok()?),
        arg1: i32::from_le_bytes(buf[28..32].try_into().ok()?),
        arg2: u32::from_le_bytes(buf[32..36].try_into().ok()?),
        arg3: u32::from_le_bytes(buf[36..40].try_into().ok()?),
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

impl Rect {
    pub fn new(x: i32, y: i32, width: u32, height: u32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.width == 0 || self.height == 0
    }

    pub fn right(&self) -> i32 {
        self.x.saturating_add(self.width as i32)
    }

    pub fn bottom(&self) -> i32 {
        self.y.saturating_add(self.height as i32)
    }

    pub fn contains(&self, px: i32, py: i32) -> bool {
        !self.is_empty()
            && px >= self.x
            && px < self.right()
            && py >= self.y
            && py < self.bottom()
    }

    pub fn intersect(&self, other: Rect) -> Option<Rect> {
        let x0 = self.x.max(other.x);
        let y0 = self.y.max(other.y);
        let x1 = self.right().min(other.right());
        let y1 = self.bottom().min(other.bottom());
        if x1 > x0 && y1 > y0 {
            Some(Rect::new(x0, y0, (x1 - x0) as u32, (y1 - y0) as u32))
        } else {
            None
        }
    }

    pub fn union(&self, other: Rect) -> Rect {
        if self.is_empty() {
            return other;
        }
        if other.is_empty() {
            return *self;
        }
        let x0 = self.x.min(other.x);
        let y0 = self.y.min(other.y);
        let x1 = self.right().max(other.right());
        let y1 = self.bottom().max(other.bottom());
        Rect::new(x0, y0, (x1 - x0) as u32, (y1 - y0) as u32)
    }

    pub fn to_idl(self) -> comp_idl::DisplayRect {
        comp_idl::DisplayRect {
            x: self.x,
            y: self.y,
            width: self.width,
            height: self.height,
        }
    }
}

/// Abstract read-only pixel backing so unit tests can use `Vec<u8>` while
/// NaOS runtime uses zero-copy mapped `MemoryObject`s.
pub trait BufferBacking: Send {
    fn as_bytes(&self) -> &[u8];
}

impl BufferBacking for Vec<u8> {
    fn as_bytes(&self) -> &[u8] {
        self.as_slice()
    }
}

pub struct BufferEntry {
    pub spec: comp_idl::BufferSpec,
    pub backing: Box<dyn BufferBacking>,
    pub busy_count: u32,
}

#[derive(Clone, Debug)]
pub struct SurfaceState {
    pub surface_id: u32,
    pub client_id: u64,
    pub role: surf_idl::SurfaceRole,
    pub parent_id: u32,
    pub rel_x: i32,
    pub rel_y: i32,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub title: String,
    pub app_id: String,
    pub attached_buffer: Option<u32>,
    pub pending_buffer: Option<Option<u32>>,
    pub pending_damage: Vec<Rect>,
    pub pending_frame_callback: bool,
    pub frame_callback_pending: bool,
}

impl SurfaceState {
    pub fn content_rect(&self) -> Rect {
        Rect::new(self.x, self.y, self.width, self.height)
    }

    pub fn titlebar_rect(&self) -> Option<Rect> {
        if self.role != surf_idl::SurfaceRole::TOPLEVEL || self.width == 0 || self.height == 0 {
            return None;
        }
        Some(Rect::new(
            self.x - BORDER_WIDTH,
            self.y - TITLEBAR_HEIGHT - BORDER_WIDTH,
            self.width + (BORDER_WIDTH * 2) as u32,
            TITLEBAR_HEIGHT as u32,
        ))
    }

    pub fn close_button_rect(&self) -> Option<Rect> {
        let tb = self.titlebar_rect()?;
        let btn_size = 14;
        let bx = tb.right() - btn_size - 6;
        let by = tb.y + (TITLEBAR_HEIGHT - btn_size) / 2;
        Some(Rect::new(bx, by, btn_size as u32, btn_size as u32))
    }

    pub fn outer_rect(&self) -> Rect {
        if self.role == surf_idl::SurfaceRole::TOPLEVEL && self.width > 0 && self.height > 0 {
            Rect::new(
                self.x - BORDER_WIDTH,
                self.y - TITLEBAR_HEIGHT - BORDER_WIDTH,
                self.width + (BORDER_WIDTH * 2) as u32,
                self.height + (TITLEBAR_HEIGHT + BORDER_WIDTH * 2) as u32,
            )
        } else {
            self.content_rect()
        }
    }
}

#[derive(Default)]
pub struct ClientState {
    pub buffers: BTreeMap<u32, BufferEntry>,
    pub surfaces: Vec<u32>,
    pub events: Vec<comp_idl::SurfaceEvent>,
    pub next_buffer_id: u32,
}

#[derive(Clone, Copy, Debug)]
struct DragState {
    surface_id: u32,
    offset_x: i32,
    offset_y: i32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HitRegion {
    CloseButton(u32),
    Titlebar(u32),
    Content(u32),
}

pub struct Scene {
    pub output_width: u32,
    pub output_height: u32,
    pub clients: BTreeMap<u64, ClientState>,
    pub surfaces: BTreeMap<u32, SurfaceState>,
    pub z_order: Vec<u32>,
    pub focused_surface: Option<u32>,
    pub hovered_surface: Option<u32>,
    pub cursor_x: i32,
    pub cursor_y: i32,
    pub cursor_visible: bool,
    pub cursor_pixels: Vec<u32>,
    pub cursor_w: u32,
    pub cursor_h: u32,
    pub cursor_hot_x: i32,
    pub cursor_hot_y: i32,
    prev_cursor_rect: Option<Rect>,
    drag: Option<DragState>,
    clipboard: Option<(String, Vec<u8>)>,
    damage: Vec<Rect>,
    next_client_id: u64,
    next_surface_id: u32,
    next_serial: u64,
    next_cascade: i32,
}

impl Scene {
    pub fn new(output_width: u32, output_height: u32) -> Self {
        let mut scene = Self {
            output_width,
            output_height,
            clients: BTreeMap::new(),
            surfaces: BTreeMap::new(),
            z_order: Vec::new(),
            focused_surface: None,
            hovered_surface: None,
            cursor_x: (output_width / 2) as i32,
            cursor_y: (output_height / 2) as i32,
            cursor_visible: true,
            cursor_pixels: default_cursor_argb(),
            cursor_w: DEFAULT_CURSOR_WIDTH,
            cursor_h: DEFAULT_CURSOR_HEIGHT,
            cursor_hot_x: DEFAULT_CURSOR_HOTSPOT_X,
            cursor_hot_y: DEFAULT_CURSOR_HOTSPOT_Y,
            prev_cursor_rect: None,
            drag: None,
            clipboard: None,
            damage: Vec::new(),
            next_client_id: 1,
            next_surface_id: 1,
            next_serial: 1,
            next_cascade: 0,
        };
        scene.mark_full_damage();
        scene
    }

    pub fn screen_rect(&self) -> Rect {
        Rect::new(0, 0, self.output_width, self.output_height)
    }

    pub fn cursor_rect(&self) -> Rect {
        Rect::new(
            self.cursor_x - self.cursor_hot_x,
            self.cursor_y - self.cursor_hot_y,
            self.cursor_w,
            self.cursor_h,
        )
    }

    pub fn mark_full_damage(&mut self) {
        self.damage.clear();
        self.damage.push(self.screen_rect());
    }

    pub fn add_damage(&mut self, rect: Rect) {
        let Some(clipped) = rect.intersect(self.screen_rect()) else {
            return;
        };
        if self.damage.len() >= 16 {
            let mut merged = clipped;
            for r in self.damage.drain(..) {
                merged = merged.union(r);
            }
            self.damage.push(merged);
        } else {
            self.damage.push(clipped);
        }
    }

    pub fn has_damage(&self) -> bool {
        !self.damage.is_empty()
    }

    fn alloc_serial(&mut self) -> u64 {
        let s = self.next_serial;
        self.next_serial = self.next_serial.wrapping_add(1).max(1);
        s
    }

    fn push_event(&mut self, client_id: u64, ev: comp_idl::SurfaceEvent) {
        if let Some(client) = self.clients.get_mut(&client_id) {
            if client.events.len() < 256 {
                client.events.push(ev);
            }
        }
    }

    pub fn drain_client_events(&mut self, client_id: u64) -> Vec<comp_idl::SurfaceEvent> {
        self.clients
            .get_mut(&client_id)
            .map(|c| core::mem::take(&mut c.events))
            .unwrap_or_default()
    }

    pub fn register_client(&mut self) -> u64 {
        let id = self.next_client_id;
        self.next_client_id += 1;
        self.clients.insert(
            id,
            ClientState {
                next_buffer_id: 1,
                ..Default::default()
            },
        );
        id
    }

    pub fn remove_client(&mut self, client_id: u64) {
        let Some(client) = self.clients.remove(&client_id) else {
            return;
        };
        for sid in client.surfaces {
            self.destroy_surface_internal(sid);
        }
    }

    pub fn import_buffer(
        &mut self,
        client_id: u64,
        spec: comp_idl::BufferSpec,
        backing: Box<dyn BufferBacking>,
    ) -> Result<u32, i64> {
        if spec.width == 0
            || spec.height == 0
            || spec.width > MAX_SURFACE_DIM
            || spec.height > MAX_SURFACE_DIM
        {
            return Err(-22); // EINVAL
        }
        let bpp = match spec.format {
            comp_idl::PixelFormat::XRGB8888
            | comp_idl::PixelFormat::ARGB8888
            | comp_idl::PixelFormat::XBGR8888
            | comp_idl::PixelFormat::ABGR8888 => 4usize,
            _ => return Err(-22),
        };
        let min_stride = (spec.width as usize).saturating_mul(bpp);
        if (spec.stride as usize) < min_stride {
            return Err(-22);
        }
        let needed = (spec.offset as usize)
            .saturating_add((spec.stride as usize).saturating_mul(spec.height as usize));
        if needed == 0 || needed > MAX_BUFFER_BYTES || backing.as_bytes().len() < needed {
            return Err(-22);
        }
        let client = self.clients.get_mut(&client_id).ok_or(-2i64)?;
        if client.buffers.len() >= MAX_BUFFERS_PER_CLIENT {
            return Err(-12); // ENOMEM
        }
        let id = client.next_buffer_id;
        client.next_buffer_id = client.next_buffer_id.wrapping_add(1).max(1);
        client.buffers.insert(
            id,
            BufferEntry {
                spec,
                backing,
                busy_count: 0,
            },
        );
        Ok(id)
    }

    pub fn destroy_buffer(&mut self, client_id: u64, buffer_id: u32) -> Result<(), i64> {
        let client = self.clients.get_mut(&client_id).ok_or(-2i64)?;
        let entry = client.buffers.get(&buffer_id).ok_or(-2i64)?;
        if entry.busy_count > 0 {
            return Err(-16); // EBUSY
        }
        client.buffers.remove(&buffer_id);
        Ok(())
    }

    pub fn create_surface(&mut self, client_id: u64) -> Result<u32, i64> {
        let client = self.clients.get_mut(&client_id).ok_or(-2i64)?;
        if client.surfaces.len() >= MAX_SURFACES_PER_CLIENT {
            return Err(-12); // ENOMEM
        }
        let sid = self.next_surface_id;
        self.next_surface_id = self.next_surface_id.wrapping_add(1).max(1);
        client.surfaces.push(sid);

        let cascade = (self.next_cascade % 8) * 32;
        self.next_cascade += 1;
        let x = 60 + cascade;
        let y = TOPBAR_HEIGHT + TITLEBAR_HEIGHT + 30 + cascade;

        self.surfaces.insert(
            sid,
            SurfaceState {
                surface_id: sid,
                client_id,
                role: surf_idl::SurfaceRole::NONE,
                parent_id: 0,
                rel_x: 0,
                rel_y: 0,
                x,
                y,
                width: 0,
                height: 0,
                title: format!("Window #{sid}"),
                app_id: String::new(),
                attached_buffer: None,
                pending_buffer: None,
                pending_damage: Vec::new(),
                pending_frame_callback: false,
                frame_callback_pending: false,
            },
        );
        Ok(sid)
    }

    pub fn destroy_surface(&mut self, surface_id: u32) {
        if let Some(client_id) = self.surfaces.get(&surface_id).map(|s| s.client_id) {
            if let Some(client) = self.clients.get_mut(&client_id) {
                client.surfaces.retain(|&id| id != surface_id);
            }
        }
        self.destroy_surface_internal(surface_id);
    }

    fn destroy_surface_internal(&mut self, surface_id: u32) {
        if let Some(surface) = self.surfaces.remove(&surface_id) {
            let outer = surface.outer_rect();
            if !outer.is_empty() {
                self.add_damage(outer);
            }
            if let Some(buf_id) = surface.attached_buffer {
                if let Some(client) = self.clients.get_mut(&surface.client_id) {
                    if let Some(buf) = client.buffers.get_mut(&buf_id) {
                        buf.busy_count = buf.busy_count.saturating_sub(1);
                    }
                }
            }
            self.z_order.retain(|&id| id != surface_id);
            if self.focused_surface == Some(surface_id) {
                self.focused_surface = self.z_order.last().copied();
            }
            if self.hovered_surface == Some(surface_id) {
                self.hovered_surface = None;
            }
            if let Some(drag) = self.drag {
                if drag.surface_id == surface_id {
                    self.drag = None;
                }
            }
        }
    }

    pub fn set_role(
        &mut self,
        surface_id: u32,
        role: surf_idl::SurfaceRole,
        parent_id: u32,
        rel_x: i32,
        rel_y: i32,
    ) -> Result<(), i64> {
        let surface = self.surfaces.get_mut(&surface_id).ok_or(-2i64)?;
        if surface.role != surf_idl::SurfaceRole::NONE && surface.role != role {
            return Err(-16); // EBUSY
        }
        surface.role = role;
        surface.parent_id = parent_id;
        surface.rel_x = rel_x;
        surface.rel_y = rel_y;
        if role == surf_idl::SurfaceRole::POPUP && parent_id != 0 {
            if let Some((px, py)) = self.surfaces.get(&parent_id).map(|p| (p.x, p.y)) {
                if let Some(s) = self.surfaces.get_mut(&surface_id) {
                    s.x = px + rel_x;
                    s.y = py + rel_y;
                }
            }
            if !self.z_order.contains(&surface_id) {
                self.z_order.push(surface_id);
            }
        } else if role == surf_idl::SurfaceRole::TOPLEVEL {
            if !self.z_order.contains(&surface_id) {
                self.z_order.push(surface_id);
            }
            self.focused_surface = Some(surface_id);
        }
        Ok(())
    }

    pub fn set_toplevel_meta(&mut self, surface_id: u32, title: String, app_id: String) -> Result<(), i64> {
        let surface = self.surfaces.get_mut(&surface_id).ok_or(-2i64)?;
        if !title.is_empty() {
            surface.title = title;
        }
        surface.app_id = app_id;
        let outer = surface.outer_rect();
        if !outer.is_empty() {
            self.add_damage(outer);
        }
        Ok(())
    }

    pub fn attach(&mut self, surface_id: u32, buffer_id: u32) -> Result<(), i64> {
        let client_id = self.surfaces.get(&surface_id).ok_or(-2i64)?.client_id;
        if buffer_id != 0 {
            let client = self.clients.get(&client_id).ok_or(-2i64)?;
            if !client.buffers.contains_key(&buffer_id) {
                return Err(-2); // ENOENT
            }
        }
        let surface = self.surfaces.get_mut(&surface_id).ok_or(-2i64)?;
        surface.pending_buffer = Some(if buffer_id == 0 { None } else { Some(buffer_id) });
        Ok(())
    }

    pub fn damage_surface(&mut self, surface_id: u32, rects: &[comp_idl::DisplayRect]) -> Result<(), i64> {
        let surface = self.surfaces.get_mut(&surface_id).ok_or(-2i64)?;
        for r in rects {
            surface
                .pending_damage
                .push(Rect::new(r.x, r.y, r.width, r.height));
        }
        Ok(())
    }

    pub fn commit(&mut self, surface_id: u32, request_frame_cb: bool, timestamp_ns: u64) -> Result<(), i64> {
        let (client_id, old_outer, old_buf, new_buf_opt, pending_damage) = {
            let surface = self.surfaces.get_mut(&surface_id).ok_or(-2i64)?;
            let old_outer = surface.outer_rect();
            let old_buf = surface.attached_buffer;
            let new_buf_opt = surface.pending_buffer.take();
            let pending_damage = core::mem::take(&mut surface.pending_damage);
            if request_frame_cb {
                surface.frame_callback_pending = true;
            }
            (surface.client_id, old_outer, old_buf, new_buf_opt, pending_damage)
        };

        let mut release_old: Option<u32> = None;
        if let Some(new_buf) = new_buf_opt {
            if let Some(bid) = new_buf {
                let (bw, bh) = {
                    let client = self.clients.get_mut(&client_id).ok_or(-2i64)?;
                    let entry = client.buffers.get_mut(&bid).ok_or(-2i64)?;
                    entry.busy_count += 1;
                    (entry.spec.width, entry.spec.height)
                };
                if let Some(surface) = self.surfaces.get_mut(&surface_id) {
                    surface.attached_buffer = Some(bid);
                    surface.width = bw;
                    surface.height = bh;
                    if surface.role == surf_idl::SurfaceRole::NONE {
                        surface.role = surf_idl::SurfaceRole::TOPLEVEL;
                        if !self.z_order.contains(&surface_id) {
                            self.z_order.push(surface_id);
                        }
                        self.focused_surface = Some(surface_id);
                    }
                }
            } else if let Some(surface) = self.surfaces.get_mut(&surface_id) {
                surface.attached_buffer = None;
                surface.width = 0;
                surface.height = 0;
            }
            if let Some(prev) = old_buf {
                if Some(prev) != new_buf {
                    if let Some(client) = self.clients.get_mut(&client_id) {
                        if let Some(entry) = client.buffers.get_mut(&prev) {
                            entry.busy_count = entry.busy_count.saturating_sub(1);
                        }
                    }
                    release_old = Some(prev);
                }
            }
        }

        if let Some(released_id) = release_old {
            let serial = self.alloc_serial();
            self.push_event(
                client_id,
                comp_idl::SurfaceEvent {
                    kind: EV_BUFFER_RELEASE,
                    surface_id,
                    serial,
                    timestamp_ns,
                    arg0: released_id as i32,
                    arg1: 0,
                    arg2: 0,
                    arg3: 0,
                },
            );
        }

        if !old_outer.is_empty() {
            self.add_damage(old_outer);
        }
        if let Some(surface) = self.surfaces.get(&surface_id) {
            let new_outer = surface.outer_rect();
            if pending_damage.is_empty() || new_outer != old_outer {
                self.add_damage(new_outer);
            } else {
                let sx = surface.x;
                let sy = surface.y;
                for r in pending_damage {
                    self.add_damage(Rect::new(sx + r.x, sy + r.y, r.width, r.height));
                }
            }
        }
        Ok(())
    }

    pub fn hit_test(&self, px: i32, py: i32) -> Option<HitRegion> {
        for &sid in self.z_order.iter().rev() {
            let Some(surface) = self.surfaces.get(&sid) else {
                continue;
            };
            if surface.attached_buffer.is_none() || surface.width == 0 || surface.height == 0 {
                continue;
            }
            if let Some(close_r) = surface.close_button_rect() {
                if close_r.contains(px, py) {
                    return Some(HitRegion::CloseButton(sid));
                }
            }
            if let Some(tb_r) = surface.titlebar_rect() {
                if tb_r.contains(px, py) {
                    return Some(HitRegion::Titlebar(sid));
                }
            }
            if surface.content_rect().contains(px, py) {
                return Some(HitRegion::Content(sid));
            }
        }
        None
    }

    fn raise_and_focus(&mut self, surface_id: u32, timestamp_ns: u64) {
        if let Some(pos) = self.z_order.iter().position(|&id| id == surface_id) {
            self.z_order.remove(pos);
            self.z_order.push(surface_id);
        }
        let prev_focus = self.focused_surface;
        if prev_focus != Some(surface_id) {
            if let Some(old_sid) = prev_focus {
                if let Some(old_surf) = self.surfaces.get(&old_sid) {
                    let old_cid = old_surf.client_id;
                    let old_outer = old_surf.outer_rect();
                    let serial = self.alloc_serial();
                    self.push_event(
                        old_cid,
                        comp_idl::SurfaceEvent {
                            kind: EV_KEY_LEAVE,
                            surface_id: old_sid,
                            serial,
                            timestamp_ns,
                            arg0: 0,
                            arg1: 0,
                            arg2: 0,
                            arg3: 0,
                        },
                    );
                    self.add_damage(old_outer);
                }
            }
            self.focused_surface = Some(surface_id);
            if let Some(new_surf) = self.surfaces.get(&surface_id) {
                let new_cid = new_surf.client_id;
                let new_outer = new_surf.outer_rect();
                let serial = self.alloc_serial();
                self.push_event(
                    new_cid,
                    comp_idl::SurfaceEvent {
                        kind: EV_KEY_ENTER,
                        surface_id,
                        serial,
                        timestamp_ns,
                        arg0: 0,
                        arg1: 0,
                        arg2: 0,
                        arg3: 0,
                    },
                );
                self.add_damage(new_outer);
            }
        } else if let Some(surf) = self.surfaces.get(&surface_id) {
            self.add_damage(surf.outer_rect());
        }
    }

    pub fn handle_pointer_rel(&mut self, dx: i32, dy: i32, timestamp_ns: u64) {
        let nx = (self.cursor_x + dx).clamp(0, self.output_width.saturating_sub(1) as i32);
        let ny = (self.cursor_y + dy).clamp(0, self.output_height.saturating_sub(1) as i32);
        self.set_cursor_pos(nx, ny, timestamp_ns);
    }

    pub fn handle_pointer_abs(&mut self, abs_x: i32, abs_y: i32, max_x: i32, max_y: i32, timestamp_ns: u64) {
        let nx = if max_x > 0 {
            ((abs_x as i64 * self.output_width as i64) / (max_x as i64 + 1)) as i32
        } else {
            abs_x
        }
        .clamp(0, self.output_width.saturating_sub(1) as i32);
        let ny = if max_y > 0 {
            ((abs_y as i64 * self.output_height as i64) / (max_y as i64 + 1)) as i32
        } else {
            abs_y
        }
        .clamp(0, self.output_height.saturating_sub(1) as i32);
        self.set_cursor_pos(nx, ny, timestamp_ns);
    }

    pub fn set_cursor_pos(&mut self, nx: i32, ny: i32, timestamp_ns: u64) {
        if nx == self.cursor_x && ny == self.cursor_y {
            return;
        }
        let old_rect = self.cursor_rect();
        self.cursor_x = nx;
        self.cursor_y = ny;
        let new_rect = self.cursor_rect();
        self.add_damage(old_rect);
        self.add_damage(new_rect);

        if let Some(drag) = self.drag {
            if let Some(surf) = self.surfaces.get_mut(&drag.surface_id) {
                let prev = surf.outer_rect();
                surf.x = nx - drag.offset_x;
                surf.y = (ny - drag.offset_y).max(TOPBAR_HEIGHT + TITLEBAR_HEIGHT + BORDER_WIDTH);
                let next = surf.outer_rect();
                self.add_damage(prev);
                self.add_damage(next);
            }
            return;
        }

        let hit_surface = match self.hit_test(nx, ny) {
            Some(HitRegion::Content(sid)) => Some(sid),
            _ => None,
        };
        if hit_surface != self.hovered_surface {
            if let Some(old_sid) = self.hovered_surface {
                if let Some(s) = self.surfaces.get(&old_sid) {
                    let cid = s.client_id;
                    let serial = self.alloc_serial();
                    self.push_event(
                        cid,
                        comp_idl::SurfaceEvent {
                            kind: EV_POINTER_LEAVE,
                            surface_id: old_sid,
                            serial,
                            timestamp_ns,
                            arg0: 0,
                            arg1: 0,
                            arg2: 0,
                            arg3: 0,
                        },
                    );
                }
            }
            self.hovered_surface = hit_surface;
            if let Some(new_sid) = hit_surface {
                if let Some(s) = self.surfaces.get(&new_sid) {
                    let cid = s.client_id;
                    let lx = nx - s.x;
                    let ly = ny - s.y;
                    let serial = self.alloc_serial();
                    self.push_event(
                        cid,
                        comp_idl::SurfaceEvent {
                            kind: EV_POINTER_ENTER,
                            surface_id: new_sid,
                            serial,
                            timestamp_ns,
                            arg0: lx,
                            arg1: ly,
                            arg2: 0,
                            arg3: 0,
                        },
                    );
                }
            }
        } else if let Some(sid) = hit_surface {
            if let Some(s) = self.surfaces.get(&sid) {
                let cid = s.client_id;
                let lx = nx - s.x;
                let ly = ny - s.y;
                let serial = self.alloc_serial();
                self.push_event(
                    cid,
                    comp_idl::SurfaceEvent {
                        kind: EV_POINTER_MOTION,
                        surface_id: sid,
                        serial,
                        timestamp_ns,
                        arg0: lx,
                        arg1: ly,
                        arg2: 0,
                        arg3: 0,
                    },
                );
            }
        }
    }

    pub fn handle_pointer_button(&mut self, button: u16, pressed: bool, timestamp_ns: u64) {
        if !pressed && button == BTN_LEFT {
            self.drag = None;
        }
        if pressed && button == BTN_LEFT {
            match self.hit_test(self.cursor_x, self.cursor_y) {
                Some(HitRegion::CloseButton(sid)) => {
                    if let Some(s) = self.surfaces.get(&sid) {
                        let cid = s.client_id;
                        let serial = self.alloc_serial();
                        self.push_event(
                            cid,
                            comp_idl::SurfaceEvent {
                                kind: EV_CLOSE,
                                surface_id: sid,
                                serial,
                                timestamp_ns,
                                arg0: 0,
                                arg1: 0,
                                arg2: 0,
                                arg3: 0,
                            },
                        );
                    }
                    return;
                }
                Some(HitRegion::Titlebar(sid)) => {
                    self.raise_and_focus(sid, timestamp_ns);
                    if let Some(s) = self.surfaces.get(&sid) {
                        self.drag = Some(DragState {
                            surface_id: sid,
                            offset_x: self.cursor_x - s.x,
                            offset_y: self.cursor_y - s.y,
                        });
                    }
                    return;
                }
                Some(HitRegion::Content(sid)) => {
                    self.raise_and_focus(sid, timestamp_ns);
                }
                None => {}
            }
        }

        if let Some(sid) = self.hovered_surface {
            if let Some(s) = self.surfaces.get(&sid) {
                let cid = s.client_id;
                let serial = self.alloc_serial();
                self.push_event(
                    cid,
                    comp_idl::SurfaceEvent {
                        kind: EV_POINTER_BUTTON,
                        surface_id: sid,
                        serial,
                        timestamp_ns,
                        arg0: button as i32,
                        arg1: if pressed { 1 } else { 0 },
                        arg2: 0,
                        arg3: 0,
                    },
                );
            }
        }
    }

    pub fn handle_pointer_axis(&mut self, delta: i32, timestamp_ns: u64) {
        if let Some(sid) = self.hovered_surface {
            if let Some(s) = self.surfaces.get(&sid) {
                let cid = s.client_id;
                let serial = self.alloc_serial();
                self.push_event(
                    cid,
                    comp_idl::SurfaceEvent {
                        kind: EV_POINTER_AXIS,
                        surface_id: sid,
                        serial,
                        timestamp_ns,
                        arg0: 0,
                        arg1: delta,
                        arg2: 0,
                        arg3: 0,
                    },
                );
            }
        }
    }

    pub fn handle_key(&mut self, keycode: u16, value: i32, timestamp_ns: u64) {
        if let Some(sid) = self.focused_surface {
            if let Some(s) = self.surfaces.get(&sid) {
                let cid = s.client_id;
                let serial = self.alloc_serial();
                self.push_event(
                    cid,
                    comp_idl::SurfaceEvent {
                        kind: EV_KEY_EVENT,
                        surface_id: sid,
                        serial,
                        timestamp_ns,
                        arg0: keycode as i32,
                        arg1: value,
                        arg2: 0,
                        arg3: 0,
                    },
                );
            }
        }
    }

    pub fn start_interactive_move(&mut self, surface_id: u32) -> Result<(), i64> {
        if self.focused_surface != Some(surface_id) {
            return Err(-13); // EACCES
        }
        let s = self.surfaces.get(&surface_id).ok_or(-2i64)?;
        self.drag = Some(DragState {
            surface_id,
            offset_x: self.cursor_x - s.x,
            offset_y: self.cursor_y - s.y,
        });
        Ok(())
    }

    pub fn set_clipboard(&mut self, client_id: u64, mime_type: String, data: Vec<u8>) -> Result<(), i64> {
        let focused_client = self
            .focused_surface
            .and_then(|sid| self.surfaces.get(&sid))
            .map(|s| s.client_id);
        if focused_client != Some(client_id) {
            return Err(-13); // EACCES
        }
        if data.len() > MAX_CLIPBOARD_BYTES {
            return Err(-22); // EINVAL
        }
        self.clipboard = Some((mime_type, data));
        Ok(())
    }

    pub fn get_clipboard(&self, client_id: u64) -> Result<(&str, &[u8]), i64> {
        let focused_client = self
            .focused_surface
            .and_then(|sid| self.surfaces.get(&sid))
            .map(|s| s.client_id);
        if focused_client != Some(client_id) {
            return Err(-13); // EACCES
        }
        match self.clipboard.as_ref() {
            Some((mime, data)) => Ok((mime.as_str(), data.as_slice())),
            None => Err(-2), // ENOENT
        }
    }

    /// Composite all dirty regions into `backbuffer` (XRGB8888, len = output_width * output_height).
    /// Returns the list of damaged rectangles actually rendered.
    pub fn render_frame(
        &mut self,
        backbuffer: &mut [u32],
        draw_software_cursor: bool,
        timestamp_ns: u64,
    ) -> Vec<Rect> {
        if draw_software_cursor && self.cursor_visible {
            let cur = self.cursor_rect();
            if self.prev_cursor_rect != Some(cur) {
                if let Some(prev) = self.prev_cursor_rect {
                    self.add_damage(prev);
                }
                self.add_damage(cur);
                self.prev_cursor_rect = Some(cur);
            }
        }
        if self.damage.is_empty() {
            return Vec::new();
        }
        let dirty = merge_overlapping_rects(core::mem::take(&mut self.damage));
        let screen = self.screen_rect();
        let w = self.output_width;
        let h = self.output_height;

        // 1. Background + top bar within dirty rects
        for &clip in &dirty {
            let Some(r) = clip.intersect(screen) else {
                continue;
            };
            render_background(backbuffer, w, h, r);
        }

        // 2. Surfaces in Z-order (bottom to top)
        for &sid in &self.z_order {
            let Some(surface) = self.surfaces.get(&sid) else {
                continue;
            };
            let Some(buf_id) = surface.attached_buffer else {
                continue;
            };
            let Some(buf) = self
                .clients
                .get(&surface.client_id)
                .and_then(|c| c.buffers.get(&buf_id))
            else {
                continue;
            };
            let focused = self.focused_surface == Some(sid);
            let outer = surface.outer_rect();
            for &clip in &dirty {
                let Some(region) = clip.intersect(outer).and_then(|r| r.intersect(screen)) else {
                    continue;
                };
                if surface.role == surf_idl::SurfaceRole::TOPLEVEL {
                    render_window_chrome(backbuffer, w, h, surface, focused, region);
                }
                blit_surface_buffer(backbuffer, w, h, surface, buf, region);
            }
        }

        // 3. Software mouse cursor on top
        if draw_software_cursor && self.cursor_visible {
            blit_cursor_argb(
                backbuffer,
                w,
                h,
                self.cursor_x,
                self.cursor_y,
                self.cursor_w,
                self.cursor_h,
                self.cursor_hot_x,
                self.cursor_hot_y,
                &self.cursor_pixels,
            );
        }

        // 4. Fire pending FRAME_DONE callbacks
        let mut frame_done_targets = Vec::new();
        for surface in self.surfaces.values_mut() {
            if surface.frame_callback_pending {
                surface.frame_callback_pending = false;
                frame_done_targets.push((surface.client_id, surface.surface_id));
            }
        }
        for (cid, sid) in frame_done_targets {
            let serial = self.alloc_serial();
            self.push_event(
                cid,
                comp_idl::SurfaceEvent {
                    kind: EV_FRAME_DONE,
                    surface_id: sid,
                    serial,
                    timestamp_ns,
                    arg0: 0,
                    arg1: 0,
                    arg2: 0,
                    arg3: 0,
                },
            );
        }

        dirty
    }
}

fn merge_overlapping_rects(mut rects: Vec<Rect>) -> Vec<Rect> {
    let mut out: Vec<Rect> = Vec::new();
    while let Some(mut cur) = rects.pop() {
        if cur.is_empty() {
            continue;
        }
        let mut merged = true;
        while merged {
            merged = false;
            let mut i = 0;
            while i < out.len() {
                if cur.intersect(out[i]).is_some() {
                    cur = cur.union(out.swap_remove(i));
                    merged = true;
                } else {
                    i += 1;
                }
            }
        }
        out.push(cur);
    }
    out
}

fn fill_rect(dst: &mut [u32], dst_w: u32, dst_h: u32, rect: Rect, color: u32) {
    let Some(r) = rect.intersect(Rect::new(0, 0, dst_w, dst_h)) else {
        return;
    };
    let w = dst_w as usize;
    for y in r.y..r.bottom() {
        let row_start = (y as usize) * w + (r.x as usize);
        let row_end = row_start + (r.width as usize);
        if row_end <= dst.len() {
            dst[row_start..row_end].fill(color);
        }
    }
}

fn render_background(dst: &mut [u32], dst_w: u32, dst_h: u32, clip: Rect) {
    let w = dst_w as usize;
    let h_denom = dst_h.max(1) as i32;
    for y in clip.y..clip.bottom() {
        let color = if y < TOPBAR_HEIGHT {
            0xFF12_1924 // dark top bar
        } else if y == TOPBAR_HEIGHT {
            0xFF2B_3B52 // subtle separator line
        } else {
            // Smooth slate-blue vertical gradient
            let t = ((y - TOPBAR_HEIGHT) * 255) / h_denom;
            let r = (24 + (t * 18) / 255) as u32;
            let g = (34 + (t * 28) / 255) as u32;
            let b = (48 + (t * 36) / 255) as u32;
            0xFF00_0000 | (r << 16) | (g << 8) | b
        };
        let row_start = (y as usize) * w + (clip.x as usize);
        let row_end = row_start + (clip.width as usize);
        if row_end <= dst.len() {
            dst[row_start..row_end].fill(color);
        }
    }
    // Simple accent badge in top-left of topbar
    if let Some(badge) = Rect::new(10, 6, 48, 14).intersect(clip) {
        fill_rect(dst, dst_w, dst_h, badge, 0xFF3B_82F6);
    }
}

fn render_window_chrome(
    dst: &mut [u32],
    dst_w: u32,
    dst_h: u32,
    surface: &SurfaceState,
    focused: bool,
    clip: Rect,
) {
    let border_color = if focused { 0xFF4F_8EF7 } else { 0xFF3E_4656 };
    let title_color = if focused { 0xFF26_4573 } else { 0xFF2D_333F };
    let outer = surface.outer_rect();

    // Top, bottom, left, right 1px borders
    let borders = [
        Rect::new(outer.x, outer.y, outer.width, BORDER_WIDTH as u32),
        Rect::new(
            outer.x,
            outer.bottom() - BORDER_WIDTH,
            outer.width,
            BORDER_WIDTH as u32,
        ),
        Rect::new(outer.x, outer.y, BORDER_WIDTH as u32, outer.height),
        Rect::new(
            outer.right() - BORDER_WIDTH,
            outer.y,
            BORDER_WIDTH as u32,
            outer.height,
        ),
    ];
    for b in borders {
        if let Some(r) = b.intersect(clip) {
            fill_rect(dst, dst_w, dst_h, r, border_color);
        }
    }

    // Titlebar interior
    if let Some(tb) = surface.titlebar_rect() {
        let tb_inner = Rect::new(
            tb.x + BORDER_WIDTH,
            tb.y + BORDER_WIDTH,
            tb.width.saturating_sub((BORDER_WIDTH * 2) as u32),
            tb.height.saturating_sub(BORDER_WIDTH as u32),
        );
        if let Some(r) = tb_inner.intersect(clip) {
            fill_rect(dst, dst_w, dst_h, r, title_color);
        }
    }

    // Close button indicator (coral-red square)
    if let Some(cb) = surface.close_button_rect() {
        if let Some(r) = cb.intersect(clip) {
            fill_rect(dst, dst_w, dst_h, r, 0xFFE0_5252);
        }
    }
}

fn blit_surface_buffer(
    dst: &mut [u32],
    dst_w: u32,
    dst_h: u32,
    surface: &SurfaceState,
    buf: &BufferEntry,
    clip: Rect,
) {
    let Some(r) = surface
        .content_rect()
        .intersect(clip)
        .and_then(|c| c.intersect(Rect::new(0, 0, dst_w, dst_h)))
    else {
        return;
    };
    let src_bytes = buf.backing.as_bytes();
    let src_stride = buf.spec.stride as usize;
    let src_off = buf.spec.offset as usize;
    let is_argb = matches!(buf.spec.format, comp_idl::PixelFormat::ARGB8888);
    let is_abgr = matches!(buf.spec.format, comp_idl::PixelFormat::ABGR8888);
    let is_xbgr = matches!(buf.spec.format, comp_idl::PixelFormat::XBGR8888);

    for dy in r.y..r.bottom() {
        let sy = (dy - surface.y) as usize;
        let dst_row = (dy as usize) * (dst_w as usize);
        let src_row = src_off + sy * src_stride;
        for dx in r.x..r.right() {
            let sx = (dx - surface.x) as usize;
            let p_off = src_row + sx * 4;
            if p_off + 4 > src_bytes.len() {
                continue;
            }
            let raw = u32::from_le_bytes([
                src_bytes[p_off],
                src_bytes[p_off + 1],
                src_bytes[p_off + 2],
                src_bytes[p_off + 3],
            ]);
            let dst_idx = dst_row + (dx as usize);
            if dst_idx >= dst.len() {
                continue;
            }
            if is_argb {
                dst[dst_idx] = blend_argb_over_xrgb(raw, dst[dst_idx]);
            } else if is_abgr {
                let a = raw & 0xFF00_0000;
                let r_ch = raw & 0x0000_00FF;
                let g_ch = raw & 0x0000_FF00;
                let b_ch = (raw >> 16) & 0xFF;
                let argb = a | (r_ch << 16) | g_ch | b_ch;
                dst[dst_idx] = blend_argb_over_xrgb(argb, dst[dst_idx]);
            } else if is_xbgr {
                let r_ch = raw & 0x0000_00FF;
                let g_ch = raw & 0x0000_FF00;
                let b_ch = (raw >> 16) & 0xFF;
                dst[dst_idx] = 0xFF00_0000 | (r_ch << 16) | g_ch | b_ch;
            } else {
                dst[dst_idx] = raw | 0xFF00_0000;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_solid_buffer(w: u32, h: u32, pixel: u32, format: comp_idl::PixelFormat) -> (comp_idl::BufferSpec, Box<dyn BufferBacking>) {
        let mut bytes = Vec::with_capacity((w * h * 4) as usize);
        for _ in 0..(w * h) {
            bytes.extend_from_slice(&pixel.to_le_bytes());
        }
        let spec = comp_idl::BufferSpec {
            width: w,
            height: h,
            stride: w * 4,
            offset: 0,
            format,
            modifier: 0,
        };
        (spec, Box::new(bytes))
    }

    #[test]
    fn z_order_alpha_blend_and_cursor_composite() {
        let mut scene = Scene::new(320, 240);
        let c1 = scene.register_client();
        let c2 = scene.register_client();

        let (spec1, buf1) = make_solid_buffer(100, 80, 0xFFFF_0000, comp_idl::PixelFormat::XRGB8888); // opaque red
        let b1 = scene.import_buffer(c1, spec1, buf1).unwrap();
        let s1 = scene.create_surface(c1).unwrap();
        scene.set_role(s1, surf_idl::SurfaceRole::TOPLEVEL, 0, 0, 0).unwrap();
        scene.surfaces.get_mut(&s1).unwrap().x = 40;
        scene.surfaces.get_mut(&s1).unwrap().y = 60;
        scene.attach(s1, b1).unwrap();
        scene.commit(s1, true, 1000).unwrap();

        // Semi-transparent blue (alpha=0x80) overlapping window 1
        let (spec2, buf2) = make_solid_buffer(80, 60, 0x8000_00FF, comp_idl::PixelFormat::ARGB8888);
        let b2 = scene.import_buffer(c2, spec2, buf2).unwrap();
        let s2 = scene.create_surface(c2).unwrap();
        scene.set_role(s2, surf_idl::SurfaceRole::TOPLEVEL, 0, 0, 0).unwrap();
        scene.surfaces.get_mut(&s2).unwrap().x = 60;
        scene.surfaces.get_mut(&s2).unwrap().y = 70;
        scene.attach(s2, b2).unwrap();
        scene.commit(s2, true, 2000).unwrap();

        // Place cursor outside windows
        scene.set_cursor_pos(10, 10, 2500);

        let mut fb = vec![0u32; 320 * 240];
        let dirty = scene.render_frame(&mut fb, true, 3000);
        assert!(!dirty.is_empty());

        // Inside window 1 only (x=45, y=65): pure red
        assert_eq!(fb[65 * 320 + 45], 0xFFFF_0000);
        // Inside overlap (x=70, y=80): red blended with 50% blue -> ~0xFF7F0080
        let overlap_px = fb[80 * 320 + 70];
        let r = (overlap_px >> 16) & 0xFF;
        let b = overlap_px & 0xFF;
        assert!((120..=135).contains(&r), "expected blended red, got {r}");
        assert!((120..=135).contains(&b), "expected blended blue, got {b}");

        // Cursor tip at (10, 10): opaque black outline
        assert_eq!(fb[10 * 320 + 10], 0xFF00_0000);
        // Cursor interior at (11, 12): opaque white fill
        assert_eq!(fb[12 * 320 + 11], 0xFFFF_FFFF);

        // Both clients received FRAME_DONE
        let ev1 = scene.drain_client_events(c1);
        let ev2 = scene.drain_client_events(c2);
        assert!(ev1.iter().any(|e| e.kind == EV_FRAME_DONE && e.surface_id == s1));
        assert!(ev2.iter().any(|e| e.kind == EV_FRAME_DONE && e.surface_id == s2));
    }

    #[test]
    fn double_buffer_release_hit_test_drag_and_clipboard() {
        let mut scene = Scene::new(640, 480);
        let c1 = scene.register_client();
        let (spec_a, buf_a) = make_solid_buffer(120, 90, 0xFF00_FF00, comp_idl::PixelFormat::XRGB8888);
        let (spec_b, buf_b) = make_solid_buffer(120, 90, 0xFF00_00FF, comp_idl::PixelFormat::XRGB8888);
        let ba = scene.import_buffer(c1, spec_a, buf_a).unwrap();
        let bb = scene.import_buffer(c1, spec_b, buf_b).unwrap();
        let s1 = scene.create_surface(c1).unwrap();
        scene.set_role(s1, surf_idl::SurfaceRole::TOPLEVEL, 0, 0, 0).unwrap();
        scene.surfaces.get_mut(&s1).unwrap().x = 100;
        scene.surfaces.get_mut(&s1).unwrap().y = 100;

        scene.attach(s1, ba).unwrap();
        scene.commit(s1, false, 10).unwrap();
        // ba is busy; destroying must fail with EBUSY
        assert_eq!(scene.destroy_buffer(c1, ba), Err(-16));

        // Swap to bb -> ba is released
        scene.attach(s1, bb).unwrap();
        scene.commit(s1, false, 20).unwrap();
        let evs = scene.drain_client_events(c1);
        assert!(evs.iter().any(|e| e.kind == EV_BUFFER_RELEASE && e.arg0 == ba as i32));
        assert!(scene.destroy_buffer(c1, ba).is_ok());

        // Hit-test titlebar and drag window by (+50, +30)
        assert_eq!(scene.hit_test(110, 90), Some(HitRegion::Titlebar(s1)));
        scene.set_cursor_pos(110, 90, 30);
        scene.handle_pointer_button(BTN_LEFT, true, 40);
        scene.handle_pointer_rel(50, 30, 50);
        scene.handle_pointer_button(BTN_LEFT, false, 60);
        assert_eq!(scene.surfaces[&s1].x, 150);
        assert_eq!(scene.surfaces[&s1].y, 130);

        // Focused client can set and read clipboard
        scene.set_clipboard(c1, "text/plain".into(), b"hello naos".to_vec()).unwrap();
        let (mime, data) = scene.get_clipboard(c1).unwrap();
        assert_eq!(mime, "text/plain");
        assert_eq!(data, b"hello naos");

        // Destroying surface releases its buffer and cleans up z_order/client state
        scene.destroy_surface(s1);
        assert!(!scene.surfaces.contains_key(&s1));
        assert!(!scene.z_order.contains(&s1));
        assert!(scene.destroy_buffer(c1, bb).is_ok());
    }
}
