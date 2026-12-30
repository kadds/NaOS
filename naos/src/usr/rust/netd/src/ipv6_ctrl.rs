//! IPv6 automatic configuration: SLAAC (RS/RA), DAD, RDNSS, and DHCPv6 (`dhcproto`).

use std::net::Ipv6Addr;

use dhcproto::v6::{DhcpOption, IANA as IaNa, Message as Dhcpv6Message, MessageType, OptionCode};
use dhcproto::{Decodable, Decoder, Encodable, Encoder};
use smoltcp::wire::{
    EthernetAddress, EthernetFrame, EthernetProtocol, Icmpv6Packet, Icmpv6Repr, IpProtocol,
    Ipv6Address, Ipv6Packet, Ipv6Repr, NdiscNeighborFlags, NdiscRepr, RawHardwareAddress,
};

/// RFC 4861 initial RS retransmit interval (4 seconds).
pub const RS_RETRANSMIT_MS: u64 = 4_000;
/// Maximum initial Router Solicitations.
pub const MAX_INITIAL_RS: u8 = 3;
/// DAD tentative wait time (1 second).
pub const DAD_TIMEOUT_MS: u64 = 1_000;
/// DHCPv6 client UDP port.
pub const DHCPV6_CLIENT_PORT: u16 = 546;
/// DHCPv6 server UDP port.
pub const DHCPV6_SERVER_PORT: u16 = 547;
/// All-routers multicast address (`ff02::2`).
pub const ALL_ROUTERS_MULTICAST: Ipv6Addr = Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 0, 2);
/// All-DHCP-relay-agents-and-servers multicast (`ff02::1:2`).
pub const ALL_DHCPV6_SERVERS: Ipv6Addr = Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 1, 2);

/// State of an auto-configured IPv6 address during DAD and lifetime tracking.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DadState {
    Tentative { started_ms: u64 },
    Preferred,
    Duplicate,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SlaacAddress {
    pub addr: Ipv6Addr,
    pub prefix_len: u8,
    pub valid_until_ms: u64,
    pub preferred_until_ms: u64,
    pub dad_state: DadState,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SlaacRouter {
    pub router_ip: Ipv6Addr,
    pub expires_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RdnssEntry {
    pub server: Ipv6Addr,
    pub expires_ms: u64,
}

/// DHCPv6 client FSM state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dhcpv6Phase {
    Idle,
    SolicitSent,
    RequestSent,
    InfoRequestSent,
    Bound,
}

/// Output actions produced by `Ipv6AutoconfState` for `netd` to apply/transmit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Ipv6Action {
    /// Transmit a raw L2 Ethernet frame (RS or DAD NS).
    SendEthernetFrame(Vec<u8>),
    /// Transmit a DHCPv6 UDP payload from port 546 to `[ff02::1:2]:547`.
    SendDhcpv6Udp { dst: Ipv6Addr, payload: Vec<u8> },
    /// Install a preferred IPv6 address on the interface.
    AddAddress { addr: Ipv6Addr, prefix_len: u8 },
    /// Remove an expired IPv6 address from the interface.
    RemoveAddress { addr: Ipv6Addr, prefix_len: u8 },
    /// Update interface MTU from RA MTU option.
    SetMtu(u32),
    /// Install/update SLAAC default IPv6 route.
    SetDefaultRouter(Ipv6Addr),
    /// Remove expired SLAAC default route.
    ClearDefaultRouter(Ipv6Addr),
    /// Update IPv6 DNS servers learned from RDNSS or DHCPv6.
    SetDnsServers(Vec<Ipv6Addr>),
}

/// Per-interface IPv6 SLAAC + DAD + DHCPv6 controller.
pub struct Ipv6AutoconfState {
    pub mac: [u8; 6],
    pub slaac_enabled: bool,
    pub dhcpv6_enabled: bool,
    rs_sent: u8,
    last_rs_ms: u64,
    pub addresses: Vec<SlaacAddress>,
    pub default_router: Option<SlaacRouter>,
    pub rdnss: Vec<RdnssEntry>,
    pub dhcpv6_phase: Dhcpv6Phase,
    pub dhcpv6_xid: [u8; 3],
    pub dhcpv6_lease: Option<Ipv6Addr>,
    pub dhcpv6_dns: Vec<Ipv6Addr>,
    pub managed_flag: bool,
    pub other_flag: bool,
}

