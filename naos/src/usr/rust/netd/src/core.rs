//! Platform-neutral network stack core built on smoltcp.
//!
//! Runs inside a single non-blocking Actor task (no `.await` inside `NetCore`),
//! making it 100% unit- and integration-testable on host Linux with a mock L2 switch.

use crate::device::ChannelDevice;
use crate::fib::{GlobalFib, IfaceId, IpPrefix, RouteEntry, RouteSource};
use crate::firewall::{Chain, FirewallEngine, FwAction, FwRule, NatKind, NatRule};
use crate::hosts::{DNS_DEFAULT_TTL_SECS, DnsCache, HostsTable, parse_resolv_conf};
use crate::ipv6_ctrl::{Ipv6Action, Ipv6AutoconfState};
use crate::router::{ForwardingEngine, InboundDecision, RouteIfaceView};
use crate::types::{
    EADDRINUSE, EADDRNOTAVAIL, EAFNOSUPPORT, EAGAIN, ECONNABORTED, ECONNREFUSED, ECONNRESET,
    EINPROGRESS, EINVAL, EISCONN, EMFILE, EMSGSIZE, ENETUNREACH, ENOENT, ENOPROTOOPT, ENOTCONN,
    EPIPE, ETIMEDOUT, FAMILY_IPV4, FAMILY_IPV6, FAMILY_UNSPEC, FLAG_NONBLOCK, FLAG_PEEK,
    IFF_DHCP_ENABLED, IFF_LOOPBACK, IFF_RUNNING, IFF_UP, IpAddrRepr, LISTENER_OPT_IPV6_V6ONLY,
    LISTENER_OPT_REUSE_ADDR, PROTO_TCP, PROTO_UDP, READY_ERROR, READY_HANGUP, READY_READABLE,
    READY_WRITABLE, SHUTDOWN_RD, SHUTDOWN_RDWR, SHUTDOWN_WR, SOCK_STATE_CLOSE_WAIT,
    SOCK_STATE_CLOSED, SOCK_STATE_ESTABLISHED, SOCK_STATE_FIN_WAIT, SOCK_STATE_LISTEN,
    SOCK_STATE_SYN_SENT, SOCK_STATE_TIME_WAIT, STREAM_OPT_KEEPALIVE_MS, STREAM_OPT_RCVTIMEO_MS,
    STREAM_OPT_SNDTIMEO_MS, STREAM_OPT_TCP_NODELAY, SocketAddrRepr, UDP_OPT_IPV6_V6ONLY,
    UDP_OPT_RCVTIMEO_MS, UDP_OPT_REUSE_ADDR, UDP_OPT_SNDTIMEO_MS, copy_name_fixed,
    mac_to_ipv6_link_local, parse_ip_str,
};
use smoltcp::iface::{Config, Interface, SocketHandle, SocketSet};
use smoltcp::phy::ChecksumCapabilities;
use smoltcp::socket::{dhcpv4, dns, icmp, tcp, udp};
use smoltcp::time::{Duration as SmolDuration, Instant};
use smoltcp::wire::{
    DnsQueryType, EthernetAddress, HardwareAddress, Icmpv4Packet, Icmpv4Repr, Icmpv6Packet,
    Icmpv6Repr, IpAddress, IpCidr, IpEndpoint, IpListenEndpoint, Ipv4Address, Ipv4Cidr,
    Ipv6Address, Ipv6Cidr,
};
use std::collections::{BTreeMap, VecDeque};
use tokio::sync::oneshot;

const MAX_PENDING_PINGS: usize = 16;
const MAX_PENDING_DNS: usize = 16;
const ICMP_ECHO_HEADER_LEN: usize = 8;

const MAX_TOTAL_SOCKETS: usize = 256;
const MAX_LISTENER_BACKLOG: usize = 16;
const TCP_BUF_SIZE: usize = 65536;
const UDP_META_COUNT: usize = 32;
const UDP_BUF_SIZE: usize = 32768;
const MAX_UDP_PAYLOAD: usize = 65507;
const ORPHAN_CLOSE_TIMEOUT_MS: i64 = 10_000;
const DEFAULT_CONNECT_TIMEOUT_MS: i64 = 15_000;
const EPHEMERAL_PORT_START: u16 = 49152;
const EPHEMERAL_PORT_END: u16 = 65535;

/// Abstract level-triggered readiness sink bridged to kernel `eventfd` on NaOS
/// or atomic flags in Linux unit tests.
pub trait ReadinessSink: Send {
    fn set_rx(&mut self, ready: bool);
    fn set_tx(&mut self, ready: bool);
}

#[derive(Default)]
pub struct NoopReadiness;

impl ReadinessSink for NoopReadiness {
    fn set_rx(&mut self, _ready: bool) {}
    fn set_tx(&mut self, _ready: bool) {}
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StackId {
    Lo,
    Eth0,
}

#[derive(Clone, Debug)]
pub struct PingReply {
    pub responder: IpAddrRepr,
    pub rtt_us: u32,
    pub ttl: u32,
    pub reply_bytes: u32,
}

#[derive(Clone, Debug)]
pub struct ResolveReply {
    pub addrs: Vec<IpAddrRepr>,
    pub ttl_secs: u32,
}

#[derive(Clone, Debug)]
pub struct TcpConnectReply {
    pub local_addr: SocketAddrRepr,
    pub ready_flags: u32,
}

#[derive(Clone, Debug)]
pub struct TcpReadReply {
    pub data: Vec<u8>,
    pub ready_flags: u32,
}

#[derive(Clone, Debug)]
pub struct TcpWriteReply {
    pub count: usize,
    pub ready_flags: u32,
}

#[derive(Clone, Debug)]
pub struct TcpAcceptReply {
    pub stream_id: u64,
    pub peer_addr: SocketAddrRepr,
    pub listener_ready_flags: u32,
}

#[derive(Clone, Debug)]
pub struct UdpRecvReply {
    pub data: Vec<u8>,
    pub peer_addr: SocketAddrRepr,
    pub ready_flags: u32,
}

#[derive(Clone, Debug)]
pub struct InterfaceSnapshot {
    pub name: String,
    pub index: u32,
    pub mtu: u32,
    pub flags: u32,
    pub mac: [u8; 6],
    pub ipv4_addr: IpAddrRepr,
    pub ipv4_prefix_len: u32,
    pub ipv4_gateway: IpAddrRepr,
    pub ipv6_addr: IpAddrRepr,
    pub ipv6_prefix_len: u32,
}

impl InterfaceSnapshot {
    pub fn to_idl(&self) -> naos_idl::net_admin::NetInterfaceInfo {
        let (name, name_len) = copy_name_fixed::<16>(&self.name);
        naos_idl::net_admin::NetInterfaceInfo {
            name,
            name_len,
            index: self.index,
            mtu: self.mtu,
            flags: self.flags,
            mac: self.mac,
            ipv4_addr: self.ipv4_addr.into(),
            ipv4_prefix_len: self.ipv4_prefix_len,
            ipv4_gateway: self.ipv4_gateway.into(),
            ipv6_addr: self.ipv6_addr.into(),
            ipv6_prefix_len: self.ipv6_prefix_len,
        }
    }
}

#[derive(Clone, Debug)]
pub struct SocketSnapshot {
    pub socket_id: u64,
    pub proto: u32,
    pub state: u32,
    pub local_addr: SocketAddrRepr,
    pub remote_addr: SocketAddrRepr,
    pub rx_queued_bytes: u32,
    pub tx_queued_bytes: u32,
}

impl SocketSnapshot {
    pub fn to_idl(&self) -> naos_idl::net_admin::NetSocketInfo {
        naos_idl::net_admin::NetSocketInfo {
            socket_id: self.socket_id,
            proto: self.proto,
            state: self.state,
            local_addr: self.local_addr.into(),
            remote_addr: self.remote_addr.into(),
            rx_queued_bytes: self.rx_queued_bytes,
            tx_queued_bytes: self.tx_queued_bytes,
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct StackMetrics {
    pub rx_packets: u64,
    pub rx_bytes: u64,
    pub rx_drops: u64,
    pub tx_packets: u64,
    pub tx_bytes: u64,
    pub tx_drops: u64,
    pub active_tcp_sockets: u64,
    pub active_udp_sockets: u64,
    pub dns_cache_hits: u64,
    pub dns_cache_misses: u64,
    pub dns_timeouts: u64,
    pub forwarded_packets: u64,
    pub fw_drops: u64,
    pub conntrack_evictions: u64,
    pub sample_time_ns: u64,
    pub generation: u64,
}

impl StackMetrics {
    pub fn to_idl(&self) -> naos_idl::net_admin::NetMetrics {
        naos_idl::net_admin::NetMetrics {
            rx_packets: self.rx_packets,
            rx_bytes: self.rx_bytes,
            rx_drops: self.rx_drops,
            tx_packets: self.tx_packets,
            tx_bytes: self.tx_bytes,
            tx_drops: self.tx_drops,
            active_tcp_sockets: self.active_tcp_sockets,
            active_udp_sockets: self.active_udp_sockets,
            dns_cache_hits: self.dns_cache_hits,
            dns_cache_misses: self.dns_cache_misses,
            dns_timeouts: self.dns_timeouts,
            forwarded_packets: self.forwarded_packets,
            fw_drops: self.fw_drops,
            conntrack_evictions: self.conntrack_evictions,
            sample_time_ns: self.sample_time_ns,
            generation: self.generation,
        }
    }
}

/// Simple xorshift64* PRNG seeded from kernel EntropySource (or deterministic test seed).
pub struct Prng {
    state: u64,
}

impl Prng {
    pub fn new(seed: u64) -> Self {
        Self {
            state: if seed == 0 {
                0x9e37_79b9_7f4a_7c15
            } else {
                seed
            },
        }
    }

    pub fn next_u64(&mut self) -> u64 {
        let mut x = self.state;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.state = x;
        x.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    pub fn next_u16(&mut self) -> u16 {
        (self.next_u64() >> 32) as u16
    }
}

struct PendingPing {
    seq: u16,
    target: IpAddress,
    sent_at_ms: i64,
    deadline_ms: i64,
    reply: oneshot::Sender<Result<PingReply, i64>>,
}

struct PendingDns {
    handle: dns::QueryHandle,
    hostname: String,
    family: u32,
    deadline_ms: i64,
    reply: oneshot::Sender<Result<ResolveReply, i64>>,
}

struct PendingConnect {
    deadline_ms: i64,
    reply: oneshot::Sender<Result<TcpConnectReply, i64>>,
}

struct PendingRead {
    max_len: usize,
    peek: bool,
    deadline_ms: Option<i64>,
    reply: oneshot::Sender<Result<TcpReadReply, i64>>,
}

struct PendingWrite {
    data: Vec<u8>,
    deadline_ms: Option<i64>,
    reply: oneshot::Sender<Result<TcpWriteReply, i64>>,
}

struct PendingAccept {
    reply: oneshot::Sender<Result<TcpAcceptReply, i64>>,
}

struct PendingUdpRecv {
    max_len: usize,
    peek: bool,
    deadline_ms: Option<i64>,
    reply: oneshot::Sender<Result<UdpRecvReply, i64>>,
}

struct TcpStreamEntry {
    family: u32,
    stack: Option<StackId>,
    handle: Option<SocketHandle>,
    local_addr: SocketAddrRepr,
    remote_addr: SocketAddrRepr,
    connecting: bool,
    was_connected: bool,
    rd_shutdown: bool,
    nodelay: bool,
    keepalive_ms: u64,
    rcvtimeo_ms: u64,
    sndtimeo_ms: u64,
    last_error: i64,
    readiness: Box<dyn ReadinessSink>,
    pending_connect: Option<PendingConnect>,
    pending_reads: VecDeque<PendingRead>,
    pending_writes: VecDeque<PendingWrite>,
}

struct ReadyAccepted {
    stack: StackId,
    handle: SocketHandle,
    local_addr: SocketAddrRepr,
    peer_addr: SocketAddrRepr,
}

struct TcpListenerEntry {
    family: u32,
    bound: bool,
    listening: bool,
    bound_ip: IpAddrRepr,
    port: u16,
    backlog: usize,
    reuse_addr: bool,
    v6_only: bool,
    listen_slots: Vec<(StackId, SocketHandle)>,
    ready_queue: VecDeque<ReadyAccepted>,
    pending_accepts: VecDeque<PendingAccept>,
    readiness: Box<dyn ReadinessSink>,
}

struct UdpSocketEntry {
    family: u32,
    lo_handle: Option<SocketHandle>,
    eth_handle: Option<SocketHandle>,
    bound: bool,
    bound_ip: IpAddrRepr,
    port: u16,
    reuse_addr: bool,
    v6_only: bool,
    rcvtimeo_ms: u64,
    sndtimeo_ms: u64,
    connected_peer: Option<(IpAddress, u16)>,
    readiness: Box<dyn ReadinessSink>,
    pending_recvs: VecDeque<PendingUdpRecv>,
}

struct ClosingSocket {
    stack: StackId,
    handle: SocketHandle,
    deadline_ms: i64,
}

struct LoopbackState {
    device: ChannelDevice,
    iface: Interface,
    sockets: SocketSet<'static>,
}

impl LoopbackState {
    fn new(prng: &mut Prng) -> Self {
        let mut device = ChannelDevice::new_ip(16384);
        let mut config = Config::new(HardwareAddress::Ip);
        config.random_seed = prng.next_u64();
        let mut iface = Interface::new(config, &mut device, Instant::from_millis(0));
        iface.update_ip_addrs(|addrs| {
            let _ = addrs.push(IpCidr::Ipv4(Ipv4Cidr::new(
                Ipv4Address::new(127, 0, 0, 1),
                8,
            )));
            let _ = addrs.push(IpCidr::Ipv6(Ipv6Cidr::new(Ipv6Address::LOCALHOST, 128)));
        });
        Self {
            device,
            iface,
            sockets: SocketSet::new(Vec::new()),
        }
    }

    fn poll_loopback(&mut self, timestamp: Instant) {
        for _ in 0..8 {
            let _ = self.iface.poll(timestamp, &mut self.device, &mut self.sockets);
            let mut moved = false;
            while let Some(frame) = self.device.pop_tx() {
                self.device.push_rx(frame);
                moved = true;
            }
            if !moved {
                break;
            }
        }
    }
}

struct EthState {
    id: IfaceId,
    name: String,
    mac: [u8; 6],
    admin_up: bool,
    link_up: bool,
    dhcp_enabled: bool,
    ipv4_cidr: Option<Ipv4Cidr>,
    ipv4_gateway: Option<Ipv4Address>,
    ipv6_link_local: Ipv6Cidr,
    ipv6_cidr: Option<Ipv6Cidr>,
    ipv6_gateway: Option<Ipv6Address>,
    ipv6_ctrl: Ipv6AutoconfState,
    device: ChannelDevice,
    iface: Interface,
    sockets: SocketSet<'static>,
    dhcp_handle: SocketHandle,
    icmp_handle: SocketHandle,
    icmp_ident: u16,
    dns_handle: SocketHandle,
}

impl EthState {
    fn new(
        id: IfaceId,
        name: String,
        mac: [u8; 6],
        mtu: usize,
        link_up: bool,
        now_ms: i64,
        prng: &mut Prng,
    ) -> Self {
        let mut device = ChannelDevice::new(mtu);
        let mut config = Config::new(HardwareAddress::Ethernet(EthernetAddress(mac)));
        config.random_seed = prng.next_u64();
        let mut iface = Interface::new(config, &mut device, Instant::from_millis(now_ms));

        let ipv6_link_local = Ipv6Cidr::new(mac_to_ipv6_link_local(mac), 64);
        iface.update_ip_addrs(|addrs| {
            let _ = addrs.push(IpCidr::Ipv6(ipv6_link_local));
        });

        let mut sockets = SocketSet::new(Vec::new());

        let dhcp_socket = dhcpv4::Socket::new();
        let dhcp_handle = sockets.add(dhcp_socket);

        let icmp_rx = icmp::PacketBuffer::new(vec![icmp::PacketMetadata::EMPTY; 16], vec![0u8; 2048]);
        let icmp_tx = icmp::PacketBuffer::new(vec![icmp::PacketMetadata::EMPTY; 16], vec![0u8; 2048]);
        let mut icmp_socket = icmp::Socket::new(icmp_rx, icmp_tx);
        let icmp_ident = prng.next_u16().max(1);
        let _ = icmp_socket.bind(icmp::Endpoint::Ident(icmp_ident));
        let icmp_handle = sockets.add(icmp_socket);

        let dns_queries: Vec<Option<dns::DnsQuery>> = (0..MAX_PENDING_DNS).map(|_| None).collect();
        let dns_socket = dns::Socket::new(&[], dns_queries);
        let dns_handle = sockets.add(dns_socket);

        let ipv6_ctrl = Ipv6AutoconfState::new(mac, true, true);

        Self {
            id,
            name,
            mac,
            admin_up: true,
            link_up,
            dhcp_enabled: true,
            ipv4_cidr: None,
            ipv4_gateway: None,
            ipv6_link_local,
            ipv6_cidr: None,
            ipv6_gateway: None,
            ipv6_ctrl,
            device,
            iface,
            sockets,
            dhcp_handle,
            icmp_handle,
            icmp_ident,
            dns_handle,
        }
    }

    fn to_route_view(&self) -> RouteIfaceView {
        let mut ipv4_addrs = Vec::new();
        if let Some(c) = self.ipv4_cidr {
            ipv4_addrs.push(c.address());
        }
        let mut ipv6_addrs = vec![self.ipv6_link_local.address()];
        if let Some(c6) = self.ipv6_cidr {
            ipv6_addrs.push(c6.address());
        }
        RouteIfaceView {
            id: self.id,
            name: self.name.clone(),
            mac: self.mac,
            mtu: self.device.mtu() as u32,
            up: self.admin_up && self.link_up,
            ipv4_addrs,
            ipv6_addrs,
        }
    }

    fn sync_iface_addrs(&mut self) {
        let v4 = self.ipv4_cidr;
        let ll = self.ipv6_link_local;
        let v6 = self.ipv6_cidr;
        self.iface.update_ip_addrs(|addrs| {
            addrs.clear();
            if let Some(c) = v4 {
                let _ = addrs.push(IpCidr::Ipv4(c));
            }
            let _ = addrs.push(IpCidr::Ipv6(ll));
            if let Some(c6) = v6 {
                let _ = addrs.push(IpCidr::Ipv6(c6));
            }
        });
    }

    fn apply_ipv4(&mut self, cidr: Option<Ipv4Cidr>, gateway: Option<Ipv4Address>) {
        self.ipv4_cidr = cidr;
        self.ipv4_gateway = gateway;
        self.sync_iface_addrs();
        self.iface.routes_mut().remove_default_ipv4_route();
        if let Some(gw) = gateway {
            let _ = self.iface.routes_mut().add_default_ipv4_route(gw);
        }
    }

    fn apply_ipv6(&mut self, cidr: Option<Ipv6Cidr>, gateway: Option<Ipv6Address>) {
        self.ipv6_cidr = cidr;
        self.ipv6_gateway = gateway;
        self.sync_iface_addrs();
        self.iface.routes_mut().remove_default_ipv6_route();
        if let Some(gw) = gateway {
            let _ = self.iface.routes_mut().add_default_ipv6_route(gw);
        }
    }

    fn primary_ipv6(&self) -> Ipv6Cidr {
        self.ipv6_cidr.unwrap_or(self.ipv6_link_local)
    }

    fn update_dns_servers(&mut self, servers: &[Ipv4Address]) {
        let ip_servers: Vec<IpAddress> = servers.iter().copied().map(IpAddress::Ipv4).collect();
        let socket = self.sockets.get_mut::<dns::Socket>(self.dns_handle);
        socket.update_servers(&ip_servers);
    }
}

pub struct PollOutcome {
    pub next_poll_delay_ms: Option<u64>,
    pub dns_servers_changed: Option<Vec<Ipv4Address>>,
}

fn new_tcp_socket() -> tcp::Socket<'static> {
    let rx = tcp::SocketBuffer::new(vec![0u8; TCP_BUF_SIZE]);
    let tx = tcp::SocketBuffer::new(vec![0u8; TCP_BUF_SIZE]);
    tcp::Socket::new(rx, tx)
}

fn new_udp_socket() -> udp::Socket<'static> {
    let rx = udp::PacketBuffer::new(vec![udp::PacketMetadata::EMPTY; UDP_META_COUNT], vec![0u8; UDP_BUF_SIZE]);
    let tx = udp::PacketBuffer::new(vec![udp::PacketMetadata::EMPTY; UDP_META_COUNT], vec![0u8; UDP_BUF_SIZE]);
    udp::Socket::new(rx, tx)
}

fn map_tcp_state(state: tcp::State) -> u32 {
    match state {
        tcp::State::Closed => SOCK_STATE_CLOSED,
        tcp::State::Listen => SOCK_STATE_LISTEN,
        tcp::State::SynSent | tcp::State::SynReceived => SOCK_STATE_SYN_SENT,
        tcp::State::Established => SOCK_STATE_ESTABLISHED,
        tcp::State::CloseWait | tcp::State::LastAck => SOCK_STATE_CLOSE_WAIT,
        tcp::State::FinWait1 | tcp::State::FinWait2 | tcp::State::Closing => SOCK_STATE_FIN_WAIT,
        tcp::State::TimeWait => SOCK_STATE_TIME_WAIT,
    }
}

fn ep_to_socket_addr(ep: Option<IpEndpoint>) -> SocketAddrRepr {
    match ep {
        Some(IpEndpoint { addr, port }) => SocketAddrRepr::from_smol(addr, port),
        None => SocketAddrRepr::default(),
    }
}

fn is_unspecified_ip(ip: IpAddrRepr) -> bool {
    match ip.family {
        FAMILY_UNSPEC => true,
        FAMILY_IPV4 => ip.as_ipv4() == Some(Ipv4Address::UNSPECIFIED),
        FAMILY_IPV6 => ip.as_ipv6() == Some(Ipv6Address::UNSPECIFIED),
        _ => false,
    }
}

fn compute_tcp_ready_flags(sock: &tcp::Socket<'_>, rd_shutdown: bool, connecting: bool) -> u32 {
    let mut flags = 0u32;
    if connecting {
        if matches!(sock.state(), tcp::State::Closed) {
            flags |= READY_ERROR | READY_HANGUP | READY_READABLE | READY_WRITABLE;
        }
        return flags;
    }
    if sock.can_recv() || !sock.may_recv() || rd_shutdown {
        flags |= READY_READABLE;
    }
    if sock.can_send() {
        flags |= READY_WRITABLE;
    }
    if matches!(sock.state(), tcp::State::Closed | tcp::State::TimeWait) {
        flags |= READY_HANGUP;
    }
    flags
}

pub struct NetCore {
    prng: Prng,
    next_id: u64,
    hosts: HostsTable,
    dns_cache: DnsCache,
    dhcp_dns_servers: Vec<Ipv4Address>,
    static_dns_servers: Option<Vec<Ipv4Address>>,
    lo: LoopbackState,
    eth0: Option<EthState>,
    extra_eths: Vec<EthState>,
    ipv6_dns_servers: Vec<Ipv6Address>,
    pub fib: GlobalFib,
    pub firewall: FirewallEngine,
    pub router: ForwardingEngine,
    pending_pings: Vec<PendingPing>,
    pending_dns: Vec<PendingDns>,
    tcp_streams: BTreeMap<u64, TcpStreamEntry>,
    tcp_listeners: BTreeMap<u64, TcpListenerEntry>,
    udp_sockets: BTreeMap<u64, UdpSocketEntry>,
    closing_sockets: Vec<ClosingSocket>,
    dns_cache_hits: u64,
    dns_cache_misses: u64,
    dns_timeouts: u64,
    last_now_ms: u64,
}

impl NetCore {
    pub fn new(seed: u64) -> Self {
        let mut prng = Prng::new(seed);
        let lo = LoopbackState::new(&mut prng);
        Self {
            prng,
            next_id: 1,
            hosts: HostsTable::with_defaults(),
            dns_cache: DnsCache::default(),
            dhcp_dns_servers: Vec::new(),
            static_dns_servers: None,
            lo,
            eth0: None,
            extra_eths: Vec::new(),
            ipv6_dns_servers: Vec::new(),
            fib: GlobalFib::new(),
            firewall: FirewallEngine::new(),
            router: ForwardingEngine::new(),
            pending_pings: Vec::new(),
            pending_dns: Vec::new(),
            tcp_streams: BTreeMap::new(),
            tcp_listeners: BTreeMap::new(),
            udp_sockets: BTreeMap::new(),
            closing_sockets: Vec::new(),
            dns_cache_hits: 0,
            dns_cache_misses: 0,
            dns_timeouts: 0,
            last_now_ms: 0,
        }
    }

    fn alloc_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    fn total_user_sockets(&self) -> usize {
        self.tcp_streams.len() + self.tcp_listeners.len() + self.udp_sockets.len()
    }

    fn alloc_ephemeral_port(&mut self) -> u16 {
        let span = u32::from(EPHEMERAL_PORT_END - EPHEMERAL_PORT_START) + 1;
        for _ in 0..64 {
            let port = EPHEMERAL_PORT_START + (self.prng.next_u16() as u32 % span) as u16;
            let in_use = self.tcp_listeners.values().any(|l| l.bound && l.port == port)
                || self.tcp_streams.values().any(|s| s.local_addr.port == port)
                || self.udp_sockets.values().any(|u| u.port == port);
            if !in_use {
                return port;
            }
        }
        EPHEMERAL_PORT_START + (self.prng.next_u16() as u32 % span) as u16
    }

    fn socket_set(&self, stack: StackId) -> Option<&SocketSet<'static>> {
        match stack {
            StackId::Lo => Some(&self.lo.sockets),
            StackId::Eth0 => self.eth0.as_ref().map(|e| &e.sockets),
        }
    }

    fn socket_set_mut(&mut self, stack: StackId) -> Option<&mut SocketSet<'static>> {
        match stack {
            StackId::Lo => Some(&mut self.lo.sockets),
            StackId::Eth0 => self.eth0.as_mut().map(|e| &mut e.sockets),
        }
    }

