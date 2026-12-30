//! NaOS capability service for netd (M1 + M2: NetStack, TcpListener, TcpStream,
//! UdpSocket, NetAdmin, VirtIO-net backend, and kernel `eventfd`-backed `epoll` readiness).

use crate::core::{
    InterfaceSnapshot, NetCore, NoopReadiness, PingReply, ReadinessSink, ResolveReply,
    SocketSnapshot, StackMetrics, TcpAcceptReply, TcpConnectReply, TcpReadReply, TcpWriteReply,
    UdpRecvReply,
};
use crate::hosts::format_resolv_conf;
use crate::types::{
    EACCES, EAGAIN, ECONNABORTED, EIO, EINVAL, ENOMEM, IpAddrRepr, SocketAddrRepr,
};
use naos_idl::transport::{RpcMethodReply, RpcOutcome};
use naos_idl::{
    OwnedHandle, ProtocolClientEndpoint, ResourceSlot, ResourceTransferBuilder, entropy_source,
    net_admin, net_firewall, net_stack, network_device, tcp_listener, tcp_stream, udp_socket,
    virtio_device_access,
};
use naos_sys as sys;
use servicekit::Context;
use servicekit::memory::{MappedMemory, MemoryObject};
use servicekit::server::{EndpointResource, Request, Response, ServeHandler, Server};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;

pub const NET_STACK_URI: &str = "naos://system/net";
pub const NET_ADMIN_URI: &str = "naos://system/net/admin";
pub const NET_FIREWALL_URI: &str = "naos://system/net/firewall";
const FIREWALL_CONFIG_PATH: &str = "/etc/netd/firewall.toml";
const PCI_NET_URI: &str = "naos://system/pci/net";
const URANDOM_URI: &str = "naos://system/dev/urandom";
const FRAME_BUF_SIZE: usize = 4096;

/// Exclusively owned persistent MemoryObject + mapping held by a single RX or TX worker task.
struct OwnedFrameBuffer {
    mem: MemoryObject,
    map: MappedMemory,
}
// SAFETY: Each `OwnedFrameBuffer` is exclusively owned by one task and never shared concurrently.
unsafe impl Send for OwnedFrameBuffer {}

impl OwnedFrameBuffer {
    fn new(size: usize) -> Option<Self> {
        let mem = MemoryObject::new(size).ok()?;
        let map = mem
            .map_all(sys::MEMORY_MAP_READ | sys::MEMORY_MAP_WRITE | sys::MEMORY_MAP_SHARED)
            .ok()?;
        Some(Self { mem, map })
    }
}

/// Level-triggered kernel `eventfd` readiness sink for `epoll` / Mio.
struct EventFdReadiness {
    rx_ev: OwnedHandle,
    tx_ev: Option<OwnedHandle>,
    rx_signaled: bool,
    tx_signaled: bool,
}

// SAFETY: `OwnedHandle` is a process-local numeric handle owned exclusively by the actor task.
unsafe impl Send for EventFdReadiness {}

impl EventFdReadiness {
    fn create_pair(need_tx: bool) -> Result<(Self, OwnedHandle, Option<OwnedHandle>), i64> {
        let (rx_server, rx_client) = create_eventfd_pair()?;
        let (tx_server, tx_client) = if need_tx {
            let (s, c) = create_eventfd_pair()?;
            (Some(s), Some(c))
        } else {
            (None, None)
        };
        Ok((
            Self {
                rx_ev: rx_server,
                tx_ev: tx_server,
                rx_signaled: false,
                tx_signaled: false,
            },
            rx_client,
            tx_client,
        ))
    }

    fn set_level(handle: sys::Handle, current: &mut bool, ready: bool) {
        if *current == ready {
            return;
        }
        if ready {
            let _ = unsafe { sys::_na_eventfd_write(handle, 1) };
        } else {
            let mut val: u64 = 0;
            let _ = unsafe { sys::_na_eventfd_read(handle, &mut val) };
        }
        *current = ready;
    }
}

impl ReadinessSink for EventFdReadiness {
    fn set_rx(&mut self, ready: bool) {
        Self::set_level(self.rx_ev.get(), &mut self.rx_signaled, ready);
    }

    fn set_tx(&mut self, ready: bool) {
        if let Some(ref tx) = self.tx_ev {
            Self::set_level(tx.get(), &mut self.tx_signaled, ready);
        }
    }
}

fn create_eventfd_pair() -> Result<(OwnedHandle, OwnedHandle), i64> {
    let mut server_raw = sys::HANDLE_INVALID;
    let status = unsafe { sys::_na_eventfd_create(0, sys::EVENTFD_FLAG_NONBLOCK, &mut server_raw) };
    if status != sys::STATUS_OK || server_raw == sys::HANDLE_INVALID {
        return Err(ENOMEM);
    }
    let server = unsafe { OwnedHandle::from_raw(server_raw) };
    let mut client_raw = sys::HANDLE_INVALID;
    let dup_status = unsafe { sys::_na_handle_duplicate(server.get(), 0, &mut client_raw) };
    if dup_status != sys::STATUS_OK || client_raw == sys::HANDLE_INVALID {
        return Err(ENOMEM);
    }
    let client = unsafe { OwnedHandle::from_raw(client_raw) };
    Ok((server, client))
}

fn failure(protocol_error: i64) -> RpcOutcome {
    RpcOutcome {
        execution: 0,
        reason: 0,
        protocol_error,
    }
}

#[derive(Clone, Copy, Debug)]
enum ResourceKind {
    TcpStream(u64),
    TcpListener(u64),
    UdpSocket(u64),
}

enum CoreCommand {
    AttachEth0 {
        mac: [u8; 6],
        mtu: usize,
        link_up: bool,
        tx_sink: mpsc::Sender<Vec<u8>>,
    },
    DetachEth0,
    EthRxFrame(Vec<u8>),
    // Ping & DNS
    Ping {
        target: IpAddrRepr,
        seq: u16,
        timeout_ms: u32,
        payload_len: u32,
        reply: oneshot::Sender<Result<PingReply, i64>>,
    },
    ResolveHost {
        hostname: String,
        family_hint: u32,
        timeout_ms: u32,
        reply: oneshot::Sender<Result<ResolveReply, i64>>,
    },
    // Admin
    ListInterfaces {
        reply: oneshot::Sender<Vec<InterfaceSnapshot>>,
    },
    ListSockets {
        cursor: u32,
        reply: oneshot::Sender<(Vec<SocketSnapshot>, u32)>,
    },
    SetIpStatic {
        iface_name: String,
        addr: IpAddrRepr,
        prefix_len: u32,
        gateway: IpAddrRepr,
        reply: oneshot::Sender<Result<(), i64>>,
    },
    SetDhcp {
        iface_name: String,
        enabled: bool,
        reply: oneshot::Sender<Result<(), i64>>,
    },
    GetDnsServers {
        reply: oneshot::Sender<(Vec<IpAddrRepr>, bool)>,
    },
    SetDnsServers {
        servers: Vec<IpAddrRepr>,
        reply: oneshot::Sender<Result<(), i64>>,
    },
    GetMetrics {
        reply: oneshot::Sender<StackMetrics>,
    },
    SetIfaceState {
        iface_name: String,
        up: Option<bool>,
        mtu: Option<u32>,
        reply: oneshot::Sender<Result<(), i64>>,
    },
    SetIpv6Autoconf {
        iface_name: String,
        slaac_enabled: bool,
        dhcpv6_enabled: bool,
        reply: oneshot::Sender<Result<(), i64>>,
    },
    ListRoutes {
        cursor: u32,
        reply: oneshot::Sender<(Vec<net_admin::NetRouteInfo>, u32)>,
    },
    AddRoute {
        prefix: IpAddrRepr,
        prefix_len: u32,
        next_hop: IpAddrRepr,
        iface_name: String,
        metric: u32,
        reply: oneshot::Sender<Result<(), i64>>,
    },
    DelRoute {
        prefix: IpAddrRepr,
        prefix_len: u32,
        iface_name: String,
        metric: u32,
        reply: oneshot::Sender<Result<(), i64>>,
    },
    GetForwarding {
        reply: oneshot::Sender<(bool, bool)>,
    },
    SetForwarding {
        ipv4: bool,
        ipv6: bool,
        reply: oneshot::Sender<()>,
    },
    // Firewall / NAT / Conntrack
    GetChainPolicies {
        reply: oneshot::Sender<net_firewall::NetChainPolicies>,
    },
    SetChainPolicy {
        chain: u32,
        action: u32,
        reply: oneshot::Sender<Result<(), i64>>,
    },
    ListFwRules {
        cursor: u32,
        reply: oneshot::Sender<(Vec<net_firewall::NetFwRule>, u32)>,
    },
    AddFwRule {
        rule: net_firewall::NetFwRule,
        reply: oneshot::Sender<Result<u32, i64>>,
    },
    DelFwRule {
        id: u32,
        reply: oneshot::Sender<Result<(), i64>>,
    },
    FlushFwRules {
        chain: u32,
        reply: oneshot::Sender<Result<(), i64>>,
    },
    ListNatRules {
        cursor: u32,
        reply: oneshot::Sender<(Vec<net_firewall::NetNatRule>, u32)>,
    },
    AddNatRule {
        rule: net_firewall::NetNatRule,
        reply: oneshot::Sender<Result<u32, i64>>,
    },
    DelNatRule {
        id: u32,
        reply: oneshot::Sender<Result<(), i64>>,
    },
    ListConntrack {
        cursor: u32,
        reply: oneshot::Sender<(Vec<net_firewall::NetConntrackEntry>, u32)>,
    },
    FlushConntrack {
        reply: oneshot::Sender<()>,
    },
    // TCP Stream
    OpenTcpStream {
        family: u32,
        readiness: Box<dyn ReadinessSink>,
        reply: oneshot::Sender<Result<u64, i64>>,
    },
    TcpConnect {
        id: u64,
        remote: SocketAddrRepr,
        flags: u32,
        reply: oneshot::Sender<Result<TcpConnectReply, i64>>,
    },
    TcpRead {
        id: u64,
        max_len: usize,
        flags: u32,
        reply: oneshot::Sender<Result<TcpReadReply, i64>>,
    },
    TcpWrite {
        id: u64,
        data: Vec<u8>,
        flags: u32,
        reply: oneshot::Sender<Result<TcpWriteReply, i64>>,
    },
    TcpShutdown {
        id: u64,
        how: u32,
        reply: oneshot::Sender<Result<(), i64>>,
    },
    TcpLocalAddr {
        id: u64,
        reply: oneshot::Sender<Result<SocketAddrRepr, i64>>,
    },
    TcpPeerAddr {
        id: u64,
        reply: oneshot::Sender<Result<SocketAddrRepr, i64>>,
    },
    TcpGetError {
        id: u64,
        reply: oneshot::Sender<i64>,
    },
    TcpSetOption {
        id: u64,
        option_id: u32,
        value: u64,
        reply: oneshot::Sender<Result<(), i64>>,
    },
    TcpAttachReadiness {
        id: u64,
        readiness: Box<dyn ReadinessSink>,
    },
    CloseTcpStream(u64),
    // TCP Listener
    OpenTcpListener {
        family: u32,
        readiness: Box<dyn ReadinessSink>,
        reply: oneshot::Sender<Result<u64, i64>>,
    },
    TcpListenerBind {
        id: u64,
        addr: SocketAddrRepr,
        reply: oneshot::Sender<Result<SocketAddrRepr, i64>>,
    },
    TcpListenerListen {
        id: u64,
        backlog: u32,
        reply: oneshot::Sender<Result<(), i64>>,
    },
    TcpListenerAccept {
        id: u64,
        flags: u32,
        reply: oneshot::Sender<Result<TcpAcceptReply, i64>>,
    },
    TcpListenerLocalAddr {
        id: u64,
        reply: oneshot::Sender<Result<SocketAddrRepr, i64>>,
    },
    TcpListenerSetOption {
        id: u64,
        option_id: u32,
        value: u64,
        reply: oneshot::Sender<Result<(), i64>>,
    },
    CloseTcpListener(u64),
    // UDP Socket
    OpenUdpSocket {
        family: u32,
        readiness: Box<dyn ReadinessSink>,
        reply: oneshot::Sender<Result<u64, i64>>,
    },
    UdpBind {
        id: u64,
        addr: SocketAddrRepr,
        reply: oneshot::Sender<Result<SocketAddrRepr, i64>>,
    },
    UdpConnect {
        id: u64,
        remote: SocketAddrRepr,
        reply: oneshot::Sender<Result<SocketAddrRepr, i64>>,
    },
    UdpSendTo {
        id: u64,
        remote: SocketAddrRepr,
        data: Vec<u8>,
        reply: oneshot::Sender<Result<(usize, u32), i64>>,
    },
    UdpRecvFrom {
        id: u64,
        max_len: usize,
        flags: u32,
        reply: oneshot::Sender<Result<UdpRecvReply, i64>>,
    },
    UdpLocalAddr {
        id: u64,
        reply: oneshot::Sender<Result<SocketAddrRepr, i64>>,
    },
    UdpPeerAddr {
        id: u64,
        reply: oneshot::Sender<Result<SocketAddrRepr, i64>>,
    },
    UdpSetOption {
        id: u64,
        option_id: u32,
        value: u64,
        reply: oneshot::Sender<Result<(), i64>>,
    },
    CloseUdpSocket(u64),
}