impl Ipv6AutoconfState {
    pub fn new(mac: [u8; 6], slaac_enabled: bool, dhcpv6_enabled: bool) -> Self {
        Self {
            mac,
            slaac_enabled,
            dhcpv6_enabled,
            rs_sent: 0,
            last_rs_ms: 0,
            addresses: Vec::new(),
            default_router: None,
            rdnss: Vec::new(),
            dhcpv6_phase: Dhcpv6Phase::Idle,
            dhcpv6_xid: [mac[3], mac[4], mac[5]],
            dhcpv6_lease: None,
            dhcpv6_dns: Vec::new(),
            managed_flag: false,
            other_flag: false,
        }
    }

    /// Generate modified EUI-64 interface identifier from a 6-byte MAC address.
    pub fn eui64_suffix(mac: [u8; 6]) -> [u8; 8] {
        [
            mac[0] ^ 0x02,
            mac[1],
            mac[2],
            0xff,
            0xfe,
            mac[3],
            mac[4],
            mac[5],
        ]
    }

    /// Generate link-local IPv6 address `fe80::<eui64>`.
    pub fn link_local_addr(mac: [u8; 6]) -> Ipv6Addr {
        let s = Self::eui64_suffix(mac);
        let mut bytes = [0u8; 16];
        bytes[0] = 0xfe;
        bytes[1] = 0x80;
        bytes[8..16].copy_from_slice(&s);
        Ipv6Addr::from(bytes)
    }

    /// Combine a /64 prefix with EUI-64 suffix.
    pub fn slaac_addr_from_prefix(prefix: Ipv6Addr, mac: [u8; 6]) -> Ipv6Addr {
        let p = prefix.octets();
        let s = Self::eui64_suffix(mac);
        let mut bytes = [0u8; 16];
        bytes[0..8].copy_from_slice(&p[0..8]);
        bytes[8..16].copy_from_slice(&s);
        Ipv6Addr::from(bytes)
    }

    /// Periodic tick: sends initial RS, advances DAD timers, expires lifetimes.
    pub fn poll(&mut self, now_ms: u64) -> Vec<Ipv6Action> {
        let mut actions = Vec::new();

        if self.slaac_enabled && self.default_router.is_none() && self.rs_sent < MAX_INITIAL_RS {
            if self.rs_sent == 0 || now_ms.saturating_sub(self.last_rs_ms) >= RS_RETRANSMIT_MS {
                actions.push(Ipv6Action::SendEthernetFrame(build_rs_frame(self.mac)));
                self.rs_sent += 1;
                self.last_rs_ms = now_ms;
            }
        }

        // Advance DAD tentative addresses -> Preferred
        for entry in &mut self.addresses {
            if let DadState::Tentative { started_ms } = entry.dad_state {
                if now_ms.saturating_sub(started_ms) >= DAD_TIMEOUT_MS {
                    entry.dad_state = DadState::Preferred;
                    actions.push(Ipv6Action::AddAddress {
                        addr: entry.addr,
                        prefix_len: entry.prefix_len,
                    });
                }
            }
        }

        // Expire valid lifetimes
        let mut expired = Vec::new();
        self.addresses.retain(|e| {
            if now_ms >= e.valid_until_ms {
                if e.dad_state == DadState::Preferred {
                    expired.push((e.addr, e.prefix_len));
                }
                false
            } else {
                true
            }
        });
        for (addr, prefix_len) in expired {
            actions.push(Ipv6Action::RemoveAddress { addr, prefix_len });
        }

        // Expire default router
        if let Some(router) = &self.default_router {
            if now_ms >= router.expires_ms {
                let ip = router.router_ip;
                self.default_router = None;
                actions.push(Ipv6Action::ClearDefaultRouter(ip));
            }
        }

        // Expire RDNSS entries
        let before_dns = self.rdnss.len();
        self.rdnss.retain(|r| now_ms < r.expires_ms);
        if self.rdnss.len() != before_dns {
            actions.push(Ipv6Action::SetDnsServers(self.effective_dns_servers()));
        }

        actions
    }