    pub fn load_hosts_text(&mut self, content: &str) {
        self.hosts = HostsTable::parse(content);
    }

    pub fn load_resolv_conf_text(&mut self, content: &str) {
        let servers = parse_resolv_conf(content);
        if !servers.is_empty() {
            self.static_dns_servers = Some(servers);
            self.sync_dns_servers();
        }
    }

    pub fn attach_eth0(&mut self, mac: [u8; 6], mtu: usize, link_up: bool, now_ms: i64) {
        let mut eth = EthState::new(1, String::from("eth0"), mac, mtu, link_up, now_ms, &mut self.prng);
        let active_dns = self.active_dns_servers();
        eth.update_dns_servers(&active_dns);
        self.eth0 = Some(eth);
        // Refill listen slots for any wildcard (0.0.0.0 / ::) listeners onto eth0.
        let listener_ids: Vec<u64> = self
            .tcp_listeners
            .iter()
            .filter(|(_, l)| l.listening && is_unspecified_ip(l.bound_ip))
            .map(|(id, _)| *id)
            .collect();
        for id in listener_ids {
            self.refill_listener_slots(id);
        }
        // Attach eth0 UDP sockets for any wildcard-bound UDP sockets.
        let wildcard_udps: Vec<u64> = self
            .udp_sockets
            .iter()
            .filter(|(_, u)| u.bound && is_unspecified_ip(u.bound_ip) && u.eth_handle.is_none())
            .map(|(id, _)| *id)
            .collect();
        for id in wildcard_udps {
            let _ = self.ensure_udp_stack_handle(id, StackId::Eth0);
        }
    }

    pub fn detach_eth0(&mut self) {
        self.eth0 = None;
        self.dhcp_dns_servers.clear();
        for ping in self.pending_pings.drain(..) {
            let _ = ping.reply.send(Err(ENETUNREACH));
        }
        for dns in self.pending_dns.drain(..) {
            let _ = dns.reply.send(Err(ENETUNREACH));
        }
        // Fail any active eth0 streams/waiters while leaving `lo` untouched.
        for stream in self.tcp_streams.values_mut() {
            if stream.stack == Some(StackId::Eth0) {
                stream.handle = None;
                stream.connecting = false;
                stream.last_error = ECONNRESET;
                stream.readiness.set_rx(true);
                stream.readiness.set_tx(true);
                if let Some(p) = stream.pending_connect.take() {
                    let _ = p.reply.send(Err(ENETUNREACH));
                }
                for p in stream.pending_reads.drain(..) {
                    let _ = p.reply.send(Err(ECONNRESET));
                }
                for p in stream.pending_writes.drain(..) {
                    let _ = p.reply.send(Err(ECONNRESET));
                }
            }
        }
        for listener in self.tcp_listeners.values_mut() {
            listener.listen_slots.retain(|(s, _)| *s != StackId::Eth0);
            listener.ready_queue.retain(|r| r.stack != StackId::Eth0);
        }
        for udp in self.udp_sockets.values_mut() {
            if udp.eth_handle.take().is_some() && udp.lo_handle.is_none() {
                for p in udp.pending_recvs.drain(..) {
                    let _ = p.reply.send(Err(ENETUNREACH));
                }
            }
        }
        self.closing_sockets.retain(|c| c.stack != StackId::Eth0);
    }

    pub fn has_eth0(&self) -> bool {
        self.eth0.is_some()
    }

    pub fn record_eth_tx_drop(&mut self) {
        if let Some(eth) = self.eth0.as_mut() {
            eth.device.stats.tx_drops += 1;
        }
    }

    pub fn attach_extra_eth(
        &mut self,
        mac: [u8; 6],
        mtu: usize,
        link_up: bool,
        now_ms: i64,
    ) -> IfaceId {
        let idx = self.extra_eths.len() + 1;
        let id = (idx + 1) as IfaceId;
        let name = format!("eth{idx}");
        let eth = EthState::new(id, name, mac, mtu, link_up, now_ms, &mut self.prng);
        self.extra_eths.push(eth);
        id
    }

    fn all_route_views(&self) -> Vec<RouteIfaceView> {
        let mut views = Vec::new();
        if let Some(eth) = &self.eth0 {
            views.push(eth.to_route_view());
        }
        for eth in &self.extra_eths {
            views.push(eth.to_route_view());
        }
        views
    }

    fn find_eth_mut_by_name(&mut self, name: &str) -> Option<&mut EthState> {
        if let Some(eth) = self.eth0.as_mut() {
            if eth.name == name {
                return Some(eth);
            }
        }
        self.extra_eths.iter_mut().find(|e| e.name == name)
    }

    fn find_eth_mut_by_id(&mut self, id: IfaceId) -> Option<&mut EthState> {
        if let Some(eth) = self.eth0.as_mut() {
            if eth.id == id {
                return Some(eth);
            }
        }
        self.extra_eths.iter_mut().find(|e| e.id == id)
    }

    fn iface_name_by_id(&self, id: IfaceId) -> &str {
        if id == 0 {
            return "lo";
        }
        if let Some(eth) = &self.eth0 {
            if eth.id == id {
                return &eth.name;
            }
        }
        for eth in &self.extra_eths {
            if eth.id == id {
                return &eth.name;
            }
        }
        "eth0"
    }

    fn iface_id_by_name(&self, name: &str) -> Option<IfaceId> {
        if name == "lo" {
            return Some(0);
        }
        if let Some(eth) = &self.eth0 {
            if eth.name == name {
                return Some(eth.id);
            }
        }
        self.extra_eths.iter().find(|e| e.name == name).map(|e| e.id)
    }

    pub fn push_eth_rx(&mut self, frame: Vec<u8>) -> bool {
        let now = self.last_now_ms;
        self.push_iface_rx(1, frame, now)
    }

    pub fn push_iface_rx(&mut self, iface_id: IfaceId, frame: Vec<u8>, now_ms: u64) -> bool {
        self.last_now_ms = self.last_now_ms.max(now_ms);
        // Check admin_up
        let is_up = match self.find_eth_mut_by_id(iface_id) {
            Some(eth) => eth.admin_up,
            None => return false,
        };
        if !is_up {
            return false;
        }

        // Feed IPv6 SLAAC / DAD controller
        let ipv6_actions = if let Some(eth) = self.find_eth_mut_by_id(iface_id) {
            eth.ipv6_ctrl.handle_ethernet_frame(&frame, now_ms)
        } else {
            Vec::new()
        };
        if !ipv6_actions.is_empty() {
            self.apply_ipv6_actions(iface_id, ipv6_actions);
        }

        // Run data-plane pipeline (PREROUTING -> FIB -> INPUT/FORWARD -> POSTROUTING)
        let views = self.all_route_views();
        match self.router.process_inbound(
            iface_id,
            frame,
            &views,
            &self.fib,
            &mut self.firewall,
            now_ms,
        ) {
            InboundDecision::DeliverLocal { frame: pkt, extra_tx } => {
                for (target_id, out_pkt) in extra_tx {
                    if let Some(eth) = self.find_eth_mut_by_id(target_id) {
                        eth.device.push_rx_tx_bypass(out_pkt);
                    }
                }
                if let Some(eth) = self.find_eth_mut_by_id(iface_id) {
                    eth.device.push_rx(pkt)
                } else {
                    false
                }
            }
            InboundDecision::Transmit(pkts) => {
                for (target_id, out_pkt) in pkts {
                    if let Some(eth) = self.find_eth_mut_by_id(target_id) {
                        eth.device.push_rx_tx_bypass(out_pkt);
                    }
                }
                true
            }
            InboundDecision::Drop => false,
        }
    }

    pub fn pop_eth_tx(&mut self) -> Option<Vec<u8>> {
        let now = self.last_now_ms;
        self.pop_iface_tx(1, now)
    }

    pub fn pop_iface_tx(&mut self, iface_id: IfaceId, now_ms: u64) -> Option<Vec<u8>> {
        self.last_now_ms = self.last_now_ms.max(now_ms);
        if !self.find_eth_mut_by_id(iface_id)?.admin_up {
            return None;
        }
        let views = self.all_route_views();
        loop {
            let frame = self.find_eth_mut_by_id(iface_id)?.device.pop_tx()?;
            if let Some(out) = self
                .router
                .process_outbound(iface_id, frame, &views, &mut self.firewall, now_ms)
            {
                return Some(out);
            }
        }
    }

    pub fn active_dns_servers(&self) -> Vec<Ipv4Address> {
        if let Some(ref static_servers) = self.static_dns_servers {
            static_servers.clone()
        } else {
            self.dhcp_dns_servers.clone()
        }
    }

    pub fn is_dns_static_override(&self) -> bool {
        self.static_dns_servers.is_some()
    }

    fn sync_dns_servers(&mut self) {
        let servers = self.active_dns_servers();
        if let Some(eth) = self.eth0.as_mut() {
            eth.update_dns_servers(&servers);
        }
    }

