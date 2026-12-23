//! Asynchronous modern VirtIO console driver with multiport, TOML startup
//! configuration (`/etc/virtio-console.toml`), `VirtioConsole` control IDL,
//! dynamic per-port `Stream` endpoints, and optional `kernel_log` forwarding.
use serde::Deserialize;
use std::collections::BTreeSet;

pub const CONSOLE_URI: &str = "naos://service/pci/console";
pub const KERNEL_LOG_STREAM_URI: &str = "naos://kernel/log/stream";
pub const CONSOLE_KLOG_PRIVATE_URI: &str = "naos://service/pci/console-klog";
pub const CONSOLE_VFS_PRIVATE_URI: &str = "naos://service/pci/console-vfs";
pub const CONFIG_PATH: &[u8] = b"/etc/virtio-console.toml";

pub const PORT_FLAG_OPEN: u32 = 1 << 0;
pub const PORT_FLAG_HOST_CONNECTED: u32 = 1 << 1;
pub const PORT_FLAG_CONSOLE_PORT: u32 = 1 << 2;
pub const PORT_FLAG_KERNEL_LOG: u32 = 1 << 3;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
pub struct ConsoleConfig {
    #[serde(default)]
    pub ports: Vec<PortConfig>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
pub struct PortConfig {
    pub id: u32,
    #[serde(default)]
    pub name: String,
    #[serde(default = "default_role")]
    pub role: String,
    #[serde(default)]
    pub auto_open: bool,
}

fn default_role() -> String {
    "tty".to_string()
}

impl Default for ConsoleConfig {
    fn default() -> Self {
        Self {
            ports: vec![PortConfig {
                id: 0,
                name: "console0".to_string(),
                role: "tty".to_string(),
                auto_open: false,
            }],
        }
    }
}

pub fn parse_config(text: &str) -> Result<ConsoleConfig, String> {
    let mut cfg: ConsoleConfig =
        toml::from_str(text).map_err(|e| format!("parse virtio-console.toml: {e}"))?;
    if cfg.ports.is_empty() {
        return Ok(ConsoleConfig::default());
    }
    let mut seen = BTreeSet::new();
    for port in &mut cfg.ports {
        if port.id >= 16 {
            return Err(format!("virtio-console port id {} exceeds limit 15", port.id));
        }
        if !seen.insert(port.id) {
            return Err(format!("duplicate virtio-console port id {}", port.id));
        }
        if !matches!(port.role.as_str(), "tty" | "kernel_log" | "raw") {
            return Err(format!(
                "unsupported virtio-console role '{}' on port {}",
                port.role, port.id
            ));
        }
        if port.name.is_empty() {
            port.name = format!("port{}", port.id);
        }
    }
    Ok(cfg)
}

#[cfg(target_os = "naos")]
mod naos_driver {
    use super::*;
    use crate::virtio_dma::{DmaDirection, DmaRegion};
    use crate::virtio_pool::Pool;
    use crate::virtio_session::{DeviceQueue, Session};
    use naos_idl::{
        ProtocolClientEndpoint, ResourceSlot, ResourceTransferBuilder, directory, file, stream,
        transport::{RpcMethodReply, RpcOutcome},
        virtio_console as vcon_idl,
    };
    use servicekit::{
        Context,
        memory::MemoryObject,
        server::{EndpointResource, Request, Server, ServerError},
        sys,
    };
    use std::collections::{HashMap, VecDeque};
    use tokio::{
        sync::{mpsc, oneshot},
        time::{Duration, Instant},
    };
    use virtio_drivers::device::console::{self, ConsoleControl};

    const PAGE: usize = servicekit::memory::MEMORY_PAGE_SIZE;
    const PORT_DEPTH: u16 = 4;
    const CTRL_DEPTH: u16 = 8;
    const MAX_RX_BUFFERED: usize = 8192;
    const DRAIN_BUDGET: usize = 8;
    const FLAG_NONBLOCK: u64 = 1;
    const EAGAIN: i64 = -11;
    const EACCES: i64 = -13;
    const ENODEV: i64 = -19;
    const EINVAL: i64 = -22;
    const EOPNOTSUPP: i64 = -95;
    const EIO: i64 = -5;

    #[derive(Clone)]
    struct PortSnapshot {
        port_id: u32,
        flags: u32,
        name: String,
    }

    #[derive(Clone, Copy)]
    struct DeviceInfo {
        max_ports: u32,
        multiport: u32,
        cols: u32,
        rows: u32,
    }

    #[derive(Clone, Copy)]
    struct WatchEvent {
        seq: u64,
        port_id: u32,
        flags: u32,
        cols: u32,
        rows: u32,
    }

    enum ConsoleCommand {
        GetInfo(oneshot::Sender<DeviceInfo>),
        ListPorts(oneshot::Sender<Vec<PortSnapshot>>),
        SetPortOpen {
            port_id: u32,
            open: bool,
            reply: oneshot::Sender<Result<(), i64>>,
        },
        SendControl {
            port_id: u32,
            event: u16,
            value: u16,
            reply: oneshot::Sender<Result<(), i64>>,
        },
        Read {
            port_id: u32,
            max_bytes: usize,
            flags: u64,
            reply: oneshot::Sender<Result<Vec<u8>, i64>>,
        },
        Write {
            port_id: u32,
            bytes: Vec<u8>,
            reply: oneshot::Sender<Result<u64, i64>>,
        },
        WatchEvents {
            last_seq: u64,
            reply: oneshot::Sender<Result<WatchEvent, i64>>,
        },
    }

    struct PortState {
        id: u32,
        name: String,
        kernel_log: bool,
        open: bool,
        host_connected: bool,
        console_port: bool,
        rx_queue: DeviceQueue,
        tx_queue: DeviceQueue,
        rx_pool: Pool<DmaRegion, ()>,
        tx_pool: Pool<DmaRegion, (u64, oneshot::Sender<Result<u64, i64>>)>,
        rx_buf: VecDeque<u8>,
        rx_waiters: VecDeque<(usize, oneshot::Sender<Result<Vec<u8>, i64>>)>,
        tx_backlog: VecDeque<(Vec<u8>, oneshot::Sender<Result<u64, i64>>)>,
    }

    impl PortState {
        fn flags(&self) -> u32 {
            let mut f = 0;
            if self.open {
                f |= PORT_FLAG_OPEN;
            }
            if self.host_connected {
                f |= PORT_FLAG_HOST_CONNECTED;
            }
            if self.console_port {
                f |= PORT_FLAG_CONSOLE_PORT;
            }
            if self.kernel_log {
                f |= PORT_FLAG_KERNEL_LOG;
            }
            f
        }

