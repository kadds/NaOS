//! NaOS `displayd` compositor daemon:
//! - Publishes `naos://system/display` (`DisplayCompositor`)
//! - Multiplexes per-window `DisplaySurface` endpoints
//! - Connects to `naos://system/input` (`InputSeat` VT2) for mouse + keyboard + VT switch
//! - Composites at 60 Hz onto VirtIO-GPU 2D or SimpleFB with hardware/software mouse cursor.

use crate::backend::{DisplayBackend, MappedMem};
use crate::compositor::{BufferBacking, Scene, encode_surface_event};
use naos_idl::{
    OwnedHandle, ProtocolClientEndpoint, ResourceSlot, ResourceTransferBuilder,
    display_compositor as comp_idl, display_surface as surf_idl, input_seat as seat_idl,
    input_session as sess_idl, memory_object as mem_idl,
    transport::{RpcMethodReply, RpcOutcome, RpcRequest},
};
use naos_sys::input as abi;
use servicekit::{
    Channel, Context,
    server::{EndpointResource, Request, ServeHandler, Server},
    sys,
};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use tokio::time::{Duration, MissedTickBehavior};

pub const DISPLAY_URI: &str = "naos://system/display";
const INPUT_SEAT_URI: &str = "naos://system/input";
const PAGE: usize = servicekit::memory::MEMORY_PAGE_SIZE;

const EBUSY: i64 = -16;
const EINVAL: i64 = -22;
const EIO: i64 = -5;
const ENOMEM: i64 = -12;

fn failure(protocol_error: i64) -> RpcOutcome {
    RpcOutcome {
        execution: 0,
        reason: 0,
        protocol_error,
    }
}

fn monotonic_ns() -> u64 {
    static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    START.get_or_init(std::time::Instant::now).elapsed().as_nanos() as u64
}

struct ReadOnlyMemoryBacking {
    _handle: OwnedHandle,
    ptr: *const u8,
    len: usize,
}

unsafe impl Send for ReadOnlyMemoryBacking {}

impl ReadOnlyMemoryBacking {
    fn map(handle: OwnedHandle, len: usize) -> Option<Self> {
        let aligned = len.next_multiple_of(PAGE);
        let mut frame = sys::MemoryMapFrame {
            struct_size: core::mem::size_of::<sys::MemoryMapFrame>() as u32,
            flags: sys::MEMORY_MAP_READ | sys::MEMORY_MAP_SHARED,
            hint: 0,
            object: handle.get(),
            pager: sys::HANDLE_INVALID,
            offset: 0,
            length: aligned as u64,
            address: 0,
            data_offset: 0,
            reserved0: 0,
            reserved1: 0,
        };
        if unsafe { sys::_na_memory_map(&mut frame) } != sys::STATUS_OK {
            return None;
        }
        Some(Self {
            _handle: handle,
            ptr: frame.address as *const u8,
            len: aligned,
        })
    }
}

impl BufferBacking for ReadOnlyMemoryBacking {
    fn as_bytes(&self) -> &[u8] {
        unsafe { core::slice::from_raw_parts(self.ptr, self.len) }
    }
}

impl Drop for ReadOnlyMemoryBacking {
    fn drop(&mut self) {
        if !self.ptr.is_null() && self.len != 0 {
            let mut frame = sys::MemoryUnmapFrame {
                struct_size: core::mem::size_of::<sys::MemoryUnmapFrame>() as u32,
                flags: 0,
                address: self.ptr as u64,
                length: self.len as u64,
                reserved0: 0,
                reserved1: 0,
            };
            unsafe {
                let _ = sys::_na_memory_unmap(&mut frame);
            }
        }
    }
}

struct SharedCompositorState {
    scene: Scene,
    display_active: bool,
    uses_hw_cursor: bool,
    backend_name: &'static str,
    // Map caller_instance -> client_id
    caller_to_client: BTreeMap<u64, u64>,
    // Map server endpoint resource_id -> surface_id
    res_to_surface: BTreeMap<u64, u32>,
    // Map client_id -> event channel producer
    client_event_channels: BTreeMap<u64, Channel>,
    // Pending absolute pointer coordinates before SYN_REPORT
    pending_abs_x: Option<i32>,
    pending_abs_y: Option<i32>,
    cursor_moved: bool,
}