    pub fn list_interfaces(&self) -> Vec<InterfaceSnapshot> {
        let mut out = Vec::with_capacity(2);
        out.push(InterfaceSnapshot {
            name: String::from("lo"),
            index: 1,
            mtu: 16384,
            flags: IFF_UP | IFF_RUNNING | IFF_LOOPBACK,
            mac: [0; 6],
            ipv4_addr: IpAddrRepr::from_ipv4(Ipv4Address::new(127, 0, 0, 1)),
            ipv4_prefix_len: 8,
            ipv4_gateway: IpAddrRepr::unspecified(),
            ipv6_addr: IpAddrRepr::from_ipv6(Ipv6Address::LOCALHOST),
            ipv6_prefix_len: 128,
        });
        let mut eth_refs: Vec<&EthState> = Vec::new();
        if let Some(eth) = &self.eth0 {
            eth_refs.push(eth);
        }
        for eth in &self.extra_eths {
            eth_refs.push(eth);
        }
        for (i, eth) in eth_refs.into_iter().enumerate() {
            let mut flags = 0u32;
            if eth.admin_up {
                flags |= IFF_UP;
            }
            if eth.admin_up && eth.link_up {
                flags |= IFF_RUNNING;
            }
            if eth.dhcp_enabled {
                flags |= IFF_DHCP_ENABLED;
            }
            let (ipv4_addr, ipv4_prefix_len) = match eth.ipv4_cidr {
                Some(cidr) => (IpAddrRepr::from_ipv4(cidr.address()), u32::from(cidr.prefix_len())),
                None => (IpAddrRepr::unspecified(), 0),
            };
            let ipv4_gateway = eth
                .ipv4_gateway
                .map(IpAddrRepr::from_ipv4)
                .unwrap_or_else(IpAddrRepr::unspecified);
            let v6 = eth.primary_ipv6();
            out.push(InterfaceSnapshot {
                name: eth.name.clone(),
                index: (i + 2) as u32,
                mtu: eth.device.mtu() as u32,
                flags,
                mac: eth.mac,
                ipv4_addr,
                ipv4_prefix_len,
                ipv4_gateway,
                ipv6_addr: IpAddrRepr::from_ipv6(v6.address()),
                ipv6_prefix_len: u32::from(v6.prefix_len()),
            });
        }
        out
    }

    pub fn list_sockets(&self, cursor: u32) -> (Vec<SocketSnapshot>, u32) {
        let mut all = Vec::new();
        for (&id, l) in &self.tcp_listeners {
            all.push(SocketSnapshot {
                socket_id: id,
                proto: PROTO_TCP,
                state: if l.listening {
                    SOCK_STATE_LISTEN
                } else {
                    SOCK_STATE_CLOSED
                },
                local_addr: SocketAddrRepr::new(l.bound_ip, l.port),
                remote_addr: SocketAddrRepr::default(),
                rx_queued_bytes: l.ready_queue.len() as u32,
                tx_queued_bytes: 0,
            });
        }
        for (&id, s) in &self.tcp_streams {
            let (state, rx_q, tx_q) = match (s.stack, s.handle) {
                (Some(stack), Some(h)) => self
                    .socket_set(stack)
                    .map(|set| {
                        let sock = set.get::<tcp::Socket>(h);
                        (
                            map_tcp_state(sock.state()),
                            sock.recv_queue() as u32,
                            sock.send_queue() as u32,
                        )
                    })
                    .unwrap_or((SOCK_STATE_CLOSED, 0, 0)),
                _ => (SOCK_STATE_CLOSED, 0, 0),
            };
            all.push(SocketSnapshot {
                socket_id: id,
                proto: PROTO_TCP,
                state,
                local_addr: s.local_addr,
                remote_addr: s.remote_addr,
                rx_queued_bytes: rx_q,
                tx_queued_bytes: tx_q,
            });
        }
        for (&id, u) in &self.udp_sockets {
            let mut rx_q = 0u32;
            let mut tx_q = 0u32;
            if let Some(h) = u.lo_handle {
                let sock = self.lo.sockets.get::<udp::Socket>(h);
                rx_q = rx_q.saturating_add(sock.recv_queue() as u32);
                tx_q = tx_q.saturating_add(sock.send_queue() as u32);
            }
            if let (Some(h), Some(eth)) = (u.eth_handle, self.eth0.as_ref()) {
                let sock = eth.sockets.get::<udp::Socket>(h);
                rx_q = rx_q.saturating_add(sock.recv_queue() as u32);
                tx_q = tx_q.saturating_add(sock.send_queue() as u32);
            }
            let remote = u
                .connected_peer
                .map(|(ip, port)| SocketAddrRepr::from_smol(ip, port))
                .unwrap_or_default();
            all.push(SocketSnapshot {
                socket_id: id,
                proto: PROTO_UDP,
                state: if u.port != 0 {
                    SOCK_STATE_ESTABLISHED
                } else {
                    SOCK_STATE_CLOSED
                },
                local_addr: SocketAddrRepr::new(u.bound_ip, u.port),
                remote_addr: remote,
                rx_queued_bytes: rx_q,
                tx_queued_bytes: tx_q,
            });
        }

        let start = cursor as usize;
        if start >= all.len() {
            return (Vec::new(), 0);
        }
        let end = (start + 32).min(all.len());
        let next_cursor = if end < all.len() { end as u32 } else { 0 };
        (all[start..end].to_vec(), next_cursor)
    }

    pub fn set_ip_static(
        &mut self,
        iface_name: &str,
        addr: IpAddrRepr,
        prefix_len: u32,
        gateway: IpAddrRepr,
    ) -> Result<(), i64> {
        let iface_id = self.iface_id_by_name(iface_name).ok_or(ENOENT)?;
        if iface_id == 0 {
            return Err(EINVAL);
        }
        match addr.family {
            FAMILY_IPV4 => {
                let ipv4 = addr.as_ipv4().ok_or(EINVAL)?;
                if prefix_len == 0 || prefix_len > 32 {
                    return Err(EINVAL);
                }
                let gw = match gateway.family {
                    FAMILY_UNSPEC => None,
                    FAMILY_IPV4 => Some(gateway.as_ipv4().ok_or(EINVAL)?),
                    _ => return Err(EAFNOSUPPORT),
                };
                let eth = self.find_eth_mut_by_id(iface_id).ok_or(ENOENT)?;
                eth.dhcp_enabled = false;
                eth.apply_ipv4(Some(Ipv4Cidr::new(ipv4, prefix_len as u8)), gw);
                self.fib
                    .remove_routes_by_iface_and_source(iface_id, Some(RouteSource::Connected));
                self.fib
                    .remove_routes_by_iface_and_source(iface_id, Some(RouteSource::Dhcp));
                if let Some(pfx) = IpPrefix::new(std::net::IpAddr::V4(ipv4), prefix_len as u8) {
                    self.fib.add_route(RouteEntry {
                        prefix: pfx,
                        next_hop: None,
                        oif: iface_id,
                        metric: 10,
                        source: RouteSource::Connected,
                    });
                }
                if let Some(gw_ip) = gw {
                    if let Some(def) =
                        IpPrefix::new(std::net::IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED), 0)
                    {
                        self.fib.add_route(RouteEntry {
                            prefix: def,
                            next_hop: Some(std::net::IpAddr::V4(gw_ip)),
                            oif: iface_id,
                            metric: 100,
                            source: RouteSource::Static,
                        });
                    }
                }
                Ok(())
            }
            FAMILY_IPV6 => {
                let ipv6 = addr.as_ipv6().ok_or(EINVAL)?;
                if prefix_len == 0 || prefix_len > 128 {
                    return Err(EINVAL);
                }
                let gw = match gateway.family {
                    FAMILY_UNSPEC => None,
                    FAMILY_IPV6 => Some(gateway.as_ipv6().ok_or(EINVAL)?),
                    _ => return Err(EAFNOSUPPORT),
                };
                let eth = self.find_eth_mut_by_id(iface_id).ok_or(ENOENT)?;
                eth.apply_ipv6(Some(Ipv6Cidr::new(ipv6, prefix_len as u8)), gw);
                if let Some(pfx) = IpPrefix::new(std::net::IpAddr::V6(ipv6), prefix_len as u8) {
                    self.fib.add_route(RouteEntry {
                        prefix: pfx,
                        next_hop: None,
                        oif: iface_id,
                        metric: 10,
                        source: RouteSource::Connected,
                    });
                }
                if let Some(gw_ip) = gw {
                    if let Some(def) =
                        IpPrefix::new(std::net::IpAddr::V6(std::net::Ipv6Addr::UNSPECIFIED), 0)
                    {
                        self.fib.add_route(RouteEntry {
                            prefix: def,
                            next_hop: Some(std::net::IpAddr::V6(gw_ip)),
                            oif: iface_id,
                            metric: 100,
                            source: RouteSource::Static,
                        });
                    }
                }
                Ok(())
            }
            _ => Err(EAFNOSUPPORT),
        }
    }

    pub fn set_dhcp(&mut self, iface_name: &str, enabled: bool) -> Result<(), i64> {
        let eth = self.find_eth_mut_by_name(iface_name).ok_or(ENOENT)?;
        eth.dhcp_enabled = enabled;
        if enabled {
            let dhcp_sock = eth.sockets.get_mut::<dhcpv4::Socket>(eth.dhcp_handle);
            dhcp_sock.reset();
        }
        Ok(())
    }

    pub fn set_iface_state(
        &mut self,
        iface_name: &str,
        up: Option<bool>,
        mtu: Option<u32>,
    ) -> Result<(), i64> {
        let iface_id = self.iface_id_by_name(iface_name).ok_or(ENOENT)?;
        if iface_id == 0 {
            return Err(EINVAL);
        }
        let eth = self.find_eth_mut_by_id(iface_id).ok_or(ENOENT)?;
        if let Some(is_up) = up {
            eth.admin_up = is_up;
            if !is_up {
                self.fib
                    .remove_routes_by_iface_and_source(iface_id, Some(RouteSource::Connected));
                self.fib
                    .remove_routes_by_iface_and_source(iface_id, Some(RouteSource::Dhcp));
                self.fib
                    .remove_routes_by_iface_and_source(iface_id, Some(RouteSource::Slaac));
            }
        }
        if let Some(m) = mtu {
            if !(68..=9000).contains(&m) {
                return Err(EINVAL);
            }
            if let Some(eth) = self.find_eth_mut_by_id(iface_id) {
                eth.device.set_mtu(m as usize);
            }
        }
        Ok(())
    }

    pub fn set_ipv6_autoconf(
        &mut self,
        iface_name: &str,
        slaac_enabled: bool,
        dhcpv6_enabled: bool,
    ) -> Result<(), i64> {
        let eth = self.find_eth_mut_by_name(iface_name).ok_or(ENOENT)?;
        eth.ipv6_ctrl.slaac_enabled = slaac_enabled;
        eth.ipv6_ctrl.dhcpv6_enabled = dhcpv6_enabled;
        Ok(())
    }

    pub fn list_routes_idl(&self, cursor: u32) -> (Vec<naos_idl::net_admin::NetRouteInfo>, u32) {
        let all = self.fib.list_routes();
        let start = cursor as usize;
        if start >= all.len() {
            return (Vec::new(), 0);
        }
        let end = (start + 32).min(all.len());
        let next_cursor = if end < all.len() { end as u32 } else { 0 };
        let items = all[start..end]
            .iter()
            .map(|r| {
                let (iface_name, iface_name_len) = copy_name_fixed(self.iface_name_by_id(r.oif));
                let prefix = match r.prefix.addr() {
                    std::net::IpAddr::V4(v4) => IpAddrRepr::from_ipv4(v4).into(),
                    std::net::IpAddr::V6(v6) => IpAddrRepr::from_ipv6(v6).into(),
                };
                let next_hop = match r.next_hop {
                    Some(std::net::IpAddr::V4(v4)) => IpAddrRepr::from_ipv4(v4).into(),
                    Some(std::net::IpAddr::V6(v6)) => IpAddrRepr::from_ipv6(v6).into(),
                    None => IpAddrRepr::unspecified().into(),
                };
                naos_idl::net_admin::NetRouteInfo {
                    prefix,
                    prefix_len: u32::from(r.prefix.prefix_len()),
                    next_hop,
                    iface_name,
                    iface_name_len,
                    metric: r.metric,
                    source: r.source.as_u32(),
                }
            })
            .collect();
        (items, next_cursor)
    }

    pub fn add_route_admin(
        &mut self,
        prefix: IpAddrRepr,
        prefix_len: u32,
        next_hop: IpAddrRepr,
        iface_name: &str,
        metric: u32,
    ) -> Result<(), i64> {
        let oif = self.iface_id_by_name(iface_name).ok_or(ENOENT)?;
        let pfx = match prefix.family {
            FAMILY_IPV4 => {
                let v4 = prefix.as_ipv4().ok_or(EINVAL)?;
                IpPrefix::new(std::net::IpAddr::V4(v4), prefix_len.min(32) as u8).ok_or(EINVAL)?
            }
            FAMILY_IPV6 => {
                let v6 = prefix.as_ipv6().ok_or(EINVAL)?;
                IpPrefix::new(std::net::IpAddr::V6(v6), prefix_len.min(128) as u8).ok_or(EINVAL)?
            }
            _ => return Err(EINVAL),
        };
        let nh = match next_hop.family {
            FAMILY_UNSPEC => None,
            FAMILY_IPV4 => Some(std::net::IpAddr::V4(next_hop.as_ipv4().ok_or(EINVAL)?)),
            FAMILY_IPV6 => Some(std::net::IpAddr::V6(next_hop.as_ipv6().ok_or(EINVAL)?)),
            _ => return Err(EINVAL),
        };
        self.fib.add_route(RouteEntry {
            prefix: pfx,
            next_hop: nh,
            oif,
            metric,
            source: RouteSource::Static,
        });
        Ok(())
    }

    pub fn del_route_admin(
        &mut self,
        prefix: IpAddrRepr,
        prefix_len: u32,
        iface_name: &str,
        metric: u32,
    ) -> Result<(), i64> {
        let pfx = match prefix.family {
            FAMILY_IPV4 => {
                let v4 = prefix.as_ipv4().ok_or(EINVAL)?;
                IpPrefix::new(std::net::IpAddr::V4(v4), prefix_len.min(32) as u8).ok_or(EINVAL)?
            }
            FAMILY_IPV6 => {
                let v6 = prefix.as_ipv6().ok_or(EINVAL)?;
                IpPrefix::new(std::net::IpAddr::V6(v6), prefix_len.min(128) as u8).ok_or(EINVAL)?
            }
            _ => return Err(EINVAL),
        };
        let oif = if iface_name.is_empty() {
            None
        } else {
            Some(self.iface_id_by_name(iface_name).ok_or(ENOENT)?)
        };
        let m = if metric == 0 { None } else { Some(metric) };
        if self.fib.del_route(pfx, oif, m) {
            Ok(())
        } else {
            Err(ENOENT)
        }
    }

    pub fn get_forwarding(&self) -> (bool, bool) {
        (self.router.ipv4_forwarding, self.router.ipv6_forwarding)
    }

    pub fn set_forwarding(&mut self, ipv4: bool, ipv6: bool) {
        self.router.ipv4_forwarding = ipv4;
        self.router.ipv6_forwarding = ipv6;
    }

    fn apply_ipv6_actions(&mut self, iface_id: IfaceId, actions: Vec<Ipv6Action>) {
        for act in actions {
            match act {
                Ipv6Action::SendEthernetFrame(frame) => {
                    if let Some(eth) = self.find_eth_mut_by_id(iface_id) {
                        eth.device.push_rx_tx_bypass(frame);
                    }
                }
                Ipv6Action::SendDhcpv6Udp { .. } => {
                    // Handled via UDP 546/547 socket when DHCPv6 server responds
                }
                Ipv6Action::AddAddress { addr, prefix_len } => {
                    if let Some(eth) = self.find_eth_mut_by_id(iface_id) {
                        let gw = eth.ipv6_gateway;
                        eth.apply_ipv6(Some(Ipv6Cidr::new(addr, prefix_len)), gw);
                    }
                    if let Some(pfx) = IpPrefix::new(std::net::IpAddr::V6(addr), prefix_len) {
                        self.fib.add_route(RouteEntry {
                            prefix: pfx,
                            next_hop: None,
                            oif: iface_id,
                            metric: 10,
                            source: RouteSource::Slaac,
                        });
                    }
                }
                Ipv6Action::RemoveAddress { .. } => {
                    if let Some(eth) = self.find_eth_mut_by_id(iface_id) {
                        let gw = eth.ipv6_gateway;
                        eth.apply_ipv6(None, gw);
                    }
                }
                Ipv6Action::SetMtu(mtu) => {
                    if let Some(eth) = self.find_eth_mut_by_id(iface_id) {
                        eth.device.set_mtu(mtu as usize);
                    }
                }
                Ipv6Action::SetDefaultRouter(router_ip) => {
                    if let Some(eth) = self.find_eth_mut_by_id(iface_id) {
                        let cidr = eth.ipv6_cidr;
                        eth.apply_ipv6(cidr, Some(router_ip));
                    }
                    if let Some(def) =
                        IpPrefix::new(std::net::IpAddr::V6(std::net::Ipv6Addr::UNSPECIFIED), 0)
                    {
                        self.fib.add_route(RouteEntry {
                            prefix: def,
                            next_hop: Some(std::net::IpAddr::V6(router_ip)),
                            oif: iface_id,
                            metric: 100,
                            source: RouteSource::Slaac,
                        });
                    }
                }
                Ipv6Action::ClearDefaultRouter(_) => {
                    self.fib
                        .remove_routes_by_iface_and_source(iface_id, Some(RouteSource::Slaac));
                }
                Ipv6Action::SetDnsServers(servers) => {
                    self.ipv6_dns_servers = servers;
                }
            }
        }
    }

