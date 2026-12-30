//! Multi-NIC IP forwarding pipeline, ARP/NDP neighbor cache, and ICMP error generation.

use std::collections::{HashMap, VecDeque};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use etherparse::Ipv4HeaderSlice;
use smoltcp::wire::{
    ArpOperation, ArpPacket, ArpRepr, EthernetAddress, EthernetFrame, EthernetProtocol,
    Icmpv4Packet, Icmpv4Repr, Icmpv6Packet, Icmpv6Repr, IpProtocol, Ipv4Address, Ipv4Packet,
    Ipv4Repr, Ipv6Address, Ipv6Packet, Ipv6Repr,
};

use crate::fib::{GlobalFib, IfaceId};
use crate::firewall::{Chain, FirewallEngine, FwAction, parse_ethernet_packet};
use crate::ipv6_ctrl::build_ndp_ns_frame;

/// Maximum queued packets waiting for ARP/NDP resolution per neighbor.
pub const MAX_PENDING_PER_NEIGHBOR: usize = 8;
/// Pending neighbor queue timeout (2 seconds).
pub const PENDING_NEIGHBOR_TIMEOUT_MS: u64 = 2_000;
/// Neighbor cache TTL (5 minutes).
pub const NEIGHBOR_CACHE_TTL_MS: u64 = 300_000;

#[derive(Clone, Copy, Debug)]
struct NeighborEntry {
    mac: [u8; 6],
    expires_ms: u64,
}

#[derive(Clone, Debug)]
struct PendingPacket {
    frame: Vec<u8>,
    enqueued_ms: u64,
}

/// Bounded ARP/NDP neighbor cache + pending packet queue.
#[derive(Default)]
pub struct NeighborCache {
    entries: HashMap<(IfaceId, IpAddr), NeighborEntry>,
    pending: HashMap<(IfaceId, IpAddr), VecDeque<PendingPacket>>,
}

impl NeighborCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record a learned `(iface, ip) -> mac` mapping and return any buffered frames ready to send.
    pub fn insert(
        &mut self,
        oif: IfaceId,
        ip: IpAddr,
        mac: [u8; 6],
        now_ms: u64,
    ) -> Vec<Vec<u8>> {
        self.entries.insert(
            (oif, ip),
            NeighborEntry {
                mac,
                expires_ms: now_ms.saturating_add(NEIGHBOR_CACHE_TTL_MS),
            },
        );
        let mut ready = Vec::new();
        if let Some(mut queue) = self.pending.remove(&(oif, ip)) {
            while let Some(mut pkt) = queue.pop_front() {
                if now_ms.saturating_sub(pkt.enqueued_ms) <= PENDING_NEIGHBOR_TIMEOUT_MS {
                    if pkt.frame.len() >= 14 {
                        pkt.frame[0..6].copy_from_slice(&mac);
                        ready.push(pkt.frame);
                    }
                }
            }
        }
        ready
    }

    /// Look up a cached MAC address for `(oif, ip)`.
    pub fn lookup(&self, oif: IfaceId, ip: IpAddr, now_ms: u64) -> Option<[u8; 6]> {
        let e = self.entries.get(&(oif, ip))?;
        if now_ms <= e.expires_ms {
            Some(e.mac)
        } else {
            None
        }
    }

    /// Buffer a frame awaiting neighbor resolution (bounded to `MAX_PENDING_PER_NEIGHBOR`).
    /// Returns `true` if a new ARP/NDP solicitation should be sent.
    pub fn enqueue_pending(&mut self, oif: IfaceId, ip: IpAddr, frame: Vec<u8>, now_ms: u64) -> bool {
        let queue = self.pending.entry((oif, ip)).or_default();
        while let Some(front) = queue.front() {
            if now_ms.saturating_sub(front.enqueued_ms) > PENDING_NEIGHBOR_TIMEOUT_MS {
                queue.pop_front();
            } else {
                break;
            }
        }
        let need_solicit = queue.is_empty();
        if queue.len() >= MAX_PENDING_PER_NEIGHBOR {
            queue.pop_front();
        }
        queue.push_back(PendingPacket {
            frame,
            enqueued_ms: now_ms,
        });
        need_solicit
    }

    /// Learn source IP -> MAC from inbound ARP/IPv4/IPv6 frames.
    pub fn snoop_inbound(&mut self, iif: IfaceId, frame: &[u8], now_ms: u64) -> Vec<Vec<u8>> {
        let Ok(eth) = EthernetFrame::new_checked(frame) else {
            return Vec::new();
        };
        let src_mac = eth.src_addr().0;
        match eth.ethertype() {
            EthernetProtocol::Arp => {
                if let Ok(arp) = ArpPacket::new_checked(eth.payload()) {
                    if let Ok(ArpRepr::EthernetIpv4 {
                        source_hardware_addr,
                        source_protocol_addr,
                        ..
                    }) = ArpRepr::parse(&arp)
                    {
                        let ip = IpAddr::V4(source_protocol_addr);
                        return self.insert(iif, ip, source_hardware_addr.0, now_ms);
                    }
                }
            }
            EthernetProtocol::Ipv4 => {
                if let Ok(ip) = Ipv4Packet::new_checked(eth.payload()) {
                    let src = ip.src_addr();
                    if !src.is_unspecified() && !src.is_broadcast() {
                        return self.insert(iif, IpAddr::V4(src), src_mac, now_ms);
                    }
                }
            }
            EthernetProtocol::Ipv6 => {
                if let Ok(ip) = Ipv6Packet::new_checked(eth.payload()) {
                    let src = ip.src_addr();
                    if !src.is_unspecified() && !src.is_multicast() {
                        return self.insert(iif, IpAddr::V6(src), src_mac, now_ms);
                    }
                }
            }
            _ => {}
        }
        Vec::new()
    }
}

