//! Asynchronous modern VirtIO network driver (Layer-2 Ethernet frames).
//! The single device task owns both RX (queue 0) and TX (queue 1) DMA pools.
use crate::virtio_dma::{DmaDirection, DmaRegion};
use crate::virtio_pool::Pool;
use crate::virtio_session::{DeviceQueue, Session};
use naos_idl::network_device as net_idl;
use naos_idl::transport::{RpcMethodReply, RpcOutcome};
use servicekit::{
    Context,
    server::{EndpointResource, Request, Server, ServerError},
};
use std::collections::VecDeque;
use tokio::{
    sync::{mpsc, oneshot},
    time::{Duration, Instant},
};
use virtio_drivers::device::net;

pub const NET_URI: &str = "naos://service/pci/net";
const PAGE: usize = servicekit::memory::MEMORY_PAGE_SIZE;
const RX_DEPTH: u16 = 16;
const TX_DEPTH: u16 = 16;
const RX_BUFFER_LEN: usize = 2048;
const MAX_RX_QUEUED: usize = 32;
const DRAIN_BUDGET: usize = 16;
const FLAG_NONBLOCK: u64 = 1;
const EAGAIN: i64 = -11;
const EACCES: i64 = -13;
const EINVAL: i64 = -22;
const EIO: i64 = -5;

#[derive(Clone, Copy)]
struct NetInfo {
    mac: [u8; 6],
    mtu: u32,
    link_up: u32,
}

enum CtrlCommand {
    GetInfo(oneshot::Sender<NetInfo>),
    GetMetrics(oneshot::Sender<net_idl::NetworkDeviceMetrics>),
    Receive {
        flags: u64,
        reply: oneshot::Sender<Result<Vec<u8>, i64>>,
    },
}

struct TxCommand {
    frame: Vec<u8>,
    reply: oneshot::Sender<Result<u64, i64>>,
}

struct NetworkClient {
    ctrl_sender: mpsc::Sender<CtrlCommand>,
    tx_sender: mpsc::Sender<TxCommand>,
}

fn failure(protocol_error: i64) -> RpcOutcome {
    RpcOutcome {
        execution: 0,
        reason: 0,
        protocol_error,
    }
}

impl net_idl::NetworkDeviceServiceKitHandler<&Request> for NetworkClient {
    type Resource = EndpointResource;

    async fn get_info<'s>(
        &'s mut self,
        _request: &mut &Request,
        _value: net_idl::get_info_request,
    ) -> Result<RpcMethodReply<net_idl::get_info_response, Self::Resource>, RpcOutcome> {
        let (reply, result) = oneshot::channel();
        self.ctrl_sender
            .send(CtrlCommand::GetInfo(reply))
            .await
            .map_err(|_| failure(EIO))?;
        let info = result.await.map_err(|_| failure(EIO))?;
        Ok(RpcMethodReply::new(net_idl::get_info_response {
            mac: info.mac,
            mtu: info.mtu,
            link_up: info.link_up,
        }))
    }

    async fn transmit<'s>(
        &'s mut self,
        request: &mut &Request,
        value: net_idl::transmit_request,
    ) -> Result<RpcMethodReply<net_idl::transmit_response, Self::Resource>, RpcOutcome> {
        let size = usize::try_from(value.size).map_err(|_| failure(EINVAL))?;
        if size < net::MIN_FRAME_LEN || size > net::MAX_FRAME_LEN {
            return Err(failure(EINVAL));
        }
        if !request.validate_memory(value.buffer, true) {
            return Err(failure(EACCES));
        }
        let mut frame = vec![0_u8; size];
        request
            .with_read_memory(value.buffer, 0, size, |src| {
                frame.copy_from_slice(src);
                Ok(())
            })
            .map_err(|_| failure(EACCES))?
            .map_err(failure)?;
        let (reply, result) = oneshot::channel();
        self.tx_sender
            .send(TxCommand { frame, reply })
            .await
            .map_err(|_| failure(EIO))?;
        let count = result.await.map_err(|_| failure(EIO))?.map_err(failure)?;
        Ok(RpcMethodReply::new(net_idl::transmit_response { count }))
    }

    async fn receive<'s>(
        &'s mut self,
        request: &mut &Request,
        value: net_idl::receive_request,
    ) -> Result<RpcMethodReply<net_idl::receive_response, Self::Resource>, RpcOutcome> {
        let size = usize::try_from(value.size).map_err(|_| failure(EINVAL))?;
        if size < net::MIN_FRAME_LEN || size > PAGE {
            return Err(failure(EINVAL));
        }
        if value.flags & !FLAG_NONBLOCK != 0 {
            return Err(failure(EINVAL));
        }
        if !request.validate_memory(value.buffer, false) {
            return Err(failure(EACCES));
        }
        let (reply, result) = oneshot::channel();
        self.ctrl_sender
            .send(CtrlCommand::Receive {
                flags: value.flags,
                reply,
            })
            .await
            .map_err(|_| failure(EIO))?;
        let frame = result.await.map_err(|_| failure(EIO))?.map_err(failure)?;
        if frame.len() > size {
            return Err(failure(EINVAL));
        }
        request
            .with_write_memory(value.buffer, 0, frame.len(), |dst| {
                dst.copy_from_slice(&frame);
                Ok(())
            })
            .map_err(|_| failure(EACCES))?
            .map_err(failure)?;
        Ok(RpcMethodReply::new(net_idl::receive_response {
            count: frame.len() as u64,
        }))
    }

    async fn get_metrics<'s>(
        &'s mut self,
        _request: &mut &Request,
        _value: net_idl::get_metrics_request,
    ) -> Result<RpcMethodReply<net_idl::get_metrics_response, Self::Resource>, RpcOutcome> {
        let (reply, result) = oneshot::channel();
        self.ctrl_sender
            .send(CtrlCommand::GetMetrics(reply))
            .await
            .map_err(|_| failure(EIO))?;
        let value = result.await.map_err(|_| failure(EIO))?;
        Ok(RpcMethodReply::new(net_idl::get_metrics_response { value }))
    }
}