    pub fn set_dns_servers(&mut self, servers: &[IpAddrRepr]) -> Result<Vec<Ipv4Address>, i64> {
        if servers.is_empty() {
            self.static_dns_servers = None;
            self.dns_cache.clear();
            self.sync_dns_servers();
            return Ok(self.active_dns_servers());
        }
        let mut parsed = Vec::with_capacity(servers.len());
        for s in servers {
            let ip = match s.family {
                FAMILY_IPV4 => s.as_ipv4().ok_or(EINVAL)?,
                _ => return Err(EAFNOSUPPORT),
            };
            if !parsed.contains(&ip) {
                parsed.push(ip);
            }
        }
        self.static_dns_servers = Some(parsed);
        self.dns_cache.clear();
        self.sync_dns_servers();
        Ok(self.active_dns_servers())
    }

    pub fn get_metrics(&self) -> StackMetrics {
        let mut stats = self.eth0.as_ref().map(|e| e.device.stats).unwrap_or_default();
        for e in &self.extra_eths {
            stats.rx_packets += e.device.stats.rx_packets;
            stats.rx_bytes += e.device.stats.rx_bytes;
            stats.rx_drops += e.device.stats.rx_drops;
            stats.tx_packets += e.device.stats.tx_packets;
            stats.tx_bytes += e.device.stats.tx_bytes;
            stats.tx_drops += e.device.stats.tx_drops;
        }
        StackMetrics {
            rx_packets: stats.rx_packets,
            rx_bytes: stats.rx_bytes,
            rx_drops: stats.rx_drops,
            tx_packets: stats.tx_packets,
            tx_bytes: stats.tx_bytes,
            tx_drops: stats.tx_drops,
            active_tcp_sockets: (self.tcp_streams.len() + self.tcp_listeners.len()) as u64,
            active_udp_sockets: self.udp_sockets.len() as u64,
            dns_cache_hits: self.dns_cache_hits,
            dns_cache_misses: self.dns_cache_misses,
            dns_timeouts: self.dns_timeouts,
            forwarded_packets: self.router.forwarded_packets,
            fw_drops: self.firewall.fw_drops,
            conntrack_evictions: self.firewall.conntrack.evictions,
            sample_time_ns: self.last_now_ms.saturating_mul(1_000_000),
            generation: 1,
        }
    }

    fn is_local_ipv4(&self, ip: Ipv4Address) -> bool {
        if ip.octets()[0] == 127 {
            return true;
        }
        if let Some(eth) = &self.eth0 {
            if let Some(cidr) = eth.ipv4_cidr {
                if cidr.address() == ip {
                    return true;
                }
            }
        }
        false
    }

    fn is_local_ip(&self, ip: IpAddress) -> bool {
        match ip {
            IpAddress::Ipv4(v4) => self.is_local_ipv4(v4),
            IpAddress::Ipv6(v6) => {
                if v6 == Ipv6Address::LOCALHOST {
                    return true;
                }
                if let Some(eth) = &self.eth0 {
                    if eth.ipv6_link_local.address() == v6 {
                        return true;
                    }
                    if let Some(cidr) = eth.ipv6_cidr {
                        if cidr.address() == v6 {
                            return true;
                        }
                    }
                }
                false
            }
        }
    }

    // ── TCP Stream Operations ───────────────────────────────────────────────

    pub fn open_tcp_stream(
        &mut self,
        family: u32,
        readiness: Box<dyn ReadinessSink>,
    ) -> Result<u64, i64> {
        if family != FAMILY_IPV4 && family != FAMILY_IPV6 {
            return Err(EAFNOSUPPORT);
        }
        if self.total_user_sockets() >= MAX_TOTAL_SOCKETS {
            return Err(EMFILE);
        }
        let id = self.alloc_id();
        self.tcp_streams.insert(
            id,
            TcpStreamEntry {
                family,
                stack: None,
                handle: None,
                local_addr: SocketAddrRepr::default(),
                remote_addr: SocketAddrRepr::default(),
                connecting: false,
                was_connected: false,
                rd_shutdown: false,
                nodelay: false,
                keepalive_ms: 0,
                rcvtimeo_ms: 0,
                sndtimeo_ms: 0,
                last_error: 0,
                readiness,
                pending_connect: None,
                pending_reads: VecDeque::new(),
                pending_writes: VecDeque::new(),
            },
        );
        Ok(id)
    }

    pub fn tcp_connect(
        &mut self,
        id: u64,
        remote: SocketAddrRepr,
        flags: u32,
        now_ms: i64,
        reply: oneshot::Sender<Result<TcpConnectReply, i64>>,
    ) {
        let Some(remote_ip) = remote.ip.as_smol_ip() else {
            let _ = reply.send(Err(EAFNOSUPPORT));
            return;
        };
        if remote.port == 0 {
            let _ = reply.send(Err(EINVAL));
            return;
        }
        let Some(entry) = self.tcp_streams.get(&id) else {
            let _ = reply.send(Err(EINVAL));
            return;
        };
        if (entry.family == FAMILY_IPV4 && remote.ip.family != FAMILY_IPV4)
            || (entry.family == FAMILY_IPV6 && remote.ip.family != FAMILY_IPV6)
        {
            let _ = reply.send(Err(EAFNOSUPPORT));
            return;
        }
        if entry.handle.is_some() || entry.connecting {
            let _ = reply.send(Err(EISCONN));
            return;
        }

        let (stack, target_ip, local_ip) = match remote_ip {
            IpAddress::Ipv4(remote_v4) => {
                if remote_v4.octets()[0] == 127 {
                    (
                        StackId::Lo,
                        IpAddress::Ipv4(remote_v4),
                        IpAddress::Ipv4(Ipv4Address::new(127, 0, 0, 1)),
                    )
                } else if self.is_local_ipv4(remote_v4) {
                    (
                        StackId::Lo,
                        IpAddress::Ipv4(Ipv4Address::new(127, 0, 0, 1)),
                        IpAddress::Ipv4(Ipv4Address::new(127, 0, 0, 1)),
                    )
                } else {
                    let Some(eth) = &self.eth0 else {
                        let _ = reply.send(Err(ENETUNREACH));
                        return;
                    };
                    let Some(cidr) = eth.ipv4_cidr else {
                        let _ = reply.send(Err(ENETUNREACH));
                        return;
                    };
                    if !eth.link_up {
                        let _ = reply.send(Err(ENETUNREACH));
                        return;
                    }
                    (
                        StackId::Eth0,
                        IpAddress::Ipv4(remote_v4),
                        IpAddress::Ipv4(cidr.address()),
                    )
                }
            }
            IpAddress::Ipv6(remote_v6) => {
                if remote_v6 == Ipv6Address::LOCALHOST || self.is_local_ip(IpAddress::Ipv6(remote_v6))
                {
                    (
                        StackId::Lo,
                        IpAddress::Ipv6(Ipv6Address::LOCALHOST),
                        IpAddress::Ipv6(Ipv6Address::LOCALHOST),
                    )
                } else {
                    let Some(eth) = &self.eth0 else {
                        let _ = reply.send(Err(ENETUNREACH));
                        return;
                    };
                    if !eth.link_up {
                        let _ = reply.send(Err(ENETUNREACH));
                        return;
                    }
                    let src_v6 = if remote_v6.is_unicast_link_local() {
                        eth.ipv6_link_local.address()
                    } else {
                        eth.primary_ipv6().address()
                    };
                    (
                        StackId::Eth0,
                        IpAddress::Ipv6(remote_v6),
                        IpAddress::Ipv6(src_v6),
                    )
                }
            }
        };

        let local_port = self.alloc_ephemeral_port();
        let mut sock = new_tcp_socket();
        let entry_ref = self.tcp_streams.get(&id).unwrap();
        sock.set_nagle_enabled(!entry_ref.nodelay);
        if entry_ref.keepalive_ms > 0 {
            sock.set_keep_alive(Some(SmolDuration::from_millis(entry_ref.keepalive_ms)));
        }

        let connect_res = match stack {
            StackId::Lo => sock.connect(
                self.lo.iface.context(),
                IpEndpoint::new(target_ip, remote.port),
                local_port,
            ),
            StackId::Eth0 => {
                let eth = self.eth0.as_mut().unwrap();
                sock.connect(
                    eth.iface.context(),
                    IpEndpoint::new(target_ip, remote.port),
                    local_port,
                )
            }
        };
        if connect_res.is_err() {
            let _ = reply.send(Err(EINVAL));
            return;
        }
        let handle = match stack {
            StackId::Lo => self.lo.sockets.add(sock),
            StackId::Eth0 => self.eth0.as_mut().unwrap().sockets.add(sock),
        };

        let entry = self.tcp_streams.get_mut(&id).unwrap();
        entry.stack = Some(stack);
        entry.handle = Some(handle);
        entry.local_addr = SocketAddrRepr::from_smol(local_ip, local_port);
        entry.remote_addr = SocketAddrRepr::from_smol(remote_ip, remote.port);
        entry.connecting = true;
        entry.last_error = 0;
        entry.readiness.set_rx(false);
        entry.readiness.set_tx(false);

        let connect_timeout_ms = if entry.sndtimeo_ms > 0 {
            entry.sndtimeo_ms.min(i64::MAX as u64) as i64
        } else {
            DEFAULT_CONNECT_TIMEOUT_MS
        };
        if flags & FLAG_NONBLOCK != 0 {
            let _ = reply.send(Err(EINPROGRESS));
        } else {
            entry.pending_connect = Some(PendingConnect {
                deadline_ms: now_ms.saturating_add(connect_timeout_ms),
                reply,
            });
        }
    }

    pub fn tcp_read(
        &mut self,
        id: u64,
        max_len: usize,
        flags: u32,
        now_ms: i64,
        reply: oneshot::Sender<Result<TcpReadReply, i64>>,
    ) {
        let Some(entry) = self.tcp_streams.get(&id) else {
            let _ = reply.send(Err(EINVAL));
            return;
        };
        if entry.rd_shutdown {
            let _ = reply.send(Ok(TcpReadReply {
                data: Vec::new(),
                ready_flags: READY_READABLE,
            }));
            return;
        }
        let (Some(stack), Some(handle)) = (entry.stack, entry.handle) else {
            let err = if entry.last_error != 0 {
                entry.last_error
            } else {
                ENOTCONN
            };
            let _ = reply.send(Err(err));
            return;
        };
        if entry.connecting {
            let _ = reply.send(Err(EAGAIN));
            return;
        }
        let peek = flags & FLAG_PEEK != 0;
        let nonblock = flags & FLAG_NONBLOCK != 0;
        let rd_shutdown = entry.rd_shutdown;
        let rcvtimeo = entry.rcvtimeo_ms;

        let Some(set) = self.socket_set_mut(stack) else {
            let _ = reply.send(Err(ECONNRESET));
            return;
        };
        let sock = set.get_mut::<tcp::Socket>(handle);
        if sock.can_recv() {
            let mut buf = vec![0u8; max_len.min(65536)];
            let n = if peek {
                sock.peek_slice(&mut buf).unwrap_or(0)
            } else {
                sock.recv_slice(&mut buf).unwrap_or(0)
            };
            buf.truncate(n);
            let rf = compute_tcp_ready_flags(sock, rd_shutdown, false);
            if let Some(e) = self.tcp_streams.get_mut(&id) {
                e.readiness.set_rx(rf & READY_READABLE != 0);
            }
            let _ = reply.send(Ok(TcpReadReply {
                data: buf,
                ready_flags: rf,
            }));
            return;
        }
        if !sock.may_recv() {
            let rf = compute_tcp_ready_flags(sock, rd_shutdown, false);
            let _ = reply.send(Ok(TcpReadReply {
                data: Vec::new(),
                ready_flags: rf,
            }));
            return;
        }
        if nonblock {
            let _ = reply.send(Err(EAGAIN));
            return;
        }
        if let Some(e) = self.tcp_streams.get_mut(&id) {
            let deadline_ms = if rcvtimeo > 0 {
                Some(now_ms.saturating_add(rcvtimeo as i64))
            } else {
                None
            };
            e.pending_reads.push_back(PendingRead {
                max_len: max_len.min(65536),
                peek,
                deadline_ms,
                reply,
            });
        }
    }

    pub fn tcp_write(
        &mut self,
        id: u64,
        data: Vec<u8>,
        flags: u32,
        now_ms: i64,
        reply: oneshot::Sender<Result<TcpWriteReply, i64>>,
    ) {
        let Some(entry) = self.tcp_streams.get(&id) else {
            let _ = reply.send(Err(EINVAL));
            return;
        };
        let (Some(stack), Some(handle)) = (entry.stack, entry.handle) else {
            let err = if entry.last_error != 0 {
                entry.last_error
            } else {
                ENOTCONN
            };
            let _ = reply.send(Err(err));
            return;
        };
        if entry.connecting {
            let _ = reply.send(Err(EAGAIN));
            return;
        }
        let nonblock = flags & FLAG_NONBLOCK != 0;
        let rd_shutdown = entry.rd_shutdown;
        let sndtimeo = entry.sndtimeo_ms;

        let Some(set) = self.socket_set_mut(stack) else {
            let _ = reply.send(Err(EPIPE));
            return;
        };
        let sock = set.get_mut::<tcp::Socket>(handle);
        if !sock.may_send() {
            let _ = reply.send(Err(EPIPE));
            return;
        }
        if data.is_empty() {
            let rf = compute_tcp_ready_flags(sock, rd_shutdown, false);
            let _ = reply.send(Ok(TcpWriteReply {
                count: 0,
                ready_flags: rf,
            }));
            return;
        }
        if sock.can_send() {
            let written = sock.send_slice(&data).unwrap_or(0);
            let rf = compute_tcp_ready_flags(sock, rd_shutdown, false);
            if let Some(e) = self.tcp_streams.get_mut(&id) {
                e.readiness.set_tx(rf & READY_WRITABLE != 0);
            }
            let _ = reply.send(Ok(TcpWriteReply {
                count: written,
                ready_flags: rf,
            }));
            return;
        }
        if nonblock {
            let _ = reply.send(Err(EAGAIN));
            return;
        }
        if let Some(e) = self.tcp_streams.get_mut(&id) {
            let deadline_ms = if sndtimeo > 0 {
                Some(now_ms.saturating_add(sndtimeo as i64))
            } else {
                None
            };
            e.pending_writes.push_back(PendingWrite {
                data,
                deadline_ms,
                reply,
            });
        }
    }

    pub fn tcp_shutdown(&mut self, id: u64, how: u32) -> Result<(), i64> {
        if how > SHUTDOWN_RDWR {
            return Err(EINVAL);
        }
        let entry = self.tcp_streams.get_mut(&id).ok_or(EINVAL)?;
        let (stack, handle) = match (entry.stack, entry.handle) {
            (Some(s), Some(h)) => (s, h),
            _ => return Err(ENOTCONN),
        };
        if how == SHUTDOWN_RD || how == SHUTDOWN_RDWR {
            entry.rd_shutdown = true;
            entry.readiness.set_rx(true);
            for p in entry.pending_reads.drain(..) {
                let _ = p.reply.send(Ok(TcpReadReply {
                    data: Vec::new(),
                    ready_flags: READY_READABLE,
                }));
            }
        }
        if how == SHUTDOWN_WR || how == SHUTDOWN_RDWR {
            if let Some(set) = self.socket_set_mut(stack) {
                set.get_mut::<tcp::Socket>(handle).close();
            }
        }
        Ok(())
    }

    pub fn tcp_local_addr(&self, id: u64) -> Result<SocketAddrRepr, i64> {
        let entry = self.tcp_streams.get(&id).ok_or(EINVAL)?;
        if entry.local_addr.port == 0 {
            return Err(ENOTCONN);
        }
        Ok(entry.local_addr)
    }

    pub fn tcp_peer_addr(&self, id: u64) -> Result<SocketAddrRepr, i64> {
        let entry = self.tcp_streams.get(&id).ok_or(EINVAL)?;
        if entry.remote_addr.port == 0 {
            return Err(ENOTCONN);
        }
        Ok(entry.remote_addr)
    }

    pub fn tcp_get_error(&mut self, id: u64) -> i64 {
        let Some(entry) = self.tcp_streams.get_mut(&id) else {
            return EINVAL;
        };
        let err = entry.last_error;
        entry.last_error = 0;
        err
    }

    pub fn tcp_set_option(&mut self, id: u64, option_id: u32, value: u64) -> Result<(), i64> {
        let entry = self.tcp_streams.get_mut(&id).ok_or(EINVAL)?;
        let (stack, handle) = (entry.stack, entry.handle);
        match option_id {
            STREAM_OPT_TCP_NODELAY => {
                entry.nodelay = value != 0;
                if let (Some(s), Some(h)) = (stack, handle) {
                    if let Some(set) = self.socket_set_mut(s) {
                        set.get_mut::<tcp::Socket>(h).set_nagle_enabled(value == 0);
                    }
                }
            }
            STREAM_OPT_KEEPALIVE_MS => {
                entry.keepalive_ms = value;
                if let (Some(s), Some(h)) = (stack, handle) {
                    if let Some(set) = self.socket_set_mut(s) {
                        let ka = (value > 0).then(|| SmolDuration::from_millis(value));
                        set.get_mut::<tcp::Socket>(h).set_keep_alive(ka);
                    }
                }
            }
            STREAM_OPT_RCVTIMEO_MS => entry.rcvtimeo_ms = value,
            STREAM_OPT_SNDTIMEO_MS => entry.sndtimeo_ms = value,
            _ => return Err(ENOPROTOOPT),
        }
        Ok(())
    }