    /// Process an inbound Ethernet frame for ICMPv6 RA or DAD NS/NA conflicts.
    pub fn handle_ethernet_frame(&mut self, frame: &[u8], now_ms: u64) -> Vec<Ipv6Action> {
        let mut actions = Vec::new();
        let Ok(eth) = EthernetFrame::new_checked(frame) else {
            return actions;
        };
        if eth.ethertype() != EthernetProtocol::Ipv6 {
            return actions;
        }
        let Ok(ip6) = Ipv6Packet::new_checked(eth.payload()) else {
            return actions;
        };
        if ip6.next_header() != IpProtocol::Icmpv6 {
            return actions;
        }
        let src_ip = Ipv6Addr::from(ip6.src_addr().octets());
        let icmp_payload = ip6.payload();
        if icmp_payload.len() < 8 {
            return actions;
        }
        let icmp_type = icmp_payload[0];

        match icmp_type {
            // Router Advertisement (type 134)
            134 if self.slaac_enabled => {
                self.handle_router_advert(src_ip, icmp_payload, now_ms, &mut actions);
            }
            // Neighbor Solicitation (135) or Neighbor Advertisement (136) -> DAD check
            135 | 136 => {
                if icmp_payload.len() >= 24 {
                    let mut target_bytes = [0u8; 16];
                    target_bytes.copy_from_slice(&icmp_payload[8..24]);
                    let target = Ipv6Addr::from(target_bytes);
                    // Ignore our own frames
                    if eth.src_addr().as_bytes() != self.mac {
                        for entry in &mut self.addresses {
                            if entry.addr == target
                                && matches!(entry.dad_state, DadState::Tentative { .. })
                            {
                                entry.dad_state = DadState::Duplicate;
                                log::warn!(
                                    "netd: IPv6 DAD conflict detected for {} (from {:02x?})",
                                    target,
                                    eth.src_addr().as_bytes()
                                );
                            }
                        }
                    }
                }
            }
            _ => {}
        }

        actions
    }