impl SharedCompositorState {
    fn reap_disconnected_clients(&mut self) {
        let mut dead_clients = Vec::new();
        for (&cid, ch) in &self.client_event_channels {
            let closed = match naos_idl::handle_info(ch.get()) {
                Ok(info) => (info.signals & (sys::SIGNAL_PEER_CLOSED | sys::SIGNAL_OBJECT_REVOKED)) != 0,
                Err(_) => true,
            };
            if closed {
                dead_clients.push(cid);
            }
        }
        for cid in dead_clients {
            self.client_event_channels.remove(&cid);
            self.scene.remove_client(cid);
            self.caller_to_client.retain(|_, v| *v != cid);
            self.res_to_surface
                .retain(|_, sid| self.scene.surfaces.contains_key(sid));
        }
    }

    fn flush_client_events(&mut self) {
        self.reap_disconnected_clients();
        let client_ids: Vec<u64> = self.client_event_channels.keys().copied().collect();
        for cid in client_ids {
            let events = self.scene.drain_client_events(cid);
            if events.is_empty() {
                continue;
            }
            let mut broken = false;
            if let Some(ch) = self.client_event_channels.get(&cid) {
                for ev in events {
                    let wire = encode_surface_event(&ev);
                    if ch.send(&wire, ResourceTransferBuilder::new()).is_err() {
                        broken = true;
                        break;
                    }
                }
            }
            if broken {
                self.client_event_channels.remove(&cid);
                self.scene.remove_client(cid);
                self.caller_to_client.retain(|_, v| *v != cid);
                self.res_to_surface
                    .retain(|_, sid| self.scene.surfaces.contains_key(sid));
            }
        }
    }

    fn process_input_events(&mut self, events: &[abi::InputEvent]) {
        for ev in events {
            match ev.event_type {
                abi::EV_REL => match ev.code {
                    abi::REL_X => {
                        self.scene.handle_pointer_rel(ev.value, 0, ev.timestamp_ns);
                        self.cursor_moved = true;
                    }
                    abi::REL_Y => {
                        self.scene.handle_pointer_rel(0, ev.value, ev.timestamp_ns);
                        self.cursor_moved = true;
                    }
                    abi::REL_WHEEL => self.scene.handle_pointer_axis(ev.value, ev.timestamp_ns),
                    _ => {}
                },
                abi::EV_ABS => match ev.code {
                    abi::ABS_X => self.pending_abs_x = Some(ev.value),
                    abi::ABS_Y => self.pending_abs_y = Some(ev.value),
                    _ => {}
                },
                abi::EV_SYN => {
                    if ev.code == abi::SYN_REPORT {
                        if self.pending_abs_x.is_some() || self.pending_abs_y.is_some() {
                            let ax = self.pending_abs_x.take().unwrap_or(0);
                            let ay = self.pending_abs_y.take().unwrap_or(0);
                            self.scene
                                .handle_pointer_abs(ax, ay, 32767, 32767, ev.timestamp_ns);
                            self.cursor_moved = true;
                        }
                    }
                }
                abi::EV_KEY => {
                    if ev.code >= 0x110 && ev.code <= 0x117 {
                        self.scene.handle_pointer_button(
                            ev.code,
                            ev.value != abi::KEY_VALUE_RELEASE,
                            ev.timestamp_ns,
                        );
                    } else {
                        self.scene.handle_key(ev.code, ev.value, ev.timestamp_ns);
                    }
                }
                _ => {}
            }
        }
        self.flush_client_events();
    }
}

struct CompositorDispatchContext<'a> {
    server: &'a mut Server,
    request: &'a mut Request,
    state: Arc<Mutex<SharedCompositorState>>,
    client_id: u64,
}

struct SurfaceDispatchContext {
    state: Arc<Mutex<SharedCompositorState>>,
    surface_id: u32,
}

struct DisplayHandler {
    state: Arc<Mutex<SharedCompositorState>>,
    last_clipboard_mime: String,
}

