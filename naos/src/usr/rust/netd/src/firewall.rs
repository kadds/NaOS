//! Stateful 5-chain firewall, Conntrack, NAT (SNAT/MASQUERADE/DNAT), and TOML config loader.
//!
//! Uses `etherparse` for zero-copy L2/L3/L4 parsing and standard IPv4/TCP/UDP checksum recomputation.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use etherparse::{
    Ipv4HeaderSlice, Ipv6HeaderSlice, SlicedPacket, TcpHeaderSlice, TransportSlice,
    UdpHeaderSlice,
};
use serde::Deserialize;

use crate::fib::IpPrefix;

/// Maximum Conntrack entries before eviction.
pub const DEFAULT_CONNTRACK_LIMIT: usize = 8192;
/// Tiered Conntrack timeouts (milliseconds).
pub const CT_TIMEOUT_TCP_ESTABLISHED_MS: u64 = 3_600_000;
pub const CT_TIMEOUT_TCP_TRANSIENT_MS: u64 = 60_000;
pub const CT_TIMEOUT_UDP_MS: u64 = 60_000;
pub const CT_TIMEOUT_ICMP_MS: u64 = 30_000;

/// Ephemeral NAT source port range.
const NAT_PORT_MIN: u16 = 40000;
const NAT_PORT_MAX: u16 = 60000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u32)]
pub enum Chain {
    PreRouting = 1,
    Input = 2,
    Forward = 3,
    Output = 4,
    PostRouting = 5,
}

impl Chain {
    pub fn from_u32(v: u32) -> Option<Self> {
        match v {
            1 => Some(Self::PreRouting),
            2 => Some(Self::Input),
            3 => Some(Self::Forward),
            4 => Some(Self::Output),
            5 => Some(Self::PostRouting),
            _ => None,
        }
    }