    fn handle_router_advert(
        &mut self,
        router_ip: Ipv6Addr,
        icmp: &[u8],
        now_ms: u64,
        actions: &mut Vec<Ipv6Action>,
    ) {
        if icmp.len() < 16 {
            return;
        }
        let flags = icmp[5];
        let m_flag = (flags & 0x80) != 0;
        let o_flag = (flags & 0x40) != 0;
        let router_lifetime_secs = u16::from_be_bytes([icmp[6], icmp[7]]) as u64;

        self.managed_flag = m_flag;
        self.other_flag = o_flag;

        if router_lifetime_secs > 0 {
            self.default_router = Some(SlaacRouter {
                router_ip,
                expires_ms: now_ms.saturating_add(router_lifetime_secs * 1000),
            });
            actions.push(Ipv6Action::SetDefaultRouter(router_ip));
        } else if self
            .default_router
            .as_ref()
            .is_some_and(|r| r.router_ip == router_ip)
        {
            self.default_router = None;
            actions.push(Ipv6Action::ClearDefaultRouter(router_ip));
        }

        // Parse ICMPv6 options starting at offset 16
        let mut off = 16usize;
        let mut rdnss_changed = false;
        while off + 2 <= icmp.len() {
            let opt_type = icmp[off];
            let opt_len_units = icmp[off + 1] as usize;
            if opt_len_units == 0 {
                break;
            }
            let opt_len = opt_len_units * 8;
            if off + opt_len > icmp.len() {
                break;
            }
            let opt = &icmp[off..off + opt_len];

            match opt_type {
                // Prefix Information Option (type 3, 32 bytes)
                3 if opt.len() >= 32 => {
                    let prefix_len = opt[2];
                    let pflags = opt[3];
                    let autonomous = (pflags & 0x40) != 0;
                    let valid_secs = u32::from_be_bytes([opt[4], opt[5], opt[6], opt[7]]) as u64;
                    let pref_secs = u32::from_be_bytes([opt[8], opt[9], opt[10], opt[11]]) as u64;
                    let mut pfx_bytes = [0u8; 16];
                    pfx_bytes.copy_from_slice(&opt[16..32]);
                    let prefix = Ipv6Addr::from(pfx_bytes);

                    if autonomous && prefix_len == 64 && valid_secs > 0 {
                        let candidate = Self::slaac_addr_from_prefix(prefix, self.mac);
                        let valid_until = now_ms.saturating_add(valid_secs * 1000);
                        let pref_until = now_ms.saturating_add(pref_secs.min(valid_secs) * 1000);

                        if let Some(existing) =
                            self.addresses.iter_mut().find(|a| a.addr == candidate)
                        {
                            existing.valid_until_ms = valid_until;
                            existing.preferred_until_ms = pref_until;
                        } else {
                            self.addresses.push(SlaacAddress {
                                addr: candidate,
                                prefix_len,
                                valid_until_ms: valid_until,
                                preferred_until_ms: pref_until,
                                dad_state: DadState::Tentative { started_ms: now_ms },
                            });
                            // Start DAD by sending Neighbor Solicitation
                            actions.push(Ipv6Action::SendEthernetFrame(build_dad_ns_frame(
                                self.mac, candidate,
                            )));
                        }
                    }
                }
                // MTU Option (type 5, 8 bytes)
                5 if opt.len() >= 8 => {
                    let mtu = u32::from_be_bytes([opt[4], opt[5], opt[6], opt[7]]);
                    if (1280..=9000).contains(&mtu) {
                        actions.push(Ipv6Action::SetMtu(mtu));
                    }
                }
                // RDNSS Option (type 25, 8 + 16*N bytes)
                25 if opt.len() >= 24 => {
                    let lifetime_secs =
                        u32::from_be_bytes([opt[4], opt[5], opt[6], opt[7]]) as u64;
                    let mut addr_off = 8;
                    while addr_off + 16 <= opt.len() {
                        let mut b = [0u8; 16];
                        b.copy_from_slice(&opt[addr_off..addr_off + 16]);
                        let dns = Ipv6Addr::from(b);
                        if lifetime_secs == 0 {
                            self.rdnss.retain(|r| r.server != dns);
                        } else {
                            let expires_ms = now_ms.saturating_add(lifetime_secs * 1000);
                            if let Some(e) = self.rdnss.iter_mut().find(|r| r.server == dns) {
                                e.expires_ms = expires_ms;
                            } else {
                                self.rdnss.push(RdnssEntry {
                                    server: dns,
                                    expires_ms,
                                });
                            }
                        }
                        rdnss_changed = true;
                        addr_off += 16;
                    }
                }
                _ => {}
            }
            off += opt_len;
        }

        if rdnss_changed {
            actions.push(Ipv6Action::SetDnsServers(self.effective_dns_servers()));
        }

        // Trigger DHCPv6 based on M-flag / O-flag
        if self.dhcpv6_enabled && self.dhcpv6_phase == Dhcpv6Phase::Idle {
            if m_flag {
                if let Some(payload) = self.build_dhcpv6_solicit() {
                    self.dhcpv6_phase = Dhcpv6Phase::SolicitSent;
                    actions.push(Ipv6Action::SendDhcpv6Udp {
                        dst: ALL_DHCPV6_SERVERS,
                        payload,
                    });
                }
            } else if o_flag {
                if let Some(payload) = self.build_dhcpv6_info_request() {
                    self.dhcpv6_phase = Dhcpv6Phase::InfoRequestSent;
                    actions.push(Ipv6Action::SendDhcpv6Udp {
                        dst: ALL_DHCPV6_SERVERS,
                        payload,
                    });
                }
            }
        }
    }

    fn client_duid(&self) -> Vec<u8> {
        // DUID-LL (type 3, hardware type Ethernet = 1, 6-byte MAC)
        let mut duid = vec![0x00, 0x03, 0x00, 0x01];
        duid.extend_from_slice(&self.mac);
        duid
    }

    /// Build a DHCPv6 Solicit message using `dhcproto`.
    pub fn build_dhcpv6_solicit(&self) -> Option<Vec<u8>> {
        let mut msg = Dhcpv6Message::new_with_id(MessageType::Solicit, self.dhcpv6_xid);
        msg.opts_mut()
            .insert(DhcpOption::ClientId(self.client_duid()));
        msg.opts_mut().insert(DhcpOption::IANA(IaNa {
            id: 1,
            t1: 0,
            t2: 0,
            opts: Default::default(),
        }));
        msg.opts_mut()
            .insert(DhcpOption::ORO(dhcproto::v6::ORO {
                opts: vec![OptionCode::DomainNameServers],
            }));
        let mut buf = Vec::new();
        let mut enc = Encoder::new(&mut buf);
        msg.encode(&mut enc).ok()?;
        Some(buf)
    }

