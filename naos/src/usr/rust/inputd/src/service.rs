//! NaOS userspace inputd daemon: aggregates kernel PS/2, VirtIO-Input (all slots),
//! and dynamically registered InputDevice providers; coordinates multi-VT focus and
//! display ownership handoff with kernel Framebuffer.

use crate::core::{InputCore, SeatAction};
use naos_idl::transport::{RpcMethodReply, RpcOutcome};
use naos_idl::{
    Decoder, OwnedHandle, ProtocolClientEndpoint, ResourceSlot, ResourceTransferBuilder,
    framebuffer, input_admin, input_device, input_seat, input_session, memory_object as mem_idl,
    virtio_device_access,
};
use naos_sys::input as abi;
use servicekit::server::{EndpointResource, Request, Response, ServeHandler, Server};
use servicekit::{Channel, Context, sys, uri};
use std::collections::{BTreeMap, HashSet};
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;
use tokio::time::{Duration, sleep};

struct SharedRingMem {
    handle: OwnedHandle,
    ptr: *mut u8,
    len: usize,
}

unsafe impl Send for SharedRingMem {}

impl SharedRingMem {
    fn create(bytes: usize) -> Option<Self> {
        let mut raw = sys::HANDLE_INVALID;
        if unsafe { sys::_na_memory_create(bytes as u64, 0, &mut raw) } != sys::STATUS_OK {
            return None;
        }
        Self::map_existing(unsafe { OwnedHandle::from_raw(raw) }, bytes)
    }

    fn map_existing(handle: OwnedHandle, bytes: usize) -> Option<Self> {
        let mut frame = sys::MemoryMapFrame {
            struct_size: core::mem::size_of::<sys::MemoryMapFrame>() as u32,
            flags: sys::MEMORY_MAP_READ | sys::MEMORY_MAP_WRITE | sys::MEMORY_MAP_SHARED,
            hint: 0,
            object: handle.get(),
            pager: sys::HANDLE_INVALID,
            offset: 0,
            length: bytes as u64,
            address: 0,
            data_offset: 0,
            reserved0: 0,
            reserved1: 0,
        };
        if unsafe { sys::_na_memory_map(&mut frame) } != sys::STATUS_OK {
            return None;
        }
        Some(Self {
            handle,
            ptr: frame.address as *mut u8,
            len: bytes,
        })
    }

    fn duplicate_handle(&self) -> Option<OwnedHandle> {
        let mut dup = sys::HANDLE_INVALID;
        let st = unsafe { sys::_na_handle_duplicate(self.handle.get(), 0, &mut dup) };
        if st != sys::STATUS_OK {
            return None;
        }
        Some(unsafe { OwnedHandle::from_raw(dup) })
    }

    fn as_ptr(&self) -> *const u8 {
        self.ptr
    }

    fn as_mut_ptr(&mut self) -> *mut u8 {
        self.ptr
    }
}

impl Drop for SharedRingMem {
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

const EACCES: i64 = -13;
const EBUSY: i64 = -16;
const EINVAL: i64 = -22;
const EIO: i64 = -5;
const ENOENT: i64 = -2;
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

enum SessionStream {
    Channel {
        producer: Channel,
        ev_mask: u64,
        overrun_pending: bool,
    },
    Ring {
        control: Channel,
        ring: SharedRingMem,
        ev_mask: u64,
        overrun_pending: bool,
    },
}

impl SessionStream {
    fn accepts(&self, ev: &abi::InputEvent) -> bool {
        let mask = match self {
            Self::Channel { ev_mask, .. } | Self::Ring { ev_mask, .. } => *ev_mask,
        };
        if mask == 0 || ev.event_type == abi::EV_SYN {
            return true;
        }
        let bit = 1u64.checked_shl(u32::from(ev.event_type)).unwrap_or(0);
        (mask & bit) != 0
    }

    fn send_control(&mut self, ctrl: &abi::InputControlFrame) -> bool {
        let ch = match self {
            Self::Channel { producer, .. } => producer,
            Self::Ring { control, .. } => control,
        };
        let mut wire = [0u8; 8 + core::mem::size_of::<abi::InputControlFrame>()];
        let Some(len) = abi::encode_control_frame(ctrl, &mut wire) else {
            return true;
        };
        !matches!(
            ch.send(&wire[..len], ResourceTransferBuilder::new()),
            Err(sys::STATUS_PEER_CLOSED)
        )
    }

