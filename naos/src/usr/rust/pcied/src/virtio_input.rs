//! Asynchronous modern VirtIO input driver (`InputDevice`, Linux evdev passthrough).
//! Supports keyboards, relative mice, absolute tablets, batched channel and
//! shared-memory SPSC ring transports, and LED synchronization via statusq.

use naos_sys::input as abi;
use virtio_drivers::device::input::{EV_KEY, InputEvent as VirtioInputEvent};

pub const INPUT_URI: &str = "naos://service/pci/input";

pub const EV_SYN: u16 = abi::EV_SYN;
pub const EV_REL: u16 = abi::EV_REL;
pub const EV_ABS: u16 = abi::EV_ABS;
pub const EV_LED: u16 = abi::EV_LED;

/// Convert a raw VirtIO input event into the uniform 24-byte NaOS evdev event.
pub fn from_virtio_event(ev: VirtioInputEvent, timestamp_ns: u64) -> abi::InputEvent {
    abi::InputEvent {
        timestamp_ns,
        device_id: 0,
        event_type: ev.event_type,
        code: ev.code,
        value: ev.value as i32,
        flags: 0,
    }
}

#[cfg(target_os = "naos")]
mod naos_driver {
    use super::*;
    use crate::virtio_dma::{DmaDirection, DmaRegion};
    use crate::virtio_pool::Pool;
    use crate::virtio_session::{DeviceQueue, Session};
    use naos_idl::{
        OwnedHandle, ResourceSlot, ResourceTransferBuilder, input_device as input_idl,
        memory_object as mem_idl,
        transport::{RpcMethodReply, RpcOutcome},
    };
    use servicekit::{
        Channel, Context,
        server::{EndpointResource, Request, Server, ServerError},
        sys,
    };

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
            let handle = unsafe { OwnedHandle::from_raw(raw) };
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
    use std::collections::VecDeque;
    use tokio::{
        sync::{mpsc, oneshot},
        time::{Duration, Instant},
    };
    use virtio_drivers::device::input::{self, InputConfigSelect};

    const PAGE: usize = servicekit::memory::MEMORY_PAGE_SIZE;
    const EVENT_DEPTH: u16 = 32;
    const STATUS_DEPTH: u16 = 8;
    const MAX_PENDING_EARLY_EVENTS: usize = 64;
    const DRAIN_BUDGET: usize = 32;
    const EBUSY: i64 = -16;
    const EINVAL: i64 = -22;
    const EIO: i64 = -5;
    const ENOMEM: i64 = -12;

    fn monotonic_ns() -> u64 {
        static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
        START.get_or_init(std::time::Instant::now).elapsed().as_nanos() as u64
    }

    enum DeviceCommand {
        OpenChannel {
            max_frames: u32,
            reply: oneshot::Sender<Result<(u32, EndpointResource), i64>>,
        },
        OpenRing {
            capacity: u32,
            reply: oneshot::Sender<Result<(u32, EndpointResource, EndpointResource), i64>>,
        },
        SetLeds {
            led_mask: u32,
            reply: oneshot::Sender<Result<(), i64>>,
        },
    }

    struct InputClient {
        info: input_idl::InputDeviceInfo,
        sender: mpsc::Sender<DeviceCommand>,
    }

    enum ActiveStream {
        Channel {
            producer: Channel,
            overrun_pending: bool,
        },
        Ring {
            control: Channel,
            ring: SharedRingMem,
            overrun_pending: bool,
        },
    }

    impl ActiveStream {
        async fn is_alive(&self) -> bool {
            let ch = match self {
                Self::Channel { producer, .. } => producer,
                Self::Ring { control, .. } => control,
            };
            if naos_idl::handle_info(ch.get()).is_err() {
                return false;
            }
            if let Ok(ready) = servicekit::wait_ready_async(&[ch.get()], Some(0)).await {
                if ready.write_closed || ready.read_closed || ready.error {
                    return false;
                }
            }
            true
        }