        fn refill_rx(&mut self) -> Result<bool, String> {
            let mut posted = false;
            while self.rx_buf.len() < MAX_RX_BUFFERED
                && self.rx_pool.available()
                && self.rx_queue.ring.available() != 0
            {
                let rx_ring = &mut self.rx_queue.ring;
                self.rx_pool
                    .submit(
                        PAGE as u32,
                        (),
                        Instant::now() + Duration::from_secs(3600),
                        |buffer| {
                            if buffer.direction() != DmaDirection::DeviceWrites
                                || PAGE > buffer.size()
                            {
                                return Err(virtio_drivers::Error::InvalidParam);
                            }
                            // SAFETY: exclusive RX lease stays in rx_pool until completion.
                            unsafe {
                                console::submit_rx_mapped(
                                    rx_ring.as_mut(),
                                    buffer.iova(),
                                    PAGE as u32,
                                )
                            }
                        },
                    )
                    .map_err(|e| format!("submit console port {} RX: {e:?}", self.id))?;
                posted = true;
            }
            Ok(posted)
        }

        fn flush_tx_backlog(&mut self, transport: &mut crate::virtio_transport::VirtioPciTransport) -> Result<(), String> {
            let mut kicked = false;
            while self.tx_pool.available() && self.tx_queue.ring.available() != 0 {
                let Some((bytes, reply)) = self.tx_backlog.pop_front() else {
                    break;
                };
                if reply.is_closed() {
                    continue;
                }
                let len = bytes.len();
                let tx_ring = &mut self.tx_queue.ring;
                self.tx_pool
                    .submit(
                        len as u32,
                        (len as u64, reply),
                        Instant::now() + Duration::from_secs(10),
                        |buffer| {
                            if buffer.direction() != DmaDirection::DeviceReads || len > buffer.size()
                            {
                                return Err(virtio_drivers::Error::InvalidParam);
                            }
                            buffer.as_mut_slice()[..len].copy_from_slice(&bytes);
                            // SAFETY: exclusive TX lease stays in tx_pool until completion.
                            unsafe {
                                console::submit_tx_mapped(
                                    tx_ring.as_mut(),
                                    buffer.iova(),
                                    len as u32,
                                )
                            }
                        },
                    )
                    .map_err(|e| format!("submit console port {} TX: {e:?}", self.id))?;
                kicked = true;
            }
            if kicked {
                self.tx_queue
                    .kick(transport)
                    .map_err(|e| format!("notify console port {} TX: {e:?}", self.id))?;
            }
            Ok(())
        }
    }

    struct ControlState {
        rx_queue: DeviceQueue,
        tx_queue: DeviceQueue,
        rx_pool: Pool<DmaRegion, ()>,
        tx_pool: Pool<DmaRegion, Option<oneshot::Sender<Result<(), i64>>>>,
        tx_backlog: VecDeque<(ConsoleControl, Option<oneshot::Sender<Result<(), i64>>>)>,
    }

    impl ControlState {
        fn refill_rx(&mut self) -> Result<bool, String> {
            let mut posted = false;
            while self.rx_pool.available() && self.rx_queue.ring.available() != 0 {
                let rx_ring = &mut self.rx_queue.ring;
                self.rx_pool
                    .submit(
                        PAGE as u32,
                        (),
                        Instant::now() + Duration::from_secs(3600),
                        |buffer| {
                            if buffer.direction() != DmaDirection::DeviceWrites
                                || PAGE > buffer.size()
                            {
                                return Err(virtio_drivers::Error::InvalidParam);
                            }
                            // SAFETY: exclusive control RX lease stays in rx_pool until completion.
                            unsafe {
                                console::submit_rx_mapped(
                                    rx_ring.as_mut(),
                                    buffer.iova(),
                                    PAGE as u32,
                                )
                            }
                        },
                    )
                    .map_err(|e| format!("submit console ctrl RX: {e:?}"))?;
                posted = true;
            }
            Ok(posted)
        }

        fn enqueue_tx(
            &mut self,
            msg: ConsoleControl,
            reply: Option<oneshot::Sender<Result<(), i64>>>,
            transport: &mut crate::virtio_transport::VirtioPciTransport,
        ) -> Result<(), String> {
            self.tx_backlog.push_back((msg, reply));
            self.flush_tx(transport)
        }

        fn flush_tx(
            &mut self,
            transport: &mut crate::virtio_transport::VirtioPciTransport,
        ) -> Result<(), String> {
            let mut kicked = false;
            while self.tx_pool.available() && self.tx_queue.ring.available() != 0 {
                let Some((msg, reply)) = self.tx_backlog.pop_front() else {
                    break;
                };
                let tx_ring = &mut self.tx_queue.ring;
                self.tx_pool
                    .submit(
                        console::CONTROL_MSG_SIZE as u32,
                        reply,
                        Instant::now() + Duration::from_secs(10),
                        |buffer| {
                            let len = console::encode_control(msg, buffer.as_mut_slice())?;
                            // SAFETY: exclusive control TX lease stays in tx_pool until completion.
                            unsafe {
                                console::submit_tx_mapped(
                                    tx_ring.as_mut(),
                                    buffer.iova(),
                                    len as u32,
                                )
                            }
                        },
                    )
                    .map_err(|e| format!("submit console ctrl TX: {e:?}"))?;
                kicked = true;
            }
            if kicked {
                self.tx_queue
                    .kick(transport)
                    .map_err(|e| format!("notify console ctrl TX: {e:?}"))?;
            }
            Ok(())
        }
    }

    fn failure(protocol_error: i64) -> RpcOutcome {
        RpcOutcome {
            execution: 0,
            reason: 0,
            protocol_error,
        }
    }

    fn drain_bytes(rx_buf: &mut VecDeque<u8>, max_bytes: usize) -> Vec<u8> {
        let count = rx_buf.len().min(max_bytes);
        let mut out = Vec::with_capacity(count);
        for _ in 0..count {
            if let Some(byte) = rx_buf.pop_front() {
                out.push(byte);
            }
        }
        out
    }

    fn validate_iov_total(layout: &stream::IOVLayout, size: u64) -> Result<usize, RpcOutcome> {
        let segs = usize::try_from(layout.segment_count).map_err(|_| failure(EINVAL))?;
        if segs == 0 || segs > layout.lengths.len() {
            return Err(failure(EINVAL));
        }
        let mut sum = 0_u64;
        for &len in &layout.lengths[..segs] {
            sum = sum.checked_add(len).ok_or_else(|| failure(EINVAL))?;
        }
        if sum != size {
            return Err(failure(EINVAL));
        }
        usize::try_from(size).map_err(|_| failure(EINVAL))
    }

    struct PortStreamHandler {
        port_id: u32,
        cmd_tx: mpsc::Sender<ConsoleCommand>,
    }