    fn send_events(&mut self, events: &[abi::InputEvent]) -> bool {
        let filtered: Vec<abi::InputEvent> = events.iter().copied().filter(|e| self.accepts(e)).collect();
        if filtered.is_empty() {
            return true;
        }
        // Skip lone SYN_REPORT frames if all payload events were filtered out.
        if filtered.len() == 1
            && filtered[0].event_type == abi::EV_SYN
            && filtered[0].code == abi::SYN_REPORT
        {
            return true;
        }

        match self {
            Self::Channel {
                producer,
                overrun_pending,
                ..
            } => {
                let mut wire = [0u8; 8 + abi::INPUT_BATCH_MAX_EVENTS * 24];
                if *overrun_pending {
                    let drop_ev = [abi::InputEvent {
                        timestamp_ns: filtered[0].timestamp_ns,
                        device_id: filtered[0].device_id,
                        event_type: abi::EV_SYN,
                        code: abi::SYN_DROPPED,
                        value: 0,
                        flags: 0,
                    }];
                    if let Some(len) = abi::encode_event_batch(&drop_ev, &mut wire) {
                        match producer.send(&wire[..len], ResourceTransferBuilder::new()) {
                            Ok(()) => *overrun_pending = false,
                            Err(sys::STATUS_PEER_CLOSED) => return false,
                            Err(_) => return true,
                        }
                    }
                }
                for chunk in filtered.chunks(abi::INPUT_BATCH_MAX_EVENTS) {
                    if let Some(len) = abi::encode_event_batch(chunk, &mut wire) {
                        match producer.send(&wire[..len], ResourceTransferBuilder::new()) {
                            Ok(()) => {}
                            Err(sys::STATUS_PEER_CLOSED) => return false,
                            Err(_) => {
                                *overrun_pending = true;
                                return true;
                            }
                        }
                    }
                }
                true
            }
            Self::Ring {
                control,
                ring,
                overrun_pending,
                ..
            } => {
                let base = ring.as_mut_ptr();
                let mut should_wake = false;
                if *overrun_pending {
                    let drop_ev = abi::InputEvent {
                        timestamp_ns: filtered[0].timestamp_ns,
                        device_id: filtered[0].device_id,
                        event_type: abi::EV_SYN,
                        code: abi::SYN_DROPPED,
                        value: 0,
                        flags: 0,
                    };
                    match unsafe { abi::ring_push(base, drop_ev) } {
                        Ok(w) => {
                            *overrun_pending = false;
                            should_wake |= w;
                        }
                        Err(()) => return true,
                    }
                }
                for &ev in &filtered {
                    match unsafe { abi::ring_push(base, ev) } {
                        Ok(w) => should_wake |= w,
                        Err(()) => {
                            *overrun_pending = true;
                            break;
                        }
                    }
                }
                if should_wake {
                    let mut wire = [0u8; 8 + core::mem::size_of::<abi::InputControlFrame>()];
                    let ctrl = abi::InputControlFrame {
                        control_kind: abi::INPUT_CTRL_WAKE,
                        ..Default::default()
                    };
                    if let Some(len) = abi::encode_control_frame(&ctrl, &mut wire) {
                        if let Err(sys::STATUS_PEER_CLOSED) =
                            control.send(&wire[..len], ResourceTransferBuilder::new())
                        {
                            return false;
                        }
                    }
                }
                true
            }
        }
    }
}

struct SharedState {
    core: InputCore,
    streams: BTreeMap<u32, SessionStream>,
    resource_to_session: BTreeMap<u64, u32>,
    led_targets: BTreeMap<u32, mpsc::UnboundedSender<u32>>,
}

impl SharedState {
    fn new() -> Self {
        Self {
            core: InputCore::new(),
            streams: BTreeMap::new(),
            resource_to_session: BTreeMap::new(),
            led_targets: BTreeMap::new(),
        }
    }