        fn send_frame(&mut self, events: &[abi::InputEvent]) -> bool {
            if events.is_empty() {
                return true;
            }
            match self {
                Self::Channel {
                    producer,
                    overrun_pending,
                } => {
                    let mut wire = [0u8; 8 + abi::INPUT_BATCH_MAX_EVENTS * 24];
                    if *overrun_pending {
                        let drop_ev = [abi::InputEvent {
                            timestamp_ns: events[0].timestamp_ns,
                            device_id: 0,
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
                    if let Some(len) = abi::encode_event_batch(events, &mut wire) {
                        match producer.send(&wire[..len], ResourceTransferBuilder::new()) {
                            Ok(()) => true,
                            Err(sys::STATUS_PEER_CLOSED) => false,
                            Err(_) => {
                                *overrun_pending = true;
                                true
                            }
                        }
                    } else {
                        true
                    }
                }
                Self::Ring {
                    control,
                    ring,
                    overrun_pending,
                } => {
                    let base = ring.as_mut_ptr();
                    let mut should_wake = false;
                    if *overrun_pending {
                        let drop_ev = abi::InputEvent {
                            timestamp_ns: events[0].timestamp_ns,
                            device_id: 0,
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
                    for &ev in events {
                        match unsafe { abi::ring_push(base, ev) } {
                            Ok(w) => should_wake |= w,
                            Err(()) => {
                                *overrun_pending = true;
                                break;
                            }
                        }
                    }
                    if should_wake {
                        let mut wire = [0u8; 64];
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

    fn failure(protocol_error: i64) -> RpcOutcome {
        RpcOutcome {
            execution: 0,
            reason: 0,
            protocol_error,
        }
    }

    impl input_idl::InputDeviceServiceKitHandler<&Request> for InputClient {
        type Resource = EndpointResource;

        async fn get_info<'s>(
            &'s mut self,
            _request: &mut &Request,
            _value: input_idl::get_info_request,
        ) -> Result<RpcMethodReply<input_idl::get_info_response, Self::Resource>, RpcOutcome> {
            Ok(RpcMethodReply::new(input_idl::get_info_response {
                info: self.info,
            }))
        }

        async fn open_channel_stream<'s>(
            &'s mut self,
            _request: &mut &Request,
            value: input_idl::open_channel_stream_request,
        ) -> Result<
            RpcMethodReply<input_idl::open_channel_stream_response, Self::Resource>,
            RpcOutcome,
        > {
            if value.max_frames == 0 || value.max_frames > 128 {
                return Err(failure(EINVAL));
            }
            let (reply, result) = oneshot::channel();
            self.sender
                .send(DeviceCommand::OpenChannel {
                    max_frames: value.max_frames,
                    reply,
                })
                .await
                .map_err(|_| failure(EIO))?;
            let (negotiated_frames, ch_res) =
                result.await.map_err(|_| failure(EIO))?.map_err(failure)?;
            let mut response = RpcMethodReply::new(input_idl::open_channel_stream_response {
                negotiated_frames,
                stream_channel: ResourceSlot::new(0).ok_or_else(|| failure(EIO))?,
            });
            response.resources.push(ch_res);
            Ok(response)
        }

        async fn open_ring_stream<'s>(
            &'s mut self,
            _request: &mut &Request,
            value: input_idl::open_ring_stream_request,
        ) -> Result<RpcMethodReply<input_idl::open_ring_stream_response, Self::Resource>, RpcOutcome>
        {
            if abi::ring_byte_size(value.capacity).is_none() {
                return Err(failure(EINVAL));
            }
            let (reply, result) = oneshot::channel();
            self.sender
                .send(DeviceCommand::OpenRing {
                    capacity: value.capacity,
                    reply,
                })
                .await
                .map_err(|_| failure(EIO))?;
            let (negotiated_capacity, ctrl_res, mem_res) =
                result.await.map_err(|_| failure(EIO))?.map_err(failure)?;
            let mut response = RpcMethodReply::new(input_idl::open_ring_stream_response {
                negotiated_capacity,
                control_channel: ResourceSlot::new(0).ok_or_else(|| failure(EIO))?,
                ring_memory: ResourceSlot::new(1).ok_or_else(|| failure(EIO))?,
            });
            response.resources.push(ctrl_res);
            response.resources.push(mem_res);
            Ok(response)
        }

        async fn set_leds<'s>(
            &'s mut self,
            _request: &mut &Request,
            value: input_idl::set_leds_request,
        ) -> Result<RpcMethodReply<input_idl::set_leds_response, Self::Resource>, RpcOutcome> {
            let (reply, result) = oneshot::channel();
            self.sender
                .send(DeviceCommand::SetLeds {
                    led_mask: value.led_mask,
                    reply,
                })
                .await
                .map_err(|_| failure(EIO))?;
            result.await.map_err(|_| failure(EIO))?.map_err(failure)?;
            Ok(RpcMethodReply::new(input_idl::set_leds_response {}))
        }
    }

    fn query_config(
        session: &mut Session,
        select: InputConfigSelect,
        subsel: u8,
    ) -> Result<Vec<u8>, String> {
        session
            .transport
            .write_device_config_u8(input::CFG_SELECT_OFFSET, select as u8)
            .map_err(|e| format!("write input select: {e:?}"))?;
        session
            .transport
            .write_device_config_u8(input::CFG_SUBSEL_OFFSET, subsel)
            .map_err(|e| format!("write input subsel: {e:?}"))?;
        let size = usize::from(
            session
                .transport
                .read_device_config_u8(input::CFG_SIZE_OFFSET)
                .map_err(|e| format!("read input size: {e:?}"))?,
        );
        if size > 128 {
            return Err(format!("invalid input config size {size}"));
        }
        let mut out = Vec::with_capacity(size);
        for i in 0..size {
            let byte = session
                .transport
                .read_device_config_u8(input::CFG_DATA_OFFSET + i as u32)
                .map_err(|e| format!("read input data[{i}]: {e:?}"))?;
            out.push(byte);
        }
        Ok(out)
    }

    fn bits_nonzero(bytes: &[u8]) -> bool {
        bytes.iter().any(|&b| b != 0)
    }

    fn query_device_info(session: &mut Session) -> Result<input_idl::InputDeviceInfo, String> {
        let mut info = input_idl::InputDeviceInfo::default();
        info.bus_type = abi::INPUT_BUS_VIRTIO;

        let name_bytes = query_config(session, InputConfigSelect::IdName, 0)?;
        let clean_len = name_bytes
            .iter()
            .position(|&b| b == 0)
            .unwrap_or(name_bytes.len())
            .min(info.name.len());
        info.name[..clean_len].copy_from_slice(&name_bytes[..clean_len]);
        info.name_len = clean_len as u32;

        if let Ok(devids) = query_config(session, InputConfigSelect::IdDevids, 0) {
            if devids.len() >= 8 {
                info.vendor_id = u16::from_le_bytes([devids[2], devids[3]]);
                info.product_id = u16::from_le_bytes([devids[4], devids[5]]);
                info.version = u16::from_le_bytes([devids[6], devids[7]]);
            }
        }

        info.ev_bits = 1u64 << abi::EV_SYN;

        let key_bits = query_config(session, InputConfigSelect::EvBits, EV_KEY as u8)?;
        if bits_nonzero(&key_bits) {
            info.ev_bits |= 1u64 << abi::EV_KEY;
            let n = key_bits.len().min(info.key_bits.len());
            info.key_bits[..n].copy_from_slice(&key_bits[..n]);
        }

        let rel_bits = query_config(session, InputConfigSelect::EvBits, EV_REL as u8)?;
        if bits_nonzero(&rel_bits) {
            info.ev_bits |= 1u64 << abi::EV_REL;
            let mut mask = 0u32;
            for (i, &b) in rel_bits.iter().take(4).enumerate() {
                mask |= u32::from(b) << (i * 8);
            }
            info.rel_bits = mask;
        }

        let abs_bits = query_config(session, InputConfigSelect::EvBits, EV_ABS as u8)?;
        if bits_nonzero(&abs_bits) {
            info.ev_bits |= 1u64 << abi::EV_ABS;
            let mut mask = 0u64;
            for (i, &b) in abs_bits.iter().take(8).enumerate() {
                mask |= u64::from(b) << (i * 8);
            }
            info.abs_bits = mask;
            let mut axis_count = 0usize;
            for code in 0..64u16 {
                if (mask & (1u64 << code)) == 0 || axis_count >= info.abs_axes.len() {
                    continue;
                }
                if let Ok(abs_data) = query_config(session, InputConfigSelect::AbsInfo, code as u8)
                {
                    if abs_data.len() >= 20 {
                        info.abs_axes[axis_count] = input_idl::InputAbsAxisInfo {
                            code,
                            reserved: 0,
                            minimum: i32::from_le_bytes([
                                abs_data[0],
                                abs_data[1],
                                abs_data[2],
                                abs_data[3],
                            ]),
                            maximum: i32::from_le_bytes([
                                abs_data[4],
                                abs_data[5],
                                abs_data[6],
                                abs_data[7],
                            ]),
                            fuzz: i32::from_le_bytes([
                                abs_data[8],
                                abs_data[9],
                                abs_data[10],
                                abs_data[11],
                            ]),
                            flat: i32::from_le_bytes([
                                abs_data[12],
                                abs_data[13],
                                abs_data[14],
                                abs_data[15],
                            ]),
                            resolution: i32::from_le_bytes([
                                abs_data[16],
                                abs_data[17],
                                abs_data[18],
                                abs_data[19],
                            ]),
                        };
                        axis_count += 1;
                    }
                }
            }
            info.abs_axis_count = axis_count as u32;
        }

        let led_bits = query_config(session, InputConfigSelect::EvBits, EV_LED as u8)?;
        if bits_nonzero(&led_bits) {
            info.ev_bits |= 1u64 << abi::EV_LED;
            let mut mask = 0u32;
            for (i, &b) in led_bits.iter().take(4).enumerate() {
                mask |= u32::from(b) << (i * 8);
            }
            info.led_bits = mask;
        }

        if (info.ev_bits & ((1u64 << abi::EV_KEY) | (1u64 << abi::EV_REL) | (1u64 << abi::EV_ABS)))
            == 0
        {
            return Err("Virtio input device exposes no KEY/REL/ABS capabilities".into());
        }

        Ok(info)
    }

    fn refill_events(
        event_queue: &mut DeviceQueue,
        pool: &mut Pool<DmaRegion, ()>,
    ) -> Result<bool, String> {
        let mut posted = false;
        while pool.available() && event_queue.ring.available() != 0 {
            pool.submit(
                input::EVENT_SIZE as u32,
                (),
                Instant::now() + Duration::from_secs(3600),
                |buffer| {
                    if buffer.direction() != DmaDirection::DeviceWrites
                        || input::EVENT_SIZE > buffer.size()
                    {
                        return Err(virtio_drivers::Error::InvalidParam);
                    }
                    unsafe {
                        input::submit_event_mapped(event_queue.ring.as_mut(), buffer.iova())
                    }
                },
            )
            .map_err(|e| format!("submit input eventq: {e:?}"))?;
            posted = true;
        }
        Ok(posted)
    }

    fn write_led_status(
        session: &mut Session,
        status_queue: &mut DeviceQueue,
        status_pool: &mut Pool<DmaRegion, ()>,
        led_mask: u32,
    ) {
        // Reclaim completed status buffers first.
        let mut completed = None;
        while let Ok(true) = status_queue.ring.complete(&mut |head, _written| {
            completed = Some(head);
            true
        }) {
            if let Some(head) = completed.take() {
                status_pool.finish(head, |_, ()| {});
            }
        }

        let leds = [
            (abi::LED_NUML, u32::from((led_mask & abi::LED_BIT_NUML) != 0)),
            (
                abi::LED_CAPSL,
                u32::from((led_mask & abi::LED_BIT_CAPSL) != 0),
            ),
            (
                abi::LED_SCROLLL,
                u32::from((led_mask & abi::LED_BIT_SCROLLL) != 0),
            ),
        ];
        let mut posted = false;
        for (code, value) in leds {
            if !status_pool.available() || status_queue.ring.available() == 0 {
                break;
            }
            let mut raw = [0u8; input::EVENT_SIZE];
            raw[0..2].copy_from_slice(&abi::EV_LED.to_le_bytes());
            raw[2..4].copy_from_slice(&code.to_le_bytes());
            raw[4..8].copy_from_slice(&value.to_le_bytes());
            let submit_res = status_pool.submit(
                input::EVENT_SIZE as u32,
                (),
                Instant::now() + Duration::from_secs(5),
                |buffer| {
                    if input::EVENT_SIZE > buffer.size() {
                        return Err(virtio_drivers::Error::InvalidParam);
                    }
                    buffer.as_mut_slice()[..input::EVENT_SIZE].copy_from_slice(&raw);
                    let seg = virtio_drivers::queue::mapped::Segment {
                        iova: buffer.iova(),
                        len: input::EVENT_SIZE as u32,
                        writable: false,
                    };
                    unsafe { status_queue.ring.as_mut().submit(&[seg]) }
                },
            );
            if submit_res.is_ok() {
                posted = true;
            }
        }
        if posted {
            let _ = status_queue.kick(&mut session.transport);
        }
    }

    async fn input_task(
        session: &mut Session,
        event_queue: &mut DeviceQueue,
        pool: &mut Pool<DmaRegion, ()>,
        status_queue: &mut DeviceQueue,
        status_pool: &mut Pool<DmaRegion, ()>,
        mut cmd_rx: mpsc::Receiver<DeviceCommand>,
    ) -> Result<(), String> {
        let mut active_stream: Option<ActiveStream> = None;
        let mut frame_buf: Vec<abi::InputEvent> = Vec::with_capacity(16);
        let mut early_events: VecDeque<abi::InputEvent> = VecDeque::new();

        loop {
            if !session.transport.running() {
                return Err("input device requires reset".into());
            }

            let mut drained = 0;
            let mut completed = None;
            while drained < DRAIN_BUDGET
                && event_queue
                    .ring
                    .complete(&mut |head, written| {
                        if !pool.validate(head, written, input::valid_event_completion) {
                            return false;
                        }
                        completed = Some(head);
                        true
                    })
                    .map_err(|e| format!("invalid input completion: {e:?}"))?
            {
                let head = completed.take().unwrap();
                if session.take_dma_faults_if_ready().await? {
                    return Err("input DMA fault".into());
                }
                let mut raw = [0_u8; input::EVENT_SIZE];
                let mut read_ok = true;
                pool.finish(head, |buffer, ()| {
                    if buffer.read_volatile_into(0, &mut raw).is_err() {
                        read_ok = false;
                    }
                });
                if !read_ok {
                    return Err("input volatile read failed".into());
                }
                if let Some(ev) = input::decode_event(&raw) {
                    let naos_ev = from_virtio_event(ev, monotonic_ns());
                    if active_stream.is_some() {
                        frame_buf.push(naos_ev);
                        if (naos_ev.event_type == abi::EV_SYN && naos_ev.code == abi::SYN_REPORT)
                            || frame_buf.len() >= abi::INPUT_BATCH_MAX_EVENTS
                        {
                            if let Some(stream) = active_stream.as_mut() {
                                if !stream.send_frame(&frame_buf) {
                                    active_stream = None;
                                }
                            }
                            frame_buf.clear();
                        }
                    } else {
                        if early_events.len() == MAX_PENDING_EARLY_EVENTS {
                            early_events.pop_front();
                        }
                        early_events.push_back(naos_ev);
                    }
                }
                drained += 1;
            }

            if !frame_buf.is_empty() {
                if let Some(stream) = active_stream.as_mut() {
                    if !stream.send_frame(&frame_buf) {
                        active_stream = None;
                    }
                }
                frame_buf.clear();
            }

            if refill_events(event_queue, pool)? {
                event_queue
                    .kick(&mut session.transport)
                    .map_err(|e| format!("notify input eventq: {e:?}"))?;
            }

            if drained == DRAIN_BUDGET {
                tokio::task::yield_now().await;
                continue;
            }

            tokio::select! {
                biased;
                event = session.wait() => session.acknowledge(event).await?,
                cmd = cmd_rx.recv() => {
                    let Some(cmd) = cmd else { return Ok(()); };
                    if let Some(stream) = active_stream.as_ref() {
                        if !stream.is_alive().await {
                            active_stream = None;
                        }
                    }
                    match cmd {
                        DeviceCommand::OpenChannel { max_frames, reply } => {
                            if active_stream.is_some() {
                                let _ = reply.send(Err(EBUSY));
                                continue;
                            }
                            let options = sys::ChannelOptions {
                                struct_size: core::mem::size_of::<sys::ChannelOptions>() as u32,
                                flags: 0,
                                max_messages: u64::from(max_frames) + 1,
                                max_bytes: (u64::from(max_frames) + 1) * 512,
                                max_resources: 0,
                                reserved0: 0,
                            };
                            let Ok((producer, receiver)) = Channel::create(Some(&options)) else {
                                let _ = reply.send(Err(EIO));
                                continue;
                            };
                            let Ok(resource) = EndpointResource::from_raw_channel(receiver.into_owned()) else {
                                let _ = reply.send(Err(EIO));
                                continue;
                            };
                            let mut stream = ActiveStream::Channel {
                                producer,
                                overrun_pending: false,
                            };
                            if !early_events.is_empty() {
                                let batch: Vec<abi::InputEvent> = early_events.drain(..).collect();
                                for chunk in batch.chunks(abi::INPUT_BATCH_MAX_EVENTS) {
                                    let _ = stream.send_frame(chunk);
                                }
                            }
                            active_stream = Some(stream);
                            let _ = reply.send(Ok((max_frames, resource)));
                        }
                        DeviceCommand::OpenRing { capacity, reply } => {
                            if active_stream.is_some() {
                                let _ = reply.send(Err(EBUSY));
                                continue;
                            }
                            let Some(ring_bytes) = abi::ring_byte_size(capacity) else {
                                let _ = reply.send(Err(EINVAL));
                                continue;
                            };
                            let Some(mut ring) = SharedRingMem::create(ring_bytes) else {
                                let _ = reply.send(Err(ENOMEM));
                                continue;
                            };
                            if !unsafe { abi::ring_init(ring.as_mut_ptr(), capacity) } {
                                let _ = reply.send(Err(EINVAL));
                                continue;
                            }
                            let Some(peer_mem) = ring.duplicate_handle() else {
                                let _ = reply.send(Err(EIO));
                                continue;
                            };
                            let Ok(mem_res) = EndpointResource::from_owned_capability(
                                peer_mem,
                                &mem_idl::protocol_descriptor(),
                                sys::RIGHT_TRANSFER | sys::RIGHT_WAIT | sys::RIGHT_INSPECT,
                                sys::MEMORY_RIGHT_READ | sys::MEMORY_RIGHT_WRITE | sys::MEMORY_RIGHT_MAP,
                            ) else {
                                let _ = reply.send(Err(EIO));
                                continue;
                            };
                            let options = sys::ChannelOptions {
                                struct_size: core::mem::size_of::<sys::ChannelOptions>() as u32,
                                flags: 0,
                                max_messages: 16,
                                max_bytes: 16 * 128,
                                max_resources: 0,
                                reserved0: 0,
                            };
                            let Ok((control, receiver)) = Channel::create(Some(&options)) else {
                                let _ = reply.send(Err(EIO));
                                continue;
                            };
                            let Ok(ctrl_res) = EndpointResource::from_raw_channel(receiver.into_owned()) else {
                                let _ = reply.send(Err(EIO));
                                continue;
                            };
                            let mut stream = ActiveStream::Ring {
                                control,
                                ring,
                                overrun_pending: false,
                            };
                            if !early_events.is_empty() {
                                let batch: Vec<abi::InputEvent> = early_events.drain(..).collect();
                                let _ = stream.send_frame(&batch);
                            }
                            active_stream = Some(stream);
                            let _ = reply.send(Ok((capacity, ctrl_res, mem_res)));
                        }
                        DeviceCommand::SetLeds { led_mask, reply } => {
                            write_led_status(session, status_queue, status_pool, led_mask);
                            let _ = reply.send(Ok(()));
                        }
                    }
                }
            }
        }
    }

    pub async fn serve(context: Context, session: &mut Session) -> Result<(), String> {
        let info = query_device_info(session)?;
        let name = String::from_utf8_lossy(&info.name[..info.name_len as usize]).into_owned();

        let mut event_queue = DeviceQueue::create(
            &mut session.transport,
            &session.dma_domain,
            input::QUEUE_EVENT_IDX,
            EVENT_DEPTH,
            0x1000_0000,
            0x1000_2000,
        )
        .await?;
        let mut status_queue = DeviceQueue::create(
            &mut session.transport,
            &session.dma_domain,
            input::QUEUE_STATUS_IDX,
            STATUS_DEPTH,
            0x1000_4000,
            0x1000_6000,
        )
        .await?;

        let mut buffers = Vec::with_capacity(EVENT_DEPTH.into());
        for slot in 0..EVENT_DEPTH {
            let iova = 0x1001_0000 + u64::from(slot) * PAGE as u64;
            buffers.push(
                DmaRegion::create(&session.dma_domain, iova, PAGE, DmaDirection::DeviceWrites)
                    .await
                    .map_err(|e| format!("map input event buffer {slot}: {e:?}"))?,
            );
        }
        let mut pool = Pool::new(EVENT_DEPTH.into(), buffers);

        let mut status_buffers = Vec::with_capacity(STATUS_DEPTH.into());
        for slot in 0..STATUS_DEPTH {
            let iova = 0x1005_0000 + u64::from(slot) * PAGE as u64;
            status_buffers.push(
                DmaRegion::create(&session.dma_domain, iova, PAGE, DmaDirection::DeviceReads)
                    .await
                    .map_err(|e| format!("map input status buffer {slot}: {e:?}"))?,
            );
        }
        let mut status_pool = Pool::new(STATUS_DEPTH.into(), status_buffers);

        refill_events(&mut event_queue, &mut pool)?;
        session.enable().await?;
        event_queue
            .kick(&mut session.transport)
            .map_err(|e| format!("initial notify input eventq: {e:?}"))?;

        let result = async {
            let mut server = Server::publish(
                &context.service_directory(),
                INPUT_URI,
                &input_idl::protocol_descriptor(),
                input_idl::validate_request_transport_resources,
            )
            .await
            .map_err(|e| format!("publish input: {e:?}"))?;
            let (sender, cmd_rx) = mpsc::channel(8);
            log::info!(
                "Virtio input online name='{name}' ev_bits={:#x} event_depth={EVENT_DEPTH}",
                info.ev_bits
            );
            let serve_loop = async {
                loop {
                    let request = match server.next().await {
                        Ok(request) => request,
                        Err(ServerError::PeerClosed | ServerError::Protocol) => continue,
                        Err(error) => return Err(format!("input server stopped: {error:?}")),
                    };
                    let mut handler = InputClient {
                        info,
                        sender: sender.clone(),
                    };
                    tokio::spawn(async move {
                        let result = input_idl::dispatch_servicekit(
                            &request.rpc_request(),
                            &mut &request,
                            &mut handler,
                        )
                        .await;
                        if let Err(error) = request.respond_dispatch(result).await {
                            log::debug!("input client closed: {error:?}");
                        }
                    });
                }
            };
            tokio::select! {
                result = input_task(
                    session,
                    &mut event_queue,
                    &mut pool,
                    &mut status_queue,
                    &mut status_pool,
                    cmd_rx,
                ) => result,
                result = serve_loop => result,
            }
        }
        .await;
        session.stop().await;
        result
    }
}

#[cfg(target_os = "naos")]
pub use naos_driver::serve;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_raw_evdev_events_without_translation() {
        let key = from_virtio_event(
            VirtioInputEvent {
                event_type: EV_KEY,
                code: abi::KEY_A,
                value: 1,
            },
            12345,
        );
        assert_eq!(key.timestamp_ns, 12345);
        assert_eq!(key.event_type, abi::EV_KEY);
        assert_eq!(key.code, abi::KEY_A);
        assert_eq!(key.value, 1);

        let wheel = from_virtio_event(
            VirtioInputEvent {
                event_type: EV_REL,
                code: abi::REL_WHEEL,
                value: (-1i32) as u32,
            },
            23456,
        );
        assert_eq!(wheel.event_type, abi::EV_REL);
        assert_eq!(wheel.code, abi::REL_WHEEL);
        assert_eq!(wheel.value, -1);
    }
}