/// Snapshot of an interface needed by the forwarding pipeline.
#[derive(Clone, Debug)]
pub struct RouteIfaceView {
    pub id: IfaceId,
    pub name: String,
    pub mac: [u8; 6],
    pub mtu: u32,
    pub up: bool,
    pub ipv4_addrs: Vec<Ipv4Addr>,
    pub ipv6_addrs: Vec<Ipv6Addr>,
}

impl RouteIfaceView {
    pub fn owns_ip(&self, ip: IpAddr) -> bool {
        match ip {
            IpAddr::V4(v4) => self.ipv4_addrs.contains(&v4),
            IpAddr::V6(v6) => self.ipv6_addrs.contains(&v6),
        }
    }
}

/// Decision produced by the inbound data-plane pipeline.
#[derive(Debug)]
pub enum InboundDecision {
    /// Deliver to the local `smoltcp::Interface` on `iif`, plus any flushed pending frames.
    DeliverLocal {
        frame: Vec<u8>,
        extra_tx: Vec<(IfaceId, Vec<u8>)>,
    },
    /// Transmit frame(s) on target interface(s) (forwarded packet, ICMP error, or ARP/NDP request).
    Transmit(Vec<(IfaceId, Vec<u8>)>),
    /// Drop packet silently.
    Drop,
}

/// Data-plane forwarding controller coordinating FIB, Firewall/NAT, and NeighborCache.
pub struct ForwardingEngine {
    pub ipv4_forwarding: bool,
    pub ipv6_forwarding: bool,
    pub forwarded_packets: u64,
    pub neighbors: NeighborCache,
}

impl Default for ForwardingEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl ForwardingEngine {
    pub fn new() -> Self {
        Self {
            ipv4_forwarding: false,
            ipv6_forwarding: false,
            forwarded_packets: 0,
            neighbors: NeighborCache::new(),
        }
    }