    fn apply_actions(&mut self, actions: Vec<SeatAction>) {
        for action in actions {
            match action {
                SeatAction::ForwardEvents(events) => {
                    let active_id = self.core.active_session_id();
                    let monitor_ids: Vec<u32> = self
                        .core
                        .sessions()
                        .filter(|s| s.role == abi::INPUT_ROLE_MONITOR)
                        .map(|s| s.session_id)
                        .collect();
                    let mut dead = Vec::new();
                    if let Some(aid) = active_id {
                        if let Some(stream) = self.streams.get_mut(&aid) {
                            if !stream.send_events(&events) {
                                dead.push(aid);
                            }
                        }
                    }
                    for mid in monitor_ids {
                        if Some(mid) == active_id {
                            continue;
                        }
                        if let Some(stream) = self.streams.get_mut(&mid) {
                            if !stream.send_events(&events) {
                                dead.push(mid);
                            }
                        }
                    }
                    for sid in dead {
                        self.streams.remove(&sid);
                    }
                }
                SeatAction::SyncLeds(mask) => {
                    self.led_targets.retain(|_, tx| tx.send(mask).is_ok());
                }
                SeatAction::ControlToSession { session_id, frame } => {
                    if let Some(stream) = self.streams.get_mut(&session_id) {
                        if !stream.send_control(&frame) {
                            self.streams.remove(&session_id);
                        }
                    }
                }
                SeatAction::BroadcastControl(frame) => {
                    let ids: Vec<u32> = self.streams.keys().copied().collect();
                    for sid in ids {
                        if let Some(stream) = self.streams.get_mut(&sid) {
                            if !stream.send_control(&frame) {
                                self.streams.remove(&sid);
                            }
                        }
                    }
                }
            }
        }
    }
}

fn schedule_vt_switch_timeout(state: Arc<Mutex<SharedState>>, token: u64) {
    tokio::spawn(async move {
        sleep(Duration::from_millis(250)).await;
        if let Ok(mut guard) = state.lock() {
            let actions = guard.core.complete_vt_switch(token);
            guard.apply_actions(actions);
        }
    });
}

async fn wait_call(handle: sys::Handle) -> Result<(), ()> {
    let ready = servicekit::wait_ready_async(&[handle], Some(5_000))
        .await
        .map_err(|_| ())?;
    if ready.readable {
        Ok(())
    } else {
        Err(())
    }
}

async fn attach_input_device(
    state: Arc<Mutex<SharedState>>,
    endpoint: Arc<ProtocolClientEndpoint>,
    label: String,
) {
    // 1. Query device info.
    let mut info_req_wire = [0u8; input_device::GET_INFO_REQUEST_HEADER_BYTES];
    let Ok(mut info_call) = input_device::submit_get_info(
        &endpoint,
        &input_device::get_info_request {},
        ResourceTransferBuilder::new(),
        &mut info_req_wire,
        0,
    ) else {
        log::warn!("inputd: {label} get_info submit failed");
        return;
    };
    if wait_call(info_call.get()).await.is_err() {
        log::warn!("inputd: {label} get_info timeout");
        return;
    }
    let mut info_resp_wire = [0u8; input_device::GET_INFO_RESPONSE_HEADER_BYTES];
    let Ok(info_reply) = input_device::take_get_info(&mut info_call, &mut info_resp_wire)
    else {
        log::warn!("inputd: {label} get_info reply failed");
        return;
    };
    let info = info_reply.info;

    // 2. Prefer MEMORY_RING, fall back to BATCHED_CHANNEL.
    enum Upstream {
        Ring {
            control: OwnedHandle,
            ring: SharedRingMem,
        },
        Channel {
            stream: OwnedHandle,
        },
    }

    let upstream = {
        let mut ring_req = [0u8; input_device::OPEN_RING_STREAM_REQUEST_HEADER_BYTES];
        let ring_attempt = match input_device::submit_open_ring_stream(
            &endpoint,
            &input_device::open_ring_stream_request { capacity: 128 },
            ResourceTransferBuilder::new(),
            &mut ring_req,
            0,
        ) {
            Ok(mut call) => {
                if wait_call(call.get()).await.is_ok() {
                    let mut resp_wire = [0u8; input_device::OPEN_RING_STREAM_RESPONSE_HEADER_BYTES];
                    match input_device::take_open_ring_stream(&mut call, &mut resp_wire) {
                        Ok((reply, mut resources)) => {
                            let ctrl = resources.take(reply.control_channel);
                            let mem_h = resources.take(reply.ring_memory);
                            if let (Some(control), Some(mem_handle)) = (ctrl, mem_h) {
                                if let Some(bytes) = abi::ring_byte_size(reply.negotiated_capacity)
                                {
                                    if let Some(ring) = SharedRingMem::map_existing(mem_handle, bytes)
                                    {
                                        if unsafe { abi::ring_validate(ring.as_ptr(), bytes) }
                                            .is_some()
                                        {
                                            Some(Upstream::Ring { control, ring })
                                        } else {
                                            None
                                        }
                                    } else {
                                        None
                                    }
                                } else {
                                    None
                                }
                            } else {
                                None
                            }
                        }
                        Err(_) => None,
                    }
                } else {
                    None
                }
            }
            Err(_) => None,
        };

        if let Some(u) = ring_attempt {
            u
        } else {
            let mut ch_req = [0u8; input_device::OPEN_CHANNEL_STREAM_REQUEST_HEADER_BYTES];
            let Ok(mut call) = input_device::submit_open_channel_stream(
                &endpoint,
                &input_device::open_channel_stream_request { max_frames: 64 },
                ResourceTransferBuilder::new(),
                &mut ch_req,
                0,
            ) else {
                log::warn!("inputd: {label} open_channel_stream submit failed");
                return;
            };
            if wait_call(call.get()).await.is_err() {
                log::warn!("inputd: {label} open_channel_stream timeout");
                return;
            }
            let mut resp_wire = [0u8; input_device::OPEN_CHANNEL_STREAM_RESPONSE_HEADER_BYTES];
            let Ok((reply, mut resources)) =
                input_device::take_open_channel_stream(&mut call, &mut resp_wire)
            else {
                log::warn!("inputd: {label} open_channel_stream reply failed");
                return;
            };
            let Some(stream) = resources.take(reply.stream_channel) else {
                return;
            };
            Upstream::Channel { stream }
        }
    };

    let (led_tx, mut led_rx) = mpsc::unbounded_channel::<u32>();
    let device_id = {
        let mut guard = state.lock().unwrap();
        let (id, actions) = guard.core.add_device(info);
        if (info.ev_bits & (1u64 << abi::EV_LED)) != 0 {
            guard.led_targets.insert(id, led_tx);
        }
        guard.apply_actions(actions);
        id
    };

    let dev_name = String::from_utf8_lossy(&info.name[..info.name_len as usize]).into_owned();
    log::info!(
        "inputd: attached device id={device_id} label={label} name='{dev_name}' ev_bits={:#x}",
        info.ev_bits
    );

    // Spawn LED sync worker for this device.
    let led_endpoint = endpoint.clone();
    let led_task = tokio::spawn(async move {
        while let Some(mask) = led_rx.recv().await {
            let mut wire = [0u8; input_device::SET_LEDS_REQUEST_HEADER_BYTES];
            if let Ok(mut call) = input_device::submit_set_leds(
                &led_endpoint,
                &input_device::set_leds_request { led_mask: mask },
                ResourceTransferBuilder::new(),
                &mut wire,
                0,
            ) {
                let _ = wait_call(call.get()).await;
                let mut resp = [0u8; input_device::SET_LEDS_RESPONSE_HEADER_BYTES];
                let _ = input_device::take_set_leds(&mut call, &mut resp);
            }
        }
    });

    // Main event pump loop.
    match upstream {
        Upstream::Ring { control, mut ring } => {
            let mut batch = [abi::InputEvent::default(); abi::INPUT_BATCH_MAX_EVENTS];
            let mut wire = [0u8; 256];
            loop {
                let n = unsafe { abi::ring_pop_batch(ring.as_mut_ptr(), &mut batch) };
                if n > 0 {
                    let tok = {
                        let mut guard = state.lock().unwrap();
                        let (tok, actions) = guard.core.process_events(device_id, &batch[..n]);
                        guard.apply_actions(actions);
                        tok
                    };
                    if let Some(t) = tok {
                        schedule_vt_switch_timeout(state.clone(), t);
                    }
                    continue;
                }
                if !unsafe { abi::ring_arm_notify(ring.as_mut_ptr()) } {
                    continue;
                }
                match servicekit::wait_ready_async(&[control.get()], None).await {
                    Ok(ready) => {
                        if ready.readable {
                            loop {
                                let mut frame = sys::ChannelReceiveFrame {
                                    struct_size: core::mem::size_of::<sys::ChannelReceiveFrame>()
                                        as u32,
                                    flags: 0,
                                    method_id: 0,
                                    bytes: wire.as_mut_ptr() as u64,
                                    byte_capacity: wire.len() as u64,
                                    resources: 0,
                                    resource_capacity: 0,
                                    responder: sys::HANDLE_INVALID,
                                    actual_bytes: 0,
                                    actual_resources: 0,
                                    required_bytes: 0,
                                    required_resources: 0,
                                    caller_pid: 0,
                                };
                                let st = unsafe { sys::_na_channel_receive(control.get(), &mut frame) };
                                if st == sys::STATUS_WOULD_BLOCK {
                                    break;
                                }
                                if st != sys::STATUS_OK {
                                    break;
                                }
                            }
                        }
                        if ready.read_closed || ready.write_closed || ready.error {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        }
        Upstream::Channel { stream } => {
            let mut wire = [0u8; 8 + abi::INPUT_BATCH_MAX_EVENTS * 24];
            let mut events = [abi::InputEvent::default(); abi::INPUT_BATCH_MAX_EVENTS];
            loop {
                let Ok(ready) = servicekit::wait_ready_async(&[stream.get()], None).await else {
                    break;
                };
                if ready.readable {
                    loop {
                        let mut frame = sys::ChannelReceiveFrame {
                            struct_size: core::mem::size_of::<sys::ChannelReceiveFrame>() as u32,
                            flags: 0,
                            method_id: 0,
                            bytes: wire.as_mut_ptr() as u64,
                            byte_capacity: wire.len() as u64,
                            resources: 0,
                            resource_capacity: 0,
                            responder: sys::HANDLE_INVALID,
                            actual_bytes: 0,
                            actual_resources: 0,
                            required_bytes: 0,
                            required_resources: 0,
                            caller_pid: 0,
                        };
                        let st = unsafe { sys::_na_channel_receive(stream.get(), &mut frame) };
                        if st == sys::STATUS_WOULD_BLOCK {
                            break;
                        }
                        if st != sys::STATUS_OK {
                            break;
                        }
                        if let Some(abi::DecodedFrame::Events(n)) =
                            abi::decode_wire_frame(&wire[..frame.actual_bytes as usize], &mut events)
                        {
                            let tok = {
                                let mut guard = state.lock().unwrap();
                                let (tok, actions) =
                                    guard.core.process_events(device_id, &events[..n]);
                                guard.apply_actions(actions);
                                tok
                            };
                            if let Some(t) = tok {
                                schedule_vt_switch_timeout(state.clone(), t);
                            }
                        }
                    }
                }
                if ready.read_closed || ready.write_closed || ready.error {
                    break;
                }
            }
        }
    }

    led_task.abort();
    log::warn!("inputd: device disconnected id={device_id} label={label}");
    if let Ok(mut guard) = state.lock() {
        guard.led_targets.remove(&device_id);
        let actions = guard.core.remove_device(device_id, monotonic_ns());
        guard.apply_actions(actions);
    }
}

async fn run_ps2_connector(context: Context, state: Arc<Mutex<SharedState>>) {
    loop {
        match servicekit::resolve_resource(context.service_directory_handle(), uri::INPUT_PS2) {
            Ok(handle) => {
                let endpoint = Arc::new(unsafe { ProtocolClientEndpoint::from_raw(handle.into_raw()) });
                attach_input_device(state.clone(), endpoint, "ps2".into()).await;
            }
            Err(_) => {}
        }
        sleep(Duration::from_millis(500)).await;
    }
}

async fn run_virtio_input_discovery(context: Context, state: Arc<Mutex<SharedState>>) {
    let active_slots: Arc<Mutex<HashSet<(u64, u32)>>> = Arc::new(Mutex::new(HashSet::new()));
    loop {
        if let Ok(broker) = servicekit::connect_until(
            context.service_directory_handle(),
            "naos://system/pci/input",
            virtio_device_access::PROTOCOL_UUID,
            virtio_device_access::PROTOCOL_RIGHTS,
            virtio_device_access::PROTOCOL_REVISION,
            virtio_device_access::PROTOCOL_FEATURES,
            Duration::from_millis(500),
        )
        .await
        {
            let mut list_req = [0u8; virtio_device_access::LIST_REQUEST_HEADER_BYTES];
            if let Ok(mut call) = virtio_device_access::submit_list(
                &broker,
                &virtio_device_access::list_request {},
                ResourceTransferBuilder::new(),
                &mut list_req,
                0,
            ) {
                if wait_call(call.get()).await.is_ok() {
                    let mut list_resp = [0u8; virtio_device_access::LIST_RESPONSE_HEADER_BYTES];
                    if let Ok(reply) =
                        virtio_device_access::take_list(&mut call, &mut list_resp)
                    {
                        let generation = reply.generation;
                        for slot in reply.slots.iter().take(reply.count as usize) {
                            if slot.online == 0 {
                                continue;
                            }
                            let key = (generation, slot.index);
                            {
                                let mut set = active_slots.lock().unwrap();
                                if !set.insert(key) {
                                    continue;
                                }
                            }
                            let mut open_req =
                                [0u8; virtio_device_access::OPEN_REQUEST_HEADER_BYTES];
                            if let Ok(mut ocall) = virtio_device_access::submit_open(
                                &broker,
                                &virtio_device_access::open_request { index: slot.index },
                                ResourceTransferBuilder::new(),
                                &mut open_req,
                                0,
                            ) {
                                if wait_call(ocall.get()).await.is_ok() {
                                    let mut oresp =
                                        [0u8; virtio_device_access::OPEN_RESPONSE_HEADER_BYTES];
                                    if let Ok((oreply, mut resources)) =
                                        virtio_device_access::take_open(&mut ocall, &mut oresp)
                                    {
                                        if let Some(ep_handle) = resources.take(oreply.endpoint) {
                                            let endpoint = Arc::new(unsafe {
                                                ProtocolClientEndpoint::from_raw(
                                                    ep_handle.into_raw(),
                                                )
                                            });
                                            let st = state.clone();
                                            let slots_ref = active_slots.clone();
                                            let idx = slot.index;
                                            tokio::spawn(async move {
                                                attach_input_device(
                                                    st,
                                                    endpoint,
                                                    format!("virtio-input-{idx}"),
                                                )
                                                .await;
                                                slots_ref.lock().unwrap().remove(&key);
                                            });
                                            continue;
                                        }
                                    }
                                }
                            }
                            active_slots.lock().unwrap().remove(&key);
                        }
                    }
                }
            }
        }
        sleep(Duration::from_millis(1000)).await;
    }
}

async fn run_framebuffer_ownership_watcher(context: Context, state: Arc<Mutex<SharedState>>) {
    loop {
        if let Ok(fb_handle) =
            servicekit::resolve_resource(context.service_directory_handle(), uri::FRAMEBUFFER)
        {
            let fb = unsafe { ProtocolClientEndpoint::from_raw(fb_handle.into_raw()) };
            let mut req_wire = [0u8; framebuffer::SUBSCRIBE_OWNERSHIP_REQUEST_HEADER_BYTES];
            if let Ok(mut call) = framebuffer::submit_subscribe_ownership(
                &fb,
                &framebuffer::subscribe_ownership_request {},
                ResourceTransferBuilder::new(),
                &mut req_wire,
                0,
            ) {
                if wait_call(call.get()).await.is_ok() {
                    let mut resp_wire =
                        [0u8; framebuffer::SUBSCRIBE_OWNERSHIP_RESPONSE_HEADER_BYTES];
                    if let Ok((reply, mut resources)) =
                        framebuffer::take_subscribe_ownership(&mut call, &mut resp_wire)
                    {
                        if let Some(events_ch) = resources.take(reply.events) {
                            log::info!(
                                "inputd: subscribed to framebuffer ownership gen={} user_enabled={}",
                                reply.current_generation,
                                reply.user_enabled
                            );
                            let mut wire = [0u8; 64];
                            loop {
                                let Ok(ready) =
                                    servicekit::wait_ready_async(&[events_ch.get()], None).await
                                else {
                                    break;
                                };
                                if ready.readable {
                                    loop {
                                        let mut frame = sys::ChannelReceiveFrame {
                                            struct_size: core::mem::size_of::<
                                                sys::ChannelReceiveFrame,
                                            >()
                                                as u32,
                                            flags: 0,
                                            method_id: 0,
                                            bytes: wire.as_mut_ptr() as u64,
                                            byte_capacity: wire.len() as u64,
                                            resources: 0,
                                            resource_capacity: 0,
                                            responder: sys::HANDLE_INVALID,
                                            actual_bytes: 0,
                                            actual_resources: 0,
                                            required_bytes: 0,
                                            required_resources: 0,
                                            caller_pid: 0,
                                        };
                                        let st = unsafe {
                                            sys::_na_channel_receive(events_ch.get(), &mut frame)
                                        };
                                        if st == sys::STATUS_WOULD_BLOCK {
                                            break;
                                        }
                                        if st != sys::STATUS_OK {
                                            break;
                                        }
                                        let mut dec =
                                            Decoder::new(&wire[..frame.actual_bytes as usize]);
                                        if let Ok(ev) =
                                            framebuffer::FramebufferOwnershipEvent::decode(&mut dec)
                                        {
                                            let user_enabled =
                                                ev.kind == abi::FB_OWNERSHIP_KERNEL_RESTORE;
                                            if let Ok(mut guard) = state.lock() {
                                                let actions = guard
                                                    .core
                                                    .on_kernel_display_ownership(user_enabled);
                                                guard.apply_actions(actions);
                                            }
                                        }
                                    }
                                }
                                if ready.read_closed || ready.write_closed || ready.error {
                                    break;
                                }
                            }
                        }
                    }
                }
            }
        }
        sleep(Duration::from_millis(500)).await;
    }
}

struct SeatDispatchContext<'a> {
    server: &'a mut Server,
    request: &'a Request,
    state: Arc<Mutex<SharedState>>,
}

struct InputSeatHandler;

impl input_seat::InputSeatServiceKitHandler<SeatDispatchContext<'_>> for InputSeatHandler {
    type Resource = EndpointResource;

    async fn open_session<'s>(
        &'s mut self,
        ctx: &mut SeatDispatchContext<'_>,
        value: input_seat::open_session_request,
    ) -> Result<RpcMethodReply<input_seat::open_session_response, Self::Resource>, RpcOutcome> {
        if value.role == abi::INPUT_ROLE_MONITOR {
            return Err(failure(EACCES));
        }
        let endpoint = ctx
            .server
            .create_endpoint(
                &input_session::protocol_descriptor(),
                sys::BINDING_CLIENT_END,
                input_session::PROTOCOL_SCOPE,
                input_session::PROTOCOL_RIGHTS,
                input_session::validate_request_transport_resources,
            )
            .map_err(|_| failure(ENOMEM))?;
        let rid = endpoint.descriptor().resource_id;
        let (session_id, assigned_vt) = {
            let mut guard = ctx.state.lock().unwrap();
            let (sid, vt, actions) = guard
                .core
                .open_session(
                    value.role,
                    value.preferred_vt,
                    value.client_name,
                    value.client_name_len,
                )
                .map_err(failure)?;
            guard.resource_to_session.insert(rid, sid);
            guard.apply_actions(actions);
            (sid, vt)
        };
        let mut reply = RpcMethodReply::new(input_seat::open_session_response {
            session_id,
            assigned_vt,
            session: ResourceSlot::new(0).ok_or_else(|| failure(EIO))?,
        });
        reply.resources.push(endpoint);
        Ok(reply)
    }

    async fn open_monitor_session<'s>(
        &'s mut self,
        ctx: &mut SeatDispatchContext<'_>,
        value: input_seat::open_monitor_session_request,
    ) -> Result<RpcMethodReply<input_seat::open_monitor_session_response, Self::Resource>, RpcOutcome>
    {
        let endpoint = ctx
            .server
            .create_endpoint(
                &input_session::protocol_descriptor(),
                sys::BINDING_CLIENT_END,
                input_session::PROTOCOL_SCOPE,
                input_session::PROTOCOL_RIGHTS,
                input_session::validate_request_transport_resources,
            )
            .map_err(|_| failure(ENOMEM))?;
        let rid = endpoint.descriptor().resource_id;
        let session_id = {
            let mut guard = ctx.state.lock().unwrap();
            let (sid, _, actions) = guard
                .core
                .open_session(
                    abi::INPUT_ROLE_MONITOR,
                    0,
                    value.client_name,
                    value.client_name_len,
                )
                .map_err(failure)?;
            guard.resource_to_session.insert(rid, sid);
            guard.apply_actions(actions);
            sid
        };
        let mut reply = RpcMethodReply::new(input_seat::open_monitor_session_response {
            session_id,
            session: ResourceSlot::new(0).ok_or_else(|| failure(EIO))?,
        });
        reply.resources.push(endpoint);
        Ok(reply)
    }
}

struct SessionContext {
    session_id: u32,
    state: Arc<Mutex<SharedState>>,
}

struct InputSessionHandler;

impl input_session::InputSessionServiceKitHandler<SessionContext> for InputSessionHandler {
    type Resource = EndpointResource;