async fn respond_err(request: Request, code: i64) {
    let resp = Response::error(&request, code);
    let _ = request.respond(resp).await;
}

struct NetStackServer {
    cmd_tx: mpsc::Sender<CoreCommand>,
    resources: Arc<Mutex<BTreeMap<u64, ResourceKind>>>,
}

impl NetStackServer {
    fn reap_closed(&self, server: &mut Server) {
        let closed = server.take_closed_resources();
        if closed.is_empty() {
            return;
        }
        let mut to_close = Vec::new();
        if let Ok(mut map) = self.resources.lock() {
            for desc in closed {
                if let Some(kind) = map.remove(&desc.resource_id) {
                    to_close.push(kind);
                }
            }
        }
        for kind in to_close {
            let cmd = match kind {
                ResourceKind::TcpStream(id) => CoreCommand::CloseTcpStream(id),
                ResourceKind::TcpListener(id) => CoreCommand::CloseTcpListener(id),
                ResourceKind::UdpSocket(id) => CoreCommand::CloseUdpSocket(id),
            };
            let _ = self.cmd_tx.try_send(cmd);
        }
    }

    fn lookup_resource(&self, request: &Request) -> Option<ResourceKind> {
        let rid = request.target?.resource_id;
        self.resources.lock().ok()?.get(&rid).copied()
    }
}

struct SyncCtx<'a> {
    server: &'a mut Server,
    cmd_tx: mpsc::Sender<CoreCommand>,
    resources: Arc<Mutex<BTreeMap<u64, ResourceKind>>>,
    socket_id: u64,
}

struct SyncNetStackHandler;

impl net_stack::NetStackServiceKitHandler<SyncCtx<'_>> for SyncNetStackHandler {
    type Resource = EndpointResource;

    async fn open_tcp_stream<'s>(
        &'s mut self,
        ctx: &mut SyncCtx<'_>,
        value: net_stack::open_tcp_stream_request,
    ) -> Result<RpcMethodReply<net_stack::open_tcp_stream_response, Self::Resource>, RpcOutcome>
    {
        let (readiness, rx_client, tx_client) =
            EventFdReadiness::create_pair(true).map_err(failure)?;
        let tx_client = tx_client.ok_or_else(|| failure(ENOMEM))?;
        let (reply_tx, reply_rx) = oneshot::channel();
        ctx.cmd_tx
            .send(CoreCommand::OpenTcpStream {
                family: value.family,
                readiness: Box::new(readiness),
                reply: reply_tx,
            })
            .await
            .map_err(|_| failure(EIO))?;
        let stream_id = reply_rx.await.map_err(|_| failure(EIO))?.map_err(failure)?;
        let endpoint = ctx
            .server
            .create_endpoint(
                &tcp_stream::protocol_descriptor(),
                sys::BINDING_CLIENT_END,
                tcp_stream::PROTOCOL_SCOPE,
                tcp_stream::PROTOCOL_RIGHTS,
                tcp_stream::validate_request_transport_resources,
            )
            .map_err(|_| failure(ENOMEM))?;
        let rid = endpoint.descriptor().resource_id;
        if let Ok(mut map) = ctx.resources.lock() {
            map.insert(rid, ResourceKind::TcpStream(stream_id));
        }
        let rx_res = EndpointResource::from_raw_channel(rx_client).map_err(|_| failure(EIO))?;
        let tx_res = EndpointResource::from_raw_channel(tx_client).map_err(|_| failure(EIO))?;
        let mut reply = RpcMethodReply::new(net_stack::open_tcp_stream_response {
            stream: ResourceSlot::new(0).ok_or_else(|| failure(EIO))?,
            rx_event: ResourceSlot::new(1).ok_or_else(|| failure(EIO))?,
            tx_event: ResourceSlot::new(2).ok_or_else(|| failure(EIO))?,
        });
        reply.resources.push(endpoint);
        reply.resources.push(rx_res);
        reply.resources.push(tx_res);
        Ok(reply)
    }

    async fn open_tcp_listener<'s>(
        &'s mut self,
        ctx: &mut SyncCtx<'_>,
        value: net_stack::open_tcp_listener_request,
    ) -> Result<RpcMethodReply<net_stack::open_tcp_listener_response, Self::Resource>, RpcOutcome>
    {
        let (readiness, rx_client, _) = EventFdReadiness::create_pair(false).map_err(failure)?;
        let (reply_tx, reply_rx) = oneshot::channel();
        ctx.cmd_tx
            .send(CoreCommand::OpenTcpListener {
                family: value.family,
                readiness: Box::new(readiness),
                reply: reply_tx,
            })
            .await
            .map_err(|_| failure(EIO))?;
        let lid = reply_rx.await.map_err(|_| failure(EIO))?.map_err(failure)?;
        let endpoint = ctx
            .server
            .create_endpoint(
                &tcp_listener::protocol_descriptor(),
                sys::BINDING_CLIENT_END,
                tcp_listener::PROTOCOL_SCOPE,
                tcp_listener::PROTOCOL_RIGHTS,
                tcp_listener::validate_request_transport_resources,
            )
            .map_err(|_| failure(ENOMEM))?;
        let rid = endpoint.descriptor().resource_id;
        if let Ok(mut map) = ctx.resources.lock() {
            map.insert(rid, ResourceKind::TcpListener(lid));
        }
        let rx_res = EndpointResource::from_raw_channel(rx_client).map_err(|_| failure(EIO))?;
        let mut reply = RpcMethodReply::new(net_stack::open_tcp_listener_response {
            listener: ResourceSlot::new(0).ok_or_else(|| failure(EIO))?,
            rx_event: ResourceSlot::new(1).ok_or_else(|| failure(EIO))?,
        });
        reply.resources.push(endpoint);
        reply.resources.push(rx_res);
        Ok(reply)
    }

    async fn open_udp_socket<'s>(
        &'s mut self,
        ctx: &mut SyncCtx<'_>,
        value: net_stack::open_udp_socket_request,
    ) -> Result<RpcMethodReply<net_stack::open_udp_socket_response, Self::Resource>, RpcOutcome>
    {
        let (readiness, rx_client, tx_client) =
            EventFdReadiness::create_pair(true).map_err(failure)?;
        let tx_client = tx_client.ok_or_else(|| failure(ENOMEM))?;
        let (reply_tx, reply_rx) = oneshot::channel();
        ctx.cmd_tx
            .send(CoreCommand::OpenUdpSocket {
                family: value.family,
                readiness: Box::new(readiness),
                reply: reply_tx,
            })
            .await
            .map_err(|_| failure(EIO))?;
        let uid = reply_rx.await.map_err(|_| failure(EIO))?.map_err(failure)?;
        let endpoint = ctx
            .server
            .create_endpoint(
                &udp_socket::protocol_descriptor(),
                sys::BINDING_CLIENT_END,
                udp_socket::PROTOCOL_SCOPE,
                udp_socket::PROTOCOL_RIGHTS,
                udp_socket::validate_request_transport_resources,
            )
            .map_err(|_| failure(ENOMEM))?;
        let rid = endpoint.descriptor().resource_id;
        if let Ok(mut map) = ctx.resources.lock() {
            map.insert(rid, ResourceKind::UdpSocket(uid));
        }
        let rx_res = EndpointResource::from_raw_channel(rx_client).map_err(|_| failure(EIO))?;
        let tx_res = EndpointResource::from_raw_channel(tx_client).map_err(|_| failure(EIO))?;
        let mut reply = RpcMethodReply::new(net_stack::open_udp_socket_response {
            socket: ResourceSlot::new(0).ok_or_else(|| failure(EIO))?,
            rx_event: ResourceSlot::new(1).ok_or_else(|| failure(EIO))?,
            tx_event: ResourceSlot::new(2).ok_or_else(|| failure(EIO))?,
        });
        reply.resources.push(endpoint);
        reply.resources.push(rx_res);
        reply.resources.push(tx_res);
        Ok(reply)
    }

    async fn ping<'s>(
        &'s mut self,
        _ctx: &mut SyncCtx<'_>,
        _value: net_stack::ping_request,
    ) -> Result<RpcMethodReply<net_stack::ping_response, Self::Resource>, RpcOutcome> {
        Err(failure(EINVAL))
    }

    async fn resolve_host<'s>(
        &'s mut self,
        _ctx: &mut SyncCtx<'_>,
        _value: net_stack::resolve_host_request<'_>,
    ) -> Result<RpcMethodReply<net_stack::resolve_host_response, Self::Resource>, RpcOutcome> {
        Err(failure(EINVAL))
    }
}

struct SyncListenerHandler;

impl tcp_listener::TcpListenerServiceKitHandler<SyncCtx<'_>> for SyncListenerHandler {
    type Resource = EndpointResource;

    async fn bind<'s>(
        &'s mut self,
        ctx: &mut SyncCtx<'_>,
        value: tcp_listener::bind_request,
    ) -> Result<RpcMethodReply<tcp_listener::bind_response, Self::Resource>, RpcOutcome> {
        let (reply_tx, reply_rx) = oneshot::channel();
        ctx.cmd_tx
            .send(CoreCommand::TcpListenerBind {
                id: ctx.socket_id,
                addr: value.addr.into(),
                reply: reply_tx,
            })
            .await
            .map_err(|_| failure(EIO))?;
        let bound = reply_rx.await.map_err(|_| failure(EIO))?.map_err(failure)?;
        Ok(RpcMethodReply::new(tcp_listener::bind_response {
            bound_addr: bound.into(),
        }))
    }

    async fn listen<'s>(
        &'s mut self,
        ctx: &mut SyncCtx<'_>,
        value: tcp_listener::listen_request,
    ) -> Result<RpcMethodReply<tcp_listener::listen_response, Self::Resource>, RpcOutcome> {
        let (reply_tx, reply_rx) = oneshot::channel();
        ctx.cmd_tx
            .send(CoreCommand::TcpListenerListen {
                id: ctx.socket_id,
                backlog: value.backlog,
                reply: reply_tx,
            })
            .await
            .map_err(|_| failure(EIO))?;
        reply_rx.await.map_err(|_| failure(EIO))?.map_err(failure)?;
        Ok(RpcMethodReply::new(tcp_listener::listen_response {}))
    }

    async fn accept<'s>(
        &'s mut self,
        _ctx: &mut SyncCtx<'_>,
        _value: tcp_listener::accept_request,
    ) -> Result<RpcMethodReply<tcp_listener::accept_response, Self::Resource>, RpcOutcome> {
        Err(failure(EINVAL))
    }

    async fn local_addr<'s>(
        &'s mut self,
        ctx: &mut SyncCtx<'_>,
        _value: tcp_listener::local_addr_request,
    ) -> Result<RpcMethodReply<tcp_listener::local_addr_response, Self::Resource>, RpcOutcome> {
        let (reply_tx, reply_rx) = oneshot::channel();
        ctx.cmd_tx
            .send(CoreCommand::TcpListenerLocalAddr {
                id: ctx.socket_id,
                reply: reply_tx,
            })
            .await
            .map_err(|_| failure(EIO))?;
        let addr = reply_rx.await.map_err(|_| failure(EIO))?.map_err(failure)?;
        Ok(RpcMethodReply::new(tcp_listener::local_addr_response {
            addr: addr.into(),
        }))
    }

    async fn set_option<'s>(
        &'s mut self,
        ctx: &mut SyncCtx<'_>,
        value: tcp_listener::set_option_request,
    ) -> Result<RpcMethodReply<tcp_listener::set_option_response, Self::Resource>, RpcOutcome> {
        let (reply_tx, reply_rx) = oneshot::channel();
        ctx.cmd_tx
            .send(CoreCommand::TcpListenerSetOption {
                id: ctx.socket_id,
                option_id: value.option_id,
                value: value.value,
                reply: reply_tx,
            })
            .await
            .map_err(|_| failure(EIO))?;
        reply_rx.await.map_err(|_| failure(EIO))?.map_err(failure)?;
        Ok(RpcMethodReply::new(tcp_listener::set_option_response {}))
    }
}