    pub fn close_tcp_stream(&mut self, id: u64, now_ms: i64) {
        let Some(mut entry) = self.tcp_streams.remove(&id) else {
            return;
        };
        if let Some(p) = entry.pending_connect.take() {
            let _ = p.reply.send(Err(ECONNABORTED));
        }
        for p in entry.pending_reads.drain(..) {
            let _ = p.reply.send(Err(ECONNRESET));
        }
        for p in entry.pending_writes.drain(..) {
            let _ = p.reply.send(Err(EPIPE));
        }
        if let (Some(stack), Some(handle)) = (entry.stack, entry.handle) {
            if let Some(set) = self.socket_set_mut(stack) {
                set.get_mut::<tcp::Socket>(handle).close();
            }
            self.closing_sockets.push(ClosingSocket {
                stack,
                handle,
                deadline_ms: now_ms.saturating_add(ORPHAN_CLOSE_TIMEOUT_MS),
            });
        }
    }

    // ── TCP Listener Operations ─────────────────────────────────────────────

    pub fn open_tcp_listener(
        &mut self,
        family: u32,
        readiness: Box<dyn ReadinessSink>,
    ) -> Result<u64, i64> {
        if family != FAMILY_IPV4 && family != FAMILY_IPV6 {
            return Err(EAFNOSUPPORT);
        }
        if self.total_user_sockets() >= MAX_TOTAL_SOCKETS {
            return Err(EMFILE);
        }
        let default_ip = if family == FAMILY_IPV6 {
            IpAddrRepr::from_ipv6(Ipv6Address::UNSPECIFIED)
        } else {
            IpAddrRepr::from_ipv4(Ipv4Address::UNSPECIFIED)
        };
        let id = self.alloc_id();
        self.tcp_listeners.insert(
            id,
            TcpListenerEntry {
                family,
                bound: false,
                listening: false,
                bound_ip: default_ip,
                port: 0,
                backlog: 8,
                reuse_addr: false,
                v6_only: false,
                listen_slots: Vec::new(),
                ready_queue: VecDeque::new(),
                pending_accepts: VecDeque::new(),
                readiness,
            },
        );
        Ok(id)
    }

    pub fn tcp_listener_bind(
        &mut self,
        id: u64,
        addr: SocketAddrRepr,
    ) -> Result<SocketAddrRepr, i64> {
        let listener_family = self.tcp_listeners.get(&id).ok_or(EINVAL)?.family;
        let ip = match addr.ip.family {
            FAMILY_UNSPEC => {
                if listener_family == FAMILY_IPV6 {
                    IpAddrRepr::from_ipv6(Ipv6Address::UNSPECIFIED)
                } else {
                    IpAddrRepr::from_ipv4(Ipv4Address::UNSPECIFIED)
                }
            }
            FAMILY_IPV4 => {
                let v4 = addr.ip.as_ipv4().ok_or(EINVAL)?;
                IpAddrRepr::from_ipv4(v4)
            }
            FAMILY_IPV6 => {
                let v6 = addr.ip.as_ipv6().ok_or(EINVAL)?;
                IpAddrRepr::from_ipv6(v6)
            }
            _ => return Err(EAFNOSUPPORT),
        };
        if !is_unspecified_ip(ip) {
            let smol_ip = ip.as_smol_ip().ok_or(EINVAL)?;
            if !self.is_local_ip(smol_ip) {
                return Err(EADDRNOTAVAIL);
            }
        }
        let entry = self.tcp_listeners.get(&id).ok_or(EINVAL)?;
        if entry.bound {
            return Err(EINVAL);
        }
        let reuse = entry.reuse_addr;
        let port = if addr.port == 0 {
            self.alloc_ephemeral_port()
        } else {
            let conflict = self.tcp_listeners.iter().any(|(&other_id, l)| {
                other_id != id
                    && l.bound
                    && l.port == addr.port
                    && !(reuse && l.reuse_addr)
                    && (l.bound_ip == ip || is_unspecified_ip(l.bound_ip) || is_unspecified_ip(ip))
            });
            if conflict {
                return Err(EADDRINUSE);
            }
            addr.port
        };
        let entry = self.tcp_listeners.get_mut(&id).unwrap();
        entry.bound = true;
        entry.bound_ip = ip;
        entry.port = port;
        Ok(SocketAddrRepr::new(ip, port))
    }

    pub fn tcp_listener_listen(&mut self, id: u64, backlog: u32) -> Result<(), i64> {
        let entry = self.tcp_listeners.get_mut(&id).ok_or(EINVAL)?;
        if !entry.bound {
            return Err(EINVAL);
        }
        entry.backlog = (backlog as usize).clamp(1, MAX_LISTENER_BACKLOG);
        entry.listening = true;
        self.refill_listener_slots(id);
        Ok(())
    }

    fn refill_listener_slots(&mut self, id: u64) {
        let Some((bound_ip, port, backlog, existing_lo, existing_eth)) =
            self.tcp_listeners.get(&id).map(|l| {
                let lo_cnt = l.listen_slots.iter().filter(|(s, _)| *s == StackId::Lo).count();
                let eth_cnt = l
                    .listen_slots
                    .iter()
                    .filter(|(s, _)| *s == StackId::Eth0)
                    .count();
                (l.bound_ip, l.port, l.backlog, lo_cnt, eth_cnt)
            })
        else {
            return;
        };

        let unspec = is_unspecified_ip(bound_ip);
        let is_lo_ip = match bound_ip.as_smol_ip() {
            Some(IpAddress::Ipv4(v4)) => v4.octets()[0] == 127,
            Some(IpAddress::Ipv6(v6)) => v6 == Ipv6Address::LOCALHOST,
            None => false,
        };
        let want_lo = unspec || is_lo_ip;
        let want_eth = self.eth0.is_some()
            && (unspec
                || (!is_lo_ip
                    && bound_ip
                        .as_smol_ip()
                        .is_some_and(|ip| self.is_local_ip(ip))));

        let specific_addr = if unspec { None } else { bound_ip.as_smol_ip() };
        let mut new_slots = Vec::new();
        if want_lo {
            let need = backlog.saturating_sub(existing_lo);
            for _ in 0..need {
                let mut sock = new_tcp_socket();
                let ep = IpListenEndpoint {
                    addr: specific_addr,
                    port,
                };
                if sock.listen(ep).is_ok() {
                    let h = self.lo.sockets.add(sock);
                    new_slots.push((StackId::Lo, h));
                }
            }
        }
        if want_eth {
            if let Some(eth) = self.eth0.as_mut() {
                let need = backlog.saturating_sub(existing_eth);
                for _ in 0..need {
                    let mut sock = new_tcp_socket();
                    let ep = IpListenEndpoint {
                        addr: specific_addr,
                        port,
                    };
                    if sock.listen(ep).is_ok() {
                        let h = eth.sockets.add(sock);
                        new_slots.push((StackId::Eth0, h));
                    }
                }
            }
        }
        if let Some(l) = self.tcp_listeners.get_mut(&id) {
            l.listen_slots.extend(new_slots);
        }
    }

    pub fn tcp_listener_accept(
        &mut self,
        id: u64,
        flags: u32,
        stream_readiness: Box<dyn ReadinessSink>,
        reply: oneshot::Sender<Result<TcpAcceptReply, i64>>,
    ) {
        let Some(listener) = self.tcp_listeners.get_mut(&id) else {
            let _ = reply.send(Err(EINVAL));
            return;
        };
        if !listener.listening {
            let _ = reply.send(Err(EINVAL));
            return;
        }
        if let Some(accepted) = listener.ready_queue.pop_front() {
            let still_ready = !listener.ready_queue.is_empty();
            listener.readiness.set_rx(still_ready);
            let listener_ready_flags = if still_ready { READY_READABLE } else { 0 };
            let stream_id = self.promote_accepted(accepted, stream_readiness);
            self.refill_listener_slots(id);
            let peer_addr = self.tcp_streams.get(&stream_id).unwrap().remote_addr;
            let _ = reply.send(Ok(TcpAcceptReply {
                stream_id,
                peer_addr,
                listener_ready_flags,
            }));
            return;
        }
        if flags & FLAG_NONBLOCK != 0 {
            let _ = reply.send(Err(EAGAIN));
            return;
        }
        listener.pending_accepts.push_back(PendingAccept { reply });
    }

    pub fn tcp_stream_attach_readiness(&mut self, id: u64, mut readiness: Box<dyn ReadinessSink>) {
        let info = self
            .tcp_streams
            .get(&id)
            .map(|s| (s.stack, s.handle, s.rd_shutdown, s.connecting));
        if let Some((stack, handle, rd_shutdown, connecting)) = info {
            let rf = match (stack, handle) {
                (Some(stack), Some(h)) => self
                    .socket_set(stack)
                    .map(|set| {
                        compute_tcp_ready_flags(set.get::<tcp::Socket>(h), rd_shutdown, connecting)
                    })
                    .unwrap_or(0),
                _ => 0,
            };
            readiness.set_rx(rf & READY_READABLE != 0);
            readiness.set_tx(rf & READY_WRITABLE != 0);
            if let Some(s) = self.tcp_streams.get_mut(&id) {
                s.readiness = readiness;
            }
        }
    }

    fn promote_accepted(
        &mut self,
        accepted: ReadyAccepted,
        mut readiness: Box<dyn ReadinessSink>,
    ) -> u64 {
        let rf = self
            .socket_set(accepted.stack)
            .map(|set| compute_tcp_ready_flags(set.get::<tcp::Socket>(accepted.handle), false, false))
            .unwrap_or(READY_WRITABLE);
        readiness.set_rx(rf & READY_READABLE != 0);
        readiness.set_tx(rf & READY_WRITABLE != 0);
        let family = if accepted.peer_addr.ip.family == FAMILY_IPV6 {
            FAMILY_IPV6
        } else {
            FAMILY_IPV4
        };
        let id = self.alloc_id();
        self.tcp_streams.insert(
            id,
            TcpStreamEntry {
                family,
                stack: Some(accepted.stack),
                handle: Some(accepted.handle),
                local_addr: accepted.local_addr,
                remote_addr: accepted.peer_addr,
                connecting: false,
                was_connected: true,
                rd_shutdown: false,
                nodelay: false,
                keepalive_ms: 0,
                rcvtimeo_ms: 0,
                sndtimeo_ms: 0,
                last_error: 0,
                readiness,
                pending_connect: None,
                pending_reads: VecDeque::new(),
                pending_writes: VecDeque::new(),
            },
        );
        id
    }

    pub fn tcp_listener_local_addr(&self, id: u64) -> Result<SocketAddrRepr, i64> {
        let l = self.tcp_listeners.get(&id).ok_or(EINVAL)?;
        if !l.bound {
            return Err(EINVAL);
        }
        Ok(SocketAddrRepr::new(l.bound_ip, l.port))
    }

    pub fn tcp_listener_set_option(
        &mut self,
        id: u64,
        option_id: u32,
        value: u64,
    ) -> Result<(), i64> {
        let l = self.tcp_listeners.get_mut(&id).ok_or(EINVAL)?;
        match option_id {
            LISTENER_OPT_REUSE_ADDR => l.reuse_addr = value != 0,
            LISTENER_OPT_IPV6_V6ONLY => l.v6_only = value != 0,
            _ => return Err(ENOPROTOOPT),
        }
        Ok(())
    }

    pub fn close_tcp_listener(&mut self, id: u64) {
        let Some(mut listener) = self.tcp_listeners.remove(&id) else {
            return;
        };
        for waiter in listener.pending_accepts.drain(..) {
            let _ = waiter.reply.send(Err(ECONNABORTED));
        }
        for (stack, handle) in listener.listen_slots.drain(..) {
            if let Some(set) = self.socket_set_mut(stack) {
                set.get_mut::<tcp::Socket>(handle).abort();
                set.remove(handle);
            }
        }
        for ready in listener.ready_queue.drain(..) {
            if let Some(set) = self.socket_set_mut(ready.stack) {
                set.get_mut::<tcp::Socket>(ready.handle).abort();
                set.remove(ready.handle);
            }
        }
    }

    // ── UDP Socket Operations ───────────────────────────────────────────────

    pub fn open_udp_socket(
        &mut self,
        family: u32,
        mut readiness: Box<dyn ReadinessSink>,
    ) -> Result<u64, i64> {
        if family != FAMILY_IPV4 && family != FAMILY_IPV6 {
            return Err(EAFNOSUPPORT);
        }
        if self.total_user_sockets() >= MAX_TOTAL_SOCKETS {
            return Err(EMFILE);
        }
        readiness.set_rx(false);
        readiness.set_tx(true);
        let default_ip = if family == FAMILY_IPV6 {
            IpAddrRepr::from_ipv6(Ipv6Address::UNSPECIFIED)
        } else {
            IpAddrRepr::from_ipv4(Ipv4Address::UNSPECIFIED)
        };
        let id = self.alloc_id();
        self.udp_sockets.insert(
            id,
            UdpSocketEntry {
                family,
                lo_handle: None,
                eth_handle: None,
                bound: false,
                bound_ip: default_ip,
                port: 0,
                reuse_addr: false,
                v6_only: false,
                rcvtimeo_ms: 0,
                sndtimeo_ms: 0,
                connected_peer: None,
                readiness,
                pending_recvs: VecDeque::new(),
            },
        );
        Ok(id)
    }

    fn ensure_udp_port(&mut self, id: u64, desired_port: u16) -> Result<u16, i64> {
        let (cur_port, reuse) = {
            let u = self.udp_sockets.get(&id).ok_or(EINVAL)?;
            (u.port, u.reuse_addr)
        };
        if cur_port != 0 {
            return Ok(cur_port);
        }
        let port = if desired_port == 0 {
            self.alloc_ephemeral_port()
        } else {
            let conflict = self.udp_sockets.iter().any(|(&other_id, u)| {
                other_id != id && u.port == desired_port && !(reuse && u.reuse_addr)
            });
            if conflict {
                return Err(EADDRINUSE);
            }
            desired_port
        };
        if let Some(u) = self.udp_sockets.get_mut(&id) {
            u.port = port;
        }
        Ok(port)
    }

    fn ensure_udp_stack_handle(&mut self, id: u64, stack: StackId) -> Result<SocketHandle, i64> {
        let (existing, port, bound_ip) = {
            let u = self.udp_sockets.get(&id).ok_or(EINVAL)?;
            let h = match stack {
                StackId::Lo => u.lo_handle,
                StackId::Eth0 => u.eth_handle,
            };
            (h, u.port, u.bound_ip)
        };
        if let Some(h) = existing {
            return Ok(h);
        }
        if port == 0 {
            return Err(EINVAL);
        }
        let mut sock = new_udp_socket();
        let bind_addr = if is_unspecified_ip(bound_ip) {
            None
        } else {
            match (stack, bound_ip.as_smol_ip()) {
                (StackId::Lo, Some(IpAddress::Ipv4(v4))) if v4.octets()[0] == 127 => {
                    Some(IpAddress::Ipv4(v4))
                }
                (StackId::Lo, Some(IpAddress::Ipv6(v6))) if v6 == Ipv6Address::LOCALHOST => {
                    Some(IpAddress::Ipv6(v6))
                }
                (StackId::Eth0, Some(ip)) => Some(ip),
                _ => None,
            }
        };
        let listen_ep = IpListenEndpoint {
            addr: bind_addr,
            port,
        };
        if sock.bind(listen_ep).is_err() {
            return Err(EADDRINUSE);
        }
        let handle = match stack {
            StackId::Lo => self.lo.sockets.add(sock),
            StackId::Eth0 => {
                let eth = self.eth0.as_mut().ok_or(ENETUNREACH)?;
                eth.sockets.add(sock)
            }
        };
        if let Some(u) = self.udp_sockets.get_mut(&id) {
            match stack {
                StackId::Lo => u.lo_handle = Some(handle),
                StackId::Eth0 => u.eth_handle = Some(handle),
            }
        }
        Ok(handle)
    }

    pub fn udp_bind(&mut self, id: u64, addr: SocketAddrRepr) -> Result<SocketAddrRepr, i64> {
        let (udp_family, already_bound) = {
            let u = self.udp_sockets.get(&id).ok_or(EINVAL)?;
            (u.family, u.bound)
        };
        if already_bound {
            return Err(EINVAL);
        }
        let ip = match addr.ip.family {
            FAMILY_UNSPEC => {
                if udp_family == FAMILY_IPV6 {
                    IpAddrRepr::from_ipv6(Ipv6Address::UNSPECIFIED)
                } else {
                    IpAddrRepr::from_ipv4(Ipv4Address::UNSPECIFIED)
                }
            }
            FAMILY_IPV4 => IpAddrRepr::from_ipv4(addr.ip.as_ipv4().ok_or(EINVAL)?),
            FAMILY_IPV6 => IpAddrRepr::from_ipv6(addr.ip.as_ipv6().ok_or(EINVAL)?),
            _ => return Err(EAFNOSUPPORT),
        };
        if !is_unspecified_ip(ip) {
            let smol_ip = ip.as_smol_ip().ok_or(EINVAL)?;
            if !self.is_local_ip(smol_ip) {
                return Err(EADDRNOTAVAIL);
            }
        }
        let port = self.ensure_udp_port(id, addr.port)?;
        if let Some(u) = self.udp_sockets.get_mut(&id) {
            u.bound_ip = ip;
        }
        let unspec = is_unspecified_ip(ip);
        let is_lo_ip = match ip.as_smol_ip() {
            Some(IpAddress::Ipv4(v4)) => v4.octets()[0] == 127,
            Some(IpAddress::Ipv6(v6)) => v6 == Ipv6Address::LOCALHOST,
            None => false,
        };
        if unspec {
            self.ensure_udp_stack_handle(id, StackId::Lo)?;
            if self.eth0.is_some() {
                let _ = self.ensure_udp_stack_handle(id, StackId::Eth0);
            }
        } else if is_lo_ip {
            self.ensure_udp_stack_handle(id, StackId::Lo)?;
        } else {
            self.ensure_udp_stack_handle(id, StackId::Eth0)?;
        }
        if let Some(u) = self.udp_sockets.get_mut(&id) {
            u.bound = true;
        }
        Ok(SocketAddrRepr::new(ip, port))
    }