    async fn open_channel_stream<'s>(
        &'s mut self,
        ctx: &mut SessionContext,
        value: input_session::open_channel_stream_request,
    ) -> Result<
        RpcMethodReply<input_session::open_channel_stream_response, Self::Resource>,
        RpcOutcome,
    > {
        if value.max_frames == 0 || value.max_frames > 128 {
            return Err(failure(EINVAL));
        }
        let options = sys::ChannelOptions {
            struct_size: core::mem::size_of::<sys::ChannelOptions>() as u32,
            flags: 0,
            max_messages: u64::from(value.max_frames) + 1,
            max_bytes: (u64::from(value.max_frames) + 1) * 512,
            max_resources: 0,
            reserved0: 0,
        };
        let (producer, receiver) = Channel::create(Some(&options)).map_err(|_| failure(ENOMEM))?;
        let res = EndpointResource::from_raw_channel(receiver.into_owned())
            .map_err(|_| failure(ENOMEM))?;

        let mut guard = ctx.state.lock().unwrap();
        if guard.streams.contains_key(&ctx.session_id) {
            return Err(failure(EBUSY));
        }
        let mut stream = SessionStream::Channel {
            producer,
            ev_mask: value.ev_mask,
            overrun_pending: false,
        };
        if let Some(sess) = guard.core.session(ctx.session_id) {
            if sess.focused {
                let (pressed_keys, pressed_count) = guard.core.pressed_keys_snapshot();
                let _ = stream.send_control(&abi::InputControlFrame {
                    control_kind: abi::INPUT_CTRL_FOCUS_ENTER,
                    led_mask: guard.core.led_mask(),
                    pressed_count,
                    token: guard.core.seat_generation(),
                    pressed_keys,
                    ..Default::default()
                });
            }
        }
        guard.streams.insert(ctx.session_id, stream);

        let mut reply = RpcMethodReply::new(input_session::open_channel_stream_response {
            negotiated_frames: value.max_frames,
            stream_channel: ResourceSlot::new(0).ok_or_else(|| failure(EIO))?,
        });
        reply.resources.push(res);
        Ok(reply)
    }