    impl PortStreamHandler {
        async fn do_read(
            &self,
            request: &Request,
            buffer: ResourceSlot,
            size: usize,
            flags: u64,
        ) -> Result<u64, RpcOutcome> {
            if size == 0 || size > 65536 || flags & !FLAG_NONBLOCK != 0 {
                return Err(failure(EINVAL));
            }
            if !request.validate_memory(buffer, false) {
                return Err(failure(EACCES));
            }
            let (reply, result) = oneshot::channel();
            self.cmd_tx
                .send(ConsoleCommand::Read {
                    port_id: self.port_id,
                    max_bytes: size,
                    flags,
                    reply,
                })
                .await
                .map_err(|_| failure(EIO))?;
            let data = result.await.map_err(|_| failure(EIO))?.map_err(failure)?;
            request
                .with_write_memory(buffer, 0, data.len(), |dst| {
                    dst.copy_from_slice(&data);
                    Ok(())
                })
                .map_err(|_| failure(EACCES))?
                .map_err(failure)?;
            Ok(data.len() as u64)
        }

        async fn do_write(
            &self,
            request: &Request,
            buffer: ResourceSlot,
            size: usize,
            flags: u64,
        ) -> Result<u64, RpcOutcome> {
            if size == 0 || size > 65536 || flags & !FLAG_NONBLOCK != 0 {
                return Err(failure(EINVAL));
            }
            if !request.validate_memory(buffer, true) {
                return Err(failure(EACCES));
            }
            let mut payload = vec![0_u8; size];
            request
                .with_read_memory(buffer, 0, size, |src| {
                    payload.copy_from_slice(src);
                    Ok(())
                })
                .map_err(|_| failure(EACCES))?
                .map_err(failure)?;
            let mut total_written = 0_u64;
            for chunk in payload.chunks(PAGE) {
                let (reply, result) = oneshot::channel();
                self.cmd_tx
                    .send(ConsoleCommand::Write {
                        port_id: self.port_id,
                        bytes: chunk.to_vec(),
                        reply,
                    })
                    .await
                    .map_err(|_| failure(EIO))?;
                let count = result.await.map_err(|_| failure(EIO))?.map_err(failure)?;
                total_written += count;
            }
            Ok(total_written)
        }
    }

    impl stream::StreamServiceKitHandler<&Request> for PortStreamHandler {
        type Resource = EndpointResource;

        async fn read<'s>(
            &'s mut self,
            request: &mut &Request,
            value: stream::read_request,
        ) -> Result<RpcMethodReply<stream::read_response, Self::Resource>, RpcOutcome> {
            let size = usize::try_from(value.size).map_err(|_| failure(EINVAL))?;
            let count = self.do_read(request, value.buffer, size, value.flags).await?;
            Ok(RpcMethodReply::new(stream::read_response { count }))
        }

        async fn write<'s>(
            &'s mut self,
            request: &mut &Request,
            value: stream::write_request,
        ) -> Result<RpcMethodReply<stream::write_response, Self::Resource>, RpcOutcome> {
            let size = usize::try_from(value.size).map_err(|_| failure(EINVAL))?;
            let count = self.do_write(request, value.buffer, size, value.flags).await?;
            Ok(RpcMethodReply::new(stream::write_response { count }))
        }