    /// Process an inbound Ethernet frame through `PREROUTING -> FIB -> INPUT/FORWARD -> POSTROUTING`.
    pub fn process_inbound(
        &mut self,
        iif: IfaceId,
        mut frame: Vec<u8>,
        ifaces: &[RouteIfaceView],
        fib: &GlobalFib,
        fw: &mut FirewallEngine,
        now_ms: u64,
    ) -> InboundDecision {
        // Snoop ARP/IP source MACs and flush any pending packets on `iif`
        let mut extra_tx: Vec<(IfaceId, Vec<u8>)> = self
            .neighbors
            .snoop_inbound(iif, &frame, now_ms)
            .into_iter()
            .map(|f| (iif, f))
            .collect();

        let Ok(eth) = EthernetFrame::new_checked(&frame) else {
            return if extra_tx.is_empty() {
                InboundDecision::Drop
            } else {
                InboundDecision::Transmit(extra_tx)
            };
        };

        // Non-IP frames (e.g. ARP) always go to local smoltcp, while preserving any flushed pending TX frames
        if !matches!(
            eth.ethertype(),
            EthernetProtocol::Ipv4 | EthernetProtocol::Ipv6
        ) {
            return InboundDecision::DeliverLocal { frame, extra_tx };
        }

        let in_iface_view = ifaces.iter().find(|i| i.id == iif);
        let in_name = in_iface_view.map(|i| i.name.as_str()).unwrap_or("eth0");

        // 1. PREROUTING (DNAT / reverse-SNAT + Conntrack)
        let Some((ct_id, is_reply, ct_state)) = fw.process_prerouting(&mut frame, in_name, now_ms)
        else {
            return InboundDecision::DeliverLocal { frame, extra_tx };
        };

        // Re-parse after potential DNAT rewrite
        let Some(meta) = parse_ethernet_packet(&frame) else {
            return if extra_tx.is_empty() {
                InboundDecision::Drop
            } else {
                InboundDecision::Transmit(extra_tx)
            };
        };

        let dst_ip = meta.tuple.dst_ip;
        let is_local_or_multicast = match dst_ip {
            IpAddr::V4(v4) => {
                v4.is_broadcast()
                    || v4.is_multicast()
                    || v4.is_loopback()
                    || ifaces.iter().any(|i| i.owns_ip(dst_ip))
            }
            IpAddr::V6(v6) => {
                v6.is_multicast()
                    || v6.is_loopback()
                    || v6.is_unspecified()
                    || ifaces.iter().any(|i| i.owns_ip(dst_ip))
            }
        };

        // 2. Destination is local -> INPUT chain
        if is_local_or_multicast {
            let action = fw.eval_filter(Chain::Input, Some(in_name), None, &meta, ct_state);
            return match action {
                FwAction::Accept => InboundDecision::DeliverLocal { frame, extra_tx },
                FwAction::Drop | FwAction::Reject => {
                    if extra_tx.is_empty() {
                        InboundDecision::Drop
                    } else {
                        InboundDecision::Transmit(extra_tx)
                    }
                }
            };
        }

        // 3. Destination is NOT local -> check forwarding switch
        let forwarding_on = match dst_ip {
            IpAddr::V4(_) => self.ipv4_forwarding,
            IpAddr::V6(_) => self.ipv6_forwarding,
        };
        if !forwarding_on {
            return if extra_tx.is_empty() {
                InboundDecision::Drop
            } else {
                InboundDecision::Transmit(extra_tx)
            };
        }

        // Lookup global FIB
        let Some(route) = fib.lookup(dst_ip) else {
            return InboundDecision::Drop;
        };
        let oif = route.oif;
        let Some(out_view) = ifaces.iter().find(|i| i.id == oif && i.up) else {
            return InboundDecision::Drop;
        };

        // Check TTL / HopLimit & decrement
        match dst_ip {
            IpAddr::V4(_) => {
                if frame.len() < 14 + 20 {
                    return InboundDecision::Drop;
                }
                let ttl = frame[14 + 8];
                if ttl <= 1 {
                    if let Some(err_frame) = build_icmpv4_time_exceeded(&frame, in_iface_view) {
                        extra_tx.push((iif, err_frame));
                    }
                    return InboundDecision::Transmit(extra_tx);
                }
                // Check MTU + DF flag
                let ip_len = u16::from_be_bytes([frame[14 + 2], frame[14 + 3]]) as u32;
                let df = (frame[14 + 6] & 0x40) != 0;
                if ip_len > out_view.mtu && df {
                    if let Some(err_frame) =
                        build_icmpv4_frag_needed(&frame, in_iface_view, out_view.mtu as u16)
                    {
                        extra_tx.push((iif, err_frame));
                    }
                    return InboundDecision::Transmit(extra_tx);
                }
                // Decrement TTL and update IPv4 header checksum
                frame[14 + 8] = ttl - 1;
                let ihl = ((frame[14] & 0x0f) as usize) * 4;
                if frame.len() >= 14 + ihl {
                    if let Ok(hdr) = Ipv4HeaderSlice::from_slice(&frame[14..14 + ihl]) {
                        let csum = hdr.to_header().calc_header_checksum();
                        frame[14 + 10..14 + 12].copy_from_slice(&csum.to_be_bytes());
                    }
                }
            }
            IpAddr::V6(_) => {
                if frame.len() < 14 + 40 {
                    return InboundDecision::Drop;
                }
                let hop_limit = frame[14 + 7];
                if hop_limit <= 1 {
                    if let Some(err_frame) = build_icmpv6_time_exceeded(&frame, in_iface_view) {
                        extra_tx.push((iif, err_frame));
                    }
                    return InboundDecision::Transmit(extra_tx);
                }
                let payload_len = u16::from_be_bytes([frame[14 + 4], frame[14 + 5]]) as u32;
                if 40 + payload_len > out_view.mtu {
                    if let Some(err_frame) =
                        build_icmpv6_packet_too_big(&frame, in_iface_view, out_view.mtu)
                    {
                        extra_tx.push((iif, err_frame));
                    }
                    return InboundDecision::Transmit(extra_tx);
                }
                frame[14 + 7] = hop_limit - 1;
            }
        }

        // 4. FORWARD chain filter
        let fwd_action = fw.eval_filter(
            Chain::Forward,
            Some(in_name),
            Some(&out_view.name),
            &meta,
            ct_state,
        );
        if fwd_action != FwAction::Accept {
            return if extra_tx.is_empty() {
                InboundDecision::Drop
            } else {
                InboundDecision::Transmit(extra_tx)
            };
        }

        // 5. POSTROUTING (SNAT / MASQUERADE / reverse-DNAT)
        fw.process_postrouting(
            &mut frame,
            &out_view.name,
            out_view.ipv4_addrs.first().copied(),
            out_view.ipv6_addrs.first().copied(),
            Some((ct_id, is_reply)),
            now_ms,
        );

        // 6. Rewrite L2 source MAC and resolve next-hop destination MAC
        frame[6..12].copy_from_slice(&out_view.mac);
        let next_hop_ip = route.next_hop.unwrap_or(dst_ip);

        if let Some(dst_mac) = self.neighbors.lookup(oif, next_hop_ip, now_ms) {
            frame[0..6].copy_from_slice(&dst_mac);
            self.forwarded_packets += 1;
            extra_tx.push((oif, frame));
        } else {
            let need_solicit = self
                .neighbors
                .enqueue_pending(oif, next_hop_ip, frame, now_ms);
            if need_solicit {
                if let Some(solicit) = build_neighbor_solicit(out_view, next_hop_ip) {
                    extra_tx.push((oif, solicit));
                }
            }
        }

        InboundDecision::Transmit(extra_tx)
    }