    async fn open_ring_stream<'s>(
        &'s mut self,
        ctx: &mut SessionContext,
        value: input_session::open_ring_stream_request,
    ) -> Result<RpcMethodReply<input_session::open_ring_stream_response, Self::Resource>, RpcOutcome>
    {
        let Some(ring_bytes) = abi::ring_byte_size(value.capacity) else {
            return Err(failure(EINVAL));
        };
        let Some(mut ring) = SharedRingMem::create(ring_bytes) else {
            return Err(failure(ENOMEM));
        };
        if !unsafe { abi::ring_init(ring.as_mut_ptr(), value.capacity) } {
            return Err(failure(EINVAL));
        }
        let Some(peer_mem) = ring.duplicate_handle() else {
            return Err(failure(ENOMEM));
        };
        let mem_res = EndpointResource::from_owned_capability(
            peer_mem,
            &mem_idl::protocol_descriptor(),
            sys::RIGHT_TRANSFER | sys::RIGHT_WAIT | sys::RIGHT_INSPECT,
            sys::MEMORY_RIGHT_READ | sys::MEMORY_RIGHT_WRITE | sys::MEMORY_RIGHT_MAP,
        )
        .map_err(|_| failure(ENOMEM))?;

        let options = sys::ChannelOptions {
            struct_size: core::mem::size_of::<sys::ChannelOptions>() as u32,
            flags: 0,
            max_messages: 32,
            max_bytes: 32 * 128,
            max_resources: 0,
            reserved0: 0,
        };
        let (control, receiver) = Channel::create(Some(&options)).map_err(|_| failure(ENOMEM))?;
        let ctrl_res = EndpointResource::from_raw_channel(receiver.into_owned())
            .map_err(|_| failure(ENOMEM))?;

        let mut guard = ctx.state.lock().unwrap();
        if guard.streams.contains_key(&ctx.session_id) {
            return Err(failure(EBUSY));
        }
        let mut stream = SessionStream::Ring {
            control,
            ring,
            ev_mask: value.ev_mask,
            overrun_pending: false,
        };
        if let Some(sess) = guard.core.session(ctx.session_id) {
            if sess.focused {
                let (pressed_keys, pressed_count) = guard.core.pressed_keys_snapshot();
                let _ = stream.send_control(&abi::InputControlFrame {
                    control_kind: abi::INPUT_CTRL_FOCUS_ENTER,
                    led_mask: guard.core.led_mask(),
                    pressed_count,
                    token: guard.core.seat_generation(),
                    pressed_keys,
                    ..Default::default()
                });
            }
        }
        guard.streams.insert(ctx.session_id, stream);

        let mut reply = RpcMethodReply::new(input_session::open_ring_stream_response {
            negotiated_capacity: value.capacity,
            control_channel: ResourceSlot::new(0).ok_or_else(|| failure(EIO))?,
            ring_memory: ResourceSlot::new(1).ok_or_else(|| failure(EIO))?,
        });
        reply.resources.push(ctrl_res);
        reply.resources.push(mem_res);
        Ok(reply)
    }

    async fn list_devices<'s>(
        &'s mut self,
        ctx: &mut SessionContext,
        _value: input_session::list_devices_request,
    ) -> Result<RpcMethodReply<input_session::list_devices_response, Self::Resource>, RpcOutcome>
    {
        let guard = ctx.state.lock().unwrap();
        let mut devices = [input_session::InputDeviceSummary::default(); 16];
        let mut count = 0usize;
        for dev in guard.core.devices() {
            if count >= devices.len() {
                break;
            }
            devices[count] = input_session::InputDeviceSummary {
                device_id: dev.device_id,
                bus_type: dev.info.bus_type,
                ev_bits: dev.info.ev_bits,
                name: dev.info.name,
                name_len: dev.info.name_len,
            };
            count += 1;
        }
        Ok(RpcMethodReply::new(input_session::list_devices_response {
            count: count as u32,
            devices,
        }))
    }

    async fn get_device_info<'s>(
        &'s mut self,
        ctx: &mut SessionContext,
        value: input_session::get_device_info_request,
    ) -> Result<RpcMethodReply<input_session::get_device_info_response, Self::Resource>, RpcOutcome>
    {
        let guard = ctx.state.lock().unwrap();
        let dev = guard
            .core
            .device(value.device_id)
            .ok_or_else(|| failure(ENOENT))?;
        // Convert between identical generated InputDeviceInfo structs.
        let mut info = input_session::InputDeviceInfo::default();
        info.bus_type = dev.info.bus_type;
        info.vendor_id = dev.info.vendor_id;
        info.product_id = dev.info.product_id;
        info.version = dev.info.version;
        info.name = dev.info.name;
        info.name_len = dev.info.name_len;
        info.ev_bits = dev.info.ev_bits;
        info.key_bits = dev.info.key_bits;
        info.rel_bits = dev.info.rel_bits;
        info.abs_bits = dev.info.abs_bits;
        info.led_bits = dev.info.led_bits;
        info.abs_axis_count = dev.info.abs_axis_count;
        for i in 0..dev.info.abs_axes.len() {
            info.abs_axes[i] = input_session::InputAbsAxisInfo {
                code: dev.info.abs_axes[i].code,
                reserved: dev.info.abs_axes[i].reserved,
                minimum: dev.info.abs_axes[i].minimum,
                maximum: dev.info.abs_axes[i].maximum,
                fuzz: dev.info.abs_axes[i].fuzz,
                flat: dev.info.abs_axes[i].flat,
                resolution: dev.info.abs_axes[i].resolution,
            };
        }
        Ok(RpcMethodReply::new(
            input_session::get_device_info_response { info },
        ))
    }

    async fn get_state<'s>(
        &'s mut self,
        ctx: &mut SessionContext,
        _value: input_session::get_state_request,
    ) -> Result<RpcMethodReply<input_session::get_state_response, Self::Resource>, RpcOutcome> {
        let guard = ctx.state.lock().unwrap();
        let sess = guard
            .core
            .session(ctx.session_id)
            .ok_or_else(|| failure(ENOENT))?;
        Ok(RpcMethodReply::new(input_session::get_state_response {
            state: input_session::InputSessionState {
                session_id: sess.session_id,
                assigned_vt: sess.assigned_vt,
                focused: u32::from(sess.focused),
                display_active: u32::from(sess.display_active),
                led_mask: guard.core.led_mask(),
                seat_generation: guard.core.seat_generation(),
            },
        }))
    }

    async fn ack_display_suspend<'s>(
        &'s mut self,
        ctx: &mut SessionContext,
        value: input_session::ack_display_suspend_request,
    ) -> Result<
        RpcMethodReply<input_session::ack_display_suspend_response, Self::Resource>,
        RpcOutcome,
    > {
        let mut guard = ctx.state.lock().unwrap();
        let actions = guard.core.complete_vt_switch(value.switch_token);
        guard.apply_actions(actions);
        Ok(RpcMethodReply::new(
            input_session::ack_display_suspend_response {},
        ))
    }

    async fn request_vt_switch<'s>(
        &'s mut self,
        ctx: &mut SessionContext,
        value: input_session::request_vt_switch_request,
    ) -> Result<
        RpcMethodReply<input_session::request_vt_switch_response, Self::Resource>,
        RpcOutcome,
    > {
        let tok = {
            let mut guard = ctx.state.lock().unwrap();
            let (tok, actions) = guard
                .core
                .request_vt_switch(value.target_vt)
                .map_err(failure)?;
            guard.apply_actions(actions);
            tok
        };
        if let Some(t) = tok {
            schedule_vt_switch_timeout(ctx.state.clone(), t);
        }
        Ok(RpcMethodReply::new(
            input_session::request_vt_switch_response {},
        ))
    }
}