    /// Build a DHCPv6 Information-Request (stateless, O-flag) using `dhcproto`.
    pub fn build_dhcpv6_info_request(&self) -> Option<Vec<u8>> {
        let mut msg = Dhcpv6Message::new_with_id(MessageType::InformationRequest, self.dhcpv6_xid);
        msg.opts_mut()
            .insert(DhcpOption::ClientId(self.client_duid()));
        msg.opts_mut()
            .insert(DhcpOption::ORO(dhcproto::v6::ORO {
                opts: vec![OptionCode::DomainNameServers],
            }));
        let mut buf = Vec::new();
        let mut enc = Encoder::new(&mut buf);
        msg.encode(&mut enc).ok()?;
        Some(buf)
    }

    /// Process an inbound DHCPv6 UDP payload (Advertise or Reply).
    pub fn handle_dhcpv6_udp(&mut self, payload: &[u8]) -> Vec<Ipv6Action> {
        let mut actions = Vec::new();
        let mut dec = Decoder::new(payload);
        let Ok(msg) = Dhcpv6Message::decode(&mut dec) else {
            return actions;
        };
        if msg.xid() != self.dhcpv6_xid {
            return actions;
        }

        match msg.msg_type() {
            MessageType::Advertise if self.dhcpv6_phase == Dhcpv6Phase::SolicitSent => {
                // Build Request echoing ServerId & offered IA_NA
                let mut req = Dhcpv6Message::new_with_id(MessageType::Request, self.dhcpv6_xid);
                req.opts_mut()
                    .insert(DhcpOption::ClientId(self.client_duid()));
                if let Some(DhcpOption::ServerId(sid)) = msg.opts().get(OptionCode::ServerId) {
                    req.opts_mut().insert(DhcpOption::ServerId(sid.clone()));
                }
                if let Some(DhcpOption::IANA(iana)) = msg.opts().get(OptionCode::IANA) {
                    req.opts_mut().insert(DhcpOption::IANA(iana.clone()));
                }
                req.opts_mut()
                    .insert(DhcpOption::ORO(dhcproto::v6::ORO {
                        opts: vec![OptionCode::DomainNameServers],
                    }));
                let mut buf = Vec::new();
                let mut enc = Encoder::new(&mut buf);
                if req.encode(&mut enc).is_ok() {
                    self.dhcpv6_phase = Dhcpv6Phase::RequestSent;
                    actions.push(Ipv6Action::SendDhcpv6Udp {
                        dst: ALL_DHCPV6_SERVERS,
                        payload: buf,
                    });
                }
            }
            MessageType::Reply
                if matches!(
                    self.dhcpv6_phase,
                    Dhcpv6Phase::RequestSent | Dhcpv6Phase::InfoRequestSent
                ) =>
            {
                if let Some(DhcpOption::IANA(iana)) = msg.opts().get(OptionCode::IANA) {
                    if let Some(DhcpOption::IAAddr(ia_addr)) = iana.opts.get(OptionCode::IAAddr) {
                        self.dhcpv6_lease = Some(ia_addr.addr);
                        actions.push(Ipv6Action::AddAddress {
                            addr: ia_addr.addr,
                            prefix_len: 128,
                        });
                    }
                }
                if let Some(DhcpOption::DomainNameServers(servers)) =
                    msg.opts().get(OptionCode::DomainNameServers)
                {
                    self.dhcpv6_dns = servers.clone();
                    actions.push(Ipv6Action::SetDnsServers(self.effective_dns_servers()));
                }
                self.dhcpv6_phase = Dhcpv6Phase::Bound;
            }
            _ => {}
        }

        actions
    }

    pub fn effective_dns_servers(&self) -> Vec<Ipv6Addr> {
        let mut out: Vec<Ipv6Addr> = self.rdnss.iter().map(|r| r.server).collect();
        for s in &self.dhcpv6_dns {
            if !out.contains(s) {
                out.push(*s);
            }
        }
        out
    }
}

/// Build an Ethernet + IPv6 + ICMPv6 Router Solicitation frame.
pub fn build_rs_frame(mac: [u8; 6]) -> Vec<u8> {
    let src_ip = Ipv6AutoconfState::link_local_addr(mac);
    let dst_ip = ALL_ROUTERS_MULTICAST;
    let icmp_repr = Icmpv6Repr::Ndisc(NdiscRepr::RouterSolicit {
        lladdr: Some(RawHardwareAddress::from_bytes(&mac)),
    });
    build_ndisc_ethernet_frame(
        mac,
        [0x33, 0x33, 0x00, 0x00, 0x00, 0x02],
        src_ip,
        dst_ip,
        icmp_repr,
    )
}