    /// Process an outbound locally-originated frame through `OUTPUT -> POSTROUTING`.
    pub fn process_outbound(
        &mut self,
        oif: IfaceId,
        mut frame: Vec<u8>,
        ifaces: &[RouteIfaceView],
        fw: &mut FirewallEngine,
        now_ms: u64,
    ) -> Option<Vec<u8>> {
        let Some(meta) = parse_ethernet_packet(&frame) else {
            return Some(frame);
        };
        let out_view = ifaces.iter().find(|i| i.id == oif)?;
        let (ct_id, is_reply, ct_state) = fw.conntrack.track(&meta, now_ms);
        let action = fw.eval_filter(Chain::Output, None, Some(&out_view.name), &meta, ct_state);
        if action != FwAction::Accept {
            return None;
        }
        fw.process_postrouting(
            &mut frame,
            &out_view.name,
            out_view.ipv4_addrs.first().copied(),
            out_view.ipv6_addrs.first().copied(),
            Some((ct_id, is_reply)),
            now_ms,
        );
        Some(frame)
    }
}

fn build_neighbor_solicit(out_view: &RouteIfaceView, target: IpAddr) -> Option<Vec<u8>> {
    match target {
        IpAddr::V4(target_v4) => {
            let src_v4 = out_view.ipv4_addrs.first().copied()?;
            let mut buf = vec![0u8; 42];
            let mut eth = EthernetFrame::new_unchecked(&mut buf);
            eth.set_src_addr(EthernetAddress(out_view.mac));
            eth.set_dst_addr(EthernetAddress::BROADCAST);
            eth.set_ethertype(EthernetProtocol::Arp);
            let repr = ArpRepr::EthernetIpv4 {
                operation: ArpOperation::Request,
                source_hardware_addr: EthernetAddress(out_view.mac),
                source_protocol_addr: src_v4,
                target_hardware_addr: EthernetAddress([0; 6]),
                target_protocol_addr: target_v4,
            };
            let mut arp = ArpPacket::new_unchecked(eth.payload_mut());
            repr.emit(&mut arp);
            Some(buf)
        }
        IpAddr::V6(target_v6) => {
            let src_v6 = out_view.ipv6_addrs.first().copied()?;
            Some(build_ndp_ns_frame(out_view.mac, src_v6, target_v6))
        }
    }
}

