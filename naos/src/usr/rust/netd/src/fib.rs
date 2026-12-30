//! Global IPv4/IPv6 Forwarding Information Base (FIB) backed by `prefix-trie`.

use ipnet::{Ipv4Net, Ipv6Net};
use prefix_trie::PrefixMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

/// Logical interface identifier (`0` = `lo`, `1` = `eth0`, `2` = `eth1`, ...).
pub type IfaceId = u32;

/// Origin of a route entry in the global FIB.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u32)]
pub enum RouteSource {
    Connected = 0,
    Static = 1,
    Dhcp = 2,
    Slaac = 3,
}

impl RouteSource {
    pub fn as_u32(self) -> u32 {
        self as u32
    }

    pub fn from_u32(v: u32) -> Option<Self> {
        match v {
            0 => Some(Self::Connected),
            1 => Some(Self::Static),
            2 => Some(Self::Dhcp),
            3 => Some(Self::Slaac),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Connected => "connected",
            Self::Static => "static",
            Self::Dhcp => "dhcp",
            Self::Slaac => "slaac",
        }
    }
}

/// IP prefix (IPv4 or IPv6 CIDR).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IpPrefix {
    V4(Ipv4Net),
    V6(Ipv6Net),
}

impl IpPrefix {
    pub fn new(addr: IpAddr, prefix_len: u8) -> Option<Self> {
        match addr {
            IpAddr::V4(v4) => Ipv4Net::new(v4, prefix_len)
                .ok()
                .map(|n| Self::V4(n.trunc())),
            IpAddr::V6(v6) => Ipv6Net::new(v6, prefix_len)
                .ok()
                .map(|n| Self::V6(n.trunc())),
        }
    }

    pub fn addr(&self) -> IpAddr {
        match self {
            Self::V4(n) => IpAddr::V4(n.network()),
            Self::V6(n) => IpAddr::V6(n.network()),
        }
    }

    pub fn prefix_len(&self) -> u8 {
        match self {
            Self::V4(n) => n.prefix_len(),
            Self::V6(n) => n.prefix_len(),
        }
    }
}

/// A single entry in the global FIB.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RouteEntry {
    pub prefix: IpPrefix,
    pub next_hop: Option<IpAddr>,
    pub oif: IfaceId,
    pub metric: u32,
    pub source: RouteSource,
}

/// Global dual-stack FIB supporting longest-prefix match and metric tie-breaking.
#[derive(Default)]
pub struct GlobalFib {
    v4: PrefixMap<Ipv4Net, Vec<RouteEntry>>,
    v6: PrefixMap<Ipv6Net, Vec<RouteEntry>>,
}

impl GlobalFib {
    pub fn new() -> Self {
        Self::default()
    }

    /// Insert or update a route entry. Duplicate `(prefix, oif, metric, source)` entries are replaced.
    pub fn add_route(&mut self, entry: RouteEntry) {
        match entry.prefix {
            IpPrefix::V4(net) => {
                let bucket = self.v4.entry(net).or_default();
                bucket.retain(|r| {
                    !(r.oif == entry.oif && r.metric == entry.metric && r.source == entry.source)
                });
                bucket.push(entry);
                bucket.sort_by_key(|r| (r.metric, r.source, r.oif));
            }
            IpPrefix::V6(net) => {
                let bucket = self.v6.entry(net).or_default();
                bucket.retain(|r| {
                    !(r.oif == entry.oif && r.metric == entry.metric && r.source == entry.source)
                });
                bucket.push(entry);
                bucket.sort_by_key(|r| (r.metric, r.source, r.oif));
            }
        }
    }

    /// Delete matching route(s) for `(prefix, optional oif, optional metric)`.
    /// Returns `true` if at least one route was removed.
    pub fn del_route(&mut self, prefix: IpPrefix, oif: Option<IfaceId>, metric: Option<u32>) -> bool {
        match prefix {
            IpPrefix::V4(net) => {
                let Some(bucket) = self.v4.get_mut(&net) else {
                    return false;
                };
                let before = bucket.len();
                bucket.retain(|r| {
                    let oif_match = oif.map_or(true, |id| r.oif == id);
                    let metric_match = metric.map_or(true, |m| r.metric == m);
                    !(oif_match && metric_match)
                });
                let removed = bucket.len() < before;
                if bucket.is_empty() {
                    self.v4.remove(&net);
                }
                removed
            }
            IpPrefix::V6(net) => {
                let Some(bucket) = self.v6.get_mut(&net) else {
                    return false;
                };
                let before = bucket.len();
                bucket.retain(|r| {
                    let oif_match = oif.map_or(true, |id| r.oif == id);
                    let metric_match = metric.map_or(true, |m| r.metric == m);
                    !(oif_match && metric_match)
                });
                let removed = bucket.len() < before;
                if bucket.is_empty() {
                    self.v6.remove(&net);
                }
                removed
            }
        }
    }