/// Build an Ethernet + IPv6 + ICMPv6 Neighbor Solicitation frame for DAD (src `::`).
pub fn build_dad_ns_frame(mac: [u8; 6], target: Ipv6Addr) -> Vec<u8> {
    let t = target.octets();
    let solicited_node = Ipv6Address::new(
        0xff02,
        0,
        0,
        0,
        0,
        1,
        0xff00 | (t[13] as u16),
        u16::from_be_bytes([t[14], t[15]]),
    );
    let dst_mac = [0x33, 0x33, 0xff, t[13], t[14], t[15]];
    let icmp_repr = Icmpv6Repr::Ndisc(NdiscRepr::NeighborSolicit {
        target_addr: target,
        lladdr: None, // RFC 4861: MUST NOT include SLLAO when src is unspecified
    });
    build_ndisc_ethernet_frame(mac, dst_mac, Ipv6Address::UNSPECIFIED, solicited_node, icmp_repr)
}

/// Build an Ethernet + IPv6 + ICMPv6 Neighbor Solicitation frame for address resolution.
pub fn build_ndp_ns_frame(mac: [u8; 6], src_ip: Ipv6Addr, target: Ipv6Addr) -> Vec<u8> {
    let t = target.octets();
    let solicited_node = Ipv6Address::new(
        0xff02,
        0,
        0,
        0,
        0,
        1,
        0xff00 | (t[13] as u16),
        u16::from_be_bytes([t[14], t[15]]),
    );
    let dst_mac = [0x33, 0x33, 0xff, t[13], t[14], t[15]];
    let icmp_repr = Icmpv6Repr::Ndisc(NdiscRepr::NeighborSolicit {
        target_addr: target,
        lladdr: Some(RawHardwareAddress::from_bytes(&mac)),
    });
    build_ndisc_ethernet_frame(mac, dst_mac, src_ip, solicited_node, icmp_repr)
}

/// Build an Ethernet + IPv6 + ICMPv6 Neighbor Advertisement (helper for tests & responder).
pub fn build_ndp_na_frame(
    mac: [u8; 6],
    dst_mac: [u8; 6],
    src_ip: Ipv6Addr,
    dst_ip: Ipv6Addr,
    target: Ipv6Addr,
) -> Vec<u8> {
    let icmp_repr = Icmpv6Repr::Ndisc(NdiscRepr::NeighborAdvert {
        flags: NdiscNeighborFlags::SOLICITED | NdiscNeighborFlags::OVERRIDE,
        target_addr: target,
        lladdr: Some(RawHardwareAddress::from_bytes(&mac)),
    });
    build_ndisc_ethernet_frame(mac, dst_mac, src_ip, dst_ip, icmp_repr)
}

fn build_ndisc_ethernet_frame(
    src_mac: [u8; 6],
    dst_mac: [u8; 6],
    src_ip: Ipv6Address,
    dst_ip: Ipv6Address,
    icmp_repr: Icmpv6Repr<'_>,
) -> Vec<u8> {
    let icmp_len = icmp_repr.buffer_len();
    let total_len = 14 + 40 + icmp_len;
    let mut buf = vec![0u8; total_len];

    let mut eth = EthernetFrame::new_unchecked(&mut buf);
    eth.set_src_addr(EthernetAddress(src_mac));
    eth.set_dst_addr(EthernetAddress(dst_mac));
    eth.set_ethertype(EthernetProtocol::Ipv6);

    let ip_repr = Ipv6Repr {
        src_addr: src_ip,
        dst_addr: dst_ip,
        next_header: IpProtocol::Icmpv6,
        payload_len: icmp_len,
        hop_limit: 255,
    };
    let mut ip_pkt = Ipv6Packet::new_unchecked(eth.payload_mut());
    ip_repr.emit(&mut ip_pkt);

    let mut icmp_pkt = Icmpv6Packet::new_unchecked(ip_pkt.payload_mut());
    icmp_repr.emit(
        &src_ip.into(),
        &dst_ip.into(),
        &mut icmp_pkt,
        &smoltcp::phy::ChecksumCapabilities::default(),
    );

    buf
}

#[cfg(test)]
mod tests {
    use super::*;
    use dhcproto::v6::IAAddr;