    pub fn from_str_name(s: &str) -> Option<Self> {
        match s.to_ascii_uppercase().as_str() {
            "PREROUTING" => Some(Self::PreRouting),
            "INPUT" => Some(Self::Input),
            "FORWARD" => Some(Self::Forward),
            "OUTPUT" => Some(Self::Output),
            "POSTROUTING" => Some(Self::PostRouting),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::PreRouting => "PREROUTING",
            Self::Input => "INPUT",
            Self::Forward => "FORWARD",
            Self::Output => "OUTPUT",
            Self::PostRouting => "POSTROUTING",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum FwAction {
    Accept = 0,
    Drop = 1,
    Reject = 2,
}

impl FwAction {
    pub fn from_u32(v: u32) -> Option<Self> {
        match v {
            0 => Some(Self::Accept),
            1 => Some(Self::Drop),
            2 => Some(Self::Reject),
            _ => None,
        }
    }

    pub fn from_str_name(s: &str) -> Option<Self> {
        match s.to_ascii_uppercase().as_str() {
            "ACCEPT" => Some(Self::Accept),
            "DROP" => Some(Self::Drop),
            "REJECT" => Some(Self::Reject),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Accept => "ACCEPT",
            Self::Drop => "DROP",
            Self::Reject => "REJECT",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum CtState {
    New = 1,
    Established = 2,
    Related = 4,
    Closing = 8,
}

impl CtState {
    pub fn bit(self) -> u32 {
        self as u32
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::New => "NEW",
            Self::Established => "ESTABLISHED",
            Self::Related => "RELATED",
            Self::Closing => "CLOSING",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum NatKind {
    Snat = 0,
    Masquerade = 1,
    Dnat = 2,
}

impl NatKind {
    pub fn from_u32(v: u32) -> Option<Self> {
        match v {
            0 => Some(Self::Snat),
            1 => Some(Self::Masquerade),
            2 => Some(Self::Dnat),
            _ => None,
        }
    }

    pub fn from_str_name(s: &str) -> Option<Self> {
        match s.to_ascii_uppercase().as_str() {
            "SNAT" => Some(Self::Snat),
            "MASQUERADE" => Some(Self::Masquerade),
            "DNAT" => Some(Self::Dnat),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Snat => "SNAT",
            Self::Masquerade => "MASQUERADE",
            Self::Dnat => "DNAT",
        }
    }
}

/// 5-tuple identifying a flow direction.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct FlowTuple {
    pub proto: u8,
    pub src_ip: IpAddr,
    pub src_port: u16,
    pub dst_ip: IpAddr,
    pub dst_port: u16,
}

impl FlowTuple {
    pub fn reverse(&self) -> Self {
        Self {
            proto: self.proto,
            src_ip: self.dst_ip,
            src_port: self.dst_port,
            dst_ip: self.src_ip,
            dst_port: self.src_port,
        }
    }
}

/// Parsed L3/L4 packet metadata extracted via `etherparse`.
#[derive(Clone, Copy, Debug)]
pub struct PacketMeta {
    pub tuple: FlowTuple,
    pub family: u32, // 4 or 6
    pub tcp_syn: bool,
    pub tcp_fin_or_rst: bool,
    pub l3_offset: usize,
    pub l4_offset: usize,
    pub total_len: usize,
}

/// Bidirectional Conntrack entry.
#[derive(Clone, Debug)]
pub struct ConntrackEntry {
    pub orig: FlowTuple,
    pub reply: FlowTuple,
    pub state: CtState,
    pub last_seen_ms: u64,
    pub timeout_ms: u64,
    pub packets: u64,
    pub bytes: u64,
    /// Optional SNAT rewrite applied to `orig` packets (new src ip/port).
    pub snat: Option<(IpAddr, u16)>,
    /// Optional DNAT rewrite applied to `orig` packets (new dst ip/port).
    pub dnat: Option<(IpAddr, u16)>,
}

/// Firewall filter rule.
#[derive(Clone, Debug)]
pub struct FwRule {
    pub id: u32,
    pub chain: Chain,
    pub priority: u32,
    pub in_iface: Option<String>,
    pub out_iface: Option<String>,
    pub family: u32, // 0 = any, 4 = IPv4, 6 = IPv6
    pub proto: u8,   // 0 = any, 1 = ICMP, 6 = TCP, 17 = UDP, 58 = ICMPv6
    pub src_cidr: Option<IpPrefix>,
    pub dst_cidr: Option<IpPrefix>,
    pub src_port_range: Option<(u16, u16)>,
    pub dst_port_range: Option<(u16, u16)>,
    pub ct_state_mask: u32, // 0 = any
    pub action: FwAction,
    pub hit_packets: u64,
    pub hit_bytes: u64,
}

/// NAT rule (`PREROUTING` for DNAT, `POSTROUTING` for SNAT/MASQUERADE).
#[derive(Clone, Debug)]
pub struct NatRule {
    pub id: u32,
    pub chain: Chain,
    pub in_iface: Option<String>,
    pub out_iface: Option<String>,
    pub proto: u8, // 0 = any
    pub match_src_cidr: Option<IpPrefix>,
    pub match_dst_cidr: Option<IpPrefix>,
    pub match_dst_port: Option<u16>,
    pub kind: NatKind,
    pub translate_ip: Option<IpAddr>,
    pub translate_port_range: Option<(u16, u16)>,
    pub hit_packets: u64,
}

/// Chain default policies.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChainPolicies {
    pub input: FwAction,
    pub forward: FwAction,
    pub output: FwAction,
}

impl Default for ChainPolicies {
    fn default() -> Self {
        Self {
            input: FwAction::Accept,
            forward: FwAction::Accept,
            output: FwAction::Accept,
        }
    }
}

/// Bounded Conntrack table with tiered timeouts and eviction counter.
pub struct ConntrackTable {
    max_entries: usize,
    next_id: u64,
    entries: HashMap<u64, ConntrackEntry>,
    orig_index: HashMap<FlowTuple, u64>,
    reply_index: HashMap<FlowTuple, u64>,
    next_nat_port: u16,
    pub evictions: u64,
}

impl Default for ConntrackTable {
    fn default() -> Self {
        Self::new(DEFAULT_CONNTRACK_LIMIT)
    }
}

impl ConntrackTable {
    pub fn new(max_entries: usize) -> Self {
        Self {
            max_entries: max_entries.max(16),
            next_id: 1,
            entries: HashMap::new(),
            orig_index: HashMap::new(),
            reply_index: HashMap::new(),
            next_nat_port: NAT_PORT_MIN,
            evictions: 0,
        }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn flush(&mut self) {
        self.entries.clear();
        self.orig_index.clear();
        self.reply_index.clear();
    }

    /// Reclaim expired entries.
    pub fn gc(&mut self, now_ms: u64) {
        let expired: Vec<u64> = self
            .entries
            .iter()
            .filter_map(|(&id, e)| {
                if now_ms.saturating_sub(e.last_seen_ms) >= e.timeout_ms {
                    Some(id)
                } else {
                    None
                }
            })
            .collect();
        for id in expired {
            self.remove_id(id);
        }
    }

    fn remove_id(&mut self, id: u64) {
        if let Some(e) = self.entries.remove(&id) {
            self.orig_index.remove(&e.orig);
            self.reply_index.remove(&e.reply);
        }
    }

    fn evict_one(&mut self) {
        // Prefer oldest non-ESTABLISHED entry; otherwise oldest entry overall.
        let non_est = self
            .entries
            .iter()
            .filter(|(_, e)| e.state != CtState::Established)
            .min_by_key(|(_, e)| e.last_seen_ms)
            .map(|(&id, _)| id);
        let victim = non_est.or_else(|| {
            self.entries
                .iter()
                .min_by_key(|(_, e)| e.last_seen_ms)
                .map(|(&id, _)| id)
        });
        if let Some(id) = victim {
            self.remove_id(id);
            self.evictions += 1;
        }
    }

    fn base_timeout_ms(proto: u8, state: CtState) -> u64 {
        match proto {
            6 => match state {
                CtState::Established => CT_TIMEOUT_TCP_ESTABLISHED_MS,
                _ => CT_TIMEOUT_TCP_TRANSIENT_MS,
            },
            17 => CT_TIMEOUT_UDP_MS,
            1 | 58 => CT_TIMEOUT_ICMP_MS,
            _ => CT_TIMEOUT_UDP_MS,
        }
    }

    /// Look up a packet in Conntrack. Returns `(entry_id, is_reply, current_state)`.
    pub fn lookup(&self, tuple: &FlowTuple) -> Option<(u64, bool, CtState)> {
        if let Some(&id) = self.orig_index.get(tuple) {
            let e = self.entries.get(&id)?;
            return Some((id, false, e.state));
        }
        if let Some(&id) = self.reply_index.get(tuple) {
            let e = self.entries.get(&id)?;
            return Some((id, true, e.state));
        }
        None
    }

    pub fn get(&self, id: u64) -> Option<&ConntrackEntry> {
        self.entries.get(&id)
    }

    /// Track a packet (updating existing entry or creating a new `NEW` entry).
    pub fn track(&mut self, meta: &PacketMeta, now_ms: u64) -> (u64, bool, CtState) {
        self.gc(now_ms);

        if let Some((id, is_reply, _)) = self.lookup(&meta.tuple) {
            let e = self.entries.get_mut(&id).unwrap();
            e.last_seen_ms = now_ms;
            e.packets += 1;
            e.bytes += meta.total_len as u64;
            if meta.tcp_fin_or_rst {
                e.state = CtState::Closing;
            } else if is_reply && e.state == CtState::New {
                e.state = CtState::Established;
            }
            e.timeout_ms = Self::base_timeout_ms(e.orig.proto, e.state);
            return (id, is_reply, e.state);
        }

        if self.entries.len() >= self.max_entries {
            self.evict_one();
        }

        let id = self.next_id;
        self.next_id += 1;
        let orig = meta.tuple;
        let reply = orig.reverse();
        let entry = ConntrackEntry {
            orig,
            reply,
            state: CtState::New,
            last_seen_ms: now_ms,
            timeout_ms: Self::base_timeout_ms(orig.proto, CtState::New),
            packets: 1,
            bytes: meta.total_len as u64,
            snat: None,
            dnat: None,
        };
        self.orig_index.insert(orig, id);
        self.reply_index.insert(reply, id);
        self.entries.insert(id, entry);
        (id, false, CtState::New)
    }

    /// Attach SNAT/MASQUERADE rewrite to an existing Conntrack entry and update reply index.
    pub fn set_snat(&mut self, id: u64, new_src_ip: IpAddr, new_src_port: u16) {
        let Some(e) = self.entries.get_mut(&id) else {
            return;
        };
        self.reply_index.remove(&e.reply);
        e.snat = Some((new_src_ip, new_src_port));
        e.reply.dst_ip = new_src_ip;
        e.reply.dst_port = new_src_port;
        self.reply_index.insert(e.reply, id);
    }

    /// Attach DNAT rewrite to an existing Conntrack entry and update reply index.
    pub fn set_dnat(&mut self, id: u64, new_dst_ip: IpAddr, new_dst_port: u16) {
        let Some(e) = self.entries.get_mut(&id) else {
            return;
        };
        self.reply_index.remove(&e.reply);
        e.dnat = Some((new_dst_ip, new_dst_port));
        e.reply.src_ip = new_dst_ip;
        e.reply.src_port = new_dst_port;
        self.reply_index.insert(e.reply, id);
    }

    /// Allocate a free ephemeral NAT port from `[min_port, max_port]`.
    pub fn alloc_nat_port(
        &mut self,
        proto: u8,
        nat_ip: IpAddr,
        dst_ip: IpAddr,
        dst_port: u16,
        range: Option<(u16, u16)>,
    ) -> u16 {
        if proto == 1 || proto == 58 {
            return dst_port; // ICMP keeps identifier
        }
        let (lo, hi) = range.unwrap_or((NAT_PORT_MIN, NAT_PORT_MAX));
        let lo = lo.max(1024);
        let hi = hi.max(lo);
        let span = (hi - lo) as usize + 1;
        for _ in 0..span {
            let candidate = if self.next_nat_port < lo || self.next_nat_port > hi {
                lo
            } else {
                self.next_nat_port
            };
            self.next_nat_port = if candidate >= hi { lo } else { candidate + 1 };
            let probe_reply = FlowTuple {
                proto,
                src_ip: dst_ip,
                src_port: dst_port,
                dst_ip: nat_ip,
                dst_port: candidate,
            };
            if !self.reply_index.contains_key(&probe_reply) {
                return candidate;
            }
        }
        lo
    }

    pub fn list(&self) -> Vec<ConntrackEntry> {
        let mut out: Vec<ConntrackEntry> = self.entries.values().cloned().collect();
        out.sort_by_key(|e| std::cmp::Reverse(e.last_seen_ms));
        out
    }
}

/// Complete 5-chain firewall + NAT + Conntrack engine.
pub struct FirewallEngine {
    pub policies: ChainPolicies,
    pub fw_rules: Vec<FwRule>,
    pub nat_rules: Vec<NatRule>,
    pub conntrack: ConntrackTable,
    pub fw_drops: u64,
    next_fw_id: u32,
    next_nat_id: u32,
}

impl Default for FirewallEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl FirewallEngine {
    pub fn new() -> Self {
        Self {
            policies: ChainPolicies::default(),
            fw_rules: Vec::new(),
            nat_rules: Vec::new(),
            conntrack: ConntrackTable::default(),
            fw_drops: 0,
            next_fw_id: 1,
            next_nat_id: 1,
        }
    }

    pub fn add_fw_rule(&mut self, mut rule: FwRule) -> u32 {
        let id = self.next_fw_id;
        self.next_fw_id += 1;
        rule.id = id;
        rule.hit_packets = 0;
        rule.hit_bytes = 0;
        self.fw_rules.push(rule);
        self.fw_rules.sort_by_key(|r| (r.priority, r.id));
        id
    }

    pub fn del_fw_rule(&mut self, id: u32) -> bool {
        let before = self.fw_rules.len();
        self.fw_rules.retain(|r| r.id != id);
        self.fw_rules.len() < before
    }

    pub fn flush_fw_rules(&mut self, chain: Option<Chain>) {
        match chain {
            Some(c) => self.fw_rules.retain(|r| r.chain != c),
            None => self.fw_rules.clear(),
        }
    }

    pub fn add_nat_rule(&mut self, mut rule: NatRule) -> u32 {
        let id = self.next_nat_id;
        self.next_nat_id += 1;
        rule.id = id;
        rule.hit_packets = 0;
        self.nat_rules.push(rule);
        id
    }

    pub fn del_nat_rule(&mut self, id: u32) -> bool {
        let before = self.nat_rules.len();
        self.nat_rules.retain(|r| r.id != id);
        self.nat_rules.len() < before
    }

    /// `PREROUTING` hook: checks Conntrack for reverse-SNAT replies, or applies matching DNAT rule.
    pub fn process_prerouting(
        &mut self,
        frame: &mut [u8],
        in_iface: &str,
        now_ms: u64,
    ) -> Option<(u64, bool, CtState)> {
        let meta = parse_ethernet_packet(frame)?;
        let (ct_id, is_reply, ct_state) = self.conntrack.track(&meta, now_ms);

        if is_reply {
            // Reverse SNAT: rewrite dst back to original src
            if let Some(entry) = self.conntrack.get(ct_id) {
                if entry.snat.is_some() {
                    let orig_src_ip = entry.orig.src_ip;
                    let orig_src_port = entry.orig.src_port;
                    let _ = rewrite_packet_addrs(
                        frame,
                        &meta,
                        None,
                        Some((orig_src_ip, orig_src_port)),
                    );
                }
            }
            return Some((ct_id, is_reply, ct_state));
        }

        // Original direction: if DNAT already recorded on entry, apply it; else check NAT rules
        if let Some((new_dst_ip, new_dst_port)) = self.conntrack.get(ct_id).and_then(|e| e.dnat) {
            let _ = rewrite_packet_addrs(frame, &meta, None, Some((new_dst_ip, new_dst_port)));
            return Some((ct_id, is_reply, ct_state));
        }

        for rule in &mut self.nat_rules {
            if rule.chain != Chain::PreRouting || rule.kind != NatKind::Dnat {
                continue;
            }
            if !nat_rule_matches(rule, Some(in_iface), None, &meta.tuple) {
                continue;
            }
            let Some(target_ip) = rule.translate_ip else {
                continue;
            };
            let target_port = rule
                .translate_port_range
                .map(|(lo, _)| lo)
                .filter(|&p| p != 0)
                .unwrap_or(meta.tuple.dst_port);
            rule.hit_packets += 1;
            self.conntrack.set_dnat(ct_id, target_ip, target_port);
            let _ = rewrite_packet_addrs(frame, &meta, None, Some((target_ip, target_port)));
            break;
        }

        Some((ct_id, is_reply, ct_state))
    }

    /// Evaluate filter rules for `INPUT`, `FORWARD`, or `OUTPUT`.
    pub fn eval_filter(
        &mut self,
        chain: Chain,
        in_iface: Option<&str>,
        out_iface: Option<&str>,
        meta: &PacketMeta,
        ct_state: CtState,
    ) -> FwAction {
        for rule in &mut self.fw_rules {
            if rule.chain != chain {
                continue;
            }
            if !fw_rule_matches(rule, in_iface, out_iface, meta, ct_state) {
                continue;
            }
            rule.hit_packets += 1;
            rule.hit_bytes += meta.total_len as u64;
            if rule.action != FwAction::Accept {
                self.fw_drops += 1;
            }
            return rule.action;
        }

        let default_action = match chain {
            Chain::Input => self.policies.input,
            Chain::Forward => self.policies.forward,
            Chain::Output => self.policies.output,
            Chain::PreRouting | Chain::PostRouting => FwAction::Accept,
        };
        if default_action != FwAction::Accept {
            self.fw_drops += 1;
        }
        default_action
    }

    /// `POSTROUTING` hook: applies reverse-DNAT on replies, or SNAT/MASQUERADE on original packets.
    pub fn process_postrouting(
        &mut self,
        frame: &mut [u8],
        out_iface: &str,
        out_iface_ipv4: Option<Ipv4Addr>,
        out_iface_ipv6: Option<Ipv6Addr>,
        ct_id_hint: Option<(u64, bool)>,
        now_ms: u64,
    ) {
        let Some(meta) = parse_ethernet_packet(frame) else {
            return;
        };

        let (ct_id, is_reply) = match ct_id_hint {
            Some(pair) => pair,
            None => {
                let (id, reply, _) = self.conntrack.track(&meta, now_ms);
                (id, reply)
            }
        };

        if is_reply {
            // Reverse DNAT: rewrite src back to original dst
            if let Some(entry) = self.conntrack.get(ct_id) {
                if entry.dnat.is_some() {
                    let orig_dst_ip = entry.orig.dst_ip;
                    let orig_dst_port = entry.orig.dst_port;
                    let _ = rewrite_packet_addrs(
                        frame,
                        &meta,
                        Some((orig_dst_ip, orig_dst_port)),
                        None,
                    );
                }
            }
            return;
        }

        // Original direction: if SNAT already assigned, apply it
        if let Some((new_src_ip, new_src_port)) = self.conntrack.get(ct_id).and_then(|e| e.snat) {
            let _ = rewrite_packet_addrs(frame, &meta, Some((new_src_ip, new_src_port)), None);
            return;
        }

        // Match POSTROUTING SNAT/MASQUERADE rules
        let mut matched: Option<(usize, IpAddr, Option<(u16, u16)>)> = None;
        for (idx, rule) in self.nat_rules.iter().enumerate() {
            if rule.chain != Chain::PostRouting {
                continue;
            }
            if !matches!(rule.kind, NatKind::Snat | NatKind::Masquerade) {
                continue;
            }
            if !nat_rule_matches(rule, None, Some(out_iface), &meta.tuple) {
                continue;
            }
            let target_ip = match rule.kind {
                NatKind::Masquerade => match meta.tuple.src_ip {
                    IpAddr::V4(_) => out_iface_ipv4.map(IpAddr::V4),
                    IpAddr::V6(_) => out_iface_ipv6.map(IpAddr::V6),
                },
                NatKind::Snat => rule.translate_ip,
                NatKind::Dnat => None,
            };
            if let Some(ip) = target_ip {
                matched = Some((idx, ip, rule.translate_port_range));
                break;
            }
        }

        if let Some((idx, new_src_ip, port_range)) = matched {
            self.nat_rules[idx].hit_packets += 1;
            let new_src_port = self.conntrack.alloc_nat_port(
                meta.tuple.proto,
                new_src_ip,
                meta.tuple.dst_ip,
                meta.tuple.dst_port,
                port_range,
            );
            self.conntrack.set_snat(ct_id, new_src_ip, new_src_port);
            let _ = rewrite_packet_addrs(frame, &meta, Some((new_src_ip, new_src_port)), None);
        }
    }

    /// Apply rules and policies parsed from `/etc/netd/firewall.toml`.
    pub fn apply_toml(&mut self, toml_str: &str) -> Result<(), String> {
        let cfg: FirewallConfigToml =
            toml::from_str(toml_str).map_err(|e| format!("invalid firewall.toml: {e}"))?;

        if let Some(pol) = cfg.policies {
            if let Some(s) = pol.input {
                self.policies.input =
                    FwAction::from_str_name(&s).ok_or_else(|| format!("bad input policy: {s}"))?;
            }
            if let Some(s) = pol.forward {
                self.policies.forward = FwAction::from_str_name(&s)
                    .ok_or_else(|| format!("bad forward policy: {s}"))?;
            }
            if let Some(s) = pol.output {
                self.policies.output = FwAction::from_str_name(&s)
                    .ok_or_else(|| format!("bad output policy: {s}"))?;
            }
        }

        self.fw_rules.clear();
        self.nat_rules.clear();

        for r in cfg.rules {
            let chain = Chain::from_str_name(&r.chain)
                .ok_or_else(|| format!("bad chain: {}", r.chain))?;
            let action = FwAction::from_str_name(&r.action)
                .ok_or_else(|| format!("bad action: {}", r.action))?;
            let proto = parse_proto_name(r.proto.as_deref())?;
            let src_cidr = match r.src {
                Some(s) => Some(parse_cidr_str(&s)?),
                None => None,
            };
            let dst_cidr = match r.dst {
                Some(s) => Some(parse_cidr_str(&s)?),
                None => None,
            };
            let ct_mask = parse_ct_states(&r.ct_states)?;
            self.add_fw_rule(FwRule {
                id: 0,
                chain,
                priority: r.priority.unwrap_or(100),
                in_iface: r.in_iface,
                out_iface: r.out_iface,
                family: r.family.unwrap_or(0),
                proto,
                src_cidr,
                dst_cidr,
                src_port_range: r.src_port.map(|p| (p, p)),
                dst_port_range: r.dst_port.map(|p| (p, p)),
                ct_state_mask: ct_mask,
                action,
                hit_packets: 0,
                hit_bytes: 0,
            });
        }

        for n in cfg.nat {
            let chain = Chain::from_str_name(&n.chain)
                .ok_or_else(|| format!("bad nat chain: {}", n.chain))?;
            let kind = NatKind::from_str_name(&n.kind)
                .ok_or_else(|| format!("bad nat kind: {}", n.kind))?;
            let proto = parse_proto_name(n.proto.as_deref())?;
            let match_src_cidr = match n.src {
                Some(s) => Some(parse_cidr_str(&s)?),
                None => None,
            };
            let match_dst_cidr = match n.dst {
                Some(s) => Some(parse_cidr_str(&s)?),
                None => None,
            };
            let translate_ip = match n.to_ip {
                Some(s) => Some(
                    s.parse::<IpAddr>()
                        .map_err(|_| format!("bad to_ip: {s}"))?,
                ),
                None => None,
            };
            self.add_nat_rule(NatRule {
                id: 0,
                chain,
                in_iface: n.in_iface,
                out_iface: n.out_iface,
                proto,
                match_src_cidr,
                match_dst_cidr,
                match_dst_port: n.dst_port,
                kind,
                translate_ip,
                translate_port_range: n.to_port.map(|p| (p, p)),
                hit_packets: 0,
            });
        }

        Ok(())
    }
}

#[derive(Deserialize)]
struct FirewallConfigToml {
    policies: Option<PoliciesToml>,
    #[serde(default)]
    rules: Vec<FwRuleToml>,
    #[serde(default)]
    nat: Vec<NatRuleToml>,
}

#[derive(Deserialize)]
struct PoliciesToml {
    input: Option<String>,
    forward: Option<String>,
    output: Option<String>,
}

#[derive(Deserialize)]
struct FwRuleToml {
    chain: String,
    action: String,
    priority: Option<u32>,
    in_iface: Option<String>,
    out_iface: Option<String>,
    family: Option<u32>,
    proto: Option<String>,
    src: Option<String>,
    dst: Option<String>,
    src_port: Option<u16>,
    dst_port: Option<u16>,
    #[serde(default)]
    ct_states: Vec<String>,
}

#[derive(Deserialize)]
struct NatRuleToml {
    chain: String,
    kind: String,
    in_iface: Option<String>,
    out_iface: Option<String>,
    proto: Option<String>,
    src: Option<String>,
    dst: Option<String>,
    dst_port: Option<u16>,
    to_ip: Option<String>,
    to_port: Option<u16>,
}

fn parse_proto_name(proto: Option<&str>) -> Result<u8, String> {
    match proto.map(|s| s.to_ascii_lowercase()).as_deref() {
        None | Some("any") | Some("all") => Ok(0),
        Some("icmp") => Ok(1),
        Some("tcp") => Ok(6),
        Some("udp") => Ok(17),
        Some("icmpv6") => Ok(58),
        Some(other) => other
            .parse::<u8>()
            .map_err(|_| format!("unknown proto: {other}")),
    }
}

fn parse_cidr_str(s: &str) -> Result<IpPrefix, String> {
    let (ip_s, pfx_s) = s
        .split_once('/')
        .ok_or_else(|| format!("expected CIDR <ip>/<len>: {s}"))?;
    let ip: IpAddr = ip_s
        .parse()
        .map_err(|_| format!("invalid IP in CIDR: {s}"))?;
    let len: u8 = pfx_s
        .parse()
        .map_err(|_| format!("invalid prefix len in CIDR: {s}"))?;
    IpPrefix::new(ip, len).ok_or_else(|| format!("invalid CIDR: {s}"))
}

fn parse_ct_states(states: &[String]) -> Result<u32, String> {
    let mut mask = 0u32;
    for s in states {
        match s.to_ascii_uppercase().as_str() {
            "NEW" => mask |= CtState::New.bit(),
            "ESTABLISHED" => mask |= CtState::Established.bit(),
            "RELATED" => mask |= CtState::Related.bit(),
            "CLOSING" => mask |= CtState::Closing.bit(),
            _ => return Err(format!("unknown ct_state: {s}")),
        }
    }
    Ok(mask)
}

fn cidr_contains(prefix: &IpPrefix, ip: IpAddr) -> bool {
    match (prefix, ip) {
        (IpPrefix::V4(net), IpAddr::V4(addr)) => net.contains(&addr),
        (IpPrefix::V6(net), IpAddr::V6(addr)) => net.contains(&addr),
        _ => false,
    }
}

fn fw_rule_matches(
    rule: &FwRule,
    in_iface: Option<&str>,
    out_iface: Option<&str>,
    meta: &PacketMeta,
    ct_state: CtState,
) -> bool {
    if let Some(req_in) = &rule.in_iface {
        if in_iface != Some(req_in.as_str()) {
            return false;
        }
    }
    if let Some(req_out) = &rule.out_iface {
        if out_iface != Some(req_out.as_str()) {
            return false;
        }
    }
    if rule.family != 0 && rule.family != meta.family {
        return false;
    }
    if rule.proto != 0 && rule.proto != meta.tuple.proto {
        return false;
    }
    if let Some(src_cidr) = &rule.src_cidr {
        if !cidr_contains(src_cidr, meta.tuple.src_ip) {
            return false;
        }
    }
    if let Some(dst_cidr) = &rule.dst_cidr {
        if !cidr_contains(dst_cidr, meta.tuple.dst_ip) {
            return false;
        }
    }
    if let Some((lo, hi)) = rule.src_port_range {
        if meta.tuple.src_port < lo || meta.tuple.src_port > hi {
            return false;
        }
    }
    if let Some((lo, hi)) = rule.dst_port_range {
        if meta.tuple.dst_port < lo || meta.tuple.dst_port > hi {
            return false;
        }
    }
    if rule.ct_state_mask != 0 && (rule.ct_state_mask & ct_state.bit()) == 0 {
        return false;
    }
    true
}

fn nat_rule_matches(
    rule: &NatRule,
    in_iface: Option<&str>,
    out_iface: Option<&str>,
    tuple: &FlowTuple,
) -> bool {
    if let Some(req_in) = &rule.in_iface {
        if in_iface != Some(req_in.as_str()) {
            return false;
        }
    }
    if let Some(req_out) = &rule.out_iface {
        if out_iface != Some(req_out.as_str()) {
            return false;
        }
    }
    if rule.proto != 0 && rule.proto != tuple.proto {
        return false;
    }
    if let Some(src_cidr) = &rule.match_src_cidr {
        if !cidr_contains(src_cidr, tuple.src_ip) {
            return false;
        }
    }
    if let Some(dst_cidr) = &rule.match_dst_cidr {
        if !cidr_contains(dst_cidr, tuple.dst_ip) {
            return false;
        }
    }
    if let Some(dport) = rule.match_dst_port {
        if dport != 0 && tuple.dst_port != dport {
            return false;
        }
    }
    true
}

/// Parse an Ethernet frame into `PacketMeta` using `etherparse`.
pub fn parse_ethernet_packet(frame: &[u8]) -> Option<PacketMeta> {
    let sliced = SlicedPacket::from_ethernet(frame).ok()?;
    let l3_offset = 14usize; // Standard Ethernet II header (VLAN not used on VirtIO-net)
    let (family, src_ip, dst_ip, proto, l4_offset) = match &sliced.net {
        Some(etherparse::NetSlice::Ipv4(v4)) => {
            let hdr = v4.header();
            (
                4u32,
                IpAddr::V4(Ipv4Addr::from(hdr.source())),
                IpAddr::V4(Ipv4Addr::from(hdr.destination())),
                hdr.protocol().0,
                l3_offset + hdr.slice().len(),
            )
        }
        Some(etherparse::NetSlice::Ipv6(v6)) => {
            let hdr = v6.header();
            (
                6u32,
                IpAddr::V6(Ipv6Addr::from(hdr.source())),
                IpAddr::V6(Ipv6Addr::from(hdr.destination())),
                hdr.next_header().0,
                l3_offset + hdr.slice().len(),
            )
        }
        _ => return None,
    };

    let (src_port, dst_port, tcp_syn, tcp_fin_or_rst) = match &sliced.transport {
        Some(TransportSlice::Tcp(tcp)) => (
            tcp.source_port(),
            tcp.destination_port(),
            tcp.syn(),
            tcp.fin() || tcp.rst(),
        ),
        Some(TransportSlice::Udp(udp)) => (udp.source_port(), udp.destination_port(), false, false),
        Some(TransportSlice::Icmpv4(icmp)) => {
            let b = icmp.slice();
            let id = if b.len() >= 6 {
                u16::from_be_bytes([b[4], b[5]])
            } else {
                0
            };
            (id, id, false, false)
        }
        Some(TransportSlice::Icmpv6(icmp)) => {
            let b = icmp.slice();
            let id = if b.len() >= 6 {
                u16::from_be_bytes([b[4], b[5]])
            } else {
                0
            };
            (id, id, false, false)
        }
        _ => (0, 0, false, false),
    };

    Some(PacketMeta {
        tuple: FlowTuple {
            proto,
            src_ip,
            src_port,
            dst_ip,
            dst_port,
        },
        family,
        tcp_syn,
        tcp_fin_or_rst,
        l3_offset,
        l4_offset,
        total_len: frame.len(),
    })
}

/// Rewrite L3 IP addresses and L4 ports in-place and recompute IPv4 + TCP/UDP checksums via `etherparse`.
pub fn rewrite_packet_addrs(
    frame: &mut [u8],
    meta: &PacketMeta,
    new_src: Option<(IpAddr, u16)>,
    new_dst: Option<(IpAddr, u16)>,
) -> bool {
    let l3 = meta.l3_offset;
    let l4 = meta.l4_offset;

    match meta.family {
        4 => {
            if frame.len() < l3 + 20 {
                return false;
            }
            if let Some((IpAddr::V4(ip), _)) = new_src {
                frame[l3 + 12..l3 + 16].copy_from_slice(&ip.octets());
            }
            if let Some((IpAddr::V4(ip), _)) = new_dst {
                frame[l3 + 16..l3 + 20].copy_from_slice(&ip.octets());
            }
            // Recompute IPv4 header checksum
            let ihl = ((frame[l3] & 0x0f) as usize) * 4;
            if frame.len() < l3 + ihl {
                return false;
            }
            let total_ip_len = u16::from_be_bytes([frame[l3 + 2], frame[l3 + 3]]) as usize;
            let ip_end = (l3 + total_ip_len).min(frame.len());
            if let Ok(hdr) = Ipv4HeaderSlice::from_slice(&frame[l3..l3 + ihl]) {
                let csum = hdr.to_header().calc_header_checksum();
                frame[l3 + 10..l3 + 12].copy_from_slice(&csum.to_be_bytes());
            }

            // Rewrite L4 ports & recompute L4 checksum
            match meta.tuple.proto {
                6 if ip_end >= l4 + 20 => {
                    if let Some((_, p)) = new_src {
                        frame[l4..l4 + 2].copy_from_slice(&p.to_be_bytes());
                    }
                    if let Some((_, p)) = new_dst {
                        frame[l4 + 2..l4 + 4].copy_from_slice(&p.to_be_bytes());
                    }
                    let ip_hdr = Ipv4HeaderSlice::from_slice(&frame[l3..l3 + ihl])
                        .ok()
                        .map(|h| h.to_header());
                    let tcp_hdr = TcpHeaderSlice::from_slice(&frame[l4..ip_end])
                        .ok()
                        .map(|t| (t.to_header(), t.slice().len()));
                    if let (Some(iph), Some((tcph, tcp_hdr_len))) = (ip_hdr, tcp_hdr) {
                        let payload = &frame[l4 + tcp_hdr_len..ip_end];
                        if let Ok(csum) = tcph.calc_checksum_ipv4(&iph, payload) {
                            frame[l4 + 16..l4 + 18].copy_from_slice(&csum.to_be_bytes());
                        }
                    }
                }
                17 if ip_end >= l4 + 8 => {
                    if let Some((_, p)) = new_src {
                        frame[l4..l4 + 2].copy_from_slice(&p.to_be_bytes());
                    }
                    if let Some((_, p)) = new_dst {
                        frame[l4 + 2..l4 + 4].copy_from_slice(&p.to_be_bytes());
                    }
                    let ip_hdr = Ipv4HeaderSlice::from_slice(&frame[l3..l3 + ihl])
                        .ok()
                        .map(|h| h.to_header());
                    let udp_hdr = UdpHeaderSlice::from_slice(&frame[l4..ip_end])
                        .ok()
                        .map(|u| u.to_header());
                    if let (Some(iph), Some(udph)) = (ip_hdr, udp_hdr) {
                        let payload = &frame[l4 + 8..ip_end];
                        if let Ok(csum) = udph.calc_checksum_ipv4(&iph, payload) {
                            frame[l4 + 6..l4 + 8].copy_from_slice(&csum.to_be_bytes());
                        }
                    }
                }
                _ => {}
            }
            true
        }
        6 => {
            if frame.len() < l3 + 40 {
                return false;
            }
            if let Some((IpAddr::V6(ip), _)) = new_src {
                frame[l3 + 8..l3 + 24].copy_from_slice(&ip.octets());
            }
            if let Some((IpAddr::V6(ip), _)) = new_dst {
                frame[l3 + 24..l3 + 40].copy_from_slice(&ip.octets());
            }
            let payload_len = u16::from_be_bytes([frame[l3 + 4], frame[l3 + 5]]) as usize;
            let ip_end = (l3 + 40 + payload_len).min(frame.len());
            match meta.tuple.proto {
                6 if ip_end >= l4 + 20 => {
                    if let Some((_, p)) = new_src {
                        frame[l4..l4 + 2].copy_from_slice(&p.to_be_bytes());
                    }
                    if let Some((_, p)) = new_dst {
                        frame[l4 + 2..l4 + 4].copy_from_slice(&p.to_be_bytes());
                    }
                    let ip_hdr = Ipv6HeaderSlice::from_slice(&frame[l3..l3 + 40])
                        .ok()
                        .map(|h| h.to_header());
                    let tcp_hdr = TcpHeaderSlice::from_slice(&frame[l4..ip_end])
                        .ok()
                        .map(|t| (t.to_header(), t.slice().len()));
                    if let (Some(iph), Some((tcph, tcp_hdr_len))) = (ip_hdr, tcp_hdr) {
                        let payload = &frame[l4 + tcp_hdr_len..ip_end];
                        if let Ok(csum) = tcph.calc_checksum_ipv6(&iph, payload) {
                            frame[l4 + 16..l4 + 18].copy_from_slice(&csum.to_be_bytes());
                        }
                    }
                }
                17 if ip_end >= l4 + 8 => {
                    if let Some((_, p)) = new_src {
                        frame[l4..l4 + 2].copy_from_slice(&p.to_be_bytes());
                    }
                    if let Some((_, p)) = new_dst {
                        frame[l4 + 2..l4 + 4].copy_from_slice(&p.to_be_bytes());
                    }
                    let ip_hdr = Ipv6HeaderSlice::from_slice(&frame[l3..l3 + 40])
                        .ok()
                        .map(|h| h.to_header());
                    let udp_hdr = UdpHeaderSlice::from_slice(&frame[l4..ip_end])
                        .ok()
                        .map(|u| u.to_header());
                    if let (Some(iph), Some(udph)) = (ip_hdr, udp_hdr) {
                        let payload = &frame[l4 + 8..ip_end];
                        if let Ok(csum) = udph.calc_checksum_ipv6(&iph, payload) {
                            frame[l4 + 6..l4 + 8].copy_from_slice(&csum.to_be_bytes());
                        }
                    }
                }
                _ => {}
            }
            true
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use etherparse::PacketBuilder;

    fn build_udp_v4_frame(
        src_ip: [u8; 4],
        src_port: u16,
        dst_ip: [u8; 4],
        dst_port: u16,
        payload: &[u8],
    ) -> Vec<u8> {
        let builder = PacketBuilder::ethernet2([1, 2, 3, 4, 5, 6], [6, 5, 4, 3, 2, 1])
            .ipv4(src_ip, dst_ip, 64)
            .udp(src_port, dst_port);
        let mut buf = Vec::with_capacity(builder.size(payload.len()));
        builder.write(&mut buf, payload).unwrap();
        buf
    }

    #[test]
    fn conntrack_state_and_eviction() {
        let mut ct = ConntrackTable::new(16);
        for i in 0..20u16 {
            let frame = build_udp_v4_frame([10, 0, 0, 1], 10000 + i, [8, 8, 8, 8], 53, b"q");
            let meta = parse_ethernet_packet(&frame).unwrap();
            let (_, is_reply, st) = ct.track(&meta, 100 + i as u64);
            assert!(!is_reply);
            assert_eq!(st, CtState::New);
        }
        assert_eq!(ct.len(), 16);
        assert_eq!(ct.evictions, 4);

        // Reply packet promotes state to Established
        let reply = build_udp_v4_frame([8, 8, 8, 8], 53, [10, 0, 0, 1], 10019, b"a");
        let meta = parse_ethernet_packet(&reply).unwrap();
        let (_, is_reply, st) = ct.track(&meta, 500);
        assert!(is_reply);
        assert_eq!(st, CtState::Established);

        // Timeout reclaims entry
        ct.gc(500 + CT_TIMEOUT_UDP_MS + 1);
        assert!(ct.is_empty());
    }

    #[test]
    fn masquerade_and_dnat_checksum_valid() {
        let mut fw = FirewallEngine::new();
        // Add MASQUERADE on eth0
        fw.add_nat_rule(NatRule {
            id: 0,
            chain: Chain::PostRouting,
            in_iface: None,
            out_iface: Some("eth0".into()),
            proto: 0,
            match_src_cidr: IpPrefix::new(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 0)), 24),
            match_dst_cidr: None,
            match_dst_port: None,
            kind: NatKind::Masquerade,
            translate_ip: None,
            translate_port_range: None,
            hit_packets: 0,
        });

        let mut out_frame =
            build_udp_v4_frame([192, 168, 1, 10], 5555, [1, 1, 1, 1], 53, b"dns-req");
        let (ct_id, is_reply, _) = fw
            .process_prerouting(&mut out_frame, "eth1", 1000)
            .unwrap();
        assert!(!is_reply);

        let wan_ip = Ipv4Addr::new(10, 0, 2, 15);
        fw.process_postrouting(
            &mut out_frame,
            "eth0",
            Some(wan_ip),
            None,
            Some((ct_id, is_reply)),
            1000,
        );

        let rewritten = parse_ethernet_packet(&out_frame).unwrap();
        assert_eq!(rewritten.tuple.src_ip, IpAddr::V4(wan_ip));
        assert!(rewritten.tuple.src_port >= NAT_PORT_MIN);
        let mapped_port = rewritten.tuple.src_port;

        // Verify IPv4 & UDP checksums with smoltcp
        let eth = smoltcp::wire::EthernetFrame::new_checked(&out_frame).unwrap();
        let ip = smoltcp::wire::Ipv4Packet::new_checked(eth.payload()).unwrap();
        assert!(ip.verify_checksum());
        let udp = smoltcp::wire::UdpPacket::new_checked(ip.payload()).unwrap();
        assert!(udp.verify_checksum(&ip.src_addr().into(), &ip.dst_addr().into()));

        // Return packet from 1.1.1.1:53 -> 10.0.2.15:mapped_port gets reverse-SNATed back to 192.168.1.10:5555
        let mut ret_frame =
            build_udp_v4_frame([1, 1, 1, 1], 53, [10, 0, 2, 15], mapped_port, b"dns-rep");
        let (_, ret_is_reply, ret_state) = fw
            .process_prerouting(&mut ret_frame, "eth0", 1010)
            .unwrap();
        assert!(ret_is_reply);
        assert_eq!(ret_state, CtState::Established);

        let restored = parse_ethernet_packet(&ret_frame).unwrap();
        assert_eq!(
            restored.tuple.dst_ip,
            IpAddr::V4(Ipv4Addr::new(192, 168, 1, 10))
        );
        assert_eq!(restored.tuple.dst_port, 5555);
    }

    #[test]
    fn toml_config_loads_policies_rules_and_nat() {
        let mut fw = FirewallEngine::new();
        let cfg = r#"
[policies]
input = "DROP"
forward = "DROP"
output = "ACCEPT"

[[rules]]
chain = "INPUT"
priority = 10
ct_states = ["ESTABLISHED", "RELATED"]
action = "ACCEPT"

[[rules]]
chain = "INPUT"
priority = 20
proto = "tcp"
dst_port = 22
action = "ACCEPT"

[[nat]]
chain = "POSTROUTING"
out_iface = "eth0"
src = "192.168.10.0/24"
kind = "MASQUERADE"
"#;
        fw.apply_toml(cfg).expect("apply toml");
        assert_eq!(fw.policies.input, FwAction::Drop);
        assert_eq!(fw.policies.forward, FwAction::Drop);
        assert_eq!(fw.policies.output, FwAction::Accept);
        assert_eq!(fw.fw_rules.len(), 2);
        assert_eq!(fw.nat_rules.len(), 1);
    }
}