fn read_net_info(session: &Session) -> Result<NetInfo, String> {
    for _ in 0..8 {
        let before = session
            .transport
            .config_generation()
            .map_err(|e| format!("read net config_generation: {e:?}"))?;
        let mut mac = [0_u8; 6];
        if session.features & net::FEATURE_MAC != 0 {
            for (i, byte) in mac.iter_mut().enumerate() {
                *byte = session
                    .transport
                    .read_device_config_u8(i as u32)
                    .map_err(|e| format!("read net MAC[{i}]: {e:?}"))?;
            }
        }
        let link_up = if session.features & net::FEATURE_STATUS != 0 {
            let status = session
                .transport
                .read_device_config_u16(6)
                .map_err(|e| format!("read net status: {e:?}"))?;
            u32::from(status & net::STATUS_LINK_UP != 0)
        } else {
            1
        };
        let after = session
            .transport
            .config_generation()
            .map_err(|e| format!("re-read net config_generation: {e:?}"))?;
        if before == after {
            return Ok(NetInfo {
                mac,
                mtu: 1500,
                link_up,
            });
        }
    }
    Err("net config_generation unstable".into())
}

fn refill_rx(
    rx_queue: &mut DeviceQueue,
    rx_pool: &mut Pool<DmaRegion, ()>,
    rx_ready_len: usize,
) -> Result<bool, String> {
    let mut posted = false;
    while rx_ready_len < MAX_RX_QUEUED && rx_pool.available() && rx_queue.ring.available() != 0 {
        rx_pool
            .submit(
                RX_BUFFER_LEN as u32,
                (),
                Instant::now() + Duration::from_secs(3600),
                |buffer| {
                    if buffer.direction() != DmaDirection::DeviceWrites
                        || RX_BUFFER_LEN > buffer.size()
                    {
                        return Err(virtio_drivers::Error::InvalidParam);
                    }
                    // SAFETY: the exclusive RX lease stays in rx_pool until
                    // completion or device quiescence.
                    unsafe {
                        net::submit_rx_mapped(
                            rx_queue.ring.as_mut(),
                            buffer.iova(),
                            RX_BUFFER_LEN as u32,
                        )
                    }
                },
            )
            .map_err(|e| format!("submit net RX: {e:?}"))?;
        posted = true;
    }
    Ok(posted)
}