    fn build_test_ra_frame(
        router_mac: [u8; 6],
        router_ip: Ipv6Addr,
        flags: u8,
        router_lifetime: u16,
        prefix: Ipv6Addr,
        mtu: u32,
        dns: Ipv6Addr,
    ) -> Vec<u8> {
        let mut icmp = vec![0u8; 16 + 32 + 8 + 24];
        icmp[0] = 134; // Router Advertisement
        icmp[1] = 0;
        icmp[4] = 64; // cur hop limit
        icmp[5] = flags;
        icmp[6..8].copy_from_slice(&router_lifetime.to_be_bytes());

        // Prefix Information Option (type 3, len 4*8=32)
        let p = &mut icmp[16..48];
        p[0] = 3;
        p[1] = 4;
        p[2] = 64; // /64
        p[3] = 0xc0; // L + A flags
        p[4..8].copy_from_slice(&3600u32.to_be_bytes());
        p[8..12].copy_from_slice(&1800u32.to_be_bytes());
        p[16..32].copy_from_slice(&prefix.octets());

        // MTU Option (type 5, len 1*8=8)
        let m = &mut icmp[48..56];
        m[0] = 5;
        m[1] = 1;
        m[4..8].copy_from_slice(&mtu.to_be_bytes());

        // RDNSS Option (type 25, len 3*8=24)
        let r = &mut icmp[56..80];
        r[0] = 25;
        r[1] = 3;
        r[4..8].copy_from_slice(&600u32.to_be_bytes());
        r[8..24].copy_from_slice(&dns.octets());

        let total = 14 + 40 + icmp.len();
        let mut buf = vec![0u8; total];
        let mut eth = EthernetFrame::new_unchecked(&mut buf);
        eth.set_src_addr(EthernetAddress(router_mac));
        eth.set_dst_addr(EthernetAddress([0x33, 0x33, 0x00, 0x00, 0x00, 0x01]));
        eth.set_ethertype(EthernetProtocol::Ipv6);
        let ip_repr = Ipv6Repr {
            src_addr: router_ip,
            dst_addr: Ipv6Address::new(0xff02, 0, 0, 0, 0, 0, 0, 1),
            next_header: IpProtocol::Icmpv6,
            payload_len: icmp.len(),
            hop_limit: 255,
        };
        let mut ip_pkt = Ipv6Packet::new_unchecked(eth.payload_mut());
        ip_repr.emit(&mut ip_pkt);
        ip_pkt.payload_mut().copy_from_slice(&icmp);
        buf
    }