fn build_icmpv4_time_exceeded(orig_frame: &[u8], in_view: Option<&RouteIfaceView>) -> Option<Vec<u8>> {
    let view = in_view?;
    let src_ip = view.ipv4_addrs.first().copied()?;
    let orig_eth = EthernetFrame::new_checked(orig_frame).ok()?;
    let orig_ip = Ipv4Packet::new_checked(orig_eth.payload()).ok()?;
    let quoted_len = (orig_ip.header_len() as usize + 8).min(orig_eth.payload().len());
    let quoted = &orig_eth.payload()[..quoted_len];

    let icmp_repr = Icmpv4Repr::TimeExceeded {
        reason: smoltcp::wire::Icmpv4TimeExceeded::TtlExpired,
        header: Ipv4Repr::parse(&orig_ip, &smoltcp::phy::ChecksumCapabilities::ignored()).ok()?,
        data: &quoted[orig_ip.header_len() as usize..],
    };
    emit_icmpv4_error(view.mac, orig_eth.src_addr().0, src_ip, orig_ip.src_addr(), icmp_repr)
}

fn build_icmpv4_frag_needed(
    orig_frame: &[u8],
    in_view: Option<&RouteIfaceView>,
    next_hop_mtu: u16,
) -> Option<Vec<u8>> {
    let view = in_view?;
    let src_ip = view.ipv4_addrs.first().copied()?;
    let orig_eth = EthernetFrame::new_checked(orig_frame).ok()?;
    let orig_ip = Ipv4Packet::new_checked(orig_eth.payload()).ok()?;
    let quoted_len = (orig_ip.header_len() as usize + 8).min(orig_eth.payload().len());
    let quoted = &orig_eth.payload()[..quoted_len];

    let _ = next_hop_mtu;
    let icmp_repr = Icmpv4Repr::DstUnreachable {
        reason: smoltcp::wire::Icmpv4DstUnreachable::FragRequired,
        header: Ipv4Repr::parse(&orig_ip, &smoltcp::phy::ChecksumCapabilities::ignored()).ok()?,
        data: &quoted[orig_ip.header_len() as usize..],
    };
    emit_icmpv4_error(view.mac, orig_eth.src_addr().0, src_ip, orig_ip.src_addr(), icmp_repr)
}

fn emit_icmpv4_error(
    src_mac: [u8; 6],
    dst_mac: [u8; 6],
    src_ip: Ipv4Addr,
    dst_ip: Ipv4Address,
    icmp_repr: Icmpv4Repr<'_>,
) -> Option<Vec<u8>> {
    let icmp_len = icmp_repr.buffer_len();
    let total = 14 + 20 + icmp_len;
    let mut buf = vec![0u8; total];
    let mut eth = EthernetFrame::new_unchecked(&mut buf);
    eth.set_src_addr(EthernetAddress(src_mac));
    eth.set_dst_addr(EthernetAddress(dst_mac));
    eth.set_ethertype(EthernetProtocol::Ipv4);

    let ip_repr = Ipv4Repr {
        src_addr: src_ip,
        dst_addr: dst_ip,
        next_header: IpProtocol::Icmp,
        payload_len: icmp_len,
        hop_limit: 64,
    };
    let mut ip_pkt = Ipv4Packet::new_unchecked(eth.payload_mut());
    ip_repr.emit(&mut ip_pkt, &smoltcp::phy::ChecksumCapabilities::default());

    let mut icmp_pkt = Icmpv4Packet::new_unchecked(ip_pkt.payload_mut());
    icmp_repr.emit(&mut icmp_pkt, &smoltcp::phy::ChecksumCapabilities::default());
    Some(buf)
}

fn build_icmpv6_time_exceeded(orig_frame: &[u8], in_view: Option<&RouteIfaceView>) -> Option<Vec<u8>> {
    let view = in_view?;
    let src_ip = view.ipv6_addrs.first().copied()?;
    let orig_eth = EthernetFrame::new_checked(orig_frame).ok()?;
    let orig_ip = Ipv6Packet::new_checked(orig_eth.payload()).ok()?;
    let data = &orig_eth.payload()[..orig_eth.payload().len().min(512)];
    let icmp_repr = Icmpv6Repr::TimeExceeded {
        reason: smoltcp::wire::Icmpv6TimeExceeded::HopLimitExceeded,
        header: Ipv6Repr::parse(&orig_ip).ok()?,
        data: &data[40.min(data.len())..],
    };
    emit_icmpv6_error(view.mac, orig_eth.src_addr().0, src_ip, orig_ip.src_addr(), icmp_repr)
}