struct SyncStreamHandler;

impl tcp_stream::TcpStreamServiceKitHandler<SyncCtx<'_>> for SyncStreamHandler {
    type Resource = EndpointResource;

    async fn connect<'s>(
        &'s mut self,
        _ctx: &mut SyncCtx<'_>,
        _value: tcp_stream::connect_request,
    ) -> Result<RpcMethodReply<tcp_stream::connect_response, Self::Resource>, RpcOutcome> {
        Err(failure(EINVAL))
    }

    async fn read<'s>(
        &'s mut self,
        _ctx: &mut SyncCtx<'_>,
        _value: tcp_stream::read_request,
    ) -> Result<RpcMethodReply<tcp_stream::read_response, Self::Resource>, RpcOutcome> {
        Err(failure(EINVAL))
    }

    async fn write<'s>(
        &'s mut self,
        _ctx: &mut SyncCtx<'_>,
        _value: tcp_stream::write_request,
    ) -> Result<RpcMethodReply<tcp_stream::write_response, Self::Resource>, RpcOutcome> {
        Err(failure(EINVAL))
    }

    async fn shutdown<'s>(
        &'s mut self,
        ctx: &mut SyncCtx<'_>,
        value: tcp_stream::shutdown_request,
    ) -> Result<RpcMethodReply<tcp_stream::shutdown_response, Self::Resource>, RpcOutcome> {
        let (reply_tx, reply_rx) = oneshot::channel();
        ctx.cmd_tx
            .send(CoreCommand::TcpShutdown {
                id: ctx.socket_id,
                how: value.how,
                reply: reply_tx,
            })
            .await
            .map_err(|_| failure(EIO))?;
        reply_rx.await.map_err(|_| failure(EIO))?.map_err(failure)?;
        Ok(RpcMethodReply::new(tcp_stream::shutdown_response {}))
    }

    async fn local_addr<'s>(
        &'s mut self,
        ctx: &mut SyncCtx<'_>,
        _value: tcp_stream::local_addr_request,
    ) -> Result<RpcMethodReply<tcp_stream::local_addr_response, Self::Resource>, RpcOutcome> {
        let (reply_tx, reply_rx) = oneshot::channel();
        ctx.cmd_tx
            .send(CoreCommand::TcpLocalAddr {
                id: ctx.socket_id,
                reply: reply_tx,
            })
            .await
            .map_err(|_| failure(EIO))?;
        let addr = reply_rx.await.map_err(|_| failure(EIO))?.map_err(failure)?;
        Ok(RpcMethodReply::new(tcp_stream::local_addr_response {
            addr: addr.into(),
        }))
    }

    async fn peer_addr<'s>(
        &'s mut self,
        ctx: &mut SyncCtx<'_>,
        _value: tcp_stream::peer_addr_request,
    ) -> Result<RpcMethodReply<tcp_stream::peer_addr_response, Self::Resource>, RpcOutcome> {
        let (reply_tx, reply_rx) = oneshot::channel();
        ctx.cmd_tx
            .send(CoreCommand::TcpPeerAddr {
                id: ctx.socket_id,
                reply: reply_tx,
            })
            .await
            .map_err(|_| failure(EIO))?;
        let addr = reply_rx.await.map_err(|_| failure(EIO))?.map_err(failure)?;
        Ok(RpcMethodReply::new(tcp_stream::peer_addr_response {
            addr: addr.into(),
        }))
    }

    async fn get_error<'s>(
        &'s mut self,
        ctx: &mut SyncCtx<'_>,
        _value: tcp_stream::get_error_request,
    ) -> Result<RpcMethodReply<tcp_stream::get_error_response, Self::Resource>, RpcOutcome> {
        let (reply_tx, reply_rx) = oneshot::channel();
        ctx.cmd_tx
            .send(CoreCommand::TcpGetError {
                id: ctx.socket_id,
                reply: reply_tx,
            })
            .await
            .map_err(|_| failure(EIO))?;
        let error_code = reply_rx.await.map_err(|_| failure(EIO))?;
        Ok(RpcMethodReply::new(tcp_stream::get_error_response {
            error_code,
        }))
    }

    async fn set_option<'s>(
        &'s mut self,
        ctx: &mut SyncCtx<'_>,
        value: tcp_stream::set_option_request,
    ) -> Result<RpcMethodReply<tcp_stream::set_option_response, Self::Resource>, RpcOutcome> {
        let (reply_tx, reply_rx) = oneshot::channel();
        ctx.cmd_tx
            .send(CoreCommand::TcpSetOption {
                id: ctx.socket_id,
                option_id: value.option_id,
                value: value.value,
                reply: reply_tx,
            })
            .await
            .map_err(|_| failure(EIO))?;
        reply_rx.await.map_err(|_| failure(EIO))?.map_err(failure)?;
        Ok(RpcMethodReply::new(tcp_stream::set_option_response {}))
    }
}

struct SyncUdpHandler;

impl udp_socket::UdpSocketServiceKitHandler<SyncCtx<'_>> for SyncUdpHandler {
    type Resource = EndpointResource;

    async fn bind<'s>(
        &'s mut self,
        ctx: &mut SyncCtx<'_>,
        value: udp_socket::bind_request,
    ) -> Result<RpcMethodReply<udp_socket::bind_response, Self::Resource>, RpcOutcome> {
        let (reply_tx, reply_rx) = oneshot::channel();
        ctx.cmd_tx
            .send(CoreCommand::UdpBind {
                id: ctx.socket_id,
                addr: value.addr.into(),
                reply: reply_tx,
            })
            .await
            .map_err(|_| failure(EIO))?;
        let bound = reply_rx.await.map_err(|_| failure(EIO))?.map_err(failure)?;
        Ok(RpcMethodReply::new(udp_socket::bind_response {
            bound_addr: bound.into(),
        }))
    }

    async fn connect<'s>(
        &'s mut self,
        ctx: &mut SyncCtx<'_>,
        value: udp_socket::connect_request,
    ) -> Result<RpcMethodReply<udp_socket::connect_response, Self::Resource>, RpcOutcome> {
        let (reply_tx, reply_rx) = oneshot::channel();
        ctx.cmd_tx
            .send(CoreCommand::UdpConnect {
                id: ctx.socket_id,
                remote: value.remote_addr.into(),
                reply: reply_tx,
            })
            .await
            .map_err(|_| failure(EIO))?;
        let local = reply_rx.await.map_err(|_| failure(EIO))?.map_err(failure)?;
        Ok(RpcMethodReply::new(udp_socket::connect_response {
            local_addr: local.into(),
        }))
    }

    async fn send_to<'s>(
        &'s mut self,
        _ctx: &mut SyncCtx<'_>,
        _value: udp_socket::send_to_request,
    ) -> Result<RpcMethodReply<udp_socket::send_to_response, Self::Resource>, RpcOutcome> {
        Err(failure(EINVAL))
    }

    async fn recv_from<'s>(
        &'s mut self,
        _ctx: &mut SyncCtx<'_>,
        _value: udp_socket::recv_from_request,
    ) -> Result<RpcMethodReply<udp_socket::recv_from_response, Self::Resource>, RpcOutcome> {
        Err(failure(EINVAL))
    }

    async fn local_addr<'s>(
        &'s mut self,
        ctx: &mut SyncCtx<'_>,
        _value: udp_socket::local_addr_request,
    ) -> Result<RpcMethodReply<udp_socket::local_addr_response, Self::Resource>, RpcOutcome> {
        let (reply_tx, reply_rx) = oneshot::channel();
        ctx.cmd_tx
            .send(CoreCommand::UdpLocalAddr {
                id: ctx.socket_id,
                reply: reply_tx,
            })
            .await
            .map_err(|_| failure(EIO))?;
        let addr = reply_rx.await.map_err(|_| failure(EIO))?.map_err(failure)?;
        Ok(RpcMethodReply::new(udp_socket::local_addr_response {
            addr: addr.into(),
        }))
    }

    async fn peer_addr<'s>(
        &'s mut self,
        ctx: &mut SyncCtx<'_>,
        _value: udp_socket::peer_addr_request,
    ) -> Result<RpcMethodReply<udp_socket::peer_addr_response, Self::Resource>, RpcOutcome> {
        let (reply_tx, reply_rx) = oneshot::channel();
        ctx.cmd_tx
            .send(CoreCommand::UdpPeerAddr {
                id: ctx.socket_id,
                reply: reply_tx,
            })
            .await
            .map_err(|_| failure(EIO))?;
        let addr = reply_rx.await.map_err(|_| failure(EIO))?.map_err(failure)?;
        Ok(RpcMethodReply::new(udp_socket::peer_addr_response {
            addr: addr.into(),
        }))
    }

    async fn set_option<'s>(
        &'s mut self,
        ctx: &mut SyncCtx<'_>,
        value: udp_socket::set_option_request,
    ) -> Result<RpcMethodReply<udp_socket::set_option_response, Self::Resource>, RpcOutcome> {
        let (reply_tx, reply_rx) = oneshot::channel();
        ctx.cmd_tx
            .send(CoreCommand::UdpSetOption {
                id: ctx.socket_id,
                option_id: value.option_id,
                value: value.value,
                reply: reply_tx,
            })
            .await
            .map_err(|_| failure(EIO))?;
        reply_rx.await.map_err(|_| failure(EIO))?.map_err(failure)?;
        Ok(RpcMethodReply::new(udp_socket::set_option_response {}))
    }
}