struct SeatServeHandler {
    state: Arc<Mutex<SharedState>>,
}

impl ServeHandler for SeatServeHandler {
    async fn handle(&mut self, server: &mut Server, request: Request) {
        let closed = server.take_closed_resources();
        if !closed.is_empty() {
            let mut guard = self.state.lock().unwrap();
            for desc in closed {
                if let Some(session_id) = guard.resource_to_session.remove(&desc.resource_id) {
                    guard.streams.remove(&session_id);
                    let actions = guard.core.close_session(session_id);
                    guard.apply_actions(actions);
                    log::info!("inputd: closed session id={session_id}");
                }
            }
        }

        let rpc = request.rpc_request();
        if request.protocol_uuid == input_seat::PROTOCOL_UUID {
            let mut ctx = SeatDispatchContext {
                server,
                request: &request,
                state: self.state.clone(),
            };
            let mut handler = InputSeatHandler;
            let result = input_seat::dispatch_servicekit(&rpc, &mut ctx, &mut handler).await;
            let _ = server.respond_dispatch(request, result).await;
            return;
        }
        if request.protocol_uuid == input_session::PROTOCOL_UUID {
            let rid = request.target.map(|t| t.resource_id).unwrap_or(0);
            let sid = {
                let guard = self.state.lock().unwrap();
                guard.resource_to_session.get(&rid).copied()
            };
            let Some(session_id) = sid else {
                let response = Response::error(&request, ENOENT);
                let _ = server.respond(request, response).await;
                return;
            };
            let mut ctx = SessionContext {
                session_id,
                state: self.state.clone(),
            };
            let mut handler = InputSessionHandler;
            let result = input_session::dispatch_servicekit(&rpc, &mut ctx, &mut handler).await;
            let _ = server.respond_dispatch(request, result).await;
        }
    }
}

