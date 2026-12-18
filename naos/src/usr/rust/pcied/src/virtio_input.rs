//! Asynchronous modern VirtIO keyboard input driver (`InputEventSource`).
//! Translates Linux evdev `EV_KEY` events into NaOS `KeyEvent` messages.
use naos_idl::input_event_source::KeyEvent;
use virtio_drivers::device::input::{EV_KEY, InputEvent};

pub const INPUT_URI: &str = "naos://service/pci/input";

pub const MOD_CTRL: u64 = 1;
pub const MOD_ALT: u64 = 2;
pub const MOD_SHIFT: u64 = 4;

pub const KIND_PRESS: u64 = 0;
pub const KIND_RELEASE: u64 = 1;
pub const KIND_OVERRUN: u64 = 2;
pub const KIND_REPEAT: u64 = 5;

const EVDEV_KEY_LEFTCTRL: u16 = 29;
const EVDEV_KEY_LEFTSHIFT: u16 = 42;
const EVDEV_KEY_RIGHTSHIFT: u16 = 54;
const EVDEV_KEY_LEFTALT: u16 = 56;
const EVDEV_KEY_RIGHTCTRL: u16 = 97;
const EVDEV_KEY_RIGHTALT: u16 = 100;

/// Translate a Linux evdev key code to NaOS's `console_key` code space.
pub fn evdev_to_naos_key(code: u16) -> Option<u64> {
    match code {
        0x01..=0x58 => Some(u64::from(code)),
        96 => Some(0x6c),  // KEY_KPENTER
        97 => Some(0x6d),  // KEY_RIGHTCTRL
        98 => Some(0x85),  // KEY_KPSLASH
        100 => Some(0x88), // KEY_RIGHTALT
        102 => Some(0x97), // KEY_HOME
        103 => Some(0x98), // KEY_UP
        104 => Some(0x99), // KEY_PAGEUP
        105 => Some(0x9a), // KEY_LEFT
        106 => Some(0x9d), // KEY_RIGHT
        107 => Some(0x9f), // KEY_END
        108 => Some(0xa0), // KEY_DOWN
        109 => Some(0xa1), // KEY_PAGEDOWN
        110 => Some(0xa2), // KEY_INSERT
        111 => Some(0xa3), // KEY_DELETE
        113 => Some(0x70), // KEY_MUTE
        114 => Some(0x7e), // KEY_VOLUMEDOWN
        115 => Some(0x80), // KEY_VOLUMEUP
        119 => Some(0xfe), // KEY_PAUSE
        _ => None,
    }
}

#[derive(Default)]
pub struct KeyTranslator {
    left_ctrl: bool,
    right_ctrl: bool,
    left_alt: bool,
    right_alt: bool,
    left_shift: bool,
    right_shift: bool,
}

impl KeyTranslator {
    fn modifiers(&self) -> u64 {
        let mut bits = 0;
        if self.left_ctrl || self.right_ctrl {
            bits |= MOD_CTRL;
        }
        if self.left_alt || self.right_alt {
            bits |= MOD_ALT;
        }
        if self.left_shift || self.right_shift {
            bits |= MOD_SHIFT;
        }
        bits
    }

    fn update_modifier(&mut self, code: u16, down: bool) {
        match code {
            EVDEV_KEY_LEFTCTRL => self.left_ctrl = down,
            EVDEV_KEY_RIGHTCTRL => self.right_ctrl = down,
            EVDEV_KEY_LEFTALT => self.left_alt = down,
            EVDEV_KEY_RIGHTALT => self.right_alt = down,
            EVDEV_KEY_LEFTSHIFT => self.left_shift = down,
            EVDEV_KEY_RIGHTSHIFT => self.right_shift = down,
            _ => {}
        }
    }

    /// Translate one raw VirtIO input event into a NaOS [`KeyEvent`].
    pub fn translate(&mut self, event: InputEvent) -> Option<KeyEvent> {
        if event.event_type != EV_KEY {
            return None;
        }
        let kind = match event.value {
            0 => KIND_RELEASE,
            1 => KIND_PRESS,
            2 => KIND_REPEAT,
            _ => return None,
        };
        let key_code = evdev_to_naos_key(event.code)?;
        if kind == KIND_RELEASE {
            self.update_modifier(event.code, false);
        } else {
            self.update_modifier(event.code, true);
        }
        Some(KeyEvent {
            key_code,
            modifiers: self.modifiers(),
            kind,
        })
    }
}