impl ServeHandler for DisplayHandler {
    async fn handle(&mut self, server: &mut Server, mut request: Request) {
        let closed = server.take_closed_resources();
        if !closed.is_empty() {
            let mut guard = self.state.lock().unwrap();
            for desc in closed {
                if let Some(sid) = guard.res_to_surface.remove(&desc.resource_id) {
                    guard.scene.destroy_surface(sid);
                }
            }
        }

        let target_res_id = request.target.map(|t| t.resource_id).unwrap_or(0);
        let surface_opt = {
            let guard = self.state.lock().unwrap();
            guard.res_to_surface.get(&target_res_id).copied()
        };

        let payload = request.payload.clone();
        let resources = request.resources.clone();
        let rpc = RpcRequest {
            protocol_uuid: request.protocol_uuid,
            revision: request.revision,
            method_id: request.method_id,
            request_id: request.request_id,
            target: request.target,
            payload: &payload,
            resources: &resources,
            bulk: &[],
        };

        if let Some(surface_id) = surface_opt {
            let mut ctx = SurfaceDispatchContext {
                state: self.state.clone(),
                surface_id,
            };
            let result = surf_idl::dispatch_servicekit(&rpc, &mut ctx, self).await;
            let _ = server.respond_dispatch(request, result).await;
            return;
        }

        let caller_key = request.caller_instance;
        let client_id = {
            let mut guard = self.state.lock().unwrap();
            if let Some(&cid) = guard.caller_to_client.get(&caller_key) {
                cid
            } else {
                let cid = guard.scene.register_client();
                guard.caller_to_client.insert(caller_key, cid);
                cid
            }
        };

        let mut ctx = CompositorDispatchContext {
            server,
            request: &mut request,
            state: self.state.clone(),
            client_id,
        };
        let result = comp_idl::dispatch_servicekit(&rpc, &mut ctx, self).await;
        let _ = server.respond_dispatch(request, result).await;
    }
}