struct AdminHandler {
    state: Arc<Mutex<SharedState>>,
}

impl input_admin::InputAdminServiceKitHandler<&mut Request> for AdminHandler {
    type Resource = EndpointResource;

    async fn register_device<'s>(
        &'s mut self,
        request: &mut &mut Request,
        value: input_admin::register_device_request,
    ) -> Result<RpcMethodReply<input_admin::register_device_response, Self::Resource>, RpcOutcome>
    {
        let handle = request
            .take_resource(value.device)
            .ok_or_else(|| failure(EINVAL))?;
        let endpoint = Arc::new(unsafe { ProtocolClientEndpoint::from_raw(handle.into_raw()) });
        let st = self.state.clone();
        tokio::spawn(async move {
            attach_input_device(st, endpoint, "dynamic".into()).await;
        });
        Ok(RpcMethodReply::new(input_admin::register_device_response {
            device_id: 0,
        }))
    }

    async fn switch_vt<'s>(
        &'s mut self,
        _request: &mut &mut Request,
        value: input_admin::switch_vt_request,
    ) -> Result<RpcMethodReply<input_admin::switch_vt_response, Self::Resource>, RpcOutcome> {
        let tok = {
            let mut guard = self.state.lock().unwrap();
            let (tok, actions) = guard
                .core
                .request_vt_switch(value.target_vt)
                .map_err(failure)?;
            guard.apply_actions(actions);
            tok
        };
        if let Some(t) = tok {
            schedule_vt_switch_timeout(self.state.clone(), t);
        }
        Ok(RpcMethodReply::new(input_admin::switch_vt_response {}))
    }

    async fn list_sessions<'s>(
        &'s mut self,
        _request: &mut &mut Request,
        _value: input_admin::list_sessions_request,
    ) -> Result<RpcMethodReply<input_admin::list_sessions_response, Self::Resource>, RpcOutcome>
    {
        let guard = self.state.lock().unwrap();
        let mut sessions = [input_admin::InputSessionSummary::default(); 32];
        let mut count = 0usize;
        for s in guard.core.sessions() {
            if count >= sessions.len() {
                break;
            }
            sessions[count] = input_admin::InputSessionSummary {
                session_id: s.session_id,
                role: s.role,
                assigned_vt: s.assigned_vt,
                focused: u32::from(s.focused),
                display_active: u32::from(s.display_active),
                client_name: s.client_name,
                client_name_len: s.client_name_len,
            };
            count += 1;
        }
        Ok(RpcMethodReply::new(input_admin::list_sessions_response {
            count: count as u32,
            sessions,
        }))
    }
}