impl ServeHandler for NetStackServer {
    async fn handle(&mut self, server: &mut Server, request: Request) {
        self.reap_closed(server);

        // Async/blocking methods are spawned onto dedicated Tokio tasks so one blocked
        // client (e.g. accept/read/ping) never stalls the Server receive loop.
        if request.protocol_uuid == net_stack::PROTOCOL_UUID
            && request.method_id == net_stack::METHOD_PING
        {
            let Ok(value) = net_stack::decode_ping_request(&request.payload) else {
                respond_err(request, EINVAL).await;
                return;
            };
            let cmd_tx = self.cmd_tx.clone();
            tokio::spawn(async move {
                let (reply_tx, reply_rx) = oneshot::channel();
                if cmd_tx
                    .send(CoreCommand::Ping {
                        target: value.target.into(),
                        seq: value.seq,
                        timeout_ms: value.timeout_ms,
                        payload_len: value.payload_len,
                        reply: reply_tx,
                    })
                    .await
                    .is_err()
                {
                    respond_err(request, EIO).await;
                    return;
                }
                match reply_rx.await {
                    Ok(Ok(res)) => {
                        let resp_val = net_stack::ping_response {
                            responder: res.responder.into(),
                            rtt_us: res.rtt_us,
                            ttl: res.ttl,
                            reply_bytes: res.reply_bytes,
                        };
                        let mut wire = [0u8; net_stack::PING_RESPONSE_HEADER_BYTES + 64];
                        if let Ok(len) = net_stack::encode_ping_response(&resp_val, &mut wire) {
                            let resp = Response::success(&request, wire[..len].to_vec());
                            let _ = request.respond(resp).await;
                        } else {
                            respond_err(request, EIO).await;
                        }
                    }
                    Ok(Err(code)) => respond_err(request, code).await,
                    Err(_) => respond_err(request, EIO).await,
                }
            });
            return;
        }

        if request.protocol_uuid == net_stack::PROTOCOL_UUID
            && request.method_id == net_stack::METHOD_RESOLVE_HOST
        {
            let Ok(value) = net_stack::decode_resolve_host_request(&request.payload) else {
                respond_err(request, EINVAL).await;
                return;
            };
            let Ok(hostname) = core::str::from_utf8(value.hostname).map(|s| s.to_string()) else {
                respond_err(request, EINVAL).await;
                return;
            };
            let family_hint = value.family_hint;
            let timeout_ms = value.timeout_ms;
            let cmd_tx = self.cmd_tx.clone();
            tokio::spawn(async move {
                let (reply_tx, reply_rx) = oneshot::channel();
                if cmd_tx
                    .send(CoreCommand::ResolveHost {
                        hostname,
                        family_hint,
                        timeout_ms,
                        reply: reply_tx,
                    })
                    .await
                    .is_err()
                {
                    respond_err(request, EIO).await;
                    return;
                }
                match reply_rx.await {
                    Ok(Ok(res)) => {
                        let mut addrs = [net_stack::NetIpAddr::default(); 8];
                        let count = res.addrs.len().min(8);
                        for (dst, src) in addrs.iter_mut().zip(res.addrs.into_iter().take(count)) {
                            *dst = src.into();
                        }
                        let resp_val = net_stack::resolve_host_response {
                            count: count as u32,
                            addrs,
                            ttl_secs: res.ttl_secs,
                        };
                        let mut wire = [0u8; net_stack::RESOLVE_HOST_RESPONSE_HEADER_BYTES + 256];
                        if let Ok(len) =
                            net_stack::encode_resolve_host_response(&resp_val, &mut wire)
                        {
                            let resp = Response::success(&request, wire[..len].to_vec());
                            let _ = request.respond(resp).await;
                        } else {
                            respond_err(request, EIO).await;
                        }
                    }
                    Ok(Err(code)) => respond_err(request, code).await,
                    Err(_) => respond_err(request, EIO).await,
                }
            });
            return;
        }

        // TcpListener.accept (blocking or nonblocking; creates child TcpStream endpoint upfront).
        if request.protocol_uuid == tcp_listener::PROTOCOL_UUID
            && request.method_id == tcp_listener::METHOD_ACCEPT
        {
            let Some(ResourceKind::TcpListener(lid)) = self.lookup_resource(&request) else {
                respond_err(request, EINVAL).await;
                return;
            };
            let Ok(value) = tcp_listener::decode_accept_request(&request.payload) else {
                respond_err(request, EINVAL).await;
                return;
            };
            let Ok(endpoint) = server.create_endpoint(
                &tcp_stream::protocol_descriptor(),
                sys::BINDING_CLIENT_END,
                tcp_stream::PROTOCOL_SCOPE,
                tcp_stream::PROTOCOL_RIGHTS,
                tcp_stream::validate_request_transport_resources,
            ) else {
                respond_err(request, ENOMEM).await;
                return;
            };
            let rid = endpoint.descriptor().resource_id;
            let cmd_tx = self.cmd_tx.clone();
            let resources_map = Arc::clone(&self.resources);
            let flags = value.flags;
            tokio::spawn(async move {
                let (reply_tx, reply_rx) = oneshot::channel();
                if cmd_tx
                    .send(CoreCommand::TcpListenerAccept {
                        id: lid,
                        flags,
                        reply: reply_tx,
                    })
                    .await
                    .is_err()
                {
                    respond_err(request, EIO).await;
                    return;
                }
                match reply_rx.await {
                    Ok(Ok(accepted)) => {
                        let Ok((readiness, rx_client, Some(tx_client))) =
                            EventFdReadiness::create_pair(true)
                        else {
                            let _ = cmd_tx
                                .send(CoreCommand::CloseTcpStream(accepted.stream_id))
                                .await;
                            respond_err(request, ENOMEM).await;
                            return;
                        };
                        let Ok(rx_res) = EndpointResource::from_raw_channel(rx_client) else {
                            let _ = cmd_tx
                                .send(CoreCommand::CloseTcpStream(accepted.stream_id))
                                .await;
                            respond_err(request, EIO).await;
                            return;
                        };
                        let Ok(tx_res) = EndpointResource::from_raw_channel(tx_client) else {
                            let _ = cmd_tx
                                .send(CoreCommand::CloseTcpStream(accepted.stream_id))
                                .await;
                            respond_err(request, EIO).await;
                            return;
                        };
                        if let Ok(mut map) = resources_map.lock() {
                            map.insert(rid, ResourceKind::TcpStream(accepted.stream_id));
                        }
                        let _ = cmd_tx
                            .send(CoreCommand::TcpAttachReadiness {
                                id: accepted.stream_id,
                                readiness: Box::new(readiness),
                            })
                            .await;
                        let resp_val = tcp_listener::accept_response {
                            stream: ResourceSlot::new(0).unwrap(),
                            rx_event: ResourceSlot::new(1).unwrap(),
                            tx_event: ResourceSlot::new(2).unwrap(),
                            peer_addr: accepted.peer_addr.into(),
                            listener_ready_flags: accepted.listener_ready_flags,
                        };
                        let mut wire = [0u8; tcp_listener::ACCEPT_RESPONSE_HEADER_BYTES + 64];
                        if let Ok(len) = tcp_listener::encode_accept_response(&resp_val, &mut wire)
                        {
                            let mut resp = Response::success(&request, wire[..len].to_vec());
                            resp.push_resource(endpoint);
                            resp.push_resource(rx_res);
                            resp.push_resource(tx_res);
                            if request.respond(resp).await.is_err() {
                                if let Ok(mut map) = resources_map.lock() {
                                    map.remove(&rid);
                                }
                                let _ = cmd_tx
                                    .send(CoreCommand::CloseTcpStream(accepted.stream_id))
                                    .await;
                            }
                        } else {
                            if let Ok(mut map) = resources_map.lock() {
                                map.remove(&rid);
                            }
                            let _ = cmd_tx
                                .send(CoreCommand::CloseTcpStream(accepted.stream_id))
                                .await;
                            respond_err(request, EIO).await;
                        }
                    }
                    Ok(Err(code)) => respond_err(request, code).await,
                    Err(_) => respond_err(request, ECONNABORTED).await,
                }
            });
            return;
        }

        // TcpStream.connect / read / write
        if request.protocol_uuid == tcp_stream::PROTOCOL_UUID {
            let Some(ResourceKind::TcpStream(sid)) = self.lookup_resource(&request) else {
                respond_err(request, EINVAL).await;
                return;
            };
            match request.method_id {
                tcp_stream::METHOD_CONNECT => {
                    let Ok(value) = tcp_stream::decode_connect_request(&request.payload) else {
                        respond_err(request, EINVAL).await;
                        return;
                    };
                    let cmd_tx = self.cmd_tx.clone();
                    tokio::spawn(async move {
                        let (reply_tx, reply_rx) = oneshot::channel();
                        if cmd_tx
                            .send(CoreCommand::TcpConnect {
                                id: sid,
                                remote: value.remote_addr.into(),
                                flags: value.flags,
                                reply: reply_tx,
                            })
                            .await
                            .is_err()
                        {
                            respond_err(request, EIO).await;
                            return;
                        }
                        match reply_rx.await {
                            Ok(Ok(res)) => {
                                let resp_val = tcp_stream::connect_response {
                                    local_addr: res.local_addr.into(),
                                    ready_flags: res.ready_flags,
                                };
                                let mut wire =
                                    [0u8; tcp_stream::CONNECT_RESPONSE_HEADER_BYTES + 64];
                                if let Ok(len) =
                                    tcp_stream::encode_connect_response(&resp_val, &mut wire)
                                {
                                    let resp = Response::success(&request, wire[..len].to_vec());
                                    let _ = request.respond(resp).await;
                                } else {
                                    respond_err(request, EIO).await;
                                }
                            }
                            Ok(Err(code)) => respond_err(request, code).await,
                            Err(_) => respond_err(request, EIO).await,
                        }
                    });
                    return;
                }
                tcp_stream::METHOD_READ => {
                    let Ok(value) = tcp_stream::decode_read_request(&request.payload) else {
                        respond_err(request, EINVAL).await;
                        return;
                    };
                    let size = usize::try_from(value.size).unwrap_or(usize::MAX);
                    if size > 65536 {
                        respond_err(request, EINVAL).await;
                        return;
                    }
                    if !request.validate_memory(value.buffer, false) {
                        respond_err(request, EACCES).await;
                        return;
                    }
                    let cmd_tx = self.cmd_tx.clone();
                    tokio::spawn(async move {
                        let (reply_tx, reply_rx) = oneshot::channel();
                        if cmd_tx
                            .send(CoreCommand::TcpRead {
                                id: sid,
                                max_len: size,
                                flags: value.flags,
                                reply: reply_tx,
                            })
                            .await
                            .is_err()
                        {
                            respond_err(request, EIO).await;
                            return;
                        }
                        match reply_rx.await {
                            Ok(Ok(res)) => {
                                if !res.data.is_empty() {
                                    let write_res = request.with_write_memory(
                                        value.buffer,
                                        0,
                                        res.data.len(),
                                        |dst| {
                                            dst.copy_from_slice(&res.data);
                                            Ok::<(), i64>(())
                                        },
                                    );
                                    if !matches!(write_res, Ok(Ok(()))) {
                                        respond_err(request, EACCES).await;
                                        return;
                                    }
                                }
                                let resp_val = tcp_stream::read_response {
                                    count: res.data.len() as u64,
                                    ready_flags: res.ready_flags,
                                };
                                let mut wire = [0u8; tcp_stream::READ_RESPONSE_HEADER_BYTES + 32];
                                if let Ok(len) =
                                    tcp_stream::encode_read_response(&resp_val, &mut wire)
                                {
                                    let resp = Response::success(&request, wire[..len].to_vec());
                                    let _ = request.respond(resp).await;
                                } else {
                                    respond_err(request, EIO).await;
                                }
                            }
                            Ok(Err(code)) => respond_err(request, code).await,
                            Err(_) => respond_err(request, EIO).await,
                        }
                    });
                    return;
                }
                tcp_stream::METHOD_WRITE => {
                    let Ok(value) = tcp_stream::decode_write_request(&request.payload) else {
                        respond_err(request, EINVAL).await;
                        return;
                    };
                    let size = usize::try_from(value.size).unwrap_or(usize::MAX);
                    if size > 65536 {
                        respond_err(request, EINVAL).await;
                        return;
                    }
                    if !request.validate_memory(value.buffer, true) {
                        respond_err(request, EACCES).await;
                        return;
                    }
                    let mut data = vec![0u8; size];
                    if size > 0 {
                        let read_res = request.with_read_memory(value.buffer, 0, size, |src| {
                            data.copy_from_slice(src);
                            Ok::<(), i64>(())
                        });
                        if !matches!(read_res, Ok(Ok(()))) {
                            respond_err(request, EACCES).await;
                            return;
                        }
                    }
                    let cmd_tx = self.cmd_tx.clone();
                    tokio::spawn(async move {
                        let (reply_tx, reply_rx) = oneshot::channel();
                        if cmd_tx
                            .send(CoreCommand::TcpWrite {
                                id: sid,
                                data,
                                flags: value.flags,
                                reply: reply_tx,
                            })
                            .await
                            .is_err()
                        {
                            respond_err(request, EIO).await;
                            return;
                        }
                        match reply_rx.await {
                            Ok(Ok(res)) => {
                                let resp_val = tcp_stream::write_response {
                                    count: res.count as u64,
                                    ready_flags: res.ready_flags,
                                };
                                let mut wire = [0u8; tcp_stream::WRITE_RESPONSE_HEADER_BYTES + 32];
                                if let Ok(len) =
                                    tcp_stream::encode_write_response(&resp_val, &mut wire)
                                {
                                    let resp = Response::success(&request, wire[..len].to_vec());
                                    let _ = request.respond(resp).await;
                                } else {
                                    respond_err(request, EIO).await;
                                }
                            }
                            Ok(Err(code)) => respond_err(request, code).await,
                            Err(_) => respond_err(request, EIO).await,
                        }
                    });
                    return;
                }
                _ => {}
            }
        }

        // UdpSocket.send_to / recv_from
        if request.protocol_uuid == udp_socket::PROTOCOL_UUID {
            let Some(ResourceKind::UdpSocket(uid)) = self.lookup_resource(&request) else {
                respond_err(request, EINVAL).await;
                return;
            };
            match request.method_id {
                udp_socket::METHOD_SEND_TO => {
                    let Ok(value) = udp_socket::decode_send_to_request(&request.payload) else {
                        respond_err(request, EINVAL).await;
                        return;
                    };
                    let size = usize::try_from(value.size).unwrap_or(usize::MAX);
                    if size > 65536 {
                        respond_err(request, EINVAL).await;
                        return;
                    }
                    if !request.validate_memory(value.buffer, true) {
                        respond_err(request, EACCES).await;
                        return;
                    }
                    let mut data = vec![0u8; size];
                    if size > 0 {
                        let read_res = request.with_read_memory(value.buffer, 0, size, |src| {
                            data.copy_from_slice(src);
                            Ok::<(), i64>(())
                        });
                        if !matches!(read_res, Ok(Ok(()))) {
                            respond_err(request, EACCES).await;
                            return;
                        }
                    }
                    let cmd_tx = self.cmd_tx.clone();
                    tokio::spawn(async move {
                        let (reply_tx, reply_rx) = oneshot::channel();
                        if cmd_tx
                            .send(CoreCommand::UdpSendTo {
                                id: uid,
                                remote: value.remote_addr.into(),
                                data,
                                reply: reply_tx,
                            })
                            .await
                            .is_err()
                        {
                            respond_err(request, EIO).await;
                            return;
                        }
                        match reply_rx.await {
                            Ok(Ok((count, ready_flags))) => {
                                let resp_val = udp_socket::send_to_response {
                                    count: count as u64,
                                    ready_flags,
                                };
                                let mut wire =
                                    [0u8; udp_socket::SEND_TO_RESPONSE_HEADER_BYTES + 32];
                                if let Ok(len) =
                                    udp_socket::encode_send_to_response(&resp_val, &mut wire)
                                {
                                    let resp = Response::success(&request, wire[..len].to_vec());
                                    let _ = request.respond(resp).await;
                                } else {
                                    respond_err(request, EIO).await;
                                }
                            }
                            Ok(Err(code)) => respond_err(request, code).await,
                            Err(_) => respond_err(request, EIO).await,
                        }
                    });
                    return;
                }
                udp_socket::METHOD_RECV_FROM => {
                    let Ok(value) = udp_socket::decode_recv_from_request(&request.payload) else {
                        respond_err(request, EINVAL).await;
                        return;
                    };
                    let size = usize::try_from(value.size).unwrap_or(usize::MAX);
                    if size > 65536 {
                        respond_err(request, EINVAL).await;
                        return;
                    }
                    if !request.validate_memory(value.buffer, false) {
                        respond_err(request, EACCES).await;
                        return;
                    }
                    let cmd_tx = self.cmd_tx.clone();
                    tokio::spawn(async move {
                        let (reply_tx, reply_rx) = oneshot::channel();
                        if cmd_tx
                            .send(CoreCommand::UdpRecvFrom {
                                id: uid,
                                max_len: size,
                                flags: value.flags,
                                reply: reply_tx,
                            })
                            .await
                            .is_err()
                        {
                            respond_err(request, EIO).await;
                            return;
                        }
                        match reply_rx.await {
                            Ok(Ok(res)) => {
                                if !res.data.is_empty() {
                                    let write_res = request.with_write_memory(
                                        value.buffer,
                                        0,
                                        res.data.len(),
                                        |dst| {
                                            dst.copy_from_slice(&res.data);
                                            Ok::<(), i64>(())
                                        },
                                    );
                                    if !matches!(write_res, Ok(Ok(()))) {
                                        respond_err(request, EACCES).await;
                                        return;
                                    }
                                }
                                let resp_val = udp_socket::recv_from_response {
                                    count: res.data.len() as u64,
                                    peer_addr: res.peer_addr.into(),
                                    ready_flags: res.ready_flags,
                                };
                                let mut wire =
                                    [0u8; udp_socket::RECV_FROM_RESPONSE_HEADER_BYTES + 64];
                                if let Ok(len) =
                                    udp_socket::encode_recv_from_response(&resp_val, &mut wire)
                                {
                                    let resp = Response::success(&request, wire[..len].to_vec());
                                    let _ = request.respond(resp).await;
                                } else {
                                    respond_err(request, EIO).await;
                                }
                            }
                            Ok(Err(code)) => respond_err(request, code).await,
                            Err(_) => respond_err(request, EIO).await,
                        }
                    });
                    return;
                }
                _ => {}
            }
        }

        // Fast non-blocking control RPCs dispatched inline.
        let rpc = request.rpc_request();
        let socket_id = match self.lookup_resource(&request) {
            Some(ResourceKind::TcpStream(id))
            | Some(ResourceKind::TcpListener(id))
            | Some(ResourceKind::UdpSocket(id)) => id,
            None => 0,
        };
        let mut ctx = SyncCtx {
            server,
            cmd_tx: self.cmd_tx.clone(),
            resources: Arc::clone(&self.resources),
            socket_id,
        };
        let result = if request.protocol_uuid == net_stack::PROTOCOL_UUID {
            net_stack::dispatch_servicekit(&rpc, &mut ctx, &mut SyncNetStackHandler).await
        } else if request.protocol_uuid == tcp_listener::PROTOCOL_UUID {
            tcp_listener::dispatch_servicekit(&rpc, &mut ctx, &mut SyncListenerHandler).await
        } else if request.protocol_uuid == tcp_stream::PROTOCOL_UUID {
            tcp_stream::dispatch_servicekit(&rpc, &mut ctx, &mut SyncStreamHandler).await
        } else if request.protocol_uuid == udp_socket::PROTOCOL_UUID {
            udp_socket::dispatch_servicekit(&rpc, &mut ctx, &mut SyncUdpHandler).await
        } else {
            naos_idl::transport::RpcDispatchResult::failure(request.method_id, -95)
        };
        let _ = server.respond_dispatch(request, result).await;
    }
}