    pub fn udp_connect(&mut self, id: u64, remote: SocketAddrRepr) -> Result<SocketAddrRepr, i64> {
        let remote_ip = remote.ip.as_smol_ip().ok_or(EAFNOSUPPORT)?;
        if remote.port == 0 {
            return Err(EINVAL);
        }
        let (stack, local_ip) = match remote_ip {
            IpAddress::Ipv4(v4) => {
                if v4.octets()[0] == 127 || self.is_local_ipv4(v4) {
                    (StackId::Lo, IpAddrRepr::from_ipv4(Ipv4Address::new(127, 0, 0, 1)))
                } else {
                    let eth = self.eth0.as_ref().ok_or(ENETUNREACH)?;
                    let cidr = eth.ipv4_cidr.ok_or(ENETUNREACH)?;
                    (StackId::Eth0, IpAddrRepr::from_ipv4(cidr.address()))
                }
            }
            IpAddress::Ipv6(v6) => {
                if v6 == Ipv6Address::LOCALHOST || self.is_local_ip(IpAddress::Ipv6(v6)) {
                    (StackId::Lo, IpAddrRepr::from_ipv6(Ipv6Address::LOCALHOST))
                } else {
                    let eth = self.eth0.as_ref().ok_or(ENETUNREACH)?;
                    let src = if v6.is_unicast_link_local() {
                        eth.ipv6_link_local.address()
                    } else {
                        eth.primary_ipv6().address()
                    };
                    (StackId::Eth0, IpAddrRepr::from_ipv6(src))
                }
            }
        };
        let port = self.ensure_udp_port(id, 0)?;
        let _ = self.ensure_udp_stack_handle(id, stack)?;
        let u = self.udp_sockets.get_mut(&id).ok_or(EINVAL)?;
        if !u.bound {
            u.bound_ip = local_ip;
        }
        u.connected_peer = Some((remote_ip, remote.port));
        Ok(SocketAddrRepr::new(u.bound_ip, port))
    }

    pub fn udp_send_to(
        &mut self,
        id: u64,
        remote: SocketAddrRepr,
        data: &[u8],
    ) -> Result<(usize, u32), i64> {
        if data.len() > MAX_UDP_PAYLOAD {
            return Err(EMSGSIZE);
        }
        let u = self.udp_sockets.get(&id).ok_or(EINVAL)?;
        let (dest_ip, dest_port) = if remote.ip.family == FAMILY_UNSPEC {
            u.connected_peer.ok_or(EINVAL)?
        } else {
            let ip = remote.ip.as_smol_ip().ok_or(EAFNOSUPPORT)?;
            if remote.port == 0 {
                return Err(EINVAL);
            }
            (ip, remote.port)
        };

        let (desired_stack, local_ip) = match dest_ip {
            IpAddress::Ipv4(v4) => {
                if v4.octets()[0] == 127 || self.is_local_ipv4(v4) {
                    (StackId::Lo, IpAddrRepr::from_ipv4(Ipv4Address::new(127, 0, 0, 1)))
                } else {
                    let eth = self.eth0.as_ref().ok_or(ENETUNREACH)?;
                    let cidr = eth.ipv4_cidr.ok_or(ENETUNREACH)?;
                    (StackId::Eth0, IpAddrRepr::from_ipv4(cidr.address()))
                }
            }
            IpAddress::Ipv6(v6) => {
                if v6 == Ipv6Address::LOCALHOST || self.is_local_ip(IpAddress::Ipv6(v6)) {
                    (StackId::Lo, IpAddrRepr::from_ipv6(Ipv6Address::LOCALHOST))
                } else {
                    let eth = self.eth0.as_ref().ok_or(ENETUNREACH)?;
                    let src = if v6.is_unicast_link_local() {
                        eth.ipv6_link_local.address()
                    } else {
                        eth.primary_ipv6().address()
                    };
                    (StackId::Eth0, IpAddrRepr::from_ipv6(src))
                }
            }
        };
        let _ = self.ensure_udp_port(id, 0)?;
        if let Some(u) = self.udp_sockets.get_mut(&id) {
            if !u.bound && is_unspecified_ip(u.bound_ip) {
                u.bound_ip = local_ip;
            }
        }
        let handle = self.ensure_udp_stack_handle(id, desired_stack)?;
        let set = self.socket_set_mut(desired_stack).ok_or(ENETUNREACH)?;
        let sock = set.get_mut::<udp::Socket>(handle);
        if !sock.can_send() {
            return Err(EAGAIN);
        }
        let target_ip = if desired_stack == StackId::Lo {
            match dest_ip {
                IpAddress::Ipv4(_) => IpAddress::Ipv4(Ipv4Address::new(127, 0, 0, 1)),
                IpAddress::Ipv6(_) => IpAddress::Ipv6(Ipv6Address::LOCALHOST),
            }
        } else {
            dest_ip
        };
        let meta = udp::UdpMetadata::from(IpEndpoint::new(target_ip, dest_port));
        sock.send_slice(data, meta).map_err(|_| EMSGSIZE)?;
        let mut rf = 0u32;
        if sock.can_recv() {
            rf |= READY_READABLE;
        }
        if sock.can_send() {
            rf |= READY_WRITABLE;
        }
        if let Some(u) = self.udp_sockets.get_mut(&id) {
            u.readiness.set_tx(rf & READY_WRITABLE != 0);
        }
        Ok((data.len(), rf))
    }

    fn try_udp_recv_from_handles(
        &mut self,
        lo_handle: Option<SocketHandle>,
        eth_handle: Option<SocketHandle>,
        max_len: usize,
        peek: bool,
    ) -> Option<(Vec<u8>, SocketAddrRepr, u32)> {
        let mut recvd: Option<(Vec<u8>, SocketAddrRepr)> = None;
        if let Some(h) = lo_handle {
            let sock = self.lo.sockets.get_mut::<udp::Socket>(h);
            if sock.can_recv() {
                let res = if peek {
                    sock.peek()
                        .ok()
                        .map(|(buf, meta)| (buf[..buf.len().min(max_len)].to_vec(), *meta))
                } else {
                    sock.recv()
                        .ok()
                        .map(|(buf, meta)| (buf[..buf.len().min(max_len)].to_vec(), meta))
                };
                if let Some((data, meta)) = res {
                    recvd = Some((
                        data,
                        SocketAddrRepr::from_smol(meta.endpoint.addr, meta.endpoint.port),
                    ));
                }
            }
        }
        if recvd.is_none() {
            if let (Some(h), Some(eth)) = (eth_handle, self.eth0.as_mut()) {
                let sock = eth.sockets.get_mut::<udp::Socket>(h);
                if sock.can_recv() {
                    let res = if peek {
                        sock.peek()
                            .ok()
                            .map(|(buf, meta)| (buf[..buf.len().min(max_len)].to_vec(), *meta))
                    } else {
                        sock.recv()
                            .ok()
                            .map(|(buf, meta)| (buf[..buf.len().min(max_len)].to_vec(), meta))
                    };
                    if let Some((data, meta)) = res {
                        recvd = Some((
                            data,
                            SocketAddrRepr::from_smol(meta.endpoint.addr, meta.endpoint.port),
                        ));
                    }
                }
            }
        }
        let (data, peer_addr) = recvd?;
        let mut can_rx = false;
        let mut can_tx = false;
        if let Some(h) = lo_handle {
            let s = self.lo.sockets.get::<udp::Socket>(h);
            can_rx |= s.can_recv();
            can_tx |= s.can_send();
        }
        if let (Some(h), Some(eth)) = (eth_handle, self.eth0.as_ref()) {
            let s = eth.sockets.get::<udp::Socket>(h);
            can_rx |= s.can_recv();
            can_tx |= s.can_send();
        }
        let mut rf = 0u32;
        if can_rx {
            rf |= READY_READABLE;
        }
        if can_tx {
            rf |= READY_WRITABLE;
        }
        Some((data, peer_addr, rf))
    }

    pub fn udp_recv_from(
        &mut self,
        id: u64,
        max_len: usize,
        flags: u32,
        now_ms: i64,
        reply: oneshot::Sender<Result<UdpRecvReply, i64>>,
    ) {
        let Some((lo_h, eth_h, rcvtimeo)) = self
            .udp_sockets
            .get(&id)
            .map(|u| (u.lo_handle, u.eth_handle, u.rcvtimeo_ms))
        else {
            let _ = reply.send(Err(EINVAL));
            return;
        };
        let peek = flags & FLAG_PEEK != 0;
        let nonblock = flags & FLAG_NONBLOCK != 0;
        if let Some((data, peer_addr, rf)) =
            self.try_udp_recv_from_handles(lo_h, eth_h, max_len, peek)
        {
            if let Some(u) = self.udp_sockets.get_mut(&id) {
                u.readiness.set_rx(rf & READY_READABLE != 0);
            }
            let _ = reply.send(Ok(UdpRecvReply {
                data,
                peer_addr,
                ready_flags: rf,
            }));
            return;
        }
        if nonblock {
            let _ = reply.send(Err(EAGAIN));
            return;
        }
        if let Some(u) = self.udp_sockets.get_mut(&id) {
            let deadline_ms = if rcvtimeo > 0 {
                Some(now_ms.saturating_add(rcvtimeo as i64))
            } else {
                None
            };
            u.pending_recvs.push_back(PendingUdpRecv {
                max_len: max_len.min(65536),
                peek,
                deadline_ms,
                reply,
            });
        }
    }

    pub fn udp_local_addr(&self, id: u64) -> Result<SocketAddrRepr, i64> {
        let u = self.udp_sockets.get(&id).ok_or(EINVAL)?;
        Ok(SocketAddrRepr::new(u.bound_ip, u.port))
    }

    pub fn udp_peer_addr(&self, id: u64) -> Result<SocketAddrRepr, i64> {
        let u = self.udp_sockets.get(&id).ok_or(EINVAL)?;
        let (ip, port) = u.connected_peer.ok_or(ENOTCONN)?;
        Ok(SocketAddrRepr::from_smol(ip, port))
    }

    pub fn udp_set_option(&mut self, id: u64, option_id: u32, value: u64) -> Result<(), i64> {
        let u = self.udp_sockets.get_mut(&id).ok_or(EINVAL)?;
        match option_id {
            UDP_OPT_REUSE_ADDR => u.reuse_addr = value != 0,
            UDP_OPT_RCVTIMEO_MS => u.rcvtimeo_ms = value,
            UDP_OPT_SNDTIMEO_MS => u.sndtimeo_ms = value,
            UDP_OPT_IPV6_V6ONLY => u.v6_only = value != 0,
            _ => return Err(ENOPROTOOPT),
        }
        Ok(())
    }

    pub fn close_udp_socket(&mut self, id: u64) {
        let Some(mut u) = self.udp_sockets.remove(&id) else {
            return;
        };
        for p in u.pending_recvs.drain(..) {
            let _ = p.reply.send(Err(ECONNABORTED));
        }
        if let Some(handle) = u.lo_handle {
            self.lo.sockets.get_mut::<udp::Socket>(handle).close();
            self.lo.sockets.remove(handle);
        }
        if let Some(handle) = u.eth_handle {
            if let Some(eth) = self.eth0.as_mut() {
                eth.sockets.get_mut::<udp::Socket>(handle).close();
                eth.sockets.remove(handle);
            }
        }
    }

    // ── Ping & DNS ──────────────────────────────────────────────────────────

    pub fn start_ping(
        &mut self,
        target: IpAddrRepr,
        seq: u16,
        timeout_ms: u32,
        payload_len: u32,
        now_ms: i64,
        reply: oneshot::Sender<Result<PingReply, i64>>,
    ) {
        let target_ip = match target.family {
            FAMILY_IPV4 | FAMILY_IPV6 => match target.as_smol_ip() {
                Some(ip) => ip,
                None => {
                    let _ = reply.send(Err(EINVAL));
                    return;
                }
            },
            _ => {
                let _ = reply.send(Err(EAFNOSUPPORT));
                return;
            }
        };
        if payload_len > 128 {
            let _ = reply.send(Err(EINVAL));
            return;
        }
        if self.is_local_ip(target_ip) {
            let _ = reply.send(Ok(PingReply {
                responder: IpAddrRepr::from_smol_ip(target_ip),
                rtt_us: 0,
                ttl: 64,
                reply_bytes: payload_len + ICMP_ECHO_HEADER_LEN as u32,
            }));
            return;
        }
        if self.pending_pings.len() >= MAX_PENDING_PINGS {
            let _ = reply.send(Err(EAGAIN));
            return;
        }
        let Some(eth) = self.eth0.as_mut() else {
            let _ = reply.send(Err(ENETUNREACH));
            return;
        };
        if !eth.link_up {
            let _ = reply.send(Err(ENETUNREACH));
            return;
        }

        let payload_len = payload_len as usize;
        let mut payload = vec![0u8; payload_len];
        for (i, b) in payload.iter_mut().enumerate() {
            *b = (i & 0xff) as u8;
        }
        match target_ip {
            IpAddress::Ipv4(ipv4) => {
                if eth.ipv4_cidr.is_none() {
                    let _ = reply.send(Err(ENETUNREACH));
                    return;
                }
                let repr = Icmpv4Repr::EchoRequest {
                    ident: eth.icmp_ident,
                    seq_no: seq,
                    data: &payload,
                };
                let sock = eth.sockets.get_mut::<icmp::Socket>(eth.icmp_handle);
                let Ok(buf) = sock.send(repr.buffer_len(), IpAddress::Ipv4(ipv4)) else {
                    let _ = reply.send(Err(EAGAIN));
                    return;
                };
                let mut packet = Icmpv4Packet::new_unchecked(buf);
                repr.emit(&mut packet, &ChecksumCapabilities::default());
            }
            IpAddress::Ipv6(ipv6) => {
                let src_v6 = if ipv6.is_unicast_link_local() {
                    eth.ipv6_link_local.address()
                } else {
                    eth.primary_ipv6().address()
                };
                let repr = Icmpv6Repr::EchoRequest {
                    ident: eth.icmp_ident,
                    seq_no: seq,
                    data: &payload,
                };
                let sock = eth.sockets.get_mut::<icmp::Socket>(eth.icmp_handle);
                let Ok(buf) = sock.send(repr.buffer_len(), IpAddress::Ipv6(ipv6)) else {
                    let _ = reply.send(Err(EAGAIN));
                    return;
                };
                let mut packet = Icmpv6Packet::new_unchecked(buf);
                repr.emit(&src_v6, &ipv6, &mut packet, &ChecksumCapabilities::default());
            }
        }

        let timeout = i64::from(timeout_ms.clamp(100, 30_000));
        self.pending_pings.push(PendingPing {
            seq,
            target: target_ip,
            sent_at_ms: now_ms,
            deadline_ms: now_ms.saturating_add(timeout),
            reply,
        });
    }

    pub fn start_resolve_host(
        &mut self,
        hostname: &str,
        family_hint: u32,
        timeout_ms: u32,
        now_ms: i64,
        reply: oneshot::Sender<Result<ResolveReply, i64>>,
    ) {
        let name = hostname.trim();
        if name.is_empty() || name.len() > 255 {
            let _ = reply.send(Err(EINVAL));
            return;
        }
        if family_hint != FAMILY_UNSPEC && family_hint != FAMILY_IPV4 && family_hint != FAMILY_IPV6
        {
            let _ = reply.send(Err(EAFNOSUPPORT));
            return;
        }

        if let Some(ip) = parse_ip_str(name) {
            if family_hint != FAMILY_UNSPEC && ip.family != family_hint {
                let _ = reply.send(Err(EAFNOSUPPORT));
                return;
            }
            let _ = reply.send(Ok(ResolveReply {
                addrs: vec![ip],
                ttl_secs: 0,
            }));
            return;
        }

        if let Some(addrs) = self.hosts.lookup(name, family_hint) {
            let _ = reply.send(Ok(ResolveReply { addrs, ttl_secs: 0 }));
            return;
        }

        let query_family = if family_hint == FAMILY_IPV6 {
            FAMILY_IPV6
        } else {
            FAMILY_IPV4
        };

        if let Some((addrs, ttl_secs)) = self.dns_cache.lookup(name, query_family, now_ms) {
            self.dns_cache_hits += 1;
            let _ = reply.send(Ok(ResolveReply { addrs, ttl_secs }));
            return;
        }

        self.dns_cache_misses += 1;

        if self.pending_dns.len() >= MAX_PENDING_DNS {
            let _ = reply.send(Err(EAGAIN));
            return;
        }
        if self.active_dns_servers().is_empty() {
            let _ = reply.send(Err(ENETUNREACH));
            return;
        }
        let Some(eth) = self.eth0.as_mut() else {
            let _ = reply.send(Err(ENETUNREACH));
            return;
        };
        if eth.ipv4_cidr.is_none() || !eth.link_up {
            let _ = reply.send(Err(ENETUNREACH));
            return;
        }

        let qtype = if query_family == FAMILY_IPV6 {
            DnsQueryType::Aaaa
        } else {
            DnsQueryType::A
        };
        let cx = eth.iface.context();
        let dns_sock = eth.sockets.get_mut::<dns::Socket>(eth.dns_handle);
        match dns_sock.start_query(cx, name, qtype) {
            Ok(handle) => {
                let timeout = i64::from(timeout_ms.clamp(200, 30_000));
                self.pending_dns.push(PendingDns {
                    handle,
                    hostname: name.to_string(),
                    family: query_family,
                    deadline_ms: now_ms.saturating_add(timeout),
                    reply,
                });
            }
            Err(dns::StartQueryError::InvalidName | dns::StartQueryError::NameTooLong) => {
                let _ = reply.send(Err(EINVAL));
            }
            Err(dns::StartQueryError::NoFreeSlot) => {
                let _ = reply.send(Err(EAGAIN));
            }
        }
    }