pub async fn run(context: Context) -> Result<(), String> {
    let state = Arc::new(Mutex::new(SharedState::new()));

    // Spawn upstream device connectors and kernel framebuffer ownership watcher.
    tokio::spawn(run_ps2_connector(context.clone(), state.clone()));
    tokio::spawn(run_virtio_input_discovery(context.clone(), state.clone()));
    tokio::spawn(run_framebuffer_ownership_watcher(
        context.clone(),
        state.clone(),
    ));

    let mut seat_server = Server::publish(
        &context.service_directory(),
        uri::INPUT_SEAT,
        &input_seat::protocol_descriptor(),
        input_seat::validate_request_transport_resources,
    )
    .await
    .map_err(|e| format!("publish {}: {e:?}", uri::INPUT_SEAT))?;

    let mut admin_server = Server::publish(
        &context.service_directory(),
        uri::INPUT_ADMIN,
        &input_admin::protocol_descriptor(),
        input_admin::validate_request_transport_resources,
    )
    .await
    .map_err(|e| format!("publish {}: {e:?}", uri::INPUT_ADMIN))?;

    log::info!(
        "inputd ready seat={} admin={}",
        uri::INPUT_SEAT,
        uri::INPUT_ADMIN
    );

    let admin_state = state.clone();
    let admin_loop = async move {
        loop {
            match admin_server.next().await {
                Ok(mut request) => {
                    let st = admin_state.clone();
                    tokio::spawn(async move {
                        let mut handler = AdminHandler { state: st };
                        let result = {
                            let rpc_buf = request.payload.clone();
                            let rpc = naos_idl::transport::RpcRequest {
                                protocol_uuid: request.protocol_uuid,
                                revision: request.revision,
                                method_id: request.method_id,
                                request_id: request.request_id,
                                target: request.target,
                                payload: &rpc_buf,
                                resources: &[],
                                bulk: &[],
                            };
                            input_admin::dispatch_servicekit(&rpc, &mut &mut request, &mut handler)
                                .await
                        };
                        let _ = request.respond_dispatch(result).await;
                    });
                }
                Err(servicekit::server::ServerError::PeerClosed)
                | Err(servicekit::server::ServerError::Protocol) => continue,
                Err(e) => return Err(format!("input admin server stopped: {e:?}")),
            }
        }
    };

    let mut seat_handler = SeatServeHandler { state };
    let seat_loop = async move {
        let code = seat_server.serve(&mut seat_handler).await;
        Err(format!("input seat server stopped: {code}"))
    };

    tokio::select! {
        r = seat_loop => r,
        r = admin_loop => r,
    }
}