struct NetAdminHandler {
    cmd_tx: mpsc::Sender<CoreCommand>,
}

struct NetAdminServer {
    handler: NetAdminHandler,
}

impl ServeHandler for NetAdminServer {
    async fn handle(&mut self, server: &mut Server, request: Request) {
        let rpc = request.rpc_request();
        let mut ctx = ();
        let result = net_admin::dispatch_servicekit(&rpc, &mut ctx, &mut self.handler).await;
        let _ = server.respond_dispatch(request, result).await;
    }
}

impl net_admin::NetAdminServiceKitHandler<()> for NetAdminHandler {
    type Resource = EndpointResource;

    async fn list_interfaces<'s>(
        &'s mut self,
        _ctx: &mut (),
        _value: net_admin::list_interfaces_request,
    ) -> Result<RpcMethodReply<net_admin::list_interfaces_response, Self::Resource>, RpcOutcome> {
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(CoreCommand::ListInterfaces { reply })
            .await
            .map_err(|_| failure(EIO))?;
        let list = rx.await.map_err(|_| failure(EIO))?;
        let mut interfaces = [net_admin::NetInterfaceInfo::default(); 8];
        let count = list.len().min(8);
        for (dst, src) in interfaces.iter_mut().zip(list.iter().take(count)) {
            *dst = src.to_idl();
        }
        Ok(RpcMethodReply::new(net_admin::list_interfaces_response {
            count: count as u32,
            interfaces,
        }))
    }

    async fn set_ip_static<'s>(
        &'s mut self,
        _ctx: &mut (),
        value: net_admin::set_ip_static_request<'_>,
    ) -> Result<RpcMethodReply<net_admin::set_ip_static_response, Self::Resource>, RpcOutcome> {
        let iface_name = core::str::from_utf8(value.iface_name)
            .map_err(|_| failure(EINVAL))?
            .to_string();
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(CoreCommand::SetIpStatic {
                iface_name,
                addr: value.addr.into(),
                prefix_len: value.prefix_len,
                gateway: value.gateway.into(),
                reply,
            })
            .await
            .map_err(|_| failure(EIO))?;
        rx.await.map_err(|_| failure(EIO))?.map_err(failure)?;
        Ok(RpcMethodReply::new(net_admin::set_ip_static_response {}))
    }

    async fn set_dhcp<'s>(
        &'s mut self,
        _ctx: &mut (),
        value: net_admin::set_dhcp_request<'_>,
    ) -> Result<RpcMethodReply<net_admin::set_dhcp_response, Self::Resource>, RpcOutcome> {
        let iface_name = core::str::from_utf8(value.iface_name)
            .map_err(|_| failure(EINVAL))?
            .to_string();
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(CoreCommand::SetDhcp {
                iface_name,
                enabled: value.enabled != 0,
                reply,
            })
            .await
            .map_err(|_| failure(EIO))?;
        rx.await.map_err(|_| failure(EIO))?.map_err(failure)?;
        Ok(RpcMethodReply::new(net_admin::set_dhcp_response {}))
    }

    async fn get_dns_servers<'s>(
        &'s mut self,
        _ctx: &mut (),
        _value: net_admin::get_dns_servers_request,
    ) -> Result<RpcMethodReply<net_admin::get_dns_servers_response, Self::Resource>, RpcOutcome> {
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(CoreCommand::GetDnsServers { reply })
            .await
            .map_err(|_| failure(EIO))?;
        let (list, is_static) = rx.await.map_err(|_| failure(EIO))?;
        let mut servers = [net_admin::NetIpAddr::default(); 4];
        let count = list.len().min(4);
        for (dst, src) in servers.iter_mut().zip(list.into_iter().take(count)) {
            *dst = src.into();
        }
        Ok(RpcMethodReply::new(net_admin::get_dns_servers_response {
            count: count as u32,
            servers,
            is_static_override: u32::from(is_static),
        }))
    }

    async fn set_dns_servers<'s>(
        &'s mut self,
        _ctx: &mut (),
        value: net_admin::set_dns_servers_request,
    ) -> Result<RpcMethodReply<net_admin::set_dns_servers_response, Self::Resource>, RpcOutcome> {
        let count = (value.count as usize).min(4);
        let servers: Vec<IpAddrRepr> = value.servers[..count].iter().copied().map(Into::into).collect();
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(CoreCommand::SetDnsServers { servers, reply })
            .await
            .map_err(|_| failure(EIO))?;
        rx.await.map_err(|_| failure(EIO))?.map_err(failure)?;
        Ok(RpcMethodReply::new(net_admin::set_dns_servers_response {}))
    }

    async fn list_sockets<'s>(
        &'s mut self,
        _ctx: &mut (),
        value: net_admin::list_sockets_request,
    ) -> Result<RpcMethodReply<net_admin::list_sockets_response, Self::Resource>, RpcOutcome> {
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(CoreCommand::ListSockets {
                cursor: value.cursor,
                reply,
            })
            .await
            .map_err(|_| failure(EIO))?;
        let (list, next_cursor) = rx.await.map_err(|_| failure(EIO))?;
        let mut sockets = [net_admin::NetSocketInfo::default(); 32];
        let count = list.len().min(32);
        for (dst, src) in sockets.iter_mut().zip(list.iter().take(count)) {
            *dst = src.to_idl();
        }
        Ok(RpcMethodReply::new(net_admin::list_sockets_response {
            count: count as u32,
            next_cursor,
            sockets,
        }))
    }

    async fn get_metrics<'s>(
        &'s mut self,
        _ctx: &mut (),
        _value: net_admin::get_metrics_request,
    ) -> Result<RpcMethodReply<net_admin::get_metrics_response, Self::Resource>, RpcOutcome> {
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(CoreCommand::GetMetrics { reply })
            .await
            .map_err(|_| failure(EIO))?;
        let metrics = rx.await.map_err(|_| failure(EIO))?;
        Ok(RpcMethodReply::new(net_admin::get_metrics_response {
            value: metrics.to_idl(),
        }))
    }

    async fn set_iface_state<'s>(
        &'s mut self,
        _ctx: &mut (),
        value: net_admin::set_iface_state_request<'_>,
    ) -> Result<RpcMethodReply<net_admin::set_iface_state_response, Self::Resource>, RpcOutcome> {
        let iface_name = core::str::from_utf8(value.iface_name)
            .map_err(|_| failure(EINVAL))?
            .to_string();
        let up = match value.up {
            0 => Some(false),
            1 => Some(true),
            2 => None,
            _ => return Err(failure(EINVAL)),
        };
        let mtu = if value.mtu == 0 {
            None
        } else {
            Some(value.mtu)
        };
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(CoreCommand::SetIfaceState {
                iface_name,
                up,
                mtu,
                reply,
            })
            .await
            .map_err(|_| failure(EIO))?;
        rx.await.map_err(|_| failure(EIO))?.map_err(failure)?;
        Ok(RpcMethodReply::new(net_admin::set_iface_state_response {}))
    }

    async fn set_ipv6_autoconf<'s>(
        &'s mut self,
        _ctx: &mut (),
        value: net_admin::set_ipv6_autoconf_request<'_>,
    ) -> Result<RpcMethodReply<net_admin::set_ipv6_autoconf_response, Self::Resource>, RpcOutcome> {
        let iface_name = core::str::from_utf8(value.iface_name)
            .map_err(|_| failure(EINVAL))?
            .to_string();
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(CoreCommand::SetIpv6Autoconf {
                iface_name,
                slaac_enabled: value.slaac_enabled != 0,
                dhcpv6_enabled: value.dhcpv6_enabled != 0,
                reply,
            })
            .await
            .map_err(|_| failure(EIO))?;
        rx.await.map_err(|_| failure(EIO))?.map_err(failure)?;
        Ok(RpcMethodReply::new(net_admin::set_ipv6_autoconf_response {}))
    }

    async fn list_routes<'s>(
        &'s mut self,
        _ctx: &mut (),
        value: net_admin::list_routes_request,
    ) -> Result<RpcMethodReply<net_admin::list_routes_response, Self::Resource>, RpcOutcome> {
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(CoreCommand::ListRoutes {
                cursor: value.cursor,
                reply,
            })
            .await
            .map_err(|_| failure(EIO))?;
        let (list, next_cursor) = rx.await.map_err(|_| failure(EIO))?;
        let mut routes = [net_admin::NetRouteInfo::default(); 32];
        let count = list.len().min(32);
        for (dst, src) in routes.iter_mut().zip(list.into_iter().take(count)) {
            *dst = src;
        }
        Ok(RpcMethodReply::new(net_admin::list_routes_response {
            count: count as u32,
            next_cursor,
            routes,
        }))
    }

    async fn add_route<'s>(
        &'s mut self,
        _ctx: &mut (),
        value: net_admin::add_route_request<'_>,
    ) -> Result<RpcMethodReply<net_admin::add_route_response, Self::Resource>, RpcOutcome> {
        let iface_name = core::str::from_utf8(value.iface_name)
            .map_err(|_| failure(EINVAL))?
            .to_string();
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(CoreCommand::AddRoute {
                prefix: value.prefix.into(),
                prefix_len: value.prefix_len,
                next_hop: value.next_hop.into(),
                iface_name,
                metric: value.metric,
                reply,
            })
            .await
            .map_err(|_| failure(EIO))?;
        rx.await.map_err(|_| failure(EIO))?.map_err(failure)?;
        Ok(RpcMethodReply::new(net_admin::add_route_response {}))
    }

    async fn del_route<'s>(
        &'s mut self,
        _ctx: &mut (),
        value: net_admin::del_route_request<'_>,
    ) -> Result<RpcMethodReply<net_admin::del_route_response, Self::Resource>, RpcOutcome> {
        let iface_name = core::str::from_utf8(value.iface_name)
            .map_err(|_| failure(EINVAL))?
            .to_string();
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(CoreCommand::DelRoute {
                prefix: value.prefix.into(),
                prefix_len: value.prefix_len,
                iface_name,
                metric: value.metric,
                reply,
            })
            .await
            .map_err(|_| failure(EIO))?;
        rx.await.map_err(|_| failure(EIO))?.map_err(failure)?;
        Ok(RpcMethodReply::new(net_admin::del_route_response {}))
    }

    async fn get_forwarding<'s>(
        &'s mut self,
        _ctx: &mut (),
        _value: net_admin::get_forwarding_request,
    ) -> Result<RpcMethodReply<net_admin::get_forwarding_response, Self::Resource>, RpcOutcome> {
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(CoreCommand::GetForwarding { reply })
            .await
            .map_err(|_| failure(EIO))?;
        let (v4, v6) = rx.await.map_err(|_| failure(EIO))?;
        Ok(RpcMethodReply::new(net_admin::get_forwarding_response {
            ipv4_forwarding: u32::from(v4),
            ipv6_forwarding: u32::from(v6),
        }))
    }

    async fn set_forwarding<'s>(
        &'s mut self,
        _ctx: &mut (),
        value: net_admin::set_forwarding_request,
    ) -> Result<RpcMethodReply<net_admin::set_forwarding_response, Self::Resource>, RpcOutcome> {
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(CoreCommand::SetForwarding {
                ipv4: value.ipv4_forwarding != 0,
                ipv6: value.ipv6_forwarding != 0,
                reply,
            })
            .await
            .map_err(|_| failure(EIO))?;
        let _ = rx.await;
        Ok(RpcMethodReply::new(net_admin::set_forwarding_response {}))
    }
}