        async fn readv<'s>(
            &'s mut self,
            request: &mut &Request,
            value: stream::readv_request,
        ) -> Result<RpcMethodReply<stream::readv_response, Self::Resource>, RpcOutcome> {
            let size = validate_iov_total(&value.layout, value.size)?;
            let count = self.do_read(request, value.buffer, size, value.flags).await?;
            Ok(RpcMethodReply::new(stream::readv_response { count }))
        }

        async fn writev<'s>(
            &'s mut self,
            request: &mut &Request,
            value: stream::writev_request,
        ) -> Result<RpcMethodReply<stream::writev_response, Self::Resource>, RpcOutcome> {
            let size = validate_iov_total(&value.layout, value.size)?;
            let count = self.do_write(request, value.buffer, size, value.flags).await?;
            Ok(RpcMethodReply::new(stream::writev_response { count }))
        }
    }

    struct ConsoleControlHandler<'a> {
        server: &'a mut Server,
        open_streams: &'a mut HashMap<u64, u32>,
        cmd_tx: &'a mpsc::Sender<ConsoleCommand>,
    }

    impl<'a> vcon_idl::VirtioConsoleServiceKitHandler<()> for ConsoleControlHandler<'a> {
        type Resource = EndpointResource;

        async fn get_info<'s>(
            &'s mut self,
            _ctx: &mut (),
            _value: vcon_idl::get_info_request,
        ) -> Result<RpcMethodReply<vcon_idl::get_info_response, Self::Resource>, RpcOutcome> {
            let (reply, result) = oneshot::channel();
            self.cmd_tx
                .send(ConsoleCommand::GetInfo(reply))
                .await
                .map_err(|_| failure(EIO))?;
            let info = result.await.map_err(|_| failure(EIO))?;
            Ok(RpcMethodReply::new(vcon_idl::get_info_response {
                max_ports: info.max_ports,
                multiport: info.multiport,
                cols: info.cols,
                rows: info.rows,
            }))
        }

        async fn list_ports<'s>(
            &'s mut self,
            _ctx: &mut (),
            value: vcon_idl::list_ports_request,
        ) -> Result<RpcMethodReply<vcon_idl::list_ports_response, Self::Resource>, RpcOutcome> {
            let (reply, result) = oneshot::channel();
            self.cmd_tx
                .send(ConsoleCommand::ListPorts(reply))
                .await
                .map_err(|_| failure(EIO))?;
            let all = result.await.map_err(|_| failure(EIO))?;
            let total = all.len() as u32;
            let start = (value.offset as usize).min(all.len());
            let limit = if value.limit == 0 {
                16
            } else {
                (value.limit as usize).min(16)
            };
            let mut ports = Vec::new();
            for p in all.into_iter().skip(start).take(limit) {
                let mut name = [0_u8; 32];
                let raw = p.name.as_bytes();
                let name_len = raw.len().min(name.len());
                name[..name_len].copy_from_slice(&raw[..name_len]);
                ports.push(vcon_idl::VirtioConsolePortInfo {
                    port_id: p.port_id,
                    flags: p.flags,
                    name_len: name_len as u32,
                    name,
                });
            }
            Ok(RpcMethodReply::new(vcon_idl::list_ports_response {
                total,
                ports,
            }))
        }

        async fn open_port<'s>(
            &'s mut self,
            _ctx: &mut (),
            value: vcon_idl::open_port_request,
        ) -> Result<RpcMethodReply<vcon_idl::open_port_response, Self::Resource>, RpcOutcome> {
            if value.flags != 0 {
                return Err(failure(EINVAL));
            }
            let (reply, result) = oneshot::channel();
            self.cmd_tx
                .send(ConsoleCommand::SetPortOpen {
                    port_id: value.port_id,
                    open: true,
                    reply,
                })
                .await
                .map_err(|_| failure(EIO))?;
            result.await.map_err(|_| failure(EIO))?.map_err(failure)?;

            let endpoint = self
                .server
                .create_endpoint(
                    &stream::protocol_descriptor(),
                    sys::BINDING_CLIENT_END,
                    stream::PROTOCOL_SCOPE,
                    stream::PROTOCOL_RIGHTS,
                    stream::validate_request_transport_resources,
                )
                .map_err(|_| failure(EIO))?;
            let resource_id = endpoint.descriptor().resource_id;
            self.open_streams.insert(resource_id, value.port_id);

            let mut response = RpcMethodReply::new(vcon_idl::open_port_response {
                stream: ResourceSlot::new(0).ok_or_else(|| failure(EIO))?,
            });
            response.resources.push(endpoint);
            Ok(response)
        }

        async fn close_port<'s>(
            &'s mut self,
            _ctx: &mut (),
            value: vcon_idl::close_port_request,
        ) -> Result<RpcMethodReply<vcon_idl::close_port_response, Self::Resource>, RpcOutcome> {
            let (reply, result) = oneshot::channel();
            self.cmd_tx
                .send(ConsoleCommand::SetPortOpen {
                    port_id: value.port_id,
                    open: false,
                    reply,
                })
                .await
                .map_err(|_| failure(EIO))?;
            result.await.map_err(|_| failure(EIO))?.map_err(failure)?;
            self.open_streams.retain(|_, pid| *pid != value.port_id);
            Ok(RpcMethodReply::new(vcon_idl::close_port_response {}))
        }

        async fn send_control<'s>(
            &'s mut self,
            _ctx: &mut (),
            value: vcon_idl::send_control_request,
        ) -> Result<RpcMethodReply<vcon_idl::send_control_response, Self::Resource>, RpcOutcome>
        {
            let (reply, result) = oneshot::channel();
            self.cmd_tx
                .send(ConsoleCommand::SendControl {
                    port_id: value.port_id,
                    event: value.event,
                    value: value.value,
                    reply,
                })
                .await
                .map_err(|_| failure(EIO))?;
            result.await.map_err(|_| failure(EIO))?.map_err(failure)?;
            Ok(RpcMethodReply::new(vcon_idl::send_control_response {}))
        }

        async fn watch_port_events<'s>(
            &'s mut self,
            _ctx: &mut (),
            value: vcon_idl::watch_port_events_request,
        ) -> Result<
            RpcMethodReply<vcon_idl::watch_port_events_response, Self::Resource>,
            RpcOutcome,
        > {
            watch_events(self.cmd_tx, value.last_seq)
                .await
                .map(RpcMethodReply::new)
        }
    }

    async fn watch_events(
        cmd_tx: &mpsc::Sender<ConsoleCommand>,
        last_seq: u64,
    ) -> Result<vcon_idl::watch_port_events_response, RpcOutcome> {
        let (reply, result) = oneshot::channel();
        cmd_tx
            .send(ConsoleCommand::WatchEvents { last_seq, reply })
            .await
            .map_err(|_| failure(EIO))?;
        let event = result.await.map_err(|_| failure(EIO))?.map_err(failure)?;
        Ok(vcon_idl::watch_port_events_response {
            seq: event.seq,
            port_id: event.port_id,
            flags: event.flags,
            cols: event.cols,
            rows: event.rows,
        })
    }

    struct WatchOnlyHandler {
        cmd_tx: mpsc::Sender<ConsoleCommand>,
    }

    impl vcon_idl::VirtioConsoleServiceKitHandler<()> for WatchOnlyHandler {
        type Resource = EndpointResource;

        async fn get_info<'s>(
            &'s mut self,
            _ctx: &mut (),
            _request: vcon_idl::get_info_request,
        ) -> Result<RpcMethodReply<vcon_idl::get_info_response, Self::Resource>, RpcOutcome>
        {
            Err(failure(EOPNOTSUPP))
        }

        async fn list_ports<'s>(
            &'s mut self,
            _ctx: &mut (),
            _request: vcon_idl::list_ports_request,
        ) -> Result<RpcMethodReply<vcon_idl::list_ports_response, Self::Resource>, RpcOutcome>
        {
            Err(failure(EOPNOTSUPP))
        }

        async fn open_port<'s>(
            &'s mut self,
            _ctx: &mut (),
            _request: vcon_idl::open_port_request,
        ) -> Result<RpcMethodReply<vcon_idl::open_port_response, Self::Resource>, RpcOutcome>
        {
            Err(failure(EOPNOTSUPP))
        }

        async fn close_port<'s>(
            &'s mut self,
            _ctx: &mut (),
            _request: vcon_idl::close_port_request,
        ) -> Result<RpcMethodReply<vcon_idl::close_port_response, Self::Resource>, RpcOutcome>
        {
            Err(failure(EOPNOTSUPP))
        }

        async fn send_control<'s>(
            &'s mut self,
            _ctx: &mut (),
            _request: vcon_idl::send_control_request,
        ) -> Result<RpcMethodReply<vcon_idl::send_control_response, Self::Resource>, RpcOutcome>
        {
            Err(failure(EOPNOTSUPP))
        }

        async fn watch_port_events<'s>(
            &'s mut self,
            _ctx: &mut (),
            request: vcon_idl::watch_port_events_request,
        ) -> Result<
            RpcMethodReply<vcon_idl::watch_port_events_response, Self::Resource>,
            RpcOutcome,
        > {
            watch_events(&self.cmd_tx, request.last_seq)
                .await
                .map(RpcMethodReply::new)
        }
    }

    async fn wait_for_call(handle: sys::Handle) -> Result<(), String> {
        let ready = servicekit::wait_ready_async(&[handle], None)
            .await
            .map_err(|status| format!("call readiness failed: {status}"))?;
        if !ready.readable {
            return Err("call completed without readable result".into());
        }
        Ok(())
    }

    async fn load_config_from_vfs(context: &Context) -> ConsoleConfig {
        let result: Result<ConsoleConfig, String> = async {
            let vfs_handle = servicekit::resolve_resource(
                context.service_directory_handle(),
                CONSOLE_VFS_PRIVATE_URI,
            )
            .map_err(|e| format!("resolve vfs: {e:?}"))?;
            // SAFETY: private directory grants the connected Directory endpoint.
            let vfs = unsafe { ProtocolClientEndpoint::from_raw(vfs_handle.into_raw()) };

            let mut open_wire = [0_u8; 4096];
            let mut open_call = directory::submit_open(
                &vfs,
                &directory::open_request {
                    mode: 1, // READ
                    flags: 0,
                    path: CONFIG_PATH,
                },
                ResourceTransferBuilder::new(),
                &mut open_wire,
                0,
            )
            .map_err(|e| format!("open config: {e:?}"))?;
            wait_for_call(open_call.get()).await?;
            let (opened, mut resources) = directory::take_open(
                &mut open_call,
                &mut [0_u8; directory::OPEN_RESPONSE_HEADER_BYTES],
            )
            .map_err(|e| format!("take open config: {e:?}"))?;
            let file_handle = resources.take(opened.object).ok_or("missing config file")?;
            // SAFETY: Directory.open transferred a File endpoint.
            let file_ep = unsafe { ProtocolClientEndpoint::from_raw(file_handle.into_raw()) };

            let buf = MemoryObject::new(PAGE).map_err(|e| format!("config buf: {e:?}"))?;
            let map = buf
                .map_all(sys::MEMORY_MAP_READ | sys::MEMORY_MAP_WRITE | sys::MEMORY_MAP_SHARED)
                .map_err(|e| format!("config map: {e:?}"))?;
            let mut res = ResourceTransferBuilder::new();
            let slot = res
                .push_duplicate(buf.as_handle())
                .map_err(|e| format!("dup config buf: {e:?}"))?;
            let mut read_call = file::submit_pread(
                &file_ep,
                &file::pread_request {
                    offset: 0,
                    size: PAGE as u64,
                    flags: 0,
                    buffer: slot,
                },
                res,
                &mut [0_u8; file::PREAD_REQUEST_HEADER_BYTES],
                0,
            )
            .map_err(|e| format!("read config: {e:?}"))?;
            wait_for_call(read_call.get()).await?;
            let read_reply = file::take_pread(
                &mut read_call,
                &mut [0_u8; file::PREAD_RESPONSE_HEADER_BYTES],
            )
            .map_err(|e| format!("take read config: {e:?}"))?;
            let bytes = &map.as_slice()[..read_reply.count as usize];
            let text = core::str::from_utf8(bytes).map_err(|e| format!("config utf8: {e}"))?;
            parse_config(text)
        }
        .await;

        match result {
            Ok(cfg) => {
                log::info!(
                    "Virtio console loaded /etc/virtio-console.toml ports={}",
                    cfg.ports.len()
                );
                cfg
            }
            Err(err) => {
                log::info!("Virtio console using default single-port config ({err})");
                ConsoleConfig::default()
            }
        }
    }

    fn copy_from_memory(buf: &MemoryObject, len: usize) -> Option<Vec<u8>> {
        let map = buf
            .map_all(sys::MEMORY_MAP_READ | sys::MEMORY_MAP_SHARED)
            .ok()?;
        Some(map.as_slice()[..len].to_vec())
    }

    async fn klog_bridge_task(
        context_dir: sys::Handle,
        port_id: u32,
        cmd_tx: mpsc::Sender<ConsoleCommand>,
    ) {
        let Ok(handle) = servicekit::resolve_resource(context_dir, CONSOLE_KLOG_PRIVATE_URI) else {
            log::warn!("Virtio console kernel_log bridge: could not resolve {CONSOLE_KLOG_PRIVATE_URI}");
            return;
        };
        // SAFETY: resolved handle is the kernel-published Stream capability.
        let klog_ep = unsafe { ProtocolClientEndpoint::from_raw(handle.into_raw()) };
        let Ok(buf) = MemoryObject::new(PAGE) else {
            return;
        };
        log::info!("Virtio console kernel_log bridge active on port={port_id}");
        let mut prev_cr = false;
        loop {
            let mut res = ResourceTransferBuilder::new();
            let Ok(slot) = res.push_duplicate(buf.as_handle()) else {
                return;
            };
            let Ok(mut call) = stream::submit_read(
                &klog_ep,
                &stream::read_request {
                    size: PAGE as u64,
                    flags: 0,
                    buffer: slot,
                },
                res,
                &mut [0_u8; stream::READ_REQUEST_HEADER_BYTES],
                0,
            ) else {
                return;
            };
            if wait_for_call(call.get()).await.is_err() {
                return;
            }
            let Ok(reply) = stream::take_read(
                &mut call,
                &mut [0_u8; stream::READ_RESPONSE_HEADER_BYTES],
            ) else {
                return;
            };
            if reply.count == 0 {
                // Blocking klog reads resume only when a record is committed;
                // yield defensively instead of polling on a timer.
                tokio::task::yield_now().await;
                continue;
            }
            let Some(data) = copy_from_memory(&buf, reply.count as usize) else {
                return;
            };
            // QEMU vc terminals treat bare LF as vertical-only movement; convert LF -> CRLF.
            let mut crlf = Vec::with_capacity(data.len() + 64);
            for &b in &data {
                if b == b'\n' && !prev_cr {
                    crlf.push(b'\r');
                }
                crlf.push(b);
                prev_cr = b == b'\r';
            }
            for chunk in crlf.chunks(PAGE) {
                let (tx_reply, tx_done) = oneshot::channel();
                if cmd_tx
                    .send(ConsoleCommand::Write {
                        port_id,
                        bytes: chunk.to_vec(),
                        reply: tx_reply,
                    })
                    .await
                    .is_err()
                {
                    return;
                }
                if tx_done.await.is_err() {
                    return;
                }
            }
        }
    }

    fn emit_watch_event(
        info: DeviceInfo,
        port_id: u32,
        flags: u32,
        event_seq: &mut u64,
        last_event: &mut Option<WatchEvent>,
        waiters: &mut VecDeque<(u64, oneshot::Sender<Result<WatchEvent, i64>>)>,
    ) {
        *event_seq = event_seq.saturating_add(1);
        let event = WatchEvent {
            seq: *event_seq,
            port_id,
            flags,
            cols: info.cols,
            rows: info.rows,
        };
        *last_event = Some(event);
        let mut remaining = VecDeque::new();
        while let Some((last_seq, reply)) = waiters.pop_front() {
            if last_seq < event.seq {
                let _ = reply.send(Ok(event));
            } else {
                remaining.push_back((last_seq, reply));
            }
        }
        *waiters = remaining;
    }

    async fn console_task(
        session: &mut Session,
        info: DeviceInfo,
        mut ctrl: Option<ControlState>,
        mut ports: Vec<PortState>,
        mut cmd_rx: mpsc::Receiver<ConsoleCommand>,
    ) -> Result<(), String> {
        let mut event_seq: u64 = 0;
        let mut last_event: Option<WatchEvent> = None;
        let mut watch_waiters: VecDeque<(u64, oneshot::Sender<Result<WatchEvent, i64>>)> =
            VecDeque::new();
        loop {
            if !session.transport.running() {
                return Err("console device requires reset".into());
            }

            let mut work_done = 0;

            // Drain control TX & RX if multiport is active.
            if let Some(c) = ctrl.as_mut() {
                let mut completed = None;
                while work_done < DRAIN_BUDGET
                    && c.tx_queue
                        .ring
                        .complete(&mut |head, written| {
                            if !c.tx_pool.validate(head, written, console::valid_tx_completion) {
                                return false;
                            }
                            completed = Some(head);
                            true
                        })
                        .map_err(|e| format!("invalid console ctrl TX completion: {e:?}"))?
                {
                    let head = completed.take().unwrap();
                    if session.take_dma_faults_if_ready().await? {
                        return Err("console ctrl TX DMA fault".into());
                    }
                    c.tx_pool.finish(head, |_, reply| {
                        if let Some(reply) = reply {
                            if !reply.is_closed() {
                                let _ = reply.send(Ok(()));
                            }
                        }
                    });
                    work_done += 1;
                }
                c.flush_tx(&mut session.transport)?;

                let mut rx_completed = None;
                while work_done < DRAIN_BUDGET
                    && c.rx_queue
                        .ring
                        .complete(&mut |head, written| {
                            if !c.rx_pool.validate(head, written, console::valid_rx_completion) {
                                return false;
                            }
                            rx_completed = Some((head, written));
                            true
                        })
                        .map_err(|e| format!("invalid console ctrl RX completion: {e:?}"))?
                {
                    let (head, written) = rx_completed.take().unwrap();
                    if session.take_dma_faults_if_ready().await? {
                        return Err("console ctrl RX DMA fault".into());
                    }
                    let mut raw = vec![0_u8; written as usize];
                    let mut read_ok = true;
                    c.rx_pool.finish(head, |buffer, ()| {
                        if buffer.read_volatile_into(0, &mut raw).is_err() {
                            read_ok = false;
                        }
                    });
                    if !read_ok {
                        return Err("console ctrl RX volatile read failed".into());
                    }
                    if let Some((msg, extra)) = console::decode_control(&raw) {
                        if let Some(index) = ports.iter().position(|p| p.id == msg.id) {
                            match msg.event {
                                console::CTRL_PORT_OPEN => {
                                    let value = msg.value != 0;
                                    let changed = ports[index].host_connected != value;
                                    ports[index].host_connected = value;
                                    if changed {
                                        let port_id = ports[index].id;
                                        let flags = ports[index].flags();
                                        emit_watch_event(
                                            info,
                                            port_id,
                                            flags,
                                            &mut event_seq,
                                            &mut last_event,
                                            &mut watch_waiters,
                                        );
                                    }
                                }
                                console::CTRL_CONSOLE_PORT => {
                                    let value = msg.value != 0;
                                    let changed = ports[index].console_port != value;
                                    ports[index].console_port = value;
                                    if changed {
                                        let port_id = ports[index].id;
                                        let flags = ports[index].flags();
                                        emit_watch_event(
                                            info,
                                            port_id,
                                            flags,
                                            &mut event_seq,
                                            &mut last_event,
                                            &mut watch_waiters,
                                        );
                                    }
                                }
                                console::CTRL_PORT_NAME => {
                                    let trimmed = extra
                                        .split(|&b| b == 0)
                                        .next()
                                        .unwrap_or(&[]);
                                    if let Ok(name) = core::str::from_utf8(trimmed) {
                                        if !name.is_empty() {
                                            ports[index].name = name.to_string();
                                        }
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                    work_done += 1;
                }
                if c.refill_rx()? {
                    c.rx_queue
                        .kick(&mut session.transport)
                        .map_err(|e| format!("notify console ctrl RX: {e:?}"))?;
                }
            }

            // Drain each port's TX and RX completions.
            for port in &mut ports {
                let mut tx_completed = None;
                while work_done < DRAIN_BUDGET * 2
                    && port
                        .tx_queue
                        .ring
                        .complete(&mut |head, written| {
                            if !port
                                .tx_pool
                                .validate(head, written, console::valid_tx_completion)
                            {
                                return false;
                            }
                            tx_completed = Some(head);
                            true
                        })
                        .map_err(|e| format!("invalid console port {} TX completion: {e:?}", port.id))?
                {
                    let head = tx_completed.take().unwrap();
                    if session.take_dma_faults_if_ready().await? {
                        return Err("console TX DMA fault".into());
                    }
                    port.tx_pool.finish(head, |_, (sent, reply)| {
                        if !reply.is_closed() {
                            let _ = reply.send(Ok(sent));
                        }
                    });
                    work_done += 1;
                }
                port.flush_tx_backlog(&mut session.transport)?;

                let mut rx_completed = None;
                while work_done < DRAIN_BUDGET * 2
                    && port
                        .rx_queue
                        .ring
                        .complete(&mut |head, written| {
                            if !port
                                .rx_pool
                                .validate(head, written, console::valid_rx_completion)
                            {
                                return false;
                            }
                            rx_completed = Some((head, written));
                            true
                        })
                        .map_err(|e| format!("invalid console port {} RX completion: {e:?}", port.id))?
                {
                    let (head, written) = rx_completed.take().unwrap();
                    if session.take_dma_faults_if_ready().await? {
                        return Err("console RX DMA fault".into());
                    }
                    let mut chunk = vec![0_u8; written as usize];
                    let mut read_ok = true;
                    port.rx_pool.finish(head, |buffer, ()| {
                        if buffer.read_volatile_into(0, &mut chunk).is_err() {
                            read_ok = false;
                        }
                    });
                    if !read_ok {
                        return Err("console RX volatile read failed".into());
                    }
                    port.rx_buf.extend(chunk);
                    while !port.rx_buf.is_empty() {
                        let Some((max_bytes, waiter)) = port.rx_waiters.pop_front() else {
                            break;
                        };
                        if waiter.is_closed() {
                            continue;
                        }
                        let data = drain_bytes(&mut port.rx_buf, max_bytes);
                        let _ = waiter.send(Ok(data));
                    }
                    work_done += 1;
                }
                if port.refill_rx()? {
                    port.rx_queue
                        .kick(&mut session.transport)
                        .map_err(|e| format!("notify console port {} RX: {e:?}", port.id))?;
                }
            }

            if work_done >= DRAIN_BUDGET * 2 {
                tokio::task::yield_now().await;
                continue;
            }

            let mut tx_deadline: Option<Instant> = ctrl.as_ref().and_then(|c| c.tx_pool.deadline());
            for port in &ports {
                if let Some(d) = port.tx_pool.deadline() {
                    tx_deadline = Some(tx_deadline.map_or(d, |cur| cur.min(d)));
                }
            }

            tokio::select! {
                biased;
                _ = tokio::time::sleep_until(tx_deadline.unwrap_or_else(Instant::now)), if tx_deadline.is_some() => {
                    return Err("console TX timeout".into());
                }
                event = session.wait() => session.acknowledge(event).await?,
                cmd = cmd_rx.recv() => {
                    let Some(cmd) = cmd else { return Ok(()); };
                    match cmd {
                        ConsoleCommand::GetInfo(reply) => {
                            let _ = reply.send(info);
                        }
                        ConsoleCommand::ListPorts(reply) => {
                            let list = ports.iter().map(|p| PortSnapshot {
                                port_id: p.id,
                                flags: p.flags(),
                                name: p.name.clone(),
                            }).collect();
                            let _ = reply.send(list);
                        }
                        ConsoleCommand::SetPortOpen { port_id, open, reply } => {
                            let Some(port) = ports.iter_mut().find(|p| p.id == port_id) else {
                                let _ = reply.send(Err(ENODEV));
                                continue;
                            };
                            port.open = open;
                            if !open {
                                while let Some((_, waiter)) = port.rx_waiters.pop_front() {
                                    let _ = waiter.send(Err(EIO));
                                }
                            }
                            if let Some(c) = ctrl.as_mut() {
                                c.enqueue_tx(
                                    ConsoleControl {
                                        id: port_id,
                                        event: console::CTRL_PORT_OPEN,
                                        value: u16::from(open),
                                    },
                                    Some(reply),
                                    &mut session.transport,
                                )?;
                            } else {
                                let _ = reply.send(Ok(()));
                            }
                        }
                        ConsoleCommand::SendControl { port_id, event, value, reply } => {
                            if !ports.iter().any(|p| p.id == port_id) {
                                let _ = reply.send(Err(ENODEV));
                                continue;
                            }
                            let Some(c) = ctrl.as_mut() else {
                                let _ = reply.send(Err(EOPNOTSUPP));
                                continue;
                            };
                            c.enqueue_tx(
                                ConsoleControl { id: port_id, event, value },
                                Some(reply),
                                &mut session.transport,
                            )?;
                        }
                        ConsoleCommand::Read { port_id, max_bytes, flags, reply } => {
                            if reply.is_closed() {
                                continue;
                            }
                            let Some(port) = ports.iter_mut().find(|p| p.id == port_id) else {
                                let _ = reply.send(Err(ENODEV));
                                continue;
                            };
                            if !port.rx_buf.is_empty() {
                                let data = drain_bytes(&mut port.rx_buf, max_bytes);
                                let _ = reply.send(Ok(data));
                                if port.refill_rx()? {
                                    port.rx_queue
                                        .kick(&mut session.transport)
                                        .map_err(|e| format!("notify console port {} RX: {e:?}", port.id))?;
                                }
                            } else if flags & FLAG_NONBLOCK != 0 {
                                let _ = reply.send(Err(EAGAIN));
                            } else {
                                port.rx_waiters.push_back((max_bytes, reply));
                            }
                        }
                        ConsoleCommand::Write { port_id, bytes, reply } => {
                            if reply.is_closed() {
                                continue;
                            }
                            let Some(port) = ports.iter_mut().find(|p| p.id == port_id) else {
                                let _ = reply.send(Err(ENODEV));
                                continue;
                            };
                            port.tx_backlog.push_back((bytes, reply));
                            port.flush_tx_backlog(&mut session.transport)?;
                        }
                        ConsoleCommand::WatchEvents { last_seq, reply } => {
                            if reply.is_closed() {
                                continue;
                            }
                            if last_seq > event_seq {
                                let _ = reply.send(Err(EINVAL));
                                continue;
                            }
                            if let Some(event) = last_event {
                                if event.seq > last_seq {
                                    let _ = reply.send(Ok(event));
                                    continue;
                                }
                            }
                            watch_waiters.push_back((last_seq, reply));
                        }
                    }
                }
            }
        }
    }

    pub async fn serve(context: Context, session: &mut Session) -> Result<(), String> {
        let multiport = session.features & console::FEATURE_MULTIPORT != 0;
        let cols = if session.features & console::FEATURE_SIZE != 0 {
            session.transport.read_device_config_u16(0).unwrap_or(80) as u32
        } else {
            80
        };
        let rows = if session.features & console::FEATURE_SIZE != 0 {
            session.transport.read_device_config_u16(2).unwrap_or(25) as u32
        } else {
            25
        };
        let max_ports = if multiport {
            session
                .transport
                .read_device_config_u32(4)
                .unwrap_or(1)
                .max(1)
        } else {
            1
        };

        let config = load_config_from_vfs(&context).await;
        let info = DeviceInfo {
            max_ports,
            multiport: u32::from(multiport),
            cols,
            rows,
        };

        let mut next_iova = 0x1000_0000_u64;
        let mut alloc_iova = |pages: u64| -> u64 {
            let base = next_iova;
            next_iova += pages * PAGE as u64;
            base
        };

        // Configure optional multiport control queues (2 & 3).
        let mut ctrl = if multiport {
            let rx_driver = alloc_iova(1);
            let rx_device = alloc_iova(1);
            let rx_queue = DeviceQueue::create(
                &mut session.transport,
                &session.dma_domain,
                console::QUEUE_CONTROL_RX,
                CTRL_DEPTH,
                rx_driver,
                rx_device,
            )
            .await?;
            let tx_driver = alloc_iova(1);
            let tx_device = alloc_iova(1);
            let tx_queue = DeviceQueue::create(
                &mut session.transport,
                &session.dma_domain,
                console::QUEUE_CONTROL_TX,
                CTRL_DEPTH,
                tx_driver,
                tx_device,
            )
            .await?;
            let mut rx_bufs = Vec::with_capacity(CTRL_DEPTH.into());
            for _ in 0..CTRL_DEPTH {
                let iova = alloc_iova(1);
                rx_bufs.push(
                    DmaRegion::create(&session.dma_domain, iova, PAGE, DmaDirection::DeviceWrites)
                        .await
                        .map_err(|e| format!("map ctrl RX: {e:?}"))?,
                );
            }
            let mut tx_bufs = Vec::with_capacity(CTRL_DEPTH.into());
            for _ in 0..CTRL_DEPTH {
                let iova = alloc_iova(1);
                tx_bufs.push(
                    DmaRegion::create(&session.dma_domain, iova, PAGE, DmaDirection::DeviceReads)
                        .await
                        .map_err(|e| format!("map ctrl TX: {e:?}"))?,
                );
            }
            let mut state = ControlState {
                rx_queue,
                tx_queue,
                rx_pool: Pool::new(CTRL_DEPTH.into(), rx_bufs),
                tx_pool: Pool::new(CTRL_DEPTH.into(), tx_bufs),
                tx_backlog: VecDeque::new(),
            };
            state.refill_rx()?;
            Some(state)
        } else {
            None
        };

        // Configure ports declared in TOML (bounded by device max_ports).
        let mut ports = Vec::new();
        for pcfg in &config.ports {
            if pcfg.id >= max_ports {
                log::warn!(
                    "Virtio console skipping port id={} (device max_ports={max_ports})",
                    pcfg.id
                );
                continue;
            }
            let Some((rx_idx, tx_idx)) = console::port_queues(pcfg.id) else {
                continue;
            };
            let rx_driver = alloc_iova(1);
            let rx_device = alloc_iova(1);
            let rx_queue = DeviceQueue::create(
                &mut session.transport,
                &session.dma_domain,
                rx_idx,
                PORT_DEPTH,
                rx_driver,
                rx_device,
            )
            .await?;
            let tx_driver = alloc_iova(1);
            let tx_device = alloc_iova(1);
            let tx_queue = DeviceQueue::create(
                &mut session.transport,
                &session.dma_domain,
                tx_idx,
                PORT_DEPTH,
                tx_driver,
                tx_device,
            )
            .await?;
            let mut rx_bufs = Vec::with_capacity(PORT_DEPTH.into());
            for _ in 0..PORT_DEPTH {
                let iova = alloc_iova(1);
                rx_bufs.push(
                    DmaRegion::create(&session.dma_domain, iova, PAGE, DmaDirection::DeviceWrites)
                        .await
                        .map_err(|e| format!("map port {} RX: {e:?}", pcfg.id))?,
                );
            }
            let mut tx_bufs = Vec::with_capacity(PORT_DEPTH.into());
            for _ in 0..PORT_DEPTH {
                let iova = alloc_iova(1);
                tx_bufs.push(
                    DmaRegion::create(&session.dma_domain, iova, PAGE, DmaDirection::DeviceReads)
                        .await
                        .map_err(|e| format!("map port {} TX: {e:?}", pcfg.id))?,
                );
            }
            let mut port = PortState {
                id: pcfg.id,
                name: pcfg.name.clone(),
                kernel_log: pcfg.role == "kernel_log",
                open: pcfg.auto_open || pcfg.role == "kernel_log",
                host_connected: false,
                console_port: pcfg.role == "tty",
                rx_queue,
                tx_queue,
                rx_pool: Pool::new(PORT_DEPTH.into(), rx_bufs),
                tx_pool: Pool::new(PORT_DEPTH.into(), tx_bufs),
                rx_buf: VecDeque::new(),
                rx_waiters: VecDeque::new(),
                tx_backlog: VecDeque::new(),
            };
            port.refill_rx()?;
            ports.push(port);
        }

        if ports.is_empty() {
            return Err("Virtio console has no usable configured ports".into());
        }

        session.enable().await?;

        if let Some(c) = ctrl.as_mut() {
            c.rx_queue
                .kick(&mut session.transport)
                .map_err(|e| format!("initial notify ctrl RX: {e:?}"))?;
            c.enqueue_tx(
                ConsoleControl {
                    id: 0,
                    event: console::CTRL_DEVICE_READY,
                    value: 1,
                },
                None,
                &mut session.transport,
            )?;
            for port in &ports {
                c.enqueue_tx(
                    ConsoleControl {
                        id: port.id,
                        event: console::CTRL_PORT_READY,
                        value: 1,
                    },
                    None,
                    &mut session.transport,
                )?;
                if port.open {
                    c.enqueue_tx(
                        ConsoleControl {
                            id: port.id,
                            event: console::CTRL_PORT_OPEN,
                            value: 1,
                        },
                        None,
                        &mut session.transport,
                    )?;
                }
            }
        }

        for port in &ports {
            port.rx_queue
                .kick(&mut session.transport)
                .map_err(|e| format!("initial notify port {} RX: {e:?}", port.id))?;
        }

        let klog_ports: Vec<u32> = ports
            .iter()
            .filter(|p| p.kernel_log)
            .map(|p| p.id)
            .collect();
        let port_count = ports.len();

        let result = async {
            let mut server = Server::publish(
                &context.service_directory(),
                CONSOLE_URI,
                &vcon_idl::protocol_descriptor(),
                vcon_idl::validate_request_transport_resources,
            )
            .await
            .map_err(|e| format!("publish VirtioConsole: {e:?}"))?;
            let (cmd_tx, cmd_rx) = mpsc::channel(64);
            let klog_port = klog_ports.first().copied();
            let klog_dir = context.service_directory_handle();
            let klog_tx = cmd_tx.clone();
            let klog_future = async move {
                if let Some(port_id) = klog_port {
                    klog_bridge_task(klog_dir, port_id, klog_tx).await;
                }
                core::future::pending::<Result<(), String>>().await
            };

            log::info!(
                "Virtio console online multiport={} max_ports={} configured_ports={} cols={} rows={}",
                multiport,
                max_ports,
                port_count,
                cols,
                rows
            );

            let mut open_streams: HashMap<u64, u32> = HashMap::new();
            let serve_loop = async {
                loop {
                    let request = match server.next().await {
                        Ok(request) => request,
                        Err(ServerError::PeerClosed | ServerError::Protocol) => continue,
                        Err(error) => return Err(format!("console server stopped: {error:?}")),
                    };
                    if request.protocol_uuid == vcon_idl::PROTOCOL_UUID
                        && request.method_id == vcon_idl::METHOD_WATCH_PORT_EVENTS
                    {
                        let cmd_tx = cmd_tx.clone();
                        tokio::spawn(async move {
                            let mut handler = WatchOnlyHandler { cmd_tx };
                            let result = vcon_idl::dispatch_servicekit(
                                &request.rpc_request(),
                                &mut (),
                                &mut handler,
                            )
                            .await;
                            if let Err(error) = request.respond_dispatch(result).await {
                                log::debug!("VirtioConsole watcher closed: {error:?}");
                            }
                        });
                        continue;
                    }
                    if request.protocol_uuid == vcon_idl::PROTOCOL_UUID {
                        let mut handler = ConsoleControlHandler {
                            server: &mut server,
                            open_streams: &mut open_streams,
                            cmd_tx: &cmd_tx,
                        };
                        let result = vcon_idl::dispatch_servicekit(
                            &request.rpc_request(),
                            &mut (),
                            &mut handler,
                        )
                        .await;
                        if let Err(error) = request.respond_dispatch(result).await {
                            log::debug!("VirtioConsole client closed: {error:?}");
                        }
                    } else if request.protocol_uuid == stream::PROTOCOL_UUID {
                        let resource_id = request.target.map_or(0, |t| t.resource_id);
                        let Some(&port_id) = open_streams.get(&resource_id) else {
                            let result = naos_idl::transport::RpcDispatchResult::failure(
                                request.method_id,
                                ENODEV,
                            );
                            let _ = request.respond_dispatch(result).await;
                            continue;
                        };
                        let mut handler = PortStreamHandler {
                            port_id,
                            cmd_tx: cmd_tx.clone(),
                        };
                        tokio::spawn(async move {
                            let result = stream::dispatch_servicekit(
                                &request.rpc_request(),
                                &mut &request,
                                &mut handler,
                            )
                            .await;
                            if let Err(error) = request.respond_dispatch(result).await {
                                log::debug!("console stream client closed: {error:?}");
                            }
                        });
                    }
                }
            };
            tokio::select! {
                result = console_task(session, info, ctrl, ports, cmd_rx) => result,
                result = serve_loop => result,
                result = klog_future => result,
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
    fn parses_multiport_toml_config() {
        let cfg = parse_config(
            r#"
[[ports]]
id = 0
name = "console0"
role = "tty"
auto_open = false

[[ports]]
id = 1
name = "kernel_log"
role = "kernel_log"
auto_open = true
"#,
        )
        .unwrap();
        assert_eq!(cfg.ports.len(), 2);
        assert_eq!(cfg.ports[0].id, 0);
        assert_eq!(cfg.ports[0].role, "tty");
        assert_eq!(cfg.ports[1].id, 1);
        assert_eq!(cfg.ports[1].name, "kernel_log");
        assert_eq!(cfg.ports[1].role, "kernel_log");
        assert!(cfg.ports[1].auto_open);
    }

    #[test]
    fn rejects_duplicate_and_invalid_ports() {
        assert!(parse_config("[[ports]]\nid = 0\n[[ports]]\nid = 0\n").is_err());
        assert!(parse_config("[[ports]]\nid = 16\n").is_err());
        assert!(parse_config("[[ports]]\nid = 0\nrole = \"invalid\"\n").is_err());
    }
}