    // ── Main Poll Loop ──────────────────────────────────────────────────────

    pub fn poll(&mut self, now_ms: i64) -> PollOutcome {
        let timestamp = Instant::from_millis(now_ms);
        let mut dns_servers_changed = None;
        let mut next_delay: Option<u64> = None;

        // 0. Pump loopback interface.
        self.lo.poll_loopback(timestamp);
        if let Some(delay) = self.lo.iface.poll_delay(timestamp, &self.lo.sockets) {
            let ms = delay.total_millis();
            next_delay = Some(next_delay.map_or(ms, |d| d.min(ms)));
        }

        // 1. Poll eth0 (DHCPv4, ICMP, DNS, TCP/UDP).
        if let Some(eth) = self.eth0.as_mut() {
            let _ = eth.iface.poll(timestamp, &mut eth.device, &mut eth.sockets);

            if eth.dhcp_enabled {
                let dhcp_update = match eth.sockets.get_mut::<dhcpv4::Socket>(eth.dhcp_handle).poll()
                {
                    Some(dhcpv4::Event::Configured(config)) => Some(Some((
                        config.address,
                        config.router,
                        config.dns_servers.iter().copied().collect::<Vec<_>>(),
                    ))),
                    Some(dhcpv4::Event::Deconfigured) => Some(None),
                    None => None,
                };
                match dhcp_update {
                    Some(Some((address, router, new_dns))) => {
                        log::info!(
                            "eth0 dhcp configured: ip={} gw={:?} dns={:?}",
                            address,
                            router,
                            new_dns
                        );
                        eth.apply_ipv4(Some(address), router);
                        self.fib.remove_routes_by_iface_and_source(1, Some(RouteSource::Dhcp));
                        if let Some(pfx) = IpPrefix::new(
                            std::net::IpAddr::V4(address.address()),
                            address.prefix_len(),
                        ) {
                            self.fib.add_route(RouteEntry {
                                prefix: pfx,
                                next_hop: None,
                                oif: 1,
                                metric: 10,
                                source: RouteSource::Dhcp,
                            });
                        }
                        if let Some(gw) = router {
                            if let Some(def) = IpPrefix::new(
                                std::net::IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED),
                                0,
                            ) {
                                self.fib.add_route(RouteEntry {
                                    prefix: def,
                                    next_hop: Some(std::net::IpAddr::V4(gw)),
                                    oif: 1,
                                    metric: 100,
                                    source: RouteSource::Dhcp,
                                });
                            }
                        }
                        if new_dns != self.dhcp_dns_servers {
                            self.dhcp_dns_servers = new_dns;
                            if self.static_dns_servers.is_none() {
                                let active = self.dhcp_dns_servers.clone();
                                eth.update_dns_servers(&active);
                                dns_servers_changed = Some(active);
                            }
                        }
                    }
                    Some(None) => {
                        log::warn!("eth0 dhcp deconfigured");
                        eth.apply_ipv4(None, None);
                        self.fib.remove_routes_by_iface_and_source(1, Some(RouteSource::Dhcp));
                        if !self.dhcp_dns_servers.is_empty() {
                            self.dhcp_dns_servers.clear();
                            if self.static_dns_servers.is_none() {
                                eth.update_dns_servers(&[]);
                                dns_servers_changed = Some(Vec::new());
                            }
                        }
                    }
                    None => {}
                }
            }

            let icmp_ident = eth.icmp_ident;
            let ll_v6 = eth.ipv6_link_local.address();
            let primary_v6 = eth.primary_ipv6().address();
            let icmp_sock = eth.sockets.get_mut::<icmp::Socket>(eth.icmp_handle);
            while icmp_sock.can_recv() {
                let Ok((data, peer)) = icmp_sock.recv() else {
                    break;
                };
                let parsed = match peer {
                    IpAddress::Ipv4(_) => Icmpv4Packet::new_checked(data)
                        .ok()
                        .and_then(|pkt| {
                            Icmpv4Repr::parse(&pkt, &ChecksumCapabilities::default()).ok()
                        })
                        .and_then(|repr| match repr {
                            Icmpv4Repr::EchoReply {
                                ident,
                                seq_no,
                                data: payload,
                            } => Some((ident, seq_no, payload.len())),
                            _ => None,
                        }),
                    IpAddress::Ipv6(peer_v6) => Icmpv6Packet::new_checked(data)
                        .ok()
                        .and_then(|pkt| {
                            let dst_first = if peer_v6.is_unicast_link_local() {
                                ll_v6
                            } else {
                                primary_v6
                            };
                            Icmpv6Repr::parse(
                                &peer_v6,
                                &dst_first,
                                &pkt,
                                &ChecksumCapabilities::default(),
                            )
                            .or_else(|_| {
                                Icmpv6Repr::parse(
                                    &peer_v6,
                                    &ll_v6,
                                    &pkt,
                                    &ChecksumCapabilities::default(),
                                )
                            })
                            .ok()
                        })
                        .and_then(|repr| match repr {
                            Icmpv6Repr::EchoReply {
                                ident,
                                seq_no,
                                data: payload,
                            } => Some((ident, seq_no, payload.len())),
                            _ => None,
                        }),
                };
                if let Some((ident, seq_no, payload_len)) = parsed {
                    if ident != icmp_ident {
                        continue;
                    }
                    if let Some(pos) = self
                        .pending_pings
                        .iter()
                        .position(|p| p.seq == seq_no && p.target == peer)
                    {
                        let pending = self.pending_pings.swap_remove(pos);
                        let rtt_ms = (now_ms - pending.sent_at_ms).max(0) as u64;
                        let rtt_us = rtt_ms.saturating_mul(1000).min(u32::MAX as u64) as u32;
                        let _ = pending.reply.send(Ok(PingReply {
                            responder: IpAddrRepr::from_smol_ip(peer),
                            rtt_us,
                            ttl: 64,
                            reply_bytes: (payload_len + ICMP_ECHO_HEADER_LEN) as u32,
                        }));
                    }
                }
            }

            let dns_sock = eth.sockets.get_mut::<dns::Socket>(eth.dns_handle);
            let mut idx = 0;
            while idx < self.pending_dns.len() {
                let handle = self.pending_dns[idx].handle;
                match dns_sock.get_query_result(handle) {
                    Ok(addrs) => {
                        let pending = self.pending_dns.swap_remove(idx);
                        let resolved: Vec<IpAddrRepr> = addrs
                            .into_iter()
                            .map(IpAddrRepr::from_smol_ip)
                            .collect();
                        if resolved.is_empty() {
                            let _ = pending.reply.send(Err(ENOENT));
                        } else {
                            self.dns_cache.insert(
                                &pending.hostname,
                                pending.family,
                                resolved.clone(),
                                DNS_DEFAULT_TTL_SECS,
                                now_ms,
                            );
                            let _ = pending.reply.send(Ok(ResolveReply {
                                addrs: resolved,
                                ttl_secs: DNS_DEFAULT_TTL_SECS,
                            }));
                        }
                    }
                    Err(dns::GetQueryResultError::Pending) => {
                        if now_ms >= self.pending_dns[idx].deadline_ms {
                            let pending = self.pending_dns.swap_remove(idx);
                            dns_sock.cancel_query(pending.handle);
                            self.dns_timeouts += 1;
                            let _ = pending.reply.send(Err(ETIMEDOUT));
                        } else {
                            idx += 1;
                        }
                    }
                    Err(dns::GetQueryResultError::Failed) => {
                        let pending = self.pending_dns.swap_remove(idx);
                        let _ = pending.reply.send(Err(ENOENT));
                    }
                }
            }
        }

        // 2. Advance TCP listeners (promote newly Established slots + wake accept waiters).
        let listener_ids: Vec<u64> = self.tcp_listeners.keys().copied().collect();
        for lid in listener_ids {
            let mut promoted = Vec::new();
            if let Some(l) = self.tcp_listeners.get_mut(&lid) {
                let mut idx = 0;
                while idx < l.listen_slots.len() {
                    let (stack, handle) = l.listen_slots[idx];
                    let state_opt = match stack {
                        StackId::Lo => Some(self.lo.sockets.get::<tcp::Socket>(handle)),
                        StackId::Eth0 => self
                            .eth0
                            .as_ref()
                            .map(|e| e.sockets.get::<tcp::Socket>(handle)),
                    };
                    if let Some(sock) = state_opt {
                        if matches!(
                            sock.state(),
                            tcp::State::Established | tcp::State::CloseWait
                        ) {
                            let local_addr = ep_to_socket_addr(sock.local_endpoint());
                            let peer_addr = ep_to_socket_addr(sock.remote_endpoint());
                            let family_mismatch = (l.family == FAMILY_IPV4
                                && peer_addr.ip.family == FAMILY_IPV6)
                                || (l.family == FAMILY_IPV6
                                    && l.v6_only
                                    && peer_addr.ip.family == FAMILY_IPV4);
                            l.listen_slots.swap_remove(idx);
                            if family_mismatch {
                                if let Some(set) = match stack {
                                    StackId::Lo => Some(&mut self.lo.sockets),
                                    StackId::Eth0 => self.eth0.as_mut().map(|e| &mut e.sockets),
                                } {
                                    set.get_mut::<tcp::Socket>(handle).abort();
                                    set.remove(handle);
                                }
                            } else {
                                promoted.push(ReadyAccepted {
                                    stack,
                                    handle,
                                    local_addr,
                                    peer_addr,
                                });
                            }
                            continue;
                        } else if sock.state() == tcp::State::Closed {
                            // Handshake aborted before Established; remove & refill.
                            l.listen_slots.swap_remove(idx);
                            if let Some(set) = match stack {
                                StackId::Lo => Some(&mut self.lo.sockets),
                                StackId::Eth0 => self.eth0.as_mut().map(|e| &mut e.sockets),
                            } {
                                set.remove(handle);
                            }
                            continue;
                        }
                    }
                    idx += 1;
                }
                for item in promoted {
                    l.ready_queue.push_back(item);
                }
            }

            // Deliver to live pending accept waiters (Guardrail #8: skip closed waiters).
            loop {
                let waiter_opt = self.tcp_listeners.get_mut(&lid).and_then(|l| {
                    while let Some(w) = l.pending_accepts.pop_front() {
                        if !w.reply.is_closed() {
                            return Some(w);
                        }
                    }
                    None
                });
                let Some(waiter) = waiter_opt else {
                    break;
                };
                let accepted_opt = self
                    .tcp_listeners
                    .get_mut(&lid)
                    .and_then(|l| l.ready_queue.pop_front());
                let Some(accepted) = accepted_opt else {
                    // Put waiter back if queue was empty.
                    if let Some(l) = self.tcp_listeners.get_mut(&lid) {
                        l.pending_accepts.push_front(waiter);
                    }
                    break;
                };
                let still_ready = self
                    .tcp_listeners
                    .get(&lid)
                    .is_some_and(|l| !l.ready_queue.is_empty());
                let listener_ready_flags = if still_ready { READY_READABLE } else { 0 };
                let peer_addr = accepted.peer_addr;
                let stream_id = self.promote_accepted(accepted, Box::new(NoopReadiness));
                let _ = waiter.reply.send(Ok(TcpAcceptReply {
                    stream_id,
                    peer_addr,
                    listener_ready_flags,
                }));
            }

            if let Some(l) = self.tcp_listeners.get_mut(&lid) {
                l.readiness.set_rx(!l.ready_queue.is_empty());
            }
            self.refill_listener_slots(lid);
        }

        // 3. Advance TCP streams (connect completion, pending reads/writes, epoll readiness).
        let stream_ids: Vec<u64> = self.tcp_streams.keys().copied().collect();
        for sid in stream_ids {
            let Some((stack, handle)) = self
                .tcp_streams
                .get(&sid)
                .and_then(|s| Some((s.stack?, s.handle?)))
            else {
                continue;
            };
            let set = match stack {
                StackId::Lo => &mut self.lo.sockets,
                StackId::Eth0 => match self.eth0.as_mut() {
                    Some(e) => &mut e.sockets,
                    None => continue,
                },
            };
            let sock = set.get_mut::<tcp::Socket>(handle);
            let entry = self.tcp_streams.get_mut(&sid).unwrap();

            // 3a. Connect completion
            if entry.connecting {
                match sock.state() {
                    tcp::State::Established | tcp::State::CloseWait => {
                        entry.connecting = false;
                        entry.was_connected = true;
                        entry.last_error = 0;
                        let rf = compute_tcp_ready_flags(sock, entry.rd_shutdown, false);
                        if let Some(p) = entry.pending_connect.take() {
                            let _ = p.reply.send(Ok(TcpConnectReply {
                                local_addr: entry.local_addr,
                                ready_flags: rf,
                            }));
                        }
                    }
                    tcp::State::Closed => {
                        entry.connecting = false;
                        entry.last_error = ECONNREFUSED;
                        if let Some(p) = entry.pending_connect.take() {
                            let _ = p.reply.send(Err(ECONNREFUSED));
                        }
                    }
                    _ => {
                        if let Some(ref p) = entry.pending_connect {
                            if now_ms >= p.deadline_ms {
                                sock.abort();
                                entry.connecting = false;
                                entry.last_error = ETIMEDOUT;
                                let p = entry.pending_connect.take().unwrap();
                                let _ = p.reply.send(Err(ETIMEDOUT));
                            } else {
                                let rem = (p.deadline_ms - now_ms) as u64;
                                next_delay = Some(next_delay.map_or(rem, |d| d.min(rem)));
                            }
                        }
                    }
                }
            }

            // 3b. Pending reads (FIFO queue; Guardrail #8: skip closed waiters before consuming bytes)
            if !entry.connecting {
                let mut remaining_reads = VecDeque::new();
                while let Some(p) = entry.pending_reads.pop_front() {
                    if p.reply.is_closed() {
                        // Cancelled by client; leave bytes untouched in smoltcp buffer.
                        continue;
                    }
                    if sock.can_recv() {
                        let mut buf = vec![0u8; p.max_len];
                        let n = if p.peek {
                            sock.peek_slice(&mut buf).unwrap_or(0)
                        } else {
                            sock.recv_slice(&mut buf).unwrap_or(0)
                        };
                        buf.truncate(n);
                        let rf = compute_tcp_ready_flags(sock, entry.rd_shutdown, false);
                        let _ = p.reply.send(Ok(TcpReadReply {
                            data: buf,
                            ready_flags: rf,
                        }));
                    } else if !sock.may_recv() || entry.rd_shutdown {
                        let rf = compute_tcp_ready_flags(sock, entry.rd_shutdown, false);
                        let _ = p.reply.send(Ok(TcpReadReply {
                            data: Vec::new(),
                            ready_flags: rf,
                        }));
                    } else if p.deadline_ms.is_some_and(|dl| now_ms >= dl) {
                        let _ = p.reply.send(Err(ETIMEDOUT));
                    } else {
                        if let Some(dl) = p.deadline_ms {
                            let rem = (dl - now_ms) as u64;
                            next_delay = Some(next_delay.map_or(rem, |d| d.min(rem)));
                        }
                        remaining_reads.push_back(p);
                    }
                }
                entry.pending_reads = remaining_reads;

                // 3c. Pending writes (FIFO queue)
                let mut remaining_writes = VecDeque::new();
                while let Some(p) = entry.pending_writes.pop_front() {
                    if p.reply.is_closed() {
                        continue;
                    }
                    if !sock.may_send() {
                        let _ = p.reply.send(Err(EPIPE));
                    } else if sock.can_send() {
                        let n = sock.send_slice(&p.data).unwrap_or(0);
                        let rf = compute_tcp_ready_flags(sock, entry.rd_shutdown, false);
                        let _ = p.reply.send(Ok(TcpWriteReply {
                            count: n,
                            ready_flags: rf,
                        }));
                    } else if p.deadline_ms.is_some_and(|dl| now_ms >= dl) {
                        let _ = p.reply.send(Err(ETIMEDOUT));
                    } else {
                        if let Some(dl) = p.deadline_ms {
                            let rem = (dl - now_ms) as u64;
                            next_delay = Some(next_delay.map_or(rem, |d| d.min(rem)));
                        }
                        remaining_writes.push_back(p);
                    }
                }
                entry.pending_writes = remaining_writes;
            }

            // 3d. Sync level-triggered epoll readiness sinks.
            let rf = compute_tcp_ready_flags(sock, entry.rd_shutdown, entry.connecting);
            entry
                .readiness
                .set_rx((rf & (READY_READABLE | READY_HANGUP | READY_ERROR)) != 0);
            entry
                .readiness
                .set_tx((rf & (READY_WRITABLE | READY_HANGUP | READY_ERROR)) != 0);
        }