struct NetFirewallHandler {
    cmd_tx: mpsc::Sender<CoreCommand>,
}

struct NetFirewallServer {
    handler: NetFirewallHandler,
}

impl ServeHandler for NetFirewallServer {
    async fn handle(&mut self, server: &mut Server, request: Request) {
        let rpc = request.rpc_request();
        let mut ctx = ();
        let result = net_firewall::dispatch_servicekit(&rpc, &mut ctx, &mut self.handler).await;
        let _ = server.respond_dispatch(request, result).await;
    }
}

impl net_firewall::NetFirewallServiceKitHandler<()> for NetFirewallHandler {
    type Resource = EndpointResource;

    async fn get_chain_policies<'s>(
        &'s mut self,
        _ctx: &mut (),
        _value: net_firewall::get_chain_policies_request,
    ) -> Result<RpcMethodReply<net_firewall::get_chain_policies_response, Self::Resource>, RpcOutcome> {
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(CoreCommand::GetChainPolicies { reply })
            .await
            .map_err(|_| failure(EIO))?;
        let policies = rx.await.map_err(|_| failure(EIO))?;
        Ok(RpcMethodReply::new(
            net_firewall::get_chain_policies_response { policies },
        ))
    }

    async fn set_chain_policy<'s>(
        &'s mut self,
        _ctx: &mut (),
        value: net_firewall::set_chain_policy_request,
    ) -> Result<RpcMethodReply<net_firewall::set_chain_policy_response, Self::Resource>, RpcOutcome> {
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(CoreCommand::SetChainPolicy {
                chain: value.chain,
                action: value.action,
                reply,
            })
            .await
            .map_err(|_| failure(EIO))?;
        rx.await.map_err(|_| failure(EIO))?.map_err(failure)?;
        Ok(RpcMethodReply::new(net_firewall::set_chain_policy_response {}))
    }

    async fn list_fw_rules<'s>(
        &'s mut self,
        _ctx: &mut (),
        value: net_firewall::list_fw_rules_request,
    ) -> Result<RpcMethodReply<net_firewall::list_fw_rules_response, Self::Resource>, RpcOutcome> {
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(CoreCommand::ListFwRules {
                cursor: value.cursor,
                reply,
            })
            .await
            .map_err(|_| failure(EIO))?;
        let (list, next_cursor) = rx.await.map_err(|_| failure(EIO))?;
        let mut rules = [net_firewall::NetFwRule::default(); 16];
        let count = list.len().min(16);
        for (dst, src) in rules.iter_mut().zip(list.into_iter().take(count)) {
            *dst = src;
        }
        Ok(RpcMethodReply::new(net_firewall::list_fw_rules_response {
            count: count as u32,
            next_cursor,
            rules,
        }))
    }

    async fn add_fw_rule<'s>(
        &'s mut self,
        _ctx: &mut (),
        value: net_firewall::add_fw_rule_request,
    ) -> Result<RpcMethodReply<net_firewall::add_fw_rule_response, Self::Resource>, RpcOutcome> {
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(CoreCommand::AddFwRule {
                rule: value.rule,
                reply,
            })
            .await
            .map_err(|_| failure(EIO))?;
        let id = rx.await.map_err(|_| failure(EIO))?.map_err(failure)?;
        Ok(RpcMethodReply::new(net_firewall::add_fw_rule_response { id }))
    }

    async fn del_fw_rule<'s>(
        &'s mut self,
        _ctx: &mut (),
        value: net_firewall::del_fw_rule_request,
    ) -> Result<RpcMethodReply<net_firewall::del_fw_rule_response, Self::Resource>, RpcOutcome> {
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(CoreCommand::DelFwRule {
                id: value.id,
                reply,
            })
            .await
            .map_err(|_| failure(EIO))?;
        rx.await.map_err(|_| failure(EIO))?.map_err(failure)?;
        Ok(RpcMethodReply::new(net_firewall::del_fw_rule_response {}))
    }

    async fn flush_fw_rules<'s>(
        &'s mut self,
        _ctx: &mut (),
        value: net_firewall::flush_fw_rules_request,
    ) -> Result<RpcMethodReply<net_firewall::flush_fw_rules_response, Self::Resource>, RpcOutcome> {
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(CoreCommand::FlushFwRules {
                chain: value.chain,
                reply,
            })
            .await
            .map_err(|_| failure(EIO))?;
        rx.await.map_err(|_| failure(EIO))?.map_err(failure)?;
        Ok(RpcMethodReply::new(net_firewall::flush_fw_rules_response {}))
    }

    async fn list_nat_rules<'s>(
        &'s mut self,
        _ctx: &mut (),
        value: net_firewall::list_nat_rules_request,
    ) -> Result<RpcMethodReply<net_firewall::list_nat_rules_response, Self::Resource>, RpcOutcome> {
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(CoreCommand::ListNatRules {
                cursor: value.cursor,
                reply,
            })
            .await
            .map_err(|_| failure(EIO))?;
        let (list, next_cursor) = rx.await.map_err(|_| failure(EIO))?;
        let mut rules = [net_firewall::NetNatRule::default(); 16];
        let count = list.len().min(16);
        for (dst, src) in rules.iter_mut().zip(list.into_iter().take(count)) {
            *dst = src;
        }
        Ok(RpcMethodReply::new(net_firewall::list_nat_rules_response {
            count: count as u32,
            next_cursor,
            rules,
        }))
    }

    async fn add_nat_rule<'s>(
        &'s mut self,
        _ctx: &mut (),
        value: net_firewall::add_nat_rule_request,
    ) -> Result<RpcMethodReply<net_firewall::add_nat_rule_response, Self::Resource>, RpcOutcome> {
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(CoreCommand::AddNatRule {
                rule: value.rule,
                reply,
            })
            .await
            .map_err(|_| failure(EIO))?;
        let id = rx.await.map_err(|_| failure(EIO))?.map_err(failure)?;
        Ok(RpcMethodReply::new(net_firewall::add_nat_rule_response { id }))
    }

    async fn del_nat_rule<'s>(
        &'s mut self,
        _ctx: &mut (),
        value: net_firewall::del_nat_rule_request,
    ) -> Result<RpcMethodReply<net_firewall::del_nat_rule_response, Self::Resource>, RpcOutcome> {
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(CoreCommand::DelNatRule {
                id: value.id,
                reply,
            })
            .await
            .map_err(|_| failure(EIO))?;
        rx.await.map_err(|_| failure(EIO))?.map_err(failure)?;
        Ok(RpcMethodReply::new(net_firewall::del_nat_rule_response {}))
    }

    async fn list_conntrack<'s>(
        &'s mut self,
        _ctx: &mut (),
        value: net_firewall::list_conntrack_request,
    ) -> Result<RpcMethodReply<net_firewall::list_conntrack_response, Self::Resource>, RpcOutcome> {
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(CoreCommand::ListConntrack {
                cursor: value.cursor,
                reply,
            })
            .await
            .map_err(|_| failure(EIO))?;
        let (list, next_cursor) = rx.await.map_err(|_| failure(EIO))?;
        let mut entries = [net_firewall::NetConntrackEntry::default(); 16];
        let count = list.len().min(16);
        for (dst, src) in entries.iter_mut().zip(list.into_iter().take(count)) {
            *dst = src;
        }
        Ok(RpcMethodReply::new(net_firewall::list_conntrack_response {
            count: count as u32,
            next_cursor,
            entries,
        }))
    }

    async fn flush_conntrack<'s>(
        &'s mut self,
        _ctx: &mut (),
        _value: net_firewall::flush_conntrack_request,
    ) -> Result<RpcMethodReply<net_firewall::flush_conntrack_response, Self::Resource>, RpcOutcome> {
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(CoreCommand::FlushConntrack { reply })
            .await
            .map_err(|_| failure(EIO))?;
        let _ = rx.await;
        Ok(RpcMethodReply::new(net_firewall::flush_conntrack_response {}))
    }
}