#[cfg(target_os = "naos")]
mod naos_driver {
    use super::*;
    use crate::virtio_dma::{DmaDirection, DmaRegion};
    use crate::virtio_pool::Pool;
    use crate::virtio_session::{DeviceQueue, Session};
    use naos_idl::{
        Encoder, ResourceSlot, ResourceTransferBuilder, input_event_source as input_idl,
        transport::{RpcMethodReply, RpcOutcome},
    };
    use servicekit::{
        Channel, Context,
        server::{EndpointResource, Request, Server, ServerError},
        sys,
    };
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
    const EAGAIN: i64 = -11;
    const EINVAL: i64 = -22;
    const EIO: i64 = -5;

    struct SubscribeCommand {
        max_events: u64,
        reply: oneshot::Sender<Result<EndpointResource, i64>>,
    }

    struct InputClient {
        sender: mpsc::Sender<SubscribeCommand>,
    }

    struct Subscriber {
        producer: Channel,
        overrun_pending: bool,
    }

    fn failure(protocol_error: i64) -> RpcOutcome {
        RpcOutcome {
            execution: 0,
            reason: 0,
            protocol_error,
        }
    }

    impl input_idl::InputEventSourceServiceKitHandler<&Request> for InputClient {
        type Resource = EndpointResource;