        // 4. Advance UDP sockets (pending recvs + epoll readiness across Lo & Eth0).
        let udp_ids: Vec<u64> = self.udp_sockets.keys().copied().collect();
        for uid in udp_ids {
            let Some((lo_h, eth_h)) = self
                .udp_sockets
                .get(&uid)
                .map(|u| (u.lo_handle, u.eth_handle))
            else {
                continue;
            };
            if lo_h.is_none() && eth_h.is_none() {
                continue;
            }
            let pending = self
                .udp_sockets
                .get_mut(&uid)
                .map(|u| core::mem::take(&mut u.pending_recvs))
                .unwrap_or_default();
            let mut remaining = VecDeque::new();
            for p in pending {
                if p.reply.is_closed() {
                    continue;
                }
                if let Some((data, peer_addr, rf)) =
                    self.try_udp_recv_from_handles(lo_h, eth_h, p.max_len, p.peek)
                {
                    let _ = p.reply.send(Ok(UdpRecvReply {
                        data,
                        peer_addr,
                        ready_flags: rf,
                    }));
                } else if p.deadline_ms.is_some_and(|dl| now_ms >= dl) {
                    let _ = p.reply.send(Err(ETIMEDOUT));
                } else {
                    if let Some(dl) = p.deadline_ms {
                        let rem = (dl - now_ms) as u64;
                        next_delay = Some(next_delay.map_or(rem, |d| d.min(rem)));
                    }
                    remaining.push_back(p);
                }
            }
            let mut can_rx = false;
            let mut can_tx = false;
            if let Some(h) = lo_h {
                let s = self.lo.sockets.get::<udp::Socket>(h);
                can_rx |= s.can_recv();
                can_tx |= s.can_send();
            }
            if let (Some(h), Some(eth)) = (eth_h, self.eth0.as_ref()) {
                let s = eth.sockets.get::<udp::Socket>(h);
                can_rx |= s.can_recv();
                can_tx |= s.can_send();
            }
            if let Some(u) = self.udp_sockets.get_mut(&uid) {
                u.pending_recvs = remaining;
                u.readiness.set_rx(can_rx);
                u.readiness.set_tx(can_tx);
            }
        }

        // 5. Reap closing orphan TCP sockets (Guardrail #6).
        let mut cidx = 0;
        while cidx < self.closing_sockets.len() {
            let item = &self.closing_sockets[cidx];
            let (stack, handle, deadline_ms) = (item.stack, item.handle, item.deadline_ms);
            let done = match stack {
                StackId::Lo => {
                    let sock = self.lo.sockets.get_mut::<tcp::Socket>(handle);
                    if sock.state() == tcp::State::Closed {
                        true
                    } else if now_ms >= deadline_ms {
                        sock.abort();
                        true
                    } else {
                        false
                    }
                }
                StackId::Eth0 => match self.eth0.as_mut() {
                    Some(eth) => {
                        let sock = eth.sockets.get_mut::<tcp::Socket>(handle);
                        if sock.state() == tcp::State::Closed {
                            true
                        } else if now_ms >= deadline_ms {
                            sock.abort();
                            true
                        } else {
                            false
                        }
                    }
                    None => true,
                },
            };
            if done {
                self.closing_sockets.swap_remove(cidx);
                if let Some(set) = self.socket_set_mut(stack) {
                    set.remove(handle);
                }
            } else {
                let rem = (deadline_ms - now_ms).max(1) as u64;
                next_delay = Some(next_delay.map_or(rem, |d| d.min(rem)));
                cidx += 1;
            }
        }

        // 6. Flush outgoing frames generated by socket operations above, poll extra NICs & IPv6 SLAAC/DAD.
        self.lo.poll_loopback(timestamp);
        let now_u64 = now_ms.max(0) as u64;
        self.last_now_ms = now_u64;
        self.firewall.conntrack.gc(now_u64);

        let mut pending_v6_actions: Vec<(IfaceId, Vec<Ipv6Action>)> = Vec::new();
        if let Some(eth) = self.eth0.as_mut() {
            let _ = eth.iface.poll(timestamp, &mut eth.device, &mut eth.sockets);
            if eth.admin_up && eth.link_up {
                let acts = eth.ipv6_ctrl.poll(now_u64);
                if !acts.is_empty() {
                    pending_v6_actions.push((eth.id, acts));
                }
            }
            if let Some(delay) = eth.iface.poll_delay(timestamp, &eth.sockets) {
                let ms = delay.total_millis();
                next_delay = Some(next_delay.map_or(ms, |d| d.min(ms)));
            }
        }
        for eth in &mut self.extra_eths {
            let _ = eth.iface.poll(timestamp, &mut eth.device, &mut eth.sockets);
            if eth.admin_up && eth.link_up {
                let acts = eth.ipv6_ctrl.poll(now_u64);
                if !acts.is_empty() {
                    pending_v6_actions.push((eth.id, acts));
                }
            }
            if let Some(delay) = eth.iface.poll_delay(timestamp, &eth.sockets) {
                let ms = delay.total_millis();
                next_delay = Some(next_delay.map_or(ms, |d| d.min(ms)));
            }
        }
        for (iface_id, acts) in pending_v6_actions {
            self.apply_ipv6_actions(iface_id, acts);
        }

        // 7. Expire timed-out pings and fold pending deadlines into next_delay.
        let mut i = 0;
        while i < self.pending_pings.len() {
            if now_ms >= self.pending_pings[i].deadline_ms {
                let pending = self.pending_pings.swap_remove(i);
                let _ = pending.reply.send(Err(ETIMEDOUT));
            } else {
                let rem = (self.pending_pings[i].deadline_ms - now_ms) as u64;
                next_delay = Some(next_delay.map_or(rem, |d| d.min(rem)));
                i += 1;
            }
        }
        for pending in &self.pending_dns {
            let rem = (pending.deadline_ms - now_ms).max(0) as u64;
            next_delay = Some(next_delay.map_or(rem, |d| d.min(rem)));
        }

        PollOutcome {
            next_poll_delay_ms: next_delay,
            dns_servers_changed,
        }
    }

    // ── NetFirewall control-plane helpers ───────────────────────────────────

    pub fn get_chain_policies_idl(&self) -> naos_idl::net_firewall::NetChainPolicies {
        naos_idl::net_firewall::NetChainPolicies {
            input_policy: self.firewall.policies.input as u32,
            forward_policy: self.firewall.policies.forward as u32,
            output_policy: self.firewall.policies.output as u32,
        }
    }

    pub fn set_chain_policy_admin(&mut self, chain: u32, action: u32) -> Result<(), i64> {
        let c = Chain::from_u32(chain).ok_or(EINVAL)?;
        let a = FwAction::from_u32(action).ok_or(EINVAL)?;
        match c {
            Chain::Input => self.firewall.policies.input = a,
            Chain::Forward => self.firewall.policies.forward = a,
            Chain::Output => self.firewall.policies.output = a,
            _ => return Err(EINVAL),
        }
        Ok(())
    }

    pub fn list_fw_rules_idl(
        &self,
        cursor: u32,
    ) -> (Vec<naos_idl::net_firewall::NetFwRule>, u32) {
        let all = &self.firewall.fw_rules;
        let start = cursor as usize;
        if start >= all.len() {
            return (Vec::new(), 0);
        }
        let end = (start + 16).min(all.len());
        let next_cursor = if end < all.len() { end as u32 } else { 0 };
        let items = all[start..end]
            .iter()
            .map(|r| {
                let (in_iface, in_iface_len) =
                    copy_name_fixed(r.in_iface.as_deref().unwrap_or(""));
                let (out_iface, out_iface_len) =
                    copy_name_fixed(r.out_iface.as_deref().unwrap_or(""));
                let (src_addr, src_prefix_len) = prefix_to_idl_parts(r.src_cidr);
                let (dst_addr, dst_prefix_len) = prefix_to_idl_parts(r.dst_cidr);
                naos_idl::net_firewall::NetFwRule {
                    id: r.id,
                    chain: r.chain as u32,
                    priority: r.priority,
                    in_iface,
                    in_iface_len,
                    out_iface,
                    out_iface_len,
                    family: r.family,
                    proto: u32::from(r.proto),
                    src_addr,
                    src_prefix_len,
                    dst_addr,
                    dst_prefix_len,
                    src_port_min: r.src_port_range.map_or(0, |p| p.0),
                    src_port_max: r.src_port_range.map_or(0, |p| p.1),
                    dst_port_min: r.dst_port_range.map_or(0, |p| p.0),
                    dst_port_max: r.dst_port_range.map_or(0, |p| p.1),
                    ct_state_mask: r.ct_state_mask,
                    action: r.action as u32,
                    hit_packets: r.hit_packets,
                    hit_bytes: r.hit_bytes,
                }
            })
            .collect();
        (items, next_cursor)
    }

    pub fn add_fw_rule_idl(&mut self, r: &naos_idl::net_firewall::NetFwRule) -> Result<u32, i64> {
        let chain = Chain::from_u32(r.chain).ok_or(EINVAL)?;
        let action = FwAction::from_u32(r.action).ok_or(EINVAL)?;
        let in_iface = fixed_name_opt(&r.in_iface, r.in_iface_len);
        let out_iface = fixed_name_opt(&r.out_iface, r.out_iface_len);
        let src_cidr = idl_parts_to_prefix(r.src_addr, r.src_prefix_len)?;
        let dst_cidr = idl_parts_to_prefix(r.dst_addr, r.dst_prefix_len)?;
        let src_port_range = if r.src_port_min == 0 && r.src_port_max == 0 {
            None
        } else {
            Some((r.src_port_min, r.src_port_max.max(r.src_port_min)))
        };
        let dst_port_range = if r.dst_port_min == 0 && r.dst_port_max == 0 {
            None
        } else {
            Some((r.dst_port_min, r.dst_port_max.max(r.dst_port_min)))
        };
        Ok(self.firewall.add_fw_rule(FwRule {
            id: 0,
            chain,
            priority: r.priority,
            in_iface,
            out_iface,
            family: r.family,
            proto: r.proto as u8,
            src_cidr,
            dst_cidr,
            src_port_range,
            dst_port_range,
            ct_state_mask: r.ct_state_mask,
            action,
            hit_packets: 0,
            hit_bytes: 0,
        }))
    }

    pub fn del_fw_rule_admin(&mut self, id: u32) -> Result<(), i64> {
        if self.firewall.del_fw_rule(id) {
            Ok(())
        } else {
            Err(ENOENT)
        }
    }

    pub fn flush_fw_rules_admin(&mut self, chain: u32) -> Result<(), i64> {
        if chain == 0 {
            self.firewall.flush_fw_rules(None);
            Ok(())
        } else {
            let c = Chain::from_u32(chain).ok_or(EINVAL)?;
            self.firewall.flush_fw_rules(Some(c));
            Ok(())
        }
    }

    pub fn list_nat_rules_idl(
        &self,
        cursor: u32,
    ) -> (Vec<naos_idl::net_firewall::NetNatRule>, u32) {
        let all = &self.firewall.nat_rules;
        let start = cursor as usize;
        if start >= all.len() {
            return (Vec::new(), 0);
        }
        let end = (start + 16).min(all.len());
        let next_cursor = if end < all.len() { end as u32 } else { 0 };
        let items = all[start..end]
            .iter()
            .map(|r| {
                let (in_iface, in_iface_len) =
                    copy_name_fixed(r.in_iface.as_deref().unwrap_or(""));
                let (out_iface, out_iface_len) =
                    copy_name_fixed(r.out_iface.as_deref().unwrap_or(""));
                let (match_src_addr, match_src_prefix_len) = prefix_to_idl_parts(r.match_src_cidr);
                let (match_dst_addr, match_dst_prefix_len) = prefix_to_idl_parts(r.match_dst_cidr);
                let translate_ip = match r.translate_ip {
                    Some(std::net::IpAddr::V4(v4)) => IpAddrRepr::from_ipv4(v4).into(),
                    Some(std::net::IpAddr::V6(v6)) => IpAddrRepr::from_ipv6(v6).into(),
                    None => IpAddrRepr::unspecified().into(),
                };
                naos_idl::net_firewall::NetNatRule {
                    id: r.id,
                    chain: r.chain as u32,
                    in_iface,
                    in_iface_len,
                    out_iface,
                    out_iface_len,
                    proto: u32::from(r.proto),
                    match_src_addr,
                    match_src_prefix_len,
                    match_dst_addr,
                    match_dst_prefix_len,
                    match_dst_port: r.match_dst_port.unwrap_or(0),
                    kind: r.kind as u32,
                    translate_ip,
                    translate_port_min: r.translate_port_range.map_or(0, |p| p.0),
                    translate_port_max: r.translate_port_range.map_or(0, |p| p.1),
                    hit_packets: r.hit_packets,
                }
            })
            .collect();
        (items, next_cursor)
    }

    pub fn add_nat_rule_idl(&mut self, r: &naos_idl::net_firewall::NetNatRule) -> Result<u32, i64> {
        let chain = Chain::from_u32(r.chain).ok_or(EINVAL)?;
        let kind = NatKind::from_u32(r.kind).ok_or(EINVAL)?;
        let in_iface = fixed_name_opt(&r.in_iface, r.in_iface_len);
        let out_iface = fixed_name_opt(&r.out_iface, r.out_iface_len);
        let match_src_cidr = idl_parts_to_prefix(r.match_src_addr, r.match_src_prefix_len)?;
        let match_dst_cidr = idl_parts_to_prefix(r.match_dst_addr, r.match_dst_prefix_len)?;
        let tip_repr = IpAddrRepr::from(r.translate_ip);
        let translate_ip = match tip_repr.family {
            FAMILY_UNSPEC => None,
            FAMILY_IPV4 => Some(std::net::IpAddr::V4(tip_repr.as_ipv4().ok_or(EINVAL)?)),
            FAMILY_IPV6 => Some(std::net::IpAddr::V6(tip_repr.as_ipv6().ok_or(EINVAL)?)),
            _ => return Err(EINVAL),
        };
        let translate_port_range = if r.translate_port_min == 0 && r.translate_port_max == 0 {
            None
        } else {
            Some((
                r.translate_port_min,
                r.translate_port_max.max(r.translate_port_min),
            ))
        };
        Ok(self.firewall.add_nat_rule(NatRule {
            id: 0,
            chain,
            in_iface,
            out_iface,
            proto: r.proto as u8,
            match_src_cidr,
            match_dst_cidr,
            match_dst_port: if r.match_dst_port == 0 {
                None
            } else {
                Some(r.match_dst_port)
            },
            kind,
            translate_ip,
            translate_port_range,
            hit_packets: 0,
        }))
    }

    pub fn del_nat_rule_admin(&mut self, id: u32) -> Result<(), i64> {
        if self.firewall.del_nat_rule(id) {
            Ok(())
        } else {
            Err(ENOENT)
        }
    }

    pub fn list_conntrack_idl(
        &self,
        cursor: u32,
        now_ms: u64,
    ) -> (Vec<naos_idl::net_firewall::NetConntrackEntry>, u32) {
        let all = self.firewall.conntrack.list();
        let start = cursor as usize;
        if start >= all.len() {
            return (Vec::new(), 0);
        }
        let end = (start + 16).min(all.len());
        let next_cursor = if end < all.len() { end as u32 } else { 0 };
        let items = all[start..end]
            .iter()
            .map(|e| {
                let elapsed = now_ms.saturating_sub(e.last_seen_ms);
                let rem_secs = (e.timeout_ms.saturating_sub(elapsed) / 1000) as u32;
                naos_idl::net_firewall::NetConntrackEntry {
                    proto: u32::from(e.orig.proto),
                    state: e.state.bit(),
                    orig_src: std_ip_to_idl(e.orig.src_ip),
                    orig_src_port: e.orig.src_port,
                    orig_dst: std_ip_to_idl(e.orig.dst_ip),
                    orig_dst_port: e.orig.dst_port,
                    reply_src: std_ip_to_idl(e.reply.src_ip),
                    reply_src_port: e.reply.src_port,
                    reply_dst: std_ip_to_idl(e.reply.dst_ip),
                    reply_dst_port: e.reply.dst_port,
                    packets: e.packets,
                    bytes: e.bytes,
                    ttl_remaining_secs: rem_secs,
                }
            })
            .collect();
        (items, next_cursor)
    }

    pub fn flush_conntrack_admin(&mut self) {
        self.firewall.conntrack.flush();
    }
}

fn std_ip_to_idl(ip: std::net::IpAddr) -> naos_idl::net_firewall::NetIpAddr {
    match ip {
        std::net::IpAddr::V4(v4) => IpAddrRepr::from_ipv4(v4).into(),
        std::net::IpAddr::V6(v6) => IpAddrRepr::from_ipv6(v6).into(),
    }
}

fn prefix_to_idl_parts(
    pfx: Option<IpPrefix>,
) -> (naos_idl::net_firewall::NetIpAddr, u32) {
    match pfx {
        Some(p) => (std_ip_to_idl(p.addr()), u32::from(p.prefix_len())),
        None => (IpAddrRepr::unspecified().into(), 0),
    }
}

fn idl_parts_to_prefix(
    addr: naos_idl::net_firewall::NetIpAddr,
    prefix_len: u32,
) -> Result<Option<IpPrefix>, i64> {
    let repr = IpAddrRepr::from(addr);
    match repr.family {
        FAMILY_UNSPEC => Ok(None),
        FAMILY_IPV4 => {
            let v4 = repr.as_ipv4().ok_or(EINVAL)?;
            Ok(Some(
                IpPrefix::new(std::net::IpAddr::V4(v4), prefix_len.min(32) as u8).ok_or(EINVAL)?,
            ))
        }
        FAMILY_IPV6 => {
            let v6 = repr.as_ipv6().ok_or(EINVAL)?;
            Ok(Some(
                IpPrefix::new(std::net::IpAddr::V6(v6), prefix_len.min(128) as u8)
                    .ok_or(EINVAL)?,
            ))
        }
        _ => Err(EINVAL),
    }
}

fn fixed_name_opt(buf: &[u8; 16], len: u32) -> Option<String> {
    let n = (len as usize).min(buf.len());
    if n == 0 {
        return None;
    }
    std::str::from_utf8(&buf[..n])
        .ok()
        .filter(|s| !s.is_empty())
        .map(String::from)
}