    /// Remove all routes belonging to a specific interface and source (e.g. DHCP renewal or link down).
    pub fn remove_routes_by_iface_and_source(&mut self, oif: IfaceId, source: Option<RouteSource>) {
        let mut empty_v4 = Vec::new();
        for (net, bucket) in self.v4.iter_mut() {
            bucket.retain(|r| {
                !(r.oif == oif && source.map_or(true, |s| r.source == s))
            });
            if bucket.is_empty() {
                empty_v4.push(*net);
            }
        }
        for net in empty_v4 {
            self.v4.remove(&net);
        }

        let mut empty_v6 = Vec::new();
        for (net, bucket) in self.v6.iter_mut() {
            bucket.retain(|r| {
                !(r.oif == oif && source.map_or(true, |s| r.source == s))
            });
            if bucket.is_empty() {
                empty_v6.push(*net);
            }
        }
        for net in empty_v6 {
            self.v6.remove(&net);
        }
    }

    /// Longest-prefix match lookup for an IPv4 destination (returns lowest-metric entry).
    pub fn lookup_v4(&self, dst: Ipv4Addr) -> Option<&RouteEntry> {
        let host = Ipv4Net::new(dst, 32).ok()?;
        let (_, bucket) = self.v4.get_lpm(&host)?;
        bucket.first()
    }

    /// Longest-prefix match lookup for an IPv6 destination (returns lowest-metric entry).
    pub fn lookup_v6(&self, dst: Ipv6Addr) -> Option<&RouteEntry> {
        let host = Ipv6Net::new(dst, 128).ok()?;
        let (_, bucket) = self.v6.get_lpm(&host)?;
        bucket.first()
    }

    /// Longest-prefix match lookup for any IP address.
    pub fn lookup(&self, dst: IpAddr) -> Option<&RouteEntry> {
        match dst {
            IpAddr::V4(v4) => self.lookup_v4(v4),
            IpAddr::V6(v6) => self.lookup_v6(v6),
        }
    }

    /// Return all routes in deterministic order (IPv4 first, then IPv6).
    pub fn list_routes(&self) -> Vec<RouteEntry> {
        let mut out = Vec::new();
        for (_, bucket) in self.v4.iter() {
            out.extend(bucket.iter().cloned());
        }
        for (_, bucket) in self.v6.iter() {
            out.extend(bucket.iter().cloned());
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lpm_and_metric_selection_v4_v6() {
        let mut fib = GlobalFib::new();
        // Two default routes with different metrics
        fib.add_route(RouteEntry {
            prefix: IpPrefix::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0).unwrap(),
            next_hop: Some(IpAddr::V4(Ipv4Addr::new(10, 0, 2, 2))),
            oif: 1,
            metric: 200,
            source: RouteSource::Dhcp,
        });
        fib.add_route(RouteEntry {
            prefix: IpPrefix::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0).unwrap(),
            next_hop: Some(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 1))),
            oif: 2,
            metric: 100,
            source: RouteSource::Static,
        });
        // More specific /24 route on oif 1
        fib.add_route(RouteEntry {
            prefix: IpPrefix::new(IpAddr::V4(Ipv4Addr::new(10, 20, 30, 0)), 24).unwrap(),
            next_hop: None,
            oif: 1,
            metric: 50,
            source: RouteSource::Connected,
        });

        let r_default = fib.lookup_v4(Ipv4Addr::new(8, 8, 8, 8)).unwrap();
        assert_eq!(r_default.oif, 2);
        assert_eq!(r_default.metric, 100);

        let r_spec = fib.lookup_v4(Ipv4Addr::new(10, 20, 30, 99)).unwrap();
        assert_eq!(r_spec.oif, 1);
        assert_eq!(r_spec.next_hop, None);

        // Remove oif 2 routes -> default falls back to oif 1 metric 200
        fib.remove_routes_by_iface_and_source(2, None);
        let r_fallback = fib.lookup_v4(Ipv4Addr::new(8, 8, 8, 8)).unwrap();
        assert_eq!(r_fallback.oif, 1);
        assert_eq!(r_fallback.metric, 200);

        // IPv6 LPM
        fib.add_route(RouteEntry {
            prefix: IpPrefix::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0).unwrap(),
            next_hop: Some(IpAddr::V6("fe80::1".parse().unwrap())),
            oif: 1,
            metric: 100,
            source: RouteSource::Slaac,
        });
        fib.add_route(RouteEntry {
            prefix: IpPrefix::new(IpAddr::V6("2001:db8:1::".parse().unwrap()), 64).unwrap(),
            next_hop: None,
            oif: 2,
            metric: 10,
            source: RouteSource::Connected,
        });

        let r6_spec = fib.lookup_v6("2001:db8:1::42".parse().unwrap()).unwrap();
        assert_eq!(r6_spec.oif, 2);
        let r6_def = fib.lookup_v6("2606:4700:4700::1111".parse().unwrap()).unwrap();
        assert_eq!(r6_def.oif, 1);
    }
}