    #[test]
    fn slaac_ra_dad_rdnss_and_dhcpv6_stateful() {
        let mac = [0x52, 0x54, 0x00, 0x12, 0x34, 0x56];
        let mut ctrl = Ipv6AutoconfState::new(mac, true, true);

        // Poll emits initial RS
        let acts0 = ctrl.poll(100);
        assert!(acts0.iter().any(|a| matches!(a, Ipv6Action::SendEthernetFrame(_))));

        // Receive RA with prefix 2001:db8:abcd::/64, MTU 1480, RDNSS 2001:4860:4860::8888, M-flag
        let router_ip: Ipv6Addr = "fe80::1".parse().unwrap();
        let prefix: Ipv6Addr = "2001:db8:abcd::".parse().unwrap();
        let dns6: Ipv6Addr = "2001:4860:4860::8888".parse().unwrap();
        let ra = build_test_ra_frame(
            [0x02, 0x00, 0x00, 0x00, 0x00, 0x01],
            router_ip,
            0x80, // M-flag
            1800,
            prefix,
            1480,
            dns6,
        );
        let acts1 = ctrl.handle_ethernet_frame(&ra, 200);
        assert!(acts1.contains(&Ipv6Action::SetDefaultRouter(router_ip)));
        assert!(acts1.contains(&Ipv6Action::SetMtu(1480)));
        assert!(acts1.contains(&Ipv6Action::SetDnsServers(vec![dns6])));
        // Must have sent DAD NS and DHCPv6 Solicit
        assert!(acts1.iter().any(|a| matches!(a, Ipv6Action::SendEthernetFrame(_))));
        assert!(acts1.iter().any(|a| matches!(a, Ipv6Action::SendDhcpv6Udp { .. })));

        // After DAD_TIMEOUT_MS, tentative address becomes Preferred
        let expected_addr = Ipv6AutoconfState::slaac_addr_from_prefix(prefix, mac);
        let acts2 = ctrl.poll(200 + DAD_TIMEOUT_MS);
        assert!(acts2.contains(&Ipv6Action::AddAddress {
            addr: expected_addr,
            prefix_len: 64,
        }));

        // Simulate DHCPv6 Advertise -> Request -> Reply
        let lease_ip: Ipv6Addr = "2001:db8:abcd::99".parse().unwrap();
        let mut adv = Dhcpv6Message::new_with_id(MessageType::Advertise, ctrl.dhcpv6_xid);
        adv.opts_mut().insert(DhcpOption::ServerId(vec![1, 2, 3, 4]));
        let mut iana_opts = dhcproto::v6::DhcpOptions::new();
        iana_opts.insert(DhcpOption::IAAddr(IAAddr {
            addr: lease_ip,
            preferred_life: 600,
            valid_life: 1200,
            opts: Default::default(),
        }));
        adv.opts_mut().insert(DhcpOption::IANA(IaNa {
            id: 1,
            t1: 300,
            t2: 450,
            opts: iana_opts,
        }));
        let mut adv_bytes = Vec::new();
        adv.encode(&mut Encoder::new(&mut adv_bytes)).unwrap();

        let acts3 = ctrl.handle_dhcpv6_udp(&adv_bytes);
        assert_eq!(ctrl.dhcpv6_phase, Dhcpv6Phase::RequestSent);
        assert!(acts3.iter().any(|a| matches!(a, Ipv6Action::SendDhcpv6Udp { .. })));

        let mut reply = Dhcpv6Message::new_with_id(MessageType::Reply, ctrl.dhcpv6_xid);
        reply.opts_mut().insert(DhcpOption::ServerId(vec![1, 2, 3, 4]));
        reply.opts_mut().insert(DhcpOption::IANA(IaNa {
            id: 1,
            t1: 300,
            t2: 450,
            opts: {
                let mut o = dhcproto::v6::DhcpOptions::new();
                o.insert(DhcpOption::IAAddr(IAAddr {
                    addr: lease_ip,
                    preferred_life: 600,
                    valid_life: 1200,
                    opts: Default::default(),
                }));
                o
            },
        }));
        let dhcp_dns: Ipv6Addr = "2606:4700:4700::1111".parse().unwrap();
        reply
            .opts_mut()
            .insert(DhcpOption::DomainNameServers(vec![dhcp_dns]));
        let mut rep_bytes = Vec::new();
        reply.encode(&mut Encoder::new(&mut rep_bytes)).unwrap();

        let acts4 = ctrl.handle_dhcpv6_udp(&rep_bytes);
        assert_eq!(ctrl.dhcpv6_phase, Dhcpv6Phase::Bound);
        assert!(acts4.contains(&Ipv6Action::AddAddress {
            addr: lease_ip,
            prefix_len: 128,
        }));
        assert!(ctrl.effective_dns_servers().contains(&dhcp_dns));
    }

    #[test]
    fn dad_conflict_prevents_address_promotion() {
        let mac = [0x52, 0x54, 0x00, 0xaa, 0xbb, 0xcc];
        let mut ctrl = Ipv6AutoconfState::new(mac, true, false);
        let prefix: Ipv6Addr = "2001:db8:99::".parse().unwrap();
        let ra = build_test_ra_frame(
            [0x02, 0, 0, 0, 0, 1],
            "fe80::1".parse().unwrap(),
            0,
            1800,
            prefix,
            1500,
            "2001:db8::53".parse().unwrap(),
        );
        let _ = ctrl.handle_ethernet_frame(&ra, 100);
        let tentative = Ipv6AutoconfState::slaac_addr_from_prefix(prefix, mac);

        // Another host claims the same address via NA
        let na = build_ndp_na_frame(
            [0xde, 0xad, 0xbe, 0xef, 0x00, 0x01],
            [0x33, 0x33, 0x00, 0x00, 0x00, 0x01],
            tentative,
            "ff02::1".parse().unwrap(),
            tentative,
        );
        let _ = ctrl.handle_ethernet_frame(&na, 300);
        let acts = ctrl.poll(100 + DAD_TIMEOUT_MS + 100);
        assert!(!acts.iter().any(|a| matches!(a, Ipv6Action::AddAddress { .. })));
        assert_eq!(ctrl.addresses[0].dad_state, DadState::Duplicate);
    }
}