impl comp_idl::DisplayCompositorServiceKitHandler<CompositorDispatchContext<'_>> for DisplayHandler {
    type Resource = EndpointResource;

    async fn list_outputs<'s>(
        &'s mut self,
        ctx: &mut CompositorDispatchContext<'_>,
        _value: comp_idl::list_outputs_request,
    ) -> Result<RpcMethodReply<comp_idl::list_outputs_response, Self::Resource>, RpcOutcome> {
        let guard = ctx.state.lock().unwrap();
        let mut name = [0u8; 64];
        let label = guard.backend_name.as_bytes();
        let copy_len = label.len().min(64);
        name[..copy_len].copy_from_slice(&label[..copy_len]);
        let info = comp_idl::DisplayOutputInfo {
            output_id: 0,
            connected: 1,
            current_width: guard.scene.output_width,
            current_height: guard.scene.output_height,
            refresh_mhz: 60_000,
            physical_width_mm: 340,
            physical_height_mm: 255,
            scale_120: 120,
            capabilities: if guard.uses_hw_cursor { 1 } else { 0 },
            name,
            name_len: copy_len as u32,
        };
        Ok(RpcMethodReply::new(comp_idl::list_outputs_response {
            outputs: vec![info],
        }))
    }

    async fn open_event_channel<'s>(
        &'s mut self,
        ctx: &mut CompositorDispatchContext<'_>,
        _value: comp_idl::open_event_channel_request,
    ) -> Result<RpcMethodReply<comp_idl::open_event_channel_response, Self::Resource>, RpcOutcome>
    {
        let options = sys::ChannelOptions {
            struct_size: core::mem::size_of::<sys::ChannelOptions>() as u32,
            flags: 0,
            max_messages: 64,
            max_bytes: 64 * 128,
            max_resources: 0,
            reserved0: 0,
        };
        let (producer, receiver) = Channel::create(Some(&options)).map_err(|_| failure(ENOMEM))?;
        let res = EndpointResource::from_raw_channel(receiver.into_owned())
            .map_err(|_| failure(ENOMEM))?;
        {
            let mut guard = ctx.state.lock().unwrap();
            if guard.client_event_channels.contains_key(&ctx.client_id) {
                return Err(failure(EBUSY));
            }
            guard.client_event_channels.insert(ctx.client_id, producer);
        }
        let mut reply = RpcMethodReply::new(comp_idl::open_event_channel_response {
            event_channel: ResourceSlot::new(0).ok_or_else(|| failure(EIO))?,
        });
        reply.resources.push(res);
        Ok(reply)
    }

    async fn import_buffer<'s>(
        &'s mut self,
        ctx: &mut CompositorDispatchContext<'_>,
        value: comp_idl::import_buffer_request,
    ) -> Result<RpcMethodReply<comp_idl::import_buffer_response, Self::Resource>, RpcOutcome> {
        let handle = ctx
            .request
            .take_resource(value.memory)
            .ok_or_else(|| failure(EINVAL))?;
        let needed = (value.spec.offset as usize)
            .saturating_add((value.spec.stride as usize).saturating_mul(value.spec.height as usize));
        if needed == 0 || needed > crate::compositor::MAX_BUFFER_BYTES {
            return Err(failure(EINVAL));
        }
        let backing = ReadOnlyMemoryBacking::map(handle, needed).ok_or_else(|| failure(ENOMEM))?;
        let buffer_id = {
            let mut guard = ctx.state.lock().unwrap();
            guard
                .scene
                .import_buffer(ctx.client_id, value.spec, Box::new(backing))
                .map_err(failure)?
        };
        Ok(RpcMethodReply::new(comp_idl::import_buffer_response {
            buffer_id,
        }))
    }

    async fn destroy_buffer<'s>(
        &'s mut self,
        ctx: &mut CompositorDispatchContext<'_>,
        value: comp_idl::destroy_buffer_request,
    ) -> Result<RpcMethodReply<comp_idl::destroy_buffer_response, Self::Resource>, RpcOutcome> {
        let mut guard = ctx.state.lock().unwrap();
        guard
            .scene
            .destroy_buffer(ctx.client_id, value.buffer_id)
            .map_err(failure)?;
        Ok(RpcMethodReply::new(comp_idl::destroy_buffer_response {}))
    }

    async fn create_surface<'s>(
        &'s mut self,
        ctx: &mut CompositorDispatchContext<'_>,
        _value: comp_idl::create_surface_request,
    ) -> Result<RpcMethodReply<comp_idl::create_surface_response, Self::Resource>, RpcOutcome> {
        let endpoint = ctx
            .server
            .create_endpoint(
                &surf_idl::protocol_descriptor(),
                sys::BINDING_CLIENT_END,
                surf_idl::PROTOCOL_SCOPE,
                surf_idl::PROTOCOL_RIGHTS,
                surf_idl::validate_request_transport_resources,
            )
            .map_err(|_| failure(ENOMEM))?;
        let rid = endpoint.descriptor().resource_id;
        let surface_id = {
            let mut guard = ctx.state.lock().unwrap();
            let sid = guard.scene.create_surface(ctx.client_id).map_err(failure)?;
            guard.res_to_surface.insert(rid, sid);
            sid
        };
        let mut reply = RpcMethodReply::new(comp_idl::create_surface_response {
            surface_id,
            surface: ResourceSlot::new(0).ok_or_else(|| failure(EIO))?,
        });
        reply.resources.push(endpoint);
        Ok(reply)
    }

    async fn set_clipboard<'s>(
        &'s mut self,
        ctx: &mut CompositorDispatchContext<'_>,
        value: comp_idl::set_clipboard_request<'_>,
    ) -> Result<RpcMethodReply<comp_idl::set_clipboard_response, Self::Resource>, RpcOutcome> {
        if value.byte_len as usize > crate::compositor::MAX_CLIPBOARD_BYTES {
            return Err(failure(EINVAL));
        }
        let handle = ctx
            .request
            .take_resource(value.payload)
            .ok_or_else(|| failure(EINVAL))?;
        let len = value.byte_len as usize;
        let data = if len == 0 {
            Vec::new()
        } else {
            let mapped = ReadOnlyMemoryBacking::map(handle, len).ok_or_else(|| failure(ENOMEM))?;
            mapped.as_bytes()[..len].to_vec()
        };
        let mut guard = ctx.state.lock().unwrap();
        guard
            .scene
            .set_clipboard(ctx.client_id, value.mime_type.to_string(), data)
            .map_err(failure)?;
        Ok(RpcMethodReply::new(comp_idl::set_clipboard_response {}))
    }

    async fn get_clipboard<'s>(
        &'s mut self,
        ctx: &mut CompositorDispatchContext<'_>,
        _value: comp_idl::get_clipboard_request,
    ) -> Result<RpcMethodReply<comp_idl::get_clipboard_response<'s>, Self::Resource>, RpcOutcome> {
        let (mime, data) = {
            let guard = ctx.state.lock().unwrap();
            let (m, d) = guard.scene.get_clipboard(ctx.client_id).map_err(failure)?;
            (m.to_string(), d.to_vec())
        };
        let mut mem = MappedMem::create_shared(data.len().max(PAGE)).map_err(|_| failure(ENOMEM))?;
        if !data.is_empty() {
            mem.as_mut_slice()[..data.len()].copy_from_slice(&data);
        }
        let dup = mem.duplicate_handle().map_err(|_| failure(ENOMEM))?;
        let mem_res = EndpointResource::from_owned_capability(
            dup,
            &mem_idl::protocol_descriptor(),
            sys::RIGHT_TRANSFER | sys::RIGHT_WAIT | sys::RIGHT_INSPECT,
            sys::MEMORY_RIGHT_READ | sys::MEMORY_RIGHT_MAP,
        )
        .map_err(|_| failure(ENOMEM))?;
        self.last_clipboard_mime = mime;
        let mut reply = RpcMethodReply::new(comp_idl::get_clipboard_response {
            mime_type: &self.last_clipboard_mime,
            byte_len: data.len() as u64,
            payload: ResourceSlot::new(0).ok_or_else(|| failure(EIO))?,
        });
        reply.resources.push(mem_res);
        Ok(reply)
    }
}