async fn wait_readable(handle: sys::Handle) -> bool {
    servicekit::wait_ready_async(&[handle], None)
        .await
        .map(|ev| ev.readable)
        .unwrap_or(false)
}

async fn read_entropy_seed(directory: sys::Handle) -> u64 {
    let Ok(endpoint) = servicekit::connect_until(
        directory,
        URANDOM_URI,
        entropy_source::PROTOCOL_UUID,
        entropy_source::PROTOCOL_RIGHTS,
        entropy_source::PROTOCOL_REVISION,
        entropy_source::PROTOCOL_FEATURES,
        Duration::from_millis(500),
    )
    .await
    else {
        return 0x5a17_9c3e_d14f_2b83;
    };
    let Ok(buffer) = MemoryObject::new(64) else {
        return 0x5a17_9c3e_d14f_2b83;
    };
    let Ok(mapping) =
        buffer.map_all(sys::MEMORY_MAP_READ | sys::MEMORY_MAP_WRITE | sys::MEMORY_MAP_SHARED)
    else {
        return 0x5a17_9c3e_d14f_2b83;
    };
    let mut resources = ResourceTransferBuilder::new();
    let Ok(slot) = resources.push_duplicate(buffer.as_handle()) else {
        return 0x5a17_9c3e_d14f_2b83;
    };
    let mut wire = [0u8; entropy_source::READ_REQUEST_HEADER_BYTES];
    let Ok(mut call) = entropy_source::submit_read(
        &endpoint,
        &entropy_source::read_request {
            size: 8,
            buffer: slot,
        },
        resources,
        &mut wire,
        0,
    ) else {
        return 0x5a17_9c3e_d14f_2b83;
    };
    if !wait_readable(call.get()).await {
        return 0x5a17_9c3e_d14f_2b83;
    }
    let mut resp_wire = [0u8; entropy_source::READ_RESPONSE_HEADER_BYTES];
    if let Ok(reply) = entropy_source::take_read(&mut call, &mut resp_wire) {
        if reply.count >= 8 {
            let mut bytes = [0u8; 8];
            bytes.copy_from_slice(&mapping.as_slice()[..8]);
            return u64::from_le_bytes(bytes);
        }
    }
    0x5a17_9c3e_d14f_2b83
}

async fn open_network_device(directory: sys::Handle) -> Option<Arc<ProtocolClientEndpoint>> {
    let broker = servicekit::connect_until(
        directory,
        PCI_NET_URI,
        virtio_device_access::PROTOCOL_UUID,
        virtio_device_access::PROTOCOL_RIGHTS,
        virtio_device_access::PROTOCOL_REVISION,
        virtio_device_access::PROTOCOL_FEATURES,
        Duration::from_millis(500),
    )
    .await
    .ok()?;
    let mut open_wire = [0u8; virtio_device_access::OPEN_REQUEST_HEADER_BYTES];
    let mut open = virtio_device_access::submit_open(
        &broker,
        &virtio_device_access::open_request { index: 0 },
        ResourceTransferBuilder::new(),
        &mut open_wire,
        0,
    )
    .ok()?;
    if !wait_readable(open.get()).await {
        return None;
    }
    let (reply, mut resources) = virtio_device_access::take_open(
        &mut open,
        &mut [0u8; virtio_device_access::OPEN_RESPONSE_HEADER_BYTES],
    )
    .ok()?;
    let raw = resources.take(reply.endpoint)?.into_raw();
    Some(Arc::new(unsafe { ProtocolClientEndpoint::from_raw(raw) }))
}

async fn query_net_info(endpoint: &ProtocolClientEndpoint) -> Option<([u8; 6], usize, bool)> {
    let mut wire = [0u8; network_device::GET_INFO_REQUEST_HEADER_BYTES];
    let mut call = network_device::submit_get_info(
        endpoint,
        &network_device::get_info_request {},
        ResourceTransferBuilder::new(),
        &mut wire,
        0,
    )
    .ok()?;
    if !wait_readable(call.get()).await {
        return None;
    }
    let reply = network_device::take_get_info(
        &mut call,
        &mut [0u8; network_device::GET_INFO_RESPONSE_HEADER_BYTES],
    )
    .ok()?;
    Some((reply.mac, reply.mtu as usize, reply.link_up != 0))
}