fn build_icmpv6_packet_too_big(
    orig_frame: &[u8],
    in_view: Option<&RouteIfaceView>,
    mtu: u32,
) -> Option<Vec<u8>> {
    let view = in_view?;
    let src_ip = view.ipv6_addrs.first().copied()?;
    let orig_eth = EthernetFrame::new_checked(orig_frame).ok()?;
    let orig_ip = Ipv6Packet::new_checked(orig_eth.payload()).ok()?;
    let data = &orig_eth.payload()[..orig_eth.payload().len().min(512)];
    let icmp_repr = Icmpv6Repr::PktTooBig {
        mtu,
        header: Ipv6Repr::parse(&orig_ip).ok()?,
        data: &data[40.min(data.len())..],
    };
    emit_icmpv6_error(view.mac, orig_eth.src_addr().0, src_ip, orig_ip.src_addr(), icmp_repr)
}

fn emit_icmpv6_error(
    src_mac: [u8; 6],
    dst_mac: [u8; 6],
    src_ip: Ipv6Addr,
    dst_ip: Ipv6Address,
    icmp_repr: Icmpv6Repr<'_>,
) -> Option<Vec<u8>> {
    let icmp_len = icmp_repr.buffer_len();
    let total = 14 + 40 + icmp_len;
    let mut buf = vec![0u8; total];
    let mut eth = EthernetFrame::new_unchecked(&mut buf);
    eth.set_src_addr(EthernetAddress(src_mac));
    eth.set_dst_addr(EthernetAddress(dst_mac));
    eth.set_ethertype(EthernetProtocol::Ipv6);

    let src_smol = src_ip;
    let ip_repr = Ipv6Repr {
        src_addr: src_smol,
        dst_addr: dst_ip,
        next_header: IpProtocol::Icmpv6,
        payload_len: icmp_len,
        hop_limit: 64,
    };
    let mut ip_pkt = Ipv6Packet::new_unchecked(eth.payload_mut());
    ip_repr.emit(&mut ip_pkt);

    let mut icmp_pkt = Icmpv6Packet::new_unchecked(ip_pkt.payload_mut());
    icmp_repr.emit(
        &src_smol.into(),
        &dst_ip.into(),
        &mut icmp_pkt,
        &smoltcp::phy::ChecksumCapabilities::default(),
    );
    Some(buf)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fib::{IpPrefix, RouteEntry, RouteSource};
    use crate::firewall::{CtState, FwRule, NatKind, NatRule};
    use etherparse::PacketBuilder;

    fn dual_nic_setup() -> (Vec<RouteIfaceView>, GlobalFib) {
        let ifaces = vec![
            RouteIfaceView {
                id: 1,
                name: "eth0".into(),
                mac: [0x52, 0x54, 0x00, 0x00, 0x00, 0x01],
                mtu: 1500,
                up: true,
                ipv4_addrs: vec![Ipv4Addr::new(10, 0, 2, 15)],
                ipv6_addrs: vec!["2001:db8:1::1".parse().unwrap()],
            },
            RouteIfaceView {
                id: 2,
                name: "eth1".into(),
                mac: [0x52, 0x54, 0x00, 0x00, 0x00, 0x02],
                mtu: 1500,
                up: true,
                ipv4_addrs: vec![Ipv4Addr::new(192, 168, 10, 1)],
                ipv6_addrs: vec!["2001:db8:2::1".parse().unwrap()],
            },
        ];
        let mut fib = GlobalFib::new();
        fib.add_route(RouteEntry {
            prefix: IpPrefix::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0).unwrap(),
            next_hop: Some(IpAddr::V4(Ipv4Addr::new(10, 0, 2, 2))),
            oif: 1,
            metric: 100,
            source: RouteSource::Static,
        });
        fib.add_route(RouteEntry {
            prefix: IpPrefix::new(IpAddr::V4(Ipv4Addr::new(192, 168, 10, 0)), 24).unwrap(),
            next_hop: None,
            oif: 2,
            metric: 10,
            source: RouteSource::Connected,
        });
        (ifaces, fib)
    }

    #[test]
    fn cross_nic_forwarding_ttl_icmp_and_masquerade_gateway() {
        let (ifaces, fib) = dual_nic_setup();
        let mut fw = FirewallEngine::new();
        let mut router = ForwardingEngine::new();
        router.ipv4_forwarding = true;

        // Seed WAN gateway MAC
        let gw_mac = [0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0x02];
        router
            .neighbors
            .insert(1, IpAddr::V4(Ipv4Addr::new(10, 0, 2, 2)), gw_mac, 100);

        // Configure MASQUERADE on eth0
        fw.add_nat_rule(NatRule {
            id: 0,
            chain: Chain::PostRouting,
            in_iface: None,
            out_iface: Some("eth0".into()),
            proto: 0,
            match_src_cidr: IpPrefix::new(IpAddr::V4(Ipv4Addr::new(192, 168, 10, 0)), 24),
            match_dst_cidr: None,
            match_dst_port: None,
            kind: NatKind::Masquerade,
            translate_ip: None,
            translate_port_range: None,
            hit_packets: 0,
        });

        // 1. LAN host sends UDP packet with TTL=1 -> ICMP Time Exceeded back on eth1
        let mut ttl1 = Vec::new();
        PacketBuilder::ethernet2([0xde, 0xad, 0x00, 0x00, 0x00, 0x10], ifaces[1].mac)
            .ipv4([192, 168, 10, 50], [8, 8, 8, 8], 1)
            .udp(12345, 53)
            .write(&mut ttl1, b"hi")
            .unwrap();
        match router.process_inbound(2, ttl1, &ifaces, &fib, &mut fw, 200) {
            InboundDecision::Transmit(pkts) => {
                assert_eq!(pkts.len(), 1);
                assert_eq!(pkts[0].0, 2); // Sent back on eth1
                let eth = EthernetFrame::new_checked(&pkts[0].1).unwrap();
                let ip = Ipv4Packet::new_checked(eth.payload()).unwrap();
                assert_eq!(ip.next_header(), IpProtocol::Icmp);
                let icmp = Icmpv4Packet::new_checked(ip.payload()).unwrap();
                assert_eq!(icmp.msg_type(), smoltcp::wire::Icmpv4Message::TimeExceeded);
            }
            other => panic!("expected ICMP Time Exceeded, got {other:?}"),
        }

        // 2. LAN host sends normal UDP packet (TTL=64) -> forwarded to eth0 with MASQUERADE & TTL=63
        let mut normal = Vec::new();
        PacketBuilder::ethernet2([0xde, 0xad, 0x00, 0x00, 0x00, 0x10], ifaces[1].mac)
            .ipv4([192, 168, 10, 50], [8, 8, 8, 8], 64)
            .udp(40001, 53)
            .write(&mut normal, b"query")
            .unwrap();
        let mapped_port = match router.process_inbound(2, normal, &ifaces, &fib, &mut fw, 300) {
            InboundDecision::Transmit(pkts) => {
                assert_eq!(pkts.len(), 1);
                assert_eq!(pkts[0].0, 1); // Forwarded to eth0
                assert_eq!(&pkts[0].1[0..6], &gw_mac);
                assert_eq!(&pkts[0].1[6..12], &ifaces[0].mac);
                assert_eq!(pkts[0].1[14 + 8], 63); // TTL decremented
                let meta = parse_ethernet_packet(&pkts[0].1).unwrap();
                assert_eq!(meta.tuple.src_ip, IpAddr::V4(Ipv4Addr::new(10, 0, 2, 15)));
                meta.tuple.src_port
            }
            other => panic!("expected forwarded frame, got {other:?}"),
        };

        // 3. Set FORWARD default policy to DROP + allow ESTABLISHED -> reply from 8.8.8.8 still passes!
        fw.policies.forward = FwAction::Drop;
        fw.add_fw_rule(FwRule {
            id: 0,
            chain: Chain::Forward,
            priority: 10,
            in_iface: None,
            out_iface: None,
            family: 0,
            proto: 0,
            src_cidr: None,
            dst_cidr: None,
            src_port_range: None,
            dst_port_range: None,
            ct_state_mask: CtState::Established.bit(),
            action: FwAction::Accept,
            hit_packets: 0,
            hit_bytes: 0,
        });

        let mut reply = Vec::new();
        PacketBuilder::ethernet2(gw_mac, ifaces[0].mac)
            .ipv4([8, 8, 8, 8], [10, 0, 2, 15], 50)
            .udp(53, mapped_port)
            .write(&mut reply, b"answer")
            .unwrap();
        match router.process_inbound(1, reply, &ifaces, &fib, &mut fw, 400) {
            InboundDecision::Transmit(pkts) => {
                assert_eq!(pkts.len(), 1);
                assert_eq!(pkts[0].0, 2); // Forwarded back to LAN eth1
                let meta = parse_ethernet_packet(&pkts[0].1).unwrap();
                assert_eq!(
                    meta.tuple.dst_ip,
                    IpAddr::V4(Ipv4Addr::new(192, 168, 10, 50))
                );
                assert_eq!(meta.tuple.dst_port, 40001);
            }
            other => panic!("expected ESTABLISHED reply forwarded, got {other:?}"),
        }

        // 4. Unsolicited WAN packet to LAN is dropped by FORWARD default policy
        let mut unsolicited = Vec::new();
        PacketBuilder::ethernet2(gw_mac, ifaces[0].mac)
            .ipv4([9, 9, 9, 9], [192, 168, 10, 50], 50)
            .udp(9999, 80)
            .write(&mut unsolicited, b"bad")
            .unwrap();
        assert!(matches!(
            router.process_inbound(1, unsolicited, &ifaces, &fib, &mut fw, 500),
            InboundDecision::Drop
        ));
        assert!(fw.fw_drops >= 1);
    }

    #[test]
    fn arp_miss_buffers_and_arp_reply_flushes_pending_frame() {
        let (ifaces, fib) = dual_nic_setup();
        let mut fw = FirewallEngine::new();
        let mut router = ForwardingEngine::new();
        router.ipv4_forwarding = true;

        // Forward packet to 8.8.8.8 (next hop 10.0.2.2) when ARP cache is empty -> emits ARP Request
        let mut pkt = Vec::new();
        PacketBuilder::ethernet2([0xde, 0xad, 0x00, 0x00, 0x00, 0x10], ifaces[1].mac)
            .ipv4([192, 168, 10, 50], [8, 8, 8, 8], 64)
            .udp(44444, 53)
            .write(&mut pkt, b"hello")
            .unwrap();
        match router.process_inbound(2, pkt, &ifaces, &fib, &mut fw, 100) {
            InboundDecision::Transmit(pkts) => {
                assert_eq!(pkts.len(), 1);
                assert_eq!(pkts[0].0, 1);
                let eth = EthernetFrame::new_checked(&pkts[0].1).unwrap();
                assert_eq!(eth.ethertype(), EthernetProtocol::Arp);
            }
            other => panic!("expected ARP request, got {other:?}"),
        }

        // Now gateway 10.0.2.2 sends ARP Reply on eth0 -> both delivered locally AND flushes buffered frame!
        let gw_mac = [0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0x02];
        let mut arp_reply = vec![0u8; 42];
        {
            let mut eth = EthernetFrame::new_unchecked(&mut arp_reply);
            eth.set_src_addr(EthernetAddress(gw_mac));
            eth.set_dst_addr(EthernetAddress(ifaces[0].mac));
            eth.set_ethertype(EthernetProtocol::Arp);
            let repr = ArpRepr::EthernetIpv4 {
                operation: ArpOperation::Reply,
                source_hardware_addr: EthernetAddress(gw_mac),
                source_protocol_addr: Ipv4Address::new(10, 0, 2, 2),
                target_hardware_addr: EthernetAddress(ifaces[0].mac),
                target_protocol_addr: Ipv4Address::new(10, 0, 2, 15),
            };
            let mut arp = ArpPacket::new_unchecked(eth.payload_mut());
            repr.emit(&mut arp);
        }

        match router.process_inbound(1, arp_reply, &ifaces, &fib, &mut fw, 150) {
            InboundDecision::DeliverLocal { extra_tx, .. } => {
                assert_eq!(extra_tx.len(), 1, "buffered frame must be flushed on ARP reply");
                assert_eq!(extra_tx[0].0, 1);
                assert_eq!(&extra_tx[0].1[0..6], &gw_mac);
            }
            other => panic!("expected DeliverLocal with flushed extra_tx, got {other:?}"),
        }
    }
}