impl surf_idl::DisplaySurfaceServiceKitHandler<SurfaceDispatchContext> for DisplayHandler {
    type Resource = EndpointResource;

    async fn set_role<'s>(
        &'s mut self,
        ctx: &mut SurfaceDispatchContext,
        value: surf_idl::set_role_request,
    ) -> Result<RpcMethodReply<surf_idl::set_role_response, Self::Resource>, RpcOutcome> {
        let mut guard = ctx.state.lock().unwrap();
        guard
            .scene
            .set_role(
                ctx.surface_id,
                value.role,
                value.parent_surface_id,
                value.rel_x,
                value.rel_y,
            )
            .map_err(failure)?;
        Ok(RpcMethodReply::new(surf_idl::set_role_response {}))
    }

    async fn attach<'s>(
        &'s mut self,
        ctx: &mut SurfaceDispatchContext,
        value: surf_idl::attach_request,
    ) -> Result<RpcMethodReply<surf_idl::attach_response, Self::Resource>, RpcOutcome> {
        let mut guard = ctx.state.lock().unwrap();
        guard
            .scene
            .attach(ctx.surface_id, value.buffer_id)
            .map_err(failure)?;
        Ok(RpcMethodReply::new(surf_idl::attach_response {}))
    }

    async fn damage<'s>(
        &'s mut self,
        ctx: &mut SurfaceDispatchContext,
        value: surf_idl::damage_request,
    ) -> Result<RpcMethodReply<surf_idl::damage_response, Self::Resource>, RpcOutcome> {
        let rects: Vec<comp_idl::DisplayRect> = value
            .rects
            .into_iter()
            .map(|r| comp_idl::DisplayRect {
                x: r.x,
                y: r.y,
                width: r.width,
                height: r.height,
            })
            .collect();
        let mut guard = ctx.state.lock().unwrap();
        guard
            .scene
            .damage_surface(ctx.surface_id, &rects)
            .map_err(failure)?;
        Ok(RpcMethodReply::new(surf_idl::damage_response {}))
    }

    async fn commit<'s>(
        &'s mut self,
        ctx: &mut SurfaceDispatchContext,
        value: surf_idl::commit_request,
    ) -> Result<RpcMethodReply<surf_idl::commit_response, Self::Resource>, RpcOutcome> {
        let mut guard = ctx.state.lock().unwrap();
        guard
            .scene
            .commit(
                ctx.surface_id,
                value.request_frame_callback != 0,
                monotonic_ns(),
            )
            .map_err(failure)?;
        guard.flush_client_events();
        Ok(RpcMethodReply::new(surf_idl::commit_response {}))
    }

    async fn set_toplevel_meta<'s>(
        &'s mut self,
        ctx: &mut SurfaceDispatchContext,
        value: surf_idl::set_toplevel_meta_request<'_>,
    ) -> Result<RpcMethodReply<surf_idl::set_toplevel_meta_response, Self::Resource>, RpcOutcome> {
        let mut guard = ctx.state.lock().unwrap();
        guard
            .scene
            .set_toplevel_meta(
                ctx.surface_id,
                value.title.to_string(),
                value.app_id.to_string(),
            )
            .map_err(failure)?;
        Ok(RpcMethodReply::new(surf_idl::set_toplevel_meta_response {}))
    }

    async fn ack_configure<'s>(
        &'s mut self,
        _ctx: &mut SurfaceDispatchContext,
        _value: surf_idl::ack_configure_request,
    ) -> Result<RpcMethodReply<surf_idl::ack_configure_response, Self::Resource>, RpcOutcome> {
        Ok(RpcMethodReply::new(surf_idl::ack_configure_response {}))
    }

    async fn start_interactive_move<'s>(
        &'s mut self,
        ctx: &mut SurfaceDispatchContext,
        _value: surf_idl::start_interactive_move_request,
    ) -> Result<RpcMethodReply<surf_idl::start_interactive_move_response, Self::Resource>, RpcOutcome>
    {
        let mut guard = ctx.state.lock().unwrap();
        guard
            .scene
            .start_interactive_move(ctx.surface_id)
            .map_err(failure)?;
        Ok(RpcMethodReply::new(surf_idl::start_interactive_move_response {}))
    }

    async fn start_interactive_resize<'s>(
        &'s mut self,
        _ctx: &mut SurfaceDispatchContext,
        _value: surf_idl::start_interactive_resize_request,
    ) -> Result<
        RpcMethodReply<surf_idl::start_interactive_resize_response, Self::Resource>,
        RpcOutcome,
    > {
        Ok(RpcMethodReply::new(surf_idl::start_interactive_resize_response {}))
    }

    async fn set_window_state<'s>(
        &'s mut self,
        _ctx: &mut SurfaceDispatchContext,
        _value: surf_idl::set_window_state_request,
    ) -> Result<RpcMethodReply<surf_idl::set_window_state_response, Self::Resource>, RpcOutcome> {
        Ok(RpcMethodReply::new(surf_idl::set_window_state_response {}))
    }
}