async fn eth0_supervisor(directory: sys::Handle, cmd_tx: mpsc::Sender<CoreCommand>) {
    loop {
        let Some(endpoint) = open_network_device(directory).await else {
            tokio::time::sleep(Duration::from_millis(500)).await;
            continue;
        };
        let Some((mac, mtu, link_up)) = query_net_info(&endpoint).await else {
            tokio::time::sleep(Duration::from_millis(500)).await;
            continue;
        };
        let tx_endpoint = Arc::clone(&endpoint);

        log::info!(
            "netd: eth0 attached mac={:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x} mtu={} link_up={}",
            mac[0],
            mac[1],
            mac[2],
            mac[3],
            mac[4],
            mac[5],
            mtu,
            link_up
        );

        let (tx_sink, mut tx_rx) = mpsc::channel::<Vec<u8>>(64);
        if cmd_tx
            .send(CoreCommand::AttachEth0 {
                mac,
                mtu,
                link_up,
                tx_sink,
            })
            .await
            .is_err()
        {
            return;
        }

        let mut tx_task = tokio::spawn(async move {
            let Some(mut buf) = OwnedFrameBuffer::new(FRAME_BUF_SIZE) else {
                return;
            };
            let mut wire = [0u8; network_device::TRANSMIT_REQUEST_HEADER_BYTES];
            let mut resp_wire = [0u8; network_device::TRANSMIT_RESPONSE_HEADER_BYTES];
            while let Some(frame) = tx_rx.recv().await {
                if frame.len() > FRAME_BUF_SIZE {
                    continue;
                }
                buf.map.as_mut_slice()[..frame.len()].copy_from_slice(&frame);
                let mut resources = ResourceTransferBuilder::new();
                if let Ok(slot) = resources.push_duplicate(buf.mem.as_handle()) {
                    if let Ok(mut call) = network_device::submit_transmit(
                        &tx_endpoint,
                        &network_device::transmit_request {
                            size: frame.len() as u64,
                            buffer: slot,
                        },
                        resources,
                        &mut wire,
                        0,
                    ) {
                        if !wait_readable(call.get()).await {
                            break;
                        }
                        if network_device::take_transmit(&mut call, &mut resp_wire).is_err() {
                            break;
                        }
                    } else {
                        break;
                    }
                }
            }
        });

        let rx_cmd_tx = cmd_tx.clone();
        let mut rx_task = tokio::spawn(async move {
            let Some(buf) = OwnedFrameBuffer::new(FRAME_BUF_SIZE) else {
                return;
            };
            let mut wire = [0u8; network_device::RECEIVE_REQUEST_HEADER_BYTES];
            let mut resp_wire = [0u8; network_device::RECEIVE_RESPONSE_HEADER_BYTES];
            loop {
                let mut resources = ResourceTransferBuilder::new();
                let Ok(slot) = resources.push_duplicate(buf.mem.as_handle()) else {
                    break;
                };
                let Ok(mut call) = network_device::submit_receive(
                    &endpoint,
                    &network_device::receive_request {
                        size: FRAME_BUF_SIZE as u64,
                        flags: 0,
                        buffer: slot,
                    },
                    resources,
                    &mut wire,
                    0,
                ) else {
                    break;
                };
                if !wait_readable(call.get()).await {
                    break;
                }
                let Ok(reply) = network_device::take_receive(&mut call, &mut resp_wire) else {
                    break;
                };
                let count = (reply.count as usize).min(FRAME_BUF_SIZE);
                if count > 0 {
                    let frame = buf.map.as_slice()[..count].to_vec();
                    if rx_cmd_tx.send(CoreCommand::EthRxFrame(frame)).await.is_err() {
                        break;
                    }
                }
            }
        });

        tokio::select! {
            _ = &mut rx_task => {
                tx_task.abort();
            }
            _ = &mut tx_task => {
                rx_task.abort();
            }
        }
        log::warn!("netd: eth0 disconnected, detaching and retrying");
        if cmd_tx.send(CoreCommand::DetachEth0).await.is_err() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

fn sync_resolv_conf_tmpfs(servers: &[smoltcp::wire::Ipv4Address]) {
    let text = format_resolv_conf(servers);
    // Write to tmpfs (/tmp/resolv.conf) so DHCP leases never dirty persistent FAT32 rootfs.
    if let Err(err) = std::fs::write("/tmp/resolv.conf", text.as_bytes()) {
        log::debug!("netd: skipping /tmp/resolv.conf update: {err}");
    }
}

fn read_hosts_stamp() -> Option<(u64, Option<std::time::SystemTime>)> {
    let meta = std::fs::metadata("/etc/hosts").ok()?;
    Some((meta.len(), meta.modified().ok()))
}

async fn run_core_actor(mut core: NetCore, mut cmd_rx: mpsc::Receiver<CoreCommand>) {
    let epoch = Instant::now();
    let mut tx_sink: Option<mpsc::Sender<Vec<u8>>> = None;
    let mut hosts_stamp = read_hosts_stamp();

    if let Ok(content) = std::fs::read_to_string(FIREWALL_CONFIG_PATH) {
        match core.firewall.apply_toml(&content) {
            Ok(()) => log::info!("netd: loaded firewall rules from {FIREWALL_CONFIG_PATH}"),
            Err(e) => log::warn!("netd: failed to load {FIREWALL_CONFIG_PATH}: {e}"),
        }
    }

    let now_ms =
        |epoch: Instant| -> i64 { epoch.elapsed().as_millis().min(i64::MAX as u128) as i64 };

    loop {
        let cur_t = now_ms(epoch);
        let outcome = core.poll(cur_t);
        if let Some(ref sink) = tx_sink {
            while let Some(frame) = core.pop_iface_tx(1, cur_t.max(0) as u64) {
                if sink.try_send(frame).is_err() {
                    core.record_eth_tx_drop();
                }
            }
        }
        if let Some(servers) = outcome.dns_servers_changed {
            sync_resolv_conf_tmpfs(&servers);
        }

        let sleep_dur = outcome
            .next_poll_delay_ms
            .map(|ms| Duration::from_millis(ms.max(1)))
            .unwrap_or_else(|| Duration::from_secs(60));

        tokio::select! {
            maybe_cmd = cmd_rx.recv() => {
                let Some(cmd) = maybe_cmd else {
                    break;
                };
                let t = now_ms(epoch);
                match cmd {
                    CoreCommand::AttachEth0 { mac, mtu, link_up, tx_sink: sink } => {
                        tx_sink = Some(sink);
                        core.attach_eth0(mac, mtu, link_up, t);
                    }
                    CoreCommand::DetachEth0 => {
                        tx_sink = None;
                        core.detach_eth0();
                    }
                    CoreCommand::EthRxFrame(frame) => {
                        core.push_iface_rx(1, frame, t.max(0) as u64);
                    }
                    CoreCommand::Ping { target, seq, timeout_ms, payload_len, reply } => {
                        core.start_ping(target, seq, timeout_ms, payload_len, t, reply);
                    }
                    CoreCommand::ResolveHost { hostname, family_hint, timeout_ms, reply } => {
                        let new_stamp = read_hosts_stamp();
                        if new_stamp != hosts_stamp {
                            hosts_stamp = new_stamp;
                            if let Ok(hosts_text) = std::fs::read_to_string("/etc/hosts") {
                                core.load_hosts_text(&hosts_text);
                            }
                        }
                        core.start_resolve_host(&hostname, family_hint, timeout_ms, t, reply);
                    }
                    CoreCommand::ListInterfaces { reply } => {
                        let _ = reply.send(core.list_interfaces());
                    }
                    CoreCommand::ListSockets { cursor, reply } => {
                        let _ = reply.send(core.list_sockets(cursor));
                    }
                    CoreCommand::SetIpStatic { iface_name, addr, prefix_len, gateway, reply } => {
                        let _ = reply.send(core.set_ip_static(&iface_name, addr, prefix_len, gateway));
                    }
                    CoreCommand::SetDhcp { iface_name, enabled, reply } => {
                        let _ = reply.send(core.set_dhcp(&iface_name, enabled));
                    }
                    CoreCommand::GetDnsServers { reply } => {
                        let servers = core
                            .active_dns_servers()
                            .into_iter()
                            .map(IpAddrRepr::from_ipv4)
                            .collect();
                        let _ = reply.send((servers, core.is_dns_static_override()));
                    }
                    CoreCommand::SetDnsServers { servers, reply } => {
                        match core.set_dns_servers(&servers) {
                            Ok(active) => {
                                sync_resolv_conf_tmpfs(&active);
                                let _ = reply.send(Ok(()));
                            }
                            Err(err) => {
                                let _ = reply.send(Err(err));
                            }
                        }
                    }
                    CoreCommand::GetMetrics { reply } => {
                        let _ = reply.send(core.get_metrics());
                    }
                    CoreCommand::SetIfaceState {
                        iface_name,
                        up,
                        mtu,
                        reply,
                    } => {
                        let _ = reply.send(core.set_iface_state(&iface_name, up, mtu));
                    }
                    CoreCommand::SetIpv6Autoconf {
                        iface_name,
                        slaac_enabled,
                        dhcpv6_enabled,
                        reply,
                    } => {
                        let _ = reply.send(core.set_ipv6_autoconf(
                            &iface_name,
                            slaac_enabled,
                            dhcpv6_enabled,
                        ));
                    }
                    CoreCommand::ListRoutes { cursor, reply } => {
                        let _ = reply.send(core.list_routes_idl(cursor));
                    }
                    CoreCommand::AddRoute {
                        prefix,
                        prefix_len,
                        next_hop,
                        iface_name,
                        metric,
                        reply,
                    } => {
                        let _ = reply.send(core.add_route_admin(
                            prefix,
                            prefix_len,
                            next_hop,
                            &iface_name,
                            metric,
                        ));
                    }
                    CoreCommand::DelRoute {
                        prefix,
                        prefix_len,
                        iface_name,
                        metric,
                        reply,
                    } => {
                        let _ = reply.send(core.del_route_admin(
                            prefix,
                            prefix_len,
                            &iface_name,
                            metric,
                        ));
                    }
                    CoreCommand::GetForwarding { reply } => {
                        let _ = reply.send(core.get_forwarding());
                    }
                    CoreCommand::SetForwarding { ipv4, ipv6, reply } => {
                        core.set_forwarding(ipv4, ipv6);
                        let _ = reply.send(());
                    }
                    CoreCommand::GetChainPolicies { reply } => {
                        let _ = reply.send(core.get_chain_policies_idl());
                    }
                    CoreCommand::SetChainPolicy {
                        chain,
                        action,
                        reply,
                    } => {
                        let _ = reply.send(core.set_chain_policy_admin(chain, action));
                    }
                    CoreCommand::ListFwRules { cursor, reply } => {
                        let _ = reply.send(core.list_fw_rules_idl(cursor));
                    }
                    CoreCommand::AddFwRule { rule, reply } => {
                        let _ = reply.send(core.add_fw_rule_idl(&rule));
                    }
                    CoreCommand::DelFwRule { id, reply } => {
                        let _ = reply.send(core.del_fw_rule_admin(id));
                    }
                    CoreCommand::FlushFwRules { chain, reply } => {
                        let _ = reply.send(core.flush_fw_rules_admin(chain));
                    }
                    CoreCommand::ListNatRules { cursor, reply } => {
                        let _ = reply.send(core.list_nat_rules_idl(cursor));
                    }
                    CoreCommand::AddNatRule { rule, reply } => {
                        let _ = reply.send(core.add_nat_rule_idl(&rule));
                    }
                    CoreCommand::DelNatRule { id, reply } => {
                        let _ = reply.send(core.del_nat_rule_admin(id));
                    }
                    CoreCommand::ListConntrack { cursor, reply } => {
                        let _ = reply.send(core.list_conntrack_idl(cursor, t.max(0) as u64));
                    }
                    CoreCommand::FlushConntrack { reply } => {
                        core.flush_conntrack_admin();
                        let _ = reply.send(());
                    }
                    CoreCommand::OpenTcpStream { family, readiness, reply } => {
                        let _ = reply.send(core.open_tcp_stream(family, readiness));
                    }
                    CoreCommand::TcpConnect { id, remote, flags, reply } => {
                        core.tcp_connect(id, remote, flags, t, reply);
                    }
                    CoreCommand::TcpRead { id, max_len, flags, reply } => {
                        core.tcp_read(id, max_len, flags, t, reply);
                    }
                    CoreCommand::TcpWrite { id, data, flags, reply } => {
                        core.tcp_write(id, data, flags, t, reply);
                    }
                    CoreCommand::TcpShutdown { id, how, reply } => {
                        let _ = reply.send(core.tcp_shutdown(id, how));
                    }
                    CoreCommand::TcpLocalAddr { id, reply } => {
                        let _ = reply.send(core.tcp_local_addr(id));
                    }
                    CoreCommand::TcpPeerAddr { id, reply } => {
                        let _ = reply.send(core.tcp_peer_addr(id));
                    }
                    CoreCommand::TcpGetError { id, reply } => {
                        let _ = reply.send(core.tcp_get_error(id));
                    }
                    CoreCommand::TcpSetOption { id, option_id, value, reply } => {
                        let _ = reply.send(core.tcp_set_option(id, option_id, value));
                    }
                    CoreCommand::TcpAttachReadiness { id, readiness } => {
                        core.tcp_stream_attach_readiness(id, readiness);
                    }
                    CoreCommand::CloseTcpStream(id) => {
                        core.close_tcp_stream(id, t);
                    }
                    CoreCommand::OpenTcpListener { family, readiness, reply } => {
                        let _ = reply.send(core.open_tcp_listener(family, readiness));
                    }
                    CoreCommand::TcpListenerBind { id, addr, reply } => {
                        let _ = reply.send(core.tcp_listener_bind(id, addr));
                    }
                    CoreCommand::TcpListenerListen { id, backlog, reply } => {
                        let _ = reply.send(core.tcp_listener_listen(id, backlog));
                    }
                    CoreCommand::TcpListenerAccept { id, flags, reply } => {
                        core.tcp_listener_accept(id, flags, Box::new(NoopReadiness), reply);
                    }
                    CoreCommand::TcpListenerLocalAddr { id, reply } => {
                        let _ = reply.send(core.tcp_listener_local_addr(id));
                    }
                    CoreCommand::TcpListenerSetOption { id, option_id, value, reply } => {
                        let _ = reply.send(core.tcp_listener_set_option(id, option_id, value));
                    }
                    CoreCommand::CloseTcpListener(id) => {
                        core.close_tcp_listener(id);
                    }
                    CoreCommand::OpenUdpSocket { family, readiness, reply } => {
                        let _ = reply.send(core.open_udp_socket(family, readiness));
                    }
                    CoreCommand::UdpBind { id, addr, reply } => {
                        let _ = reply.send(core.udp_bind(id, addr));
                    }
                    CoreCommand::UdpConnect { id, remote, reply } => {
                        let _ = reply.send(core.udp_connect(id, remote));
                    }
                    CoreCommand::UdpSendTo { id, remote, data, reply } => {
                        let _ = reply.send(core.udp_send_to(id, remote, &data));
                    }
                    CoreCommand::UdpRecvFrom { id, max_len, flags, reply } => {
                        core.udp_recv_from(id, max_len, flags, t, reply);
                    }
                    CoreCommand::UdpLocalAddr { id, reply } => {
                        let _ = reply.send(core.udp_local_addr(id));
                    }
                    CoreCommand::UdpPeerAddr { id, reply } => {
                        let _ = reply.send(core.udp_peer_addr(id));
                    }
                    CoreCommand::UdpSetOption { id, option_id, value, reply } => {
                        let _ = reply.send(core.udp_set_option(id, option_id, value));
                    }
                    CoreCommand::CloseUdpSocket(id) => {
                        core.close_udp_socket(id);
                    }
                }
            }
            _ = tokio::time::sleep(sleep_dur) => {}
        }
    }
}

pub async fn run(context: Context) -> i64 {
    let directory = context.service_directory_handle();
    let seed = read_entropy_seed(directory).await;
    let mut core = NetCore::new(seed);

    if let Ok(hosts_text) = std::fs::read_to_string("/etc/hosts") {
        core.load_hosts_text(&hosts_text);
    }
    if let Ok(resolv_text) = std::fs::read_to_string("/etc/resolv.conf") {
        core.load_resolv_conf_text(&resolv_text);
    }

    let (cmd_tx, cmd_rx) = mpsc::channel::<CoreCommand>(256);
    tokio::spawn(run_core_actor(core, cmd_rx));
    tokio::spawn(eth0_supervisor(directory, cmd_tx.clone()));

    let dir_endpoint = context.service_directory();

    let mut stack_server = match Server::publish(
        &dir_endpoint,
        NET_STACK_URI,
        &net_stack::protocol_descriptor(),
        net_stack::validate_request_transport_resources,
    )
    .await
    {
        Ok(s) => s,
        Err(err) => {
            log::error!("netd: publish {NET_STACK_URI} failed: {err:?}");
            return 1;
        }
    };
    stack_server.set_max_in_flight(64);

    let mut admin_server = match Server::publish(
        &dir_endpoint,
        NET_ADMIN_URI,
        &net_admin::protocol_descriptor(),
        net_admin::validate_request_transport_resources,
    )
    .await
    {
        Ok(s) => s,
        Err(err) => {
            log::error!("netd: publish {NET_ADMIN_URI} failed: {err:?}");
            return 1;
        }
    };
    admin_server.set_max_in_flight(8);

    let mut fw_server = match Server::publish(
        &dir_endpoint,
        NET_FIREWALL_URI,
        &net_firewall::protocol_descriptor(),
        net_firewall::validate_request_transport_resources,
    )
    .await
    {
        Ok(s) => s,
        Err(err) => {
            log::error!("netd: publish {NET_FIREWALL_URI} failed: {err:?}");
            return 1;
        }
    };
    fw_server.set_max_in_flight(8);

    log::info!("netd ready uris={NET_STACK_URI},{NET_ADMIN_URI},{NET_FIREWALL_URI}");

    let stack_cmd = cmd_tx.clone();
    let stack_task = tokio::spawn(async move {
        let mut handler = NetStackServer {
            cmd_tx: stack_cmd,
            resources: Arc::new(Mutex::new(BTreeMap::new())),
        };
        let status = stack_server.serve(&mut handler).await;
        log::error!("netd: NetStack server stopped status={status}");
    });

    let admin_cmd = cmd_tx.clone();
    let admin_task = tokio::spawn(async move {
        let mut handler = NetAdminServer {
            handler: NetAdminHandler { cmd_tx: admin_cmd },
        };
        let status = admin_server.serve(&mut handler).await;
        log::error!("netd: NetAdmin server stopped status={status}");
    });

    let fw_task = tokio::spawn(async move {
        let mut handler = NetFirewallServer {
            handler: NetFirewallHandler { cmd_tx },
        };
        let status = fw_server.serve(&mut handler).await;
        log::error!("netd: NetFirewall server stopped status={status}");
    });

    let _ = tokio::join!(stack_task, admin_task, fw_task);
    0
}