async fn net_task(
    session: &mut Session,
    rx_queue: &mut DeviceQueue,
    tx_queue: &mut DeviceQueue,
    rx_pool: &mut Pool<DmaRegion, ()>,
    tx_pool: &mut Pool<DmaRegion, (u64, oneshot::Sender<Result<u64, i64>>)>,
    mut ctrl_rx: mpsc::Receiver<CtrlCommand>,
    mut tx_rx: mpsc::Receiver<TxCommand>,
) -> Result<(), String> {
    let mut rx_ready: VecDeque<Vec<u8>> = VecDeque::new();
    let mut rx_waiters: VecDeque<oneshot::Sender<Result<Vec<u8>, i64>>> = VecDeque::new();
    let mut metrics = net_idl::NetworkDeviceMetrics::default();

    loop {
        if !session.transport.running() {
            return Err("net device requires reset".into());
        }

        // Drain bounded TX completions first so TX cannot be starved by RX.
        let mut tx_drained = 0;
        let mut completed = None;
        while tx_drained < DRAIN_BUDGET
            && tx_queue
                .ring
                .complete(&mut |head, written| {
                    if !tx_pool.validate(head, written, net::valid_tx_completion) {
                        return false;
                    }
                    completed = Some(head);
                    true
                })
                .map_err(|e| format!("invalid net TX completion: {e:?}"))?
        {
            let head = completed.take().unwrap();
            if session.take_dma_faults_if_ready().await? {
                return Err("net TX DMA fault".into());
            }
            tx_pool.finish(head, |_, (sent, reply)| {
                metrics.tx_packets = metrics.tx_packets.saturating_add(1);
                metrics.tx_bytes = metrics.tx_bytes.saturating_add(sent);
                if !reply.is_closed() {
                    let _ = reply.send(Ok(sent));
                }
            });
            tx_drained += 1;
        }

        // Drain bounded RX completions.
        let mut rx_drained = 0;
        let mut rx_completed = None;
        while rx_drained < DRAIN_BUDGET
            && rx_queue
                .ring
                .complete(&mut |head, written| {
                    if !rx_pool.validate(head, written, net::valid_rx_completion) {
                        return false;
                    }
                    rx_completed = Some((head, written));
                    true
                })
                .map_err(|e| format!("invalid net RX completion: {e:?}"))?
        {
            let (head, written) = rx_completed.take().unwrap();
            if session.take_dma_faults_if_ready().await? {
                return Err("net RX DMA fault".into());
            }
            let payload_len = written as usize - net::NET_HDR_SIZE;
            let mut frame = vec![0_u8; payload_len];
            let mut read_ok = true;
            rx_pool.finish(head, |buffer, ()| {
                if buffer
                    .read_volatile_into(net::NET_HDR_SIZE, &mut frame)
                    .is_err()
                {
                    read_ok = false;
                }
            });
            if !read_ok {
                metrics.rx_errors = metrics.rx_errors.saturating_add(1);
                return Err("net RX volatile read failed".into());
            }
            metrics.rx_packets = metrics.rx_packets.saturating_add(1);
            metrics.rx_bytes = metrics.rx_bytes.saturating_add(payload_len as u64);
            let mut pending_frame = Some(frame);
            while let Some(waiter) = rx_waiters.pop_front() {
                if !waiter.is_closed() {
                    if let Some(frame) = pending_frame.take() {
                        let _ = waiter.send(Ok(frame));
                    }
                    break;
                }
            }
            if let Some(frame) = pending_frame {
                rx_ready.push_back(frame);
            }
            rx_drained += 1;
        }

        if refill_rx(rx_queue, rx_pool, rx_ready.len())? {
            rx_queue
                .kick(&mut session.transport)
                .map_err(|e| format!("notify net RX: {e:?}"))?;
        }

        if rx_drained == DRAIN_BUDGET || tx_drained == DRAIN_BUDGET {
            tokio::task::yield_now().await;
            continue;
        }

        let tx_deadline = tx_pool.deadline();
        let tx_available = tx_pool.available() && tx_queue.ring.available() != 0;

        tokio::select! {
            biased;
            _ = tokio::time::sleep_until(tx_deadline.unwrap_or_else(Instant::now)), if tx_deadline.is_some() => {
                return Err("net TX timeout".into());
            }
            event = session.wait() => session.acknowledge(event).await?,
            ctrl = ctrl_rx.recv() => {
                let Some(cmd) = ctrl else { return Ok(()); };
                match cmd {
                    CtrlCommand::GetInfo(reply) => {
                        if let Ok(info) = read_net_info(session) {
                            let _ = reply.send(info);
                        }
                    }
                    CtrlCommand::GetMetrics(reply) => {
                        let mut snapshot = metrics;
                        snapshot.queue_depth = rx_ready.len() as u64;
                        let _ = reply.send(snapshot);
                    }
                    CtrlCommand::Receive { flags, reply } => {
                        if reply.is_closed() {
                            continue;
                        }
                        if let Some(frame) = rx_ready.pop_front() {
                            let _ = reply.send(Ok(frame));
                            if refill_rx(rx_queue, rx_pool, rx_ready.len())? {
                                rx_queue
                                    .kick(&mut session.transport)
                                    .map_err(|e| format!("notify net RX: {e:?}"))?;
                            }
                        } else if flags & FLAG_NONBLOCK != 0 {
                            let _ = reply.send(Err(EAGAIN));
                        } else {
                            rx_waiters.push_back(reply);
                        }
                    }
                }
            }
            tx = tx_rx.recv(), if tx_available => {
                let Some(TxCommand { frame, reply }) = tx else { return Ok(()); };
                if reply.is_closed() {
                    continue;
                }
                let frame_len = frame.len();
                let total_len = net::NET_HDR_SIZE + frame_len;
                tx_pool
                    .submit(
                        total_len as u32,
                        (frame_len as u64, reply),
                        Instant::now() + Duration::from_secs(10),
                        |buffer| {
                            if buffer.direction() != DmaDirection::DeviceReads
                                || total_len > buffer.size()
                            {
                                return Err(virtio_drivers::Error::InvalidParam);
                            }
                            let dst = buffer.as_mut_slice();
                            let hdr = net::fill_modern_header(dst)?;
                            dst[hdr..hdr + frame_len].copy_from_slice(&frame);
                            // SAFETY: the exclusive TX lease stays in tx_pool
                            // until completion or device quiescence.
                            unsafe {
                                net::submit_tx_mapped(
                                    tx_queue.ring.as_mut(),
                                    buffer.iova(),
                                    total_len as u32,
                                )
                            }
                        },
                    )
                    .map_err(|e| format!("submit net TX: {e:?}"))?;
                tx_queue
                    .kick(&mut session.transport)
                    .map_err(|e| format!("notify net TX: {e:?}"))?;
            }
        }
    }
}