async fn run_input_loop(
    context: Context,
    state: Arc<Mutex<SharedCompositorState>>,
    backend: Arc<tokio::sync::Mutex<DisplayBackend>>,
) {
    let seat = match servicekit::connect_until(
        context.service_directory_handle(),
        INPUT_SEAT_URI,
        seat_idl::PROTOCOL_UUID,
        sys::PROTOCOL_RIGHT_INVOKE,
        seat_idl::PROTOCOL_REVISION,
        seat_idl::PROTOCOL_FEATURES,
        Duration::from_secs(5),
    )
    .await
    {
        Ok(s) => s,
        Err(err) => {
            log::warn!("displayd: unable to connect to {INPUT_SEAT_URI}: {err:?}");
            return;
        }
    };

    let mut client_name = [0u8; 64];
    let label = b"displayd";
    client_name[..label.len()].copy_from_slice(label);

    let mut open_req = [0u8; seat_idl::OPEN_SESSION_REQUEST_HEADER_BYTES];
    let mut ocall = match seat_idl::submit_open_session(
        &seat,
        &seat_idl::open_session_request {
            role: abi::INPUT_ROLE_COMPOSITOR,
            preferred_vt: 2,
            client_name,
            client_name_len: label.len() as u32,
        },
        ResourceTransferBuilder::new(),
        &mut open_req,
        0,
    ) {
        Ok(c) => c,
        Err(err) => {
            log::warn!("displayd: submit open_session failed: {err:?}");
            return;
        }
    };
    let _ = servicekit::wait_ready_async(&[ocall.get()], Some(5_000)).await;
    let mut open_resp = [0u8; seat_idl::OPEN_SESSION_RESPONSE_HEADER_BYTES];
    let (open_body, mut open_res) = match seat_idl::take_open_session(&mut ocall, &mut open_resp) {
        Ok(v) => v,
        Err(err) => {
            log::warn!("displayd: open_session reply failed: {err:?}");
            return;
        }
    };
    let assigned_vt = open_body.assigned_vt;
    let Some(sess_handle) = open_res.take(open_body.session) else {
        log::warn!("displayd: missing InputSession handle");
        return;
    };
    let session = unsafe { ProtocolClientEndpoint::from_raw(sess_handle.into_raw()) };

    // Query initial display_active state from inputd.
    let mut st_req = [0u8; sess_idl::GET_STATE_REQUEST_HEADER_BYTES];
    if let Ok(mut scall) = sess_idl::submit_get_state(
        &session,
        &sess_idl::get_state_request {},
        ResourceTransferBuilder::new(),
        &mut st_req,
        0,
    ) {
        let _ = servicekit::wait_ready_async(&[scall.get()], Some(2_000)).await;
        let mut st_resp = [0u8; sess_idl::GET_STATE_RESPONSE_HEADER_BYTES];
        if let Ok(st) = sess_idl::take_get_state(&mut scall, &mut st_resp) {
            let active = st.state.display_active != 0;
            let mut guard = state.lock().unwrap();
            if active {
                guard.display_active = true;
                guard.scene.mark_full_damage();
            }
        }
    }

    let ev_mask = (1u64 << abi::EV_SYN)
        | (1u64 << abi::EV_KEY)
        | (1u64 << abi::EV_REL)
        | (1u64 << abi::EV_ABS);
    let mut ring_req = [0u8; sess_idl::OPEN_RING_STREAM_REQUEST_HEADER_BYTES];
    let mut rcall = match sess_idl::submit_open_ring_stream(
        &session,
        &sess_idl::open_ring_stream_request {
            capacity: 256,
            ev_mask,
        },
        ResourceTransferBuilder::new(),
        &mut ring_req,
        0,
    ) {
        Ok(c) => c,
        Err(err) => {
            log::warn!("displayd: submit open_ring_stream failed: {err:?}");
            return;
        }
    };
    let _ = servicekit::wait_ready_async(&[rcall.get()], Some(5_000)).await;
    let mut ring_resp = [0u8; sess_idl::OPEN_RING_STREAM_RESPONSE_HEADER_BYTES];
    let (ring_body, mut ring_res) =
        match sess_idl::take_open_ring_stream(&mut rcall, &mut ring_resp) {
            Ok(v) => v,
            Err(err) => {
                log::warn!("displayd: open_ring_stream reply failed: {err:?}");
                return;
            }
        };
    let negotiated_cap = ring_body.negotiated_capacity;
    let Some(ctrl_handle) = ring_res.take(ring_body.control_channel) else {
        return;
    };
    let Some(ring_handle) = ring_res.take(ring_body.ring_memory) else {
        return;
    };
    let Some(ring_bytes) = abi::ring_byte_size(negotiated_cap) else {
        return;
    };
    let Ok(ring_mem) = MappedMem::map_existing(
        ring_handle,
        ring_bytes,
        sys::MEMORY_MAP_READ | sys::MEMORY_MAP_WRITE | sys::MEMORY_MAP_SHARED,
    ) else {
        log::warn!("displayd: failed to map input ring memory");
        return;
    };
    if unsafe { abi::ring_validate(ring_mem.ptr, ring_mem.len) }.is_none() {
        log::warn!("displayd: invalid input ring header");
        return;
    }

    log::info!(
        "displayd: attached to inputd VT{assigned_vt} (ring capacity={negotiated_cap})"
    );

    let mut events = [abi::InputEvent::default(); 64];
    let mut ctrl_buf = [0u8; 256];
    let mut ctrl_events = [abi::InputEvent::default(); 4];
    loop {
        loop {
            let n = unsafe { abi::ring_pop_batch(ring_mem.ptr, &mut events) };
            if n == 0 {
                break;
            }
            let mut guard = state.lock().unwrap();
            guard.process_input_events(&events[..n]);
        }

        loop {
            let mut frame = sys::ChannelReceiveFrame {
                struct_size: core::mem::size_of::<sys::ChannelReceiveFrame>() as u32,
                bytes: ctrl_buf.as_mut_ptr() as u64,
                byte_capacity: ctrl_buf.len() as u64,
                responder: sys::HANDLE_INVALID,
                ..sys::ChannelReceiveFrame::default()
            };
            let st = unsafe { sys::_na_channel_receive(ctrl_handle.get(), &mut frame) };
            if st == sys::STATUS_WOULD_BLOCK {
                break;
            }
            if st != sys::STATUS_OK {
                log::warn!("displayd: input control channel closed ({st:?})");
                return;
            }
            if let Some(abi::DecodedFrame::Control(ctrl)) =
                abi::decode_wire_frame(&ctrl_buf[..frame.actual_bytes as usize], &mut ctrl_events)
            {
                match ctrl.control_kind {
                    abi::INPUT_CTRL_DISPLAY_SUSPEND => {
                        {
                            let mut guard = state.lock().unwrap();
                            guard.display_active = false;
                        }
                        backend.lock().await.set_active(false).await;
                        let mut ack_req = [0u8; sess_idl::ACK_DISPLAY_SUSPEND_REQUEST_HEADER_BYTES];
                        if let Ok(mut acall) = sess_idl::submit_ack_display_suspend(
                            &session,
                            &sess_idl::ack_display_suspend_request {
                                switch_token: ctrl.token,
                            },
                            ResourceTransferBuilder::new(),
                            &mut ack_req,
                            0,
                        ) {
                            let _ = servicekit::wait_ready_async(&[acall.get()], Some(1_000)).await;
                            let mut ack_resp =
                                [0u8; sess_idl::ACK_DISPLAY_SUSPEND_RESPONSE_HEADER_BYTES];
                            let _ = sess_idl::take_ack_display_suspend(&mut acall, &mut ack_resp);
                        }
                    }
                    abi::INPUT_CTRL_DISPLAY_RESUME => {
                        let (new_w, new_h) = {
                            let mut b = backend.lock().await;
                            b.set_active(true).await;
                            (b.width(), b.height())
                        };
                        let mut guard = state.lock().unwrap();
                        if guard.scene.output_width != new_w || guard.scene.output_height != new_h {
                            guard.scene.output_width = new_w;
                            guard.scene.output_height = new_h;
                        }
                        guard.display_active = true;
                        guard.scene.mark_full_damage();
                    }
                    _ => {}
                }
            }
        }

        if !unsafe { abi::ring_arm_notify(ring_mem.ptr) } {
            continue;
        }
        match servicekit::wait_ready_async(&[ctrl_handle.get()], None).await {
            Ok(ready) => {
                if ready.read_closed || ready.error {
                    break;
                }
            }
            Err(_) => break,
        }
    }
}