        async fn subscribe<'s>(
            &'s mut self,
            _request: &mut &Request,
            value: input_idl::subscribe_request,
        ) -> Result<RpcMethodReply<input_idl::subscribe_response, Self::Resource>, RpcOutcome> {
            if value.max_events == 0 || value.max_events > 64 {
                return Err(failure(EINVAL));
            }
            let (reply, result) = oneshot::channel();
            self.sender
                .send(SubscribeCommand {
                    max_events: value.max_events,
                    reply,
                })
                .await
                .map_err(|_| failure(EIO))?;
            let resource = result.await.map_err(|_| failure(EIO))?.map_err(failure)?;
            let mut response = RpcMethodReply::new(input_idl::subscribe_response {
                receiver: ResourceSlot::new(0).ok_or_else(|| failure(EIO))?,
            });
            response.resources.push(resource);
            Ok(response)
        }
    }

    fn encode_key_event(event: &KeyEvent) -> [u8; 24] {
        let mut wire = [0_u8; 24];
        let mut encoder = Encoder::new(&mut wire);
        let _ = event.encode(&mut encoder);
        wire
    }

    fn deliver_to_subscriber(sub: &mut Subscriber, event: &KeyEvent) -> bool {
        if sub.overrun_pending {
            let overrun = encode_key_event(&KeyEvent {
                key_code: 0,
                modifiers: 0,
                kind: KIND_OVERRUN,
            });
            match sub.producer.send(&overrun, ResourceTransferBuilder::new()) {
                Ok(()) => sub.overrun_pending = false,
                Err(sys::STATUS_PEER_CLOSED) => return false,
                Err(_) => return true,
            }
        }
        let wire = encode_key_event(event);
        match sub.producer.send(&wire, ResourceTransferBuilder::new()) {
            Ok(()) => true,
            Err(sys::STATUS_PEER_CLOSED) => false,
            Err(_) => {
                sub.overrun_pending = true;
                true
            }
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
                    // SAFETY: the exclusive event lease stays in pool until
                    // completion or device quiescence.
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

    async fn input_task(
        session: &mut Session,
        event_queue: &mut DeviceQueue,
        pool: &mut Pool<DmaRegion, ()>,
        mut sub_rx: mpsc::Receiver<SubscribeCommand>,
    ) -> Result<(), String> {
        const MAX_SUBSCRIBERS: usize = 8;
        let mut translator = KeyTranslator::default();
        let mut subscribers: Vec<Subscriber> = Vec::new();
        let mut early_events: VecDeque<KeyEvent> = VecDeque::new();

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
                    if let Some(key_event) = translator.translate(ev) {
                        if !subscribers.is_empty() {
                            subscribers.retain_mut(|sub| deliver_to_subscriber(sub, &key_event));
                        } else {
                            if early_events.len() == MAX_PENDING_EARLY_EVENTS {
                                early_events.pop_front();
                            }
                            early_events.push_back(key_event);
                        }
                    }
                }
                drained += 1;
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
                cmd = sub_rx.recv() => {
                    let Some(SubscribeCommand { max_events, reply }) = cmd else { return Ok(()); };
                    if reply.is_closed() {
                        continue;
                    }
                    // Prune closed subscribers before enforcing capacity.
                    let mut keep = Vec::with_capacity(subscribers.len());
                    for sub in subscribers.drain(..) {
                        let mut alive = naos_idl::handle_info(sub.producer.get()).is_ok();
                        if alive {
                            if let Ok(ready) = servicekit::wait_ready_async(&[sub.producer.get()], Some(0)).await {
                                if ready.write_closed || ready.read_closed || ready.error {
                                    alive = false;
                                }
                            }
                        }
                        if alive {
                            keep.push(sub);
                        }
                    }
                    subscribers = keep;
                    if subscribers.len() >= MAX_SUBSCRIBERS {
                        let _ = reply.send(Err(EAGAIN));
                        continue;
                    }
                    let options = sys::ChannelOptions {
                        struct_size: core::mem::size_of::<sys::ChannelOptions>() as u32,
                        flags: 0,
                        max_messages: max_events + 1,
                        max_bytes: (max_events + 1) * 64,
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
                    let mut sub = Subscriber {
                        producer,
                        overrun_pending: false,
                    };
                    let mut alive = true;
                    while let Some(ev) = early_events.pop_front() {
                        if !deliver_to_subscriber(&mut sub, &ev) {
                            alive = false;
                            break;
                        }
                    }
                    if alive {
                        subscribers.push(sub);
                    }
                    let _ = reply.send(Ok(resource));
                }
            }
        }
    }

    pub async fn serve(context: Context, session: &mut Session) -> Result<(), String> {
        let name_bytes = query_config(session, InputConfigSelect::IdName, 0)?;
        let name = String::from_utf8_lossy(&name_bytes).into_owned();
        let key_bits = query_config(session, InputConfigSelect::EvBits, EV_KEY as u8)?;
        if key_bits.is_empty() || key_bits.iter().all(|&b| b == 0) {
            return Err(format!("Virtio input device '{name}' does not support EV_KEY"));
        }

        let mut event_queue = DeviceQueue::create(
            &mut session.transport,
            &session.dma_domain,
            input::QUEUE_EVENT_IDX,
            EVENT_DEPTH,
            0x1000_0000,
            0x1000_2000,
        )
        .await?;
        let _status_queue = DeviceQueue::create(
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

        // Pre-fill eventq before DRIVER_OK so the very first key event is never lost.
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
            let (sender, sub_rx) = mpsc::channel(8);
            log::info!("Virtio input online name='{name}' event_depth={EVENT_DEPTH}");
            let serve_loop = async {
                loop {
                    let request = match server.next().await {
                        Ok(request) => request,
                        Err(ServerError::PeerClosed | ServerError::Protocol) => continue,
                        Err(error) => return Err(format!("input server stopped: {error:?}")),
                    };
                    let mut handler = InputClient {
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
                result = input_task(session, &mut event_queue, &mut pool, sub_rx) => result,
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

    fn ev(code: u16, value: u32) -> InputEvent {
        InputEvent {
            event_type: EV_KEY,
            code,
            value,
        }
    }

    #[test]
    fn translates_press_repeat_release_and_modifiers() {
        let mut tr = KeyTranslator::default();
        // Press Left Shift (42)
        let s_down = tr.translate(ev(EVDEV_KEY_LEFTSHIFT, 1)).unwrap();
        assert_eq!(s_down.key_code, 42);
        assert_eq!(s_down.modifiers, MOD_SHIFT);
        assert_eq!(s_down.kind, KIND_PRESS);

        // Press 'a' (30) while Shift is held
        let a_down = tr.translate(ev(30, 1)).unwrap();
        assert_eq!(a_down.key_code, 30);
        assert_eq!(a_down.modifiers, MOD_SHIFT);
        assert_eq!(a_down.kind, KIND_PRESS);

        // Repeat 'a'
        let a_rep = tr.translate(ev(30, 2)).unwrap();
        assert_eq!(a_rep.key_code, 30);
        assert_eq!(a_rep.modifiers, MOD_SHIFT);
        assert_eq!(a_rep.kind, KIND_REPEAT);

        // Release 'a'
        let a_up = tr.translate(ev(30, 0)).unwrap();
        assert_eq!(a_up.key_code, 30);
        assert_eq!(a_up.modifiers, MOD_SHIFT);
        assert_eq!(a_up.kind, KIND_RELEASE);

        // Release Left Shift
        let s_up = tr.translate(ev(EVDEV_KEY_LEFTSHIFT, 0)).unwrap();
        assert_eq!(s_up.key_code, 42);
        assert_eq!(s_up.modifiers, 0);
        assert_eq!(s_up.kind, KIND_RELEASE);

        // Ctrl + Right Arrow (extended key)
        let c_down = tr.translate(ev(EVDEV_KEY_LEFTCTRL, 1)).unwrap();
        assert_eq!(c_down.modifiers, MOD_CTRL);
        let arrow = tr.translate(ev(106, 1)).unwrap();
        assert_eq!(arrow.key_code, 0x9d);
        assert_eq!(arrow.modifiers, MOD_CTRL);
        assert_eq!(arrow.kind, KIND_PRESS);

        // Non-EV_KEY events (e.g. EV_SYN) are ignored.
        assert!(tr
            .translate(InputEvent {
                event_type: 0,
                code: 0,
                value: 0,
            })
            .is_none());
    }
}