pub async fn serve(context: Context, session: &mut Session) -> Result<(), String> {
    let info = read_net_info(session)?;
    let mut rx_queue = DeviceQueue::create(
        &mut session.transport,
        &session.dma_domain,
        0,
        RX_DEPTH,
        0x1000_0000,
        0x1000_2000,
    )
    .await?;
    let mut tx_queue = DeviceQueue::create(
        &mut session.transport,
        &session.dma_domain,
        1,
        TX_DEPTH,
        0x1000_4000,
        0x1000_6000,
    )
    .await?;

    let mut rx_buffers = Vec::with_capacity(RX_DEPTH.into());
    for slot in 0..RX_DEPTH {
        let iova = 0x1001_0000 + u64::from(slot) * PAGE as u64;
        rx_buffers.push(
            DmaRegion::create(&session.dma_domain, iova, PAGE, DmaDirection::DeviceWrites)
                .await
                .map_err(|e| format!("map net RX buffer {slot}: {e:?}"))?,
        );
    }
    let mut tx_buffers = Vec::with_capacity(TX_DEPTH.into());
    for slot in 0..TX_DEPTH {
        let iova = 0x1003_0000 + u64::from(slot) * PAGE as u64;
        tx_buffers.push(
            DmaRegion::create(&session.dma_domain, iova, PAGE, DmaDirection::DeviceReads)
                .await
                .map_err(|e| format!("map net TX buffer {slot}: {e:?}"))?,
        );
    }

    let mut rx_pool = Pool::new(RX_DEPTH.into(), rx_buffers);
    let mut tx_pool = Pool::new(TX_DEPTH.into(), tx_buffers);

    // Pre-fill RX queue before DRIVER_OK, then kick after DRIVER_OK.
    refill_rx(&mut rx_queue, &mut rx_pool, 0)?;
    session.enable().await?;
    rx_queue
        .kick(&mut session.transport)
        .map_err(|e| format!("initial notify net RX: {e:?}"))?;

    let result = async {
        let mut server = Server::publish(
            &context.service_directory(),
            NET_URI,
            &net_idl::protocol_descriptor(),
            net_idl::validate_request_transport_resources,
        )
        .await
        .map_err(|e| format!("publish net: {e:?}"))?;
        let (ctrl_sender, ctrl_rx) = mpsc::channel(32);
        let (tx_sender, tx_rx) = mpsc::channel(TX_DEPTH.into());
        log::info!(
            "Virtio net online mac={:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x} mtu={} link_up={} rx_depth={} tx_depth={}",
            info.mac[0],
            info.mac[1],
            info.mac[2],
            info.mac[3],
            info.mac[4],
            info.mac[5],
            info.mtu,
            info.link_up,
            RX_DEPTH,
            TX_DEPTH
        );
        let serve_loop = async {
            loop {
                let request = match server.next().await {
                    Ok(request) => request,
                    Err(ServerError::PeerClosed | ServerError::Protocol) => continue,
                    Err(error) => return Err(format!("net server stopped: {error:?}")),
                };
                let mut handler = NetworkClient {
                    ctrl_sender: ctrl_sender.clone(),
                    tx_sender: tx_sender.clone(),
                };
                tokio::spawn(async move {
                    let result = net_idl::dispatch_servicekit(
                        &request.rpc_request(),
                        &mut &request,
                        &mut handler,
                    )
                    .await;
                    if let Err(error) = request.respond_dispatch(result).await {
                        log::debug!("network client closed: {error:?}");
                    }
                });
            }
        };
        tokio::select! {
            result = net_task(session, &mut rx_queue, &mut tx_queue, &mut rx_pool, &mut tx_pool, ctrl_rx, tx_rx) => result,
            result = serve_loop => result,
        }
    }
    .await;
    session.stop().await;
    result
}