pub async fn run(context: Context) -> Result<(), String> {
    let backend = match DisplayBackend::open(&context).await {
        Ok(backend) => backend,
        Err(err) => {
            log::info!("displayd: no display backend available ({err}); exiting cleanly");
            return Ok(());
        }
    };
    let width = backend.width();
    let height = backend.height();
    let uses_hw_cursor = backend.uses_hw_cursor();
    let backend_name = backend.name();
    let initial_active = matches!(backend, DisplayBackend::VirtioGpu(_));
    let backend = Arc::new(tokio::sync::Mutex::new(backend));
    let scene = Scene::new(width, height);
    let backbuffer = vec![0u32; (width as usize) * (height as usize)];

    let state = Arc::new(Mutex::new(SharedCompositorState {
        scene,
        display_active: initial_active,
        uses_hw_cursor,
        backend_name,
        caller_to_client: BTreeMap::new(),
        res_to_surface: BTreeMap::new(),
        client_event_channels: BTreeMap::new(),
        pending_abs_x: None,
        pending_abs_y: None,
        cursor_moved: false,
    }));

    let mut server = Server::publish(
        &context.service_directory(),
        DISPLAY_URI,
        &comp_idl::protocol_descriptor(),
        comp_idl::validate_request_transport_resources,
    )
    .await
    .map_err(|e| format!("publish {DISPLAY_URI}: {e:?}"))?;

    log::info!(
        "displayd online uri={DISPLAY_URI} backend={backend_name} resolution={width}x{height} hw_cursor={uses_hw_cursor}"
    );

    let input_state = state.clone();
    let input_ctx = context.clone();
    let input_backend = backend.clone();
    tokio::spawn(async move {
        run_input_loop(input_ctx, input_state, input_backend).await;
    });

    let tick_state = state.clone();
    let tick_backend = backend.clone();
    let tick_task = tokio::spawn(async move {
        let mut backbuffer = backbuffer;
        let mut interval = tokio::time::interval(Duration::from_millis(16));
        interval.set_missed_tick_behavior(MissedTickBehavior::Skip);
        loop {
            interval.tick().await;
            let (active, dirty, cursor_pos) = {
                let mut guard = tick_state.lock().unwrap();
                let g = &mut *guard;
                let needed_len = (g.scene.output_width as usize) * (g.scene.output_height as usize);
                if backbuffer.len() != needed_len {
                    backbuffer.resize(needed_len, 0);
                }
                let active = g.display_active;
                let draw_sw = !g.uses_hw_cursor;
                let dirty = if g.scene.has_damage() {
                    g.scene
                        .render_frame(&mut backbuffer, draw_sw, monotonic_ns())
                } else {
                    Vec::new()
                };
                let cursor_pos = if active && g.uses_hw_cursor && g.cursor_moved {
                    g.cursor_moved = false;
                    Some((g.scene.cursor_x, g.scene.cursor_y))
                } else {
                    None
                };
                g.flush_client_events();
                (active, dirty, cursor_pos)
            };
            if active {
                if !dirty.is_empty() {
                    tick_backend.lock().await.present(&backbuffer, &dirty).await;
                }
                if let Some((cx, cy)) = cursor_pos {
                    tick_backend.lock().await.move_cursor(cx, cy).await;
                }
            }
        }
    });

    let mut handler = DisplayHandler {
        state: state.clone(),
        last_clipboard_mime: String::new(),
    };
    let status = server.serve(&mut handler).await;
    tick_task.abort();
    Err(format!("displayd server stopped: {status}"))
}
