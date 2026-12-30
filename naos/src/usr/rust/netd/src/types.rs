//! Shared constants and type conversions for netd.

use smoltcp::wire::{IpAddress, Ipv4Address, Ipv6Address};

pub const FAMILY_UNSPEC: u32 = 0;
pub const FAMILY_IPV4: u32 = 4;
pub const FAMILY_IPV6: u32 = 6;

pub const IFF_UP: u32 = 1 << 0;
pub const IFF_RUNNING: u32 = 1 << 1;
pub const IFF_LOOPBACK: u32 = 1 << 2;
pub const IFF_DHCP_ENABLED: u32 = 1 << 3;

pub const FLAG_NONBLOCK: u32 = 1 << 0;
pub const FLAG_PEEK: u32 = 1 << 1;

pub const READY_READABLE: u32 = 1 << 0;
pub const READY_WRITABLE: u32 = 1 << 1;
pub const READY_HANGUP: u32 = 1 << 2;
pub const READY_ERROR: u32 = 1 << 3;

pub const PROTO_TCP: u32 = 1;
pub const PROTO_UDP: u32 = 2;

pub const SOCK_STATE_CLOSED: u32 = 0;
pub const SOCK_STATE_LISTEN: u32 = 1;
pub const SOCK_STATE_SYN_SENT: u32 = 2;
pub const SOCK_STATE_ESTABLISHED: u32 = 3;
pub const SOCK_STATE_CLOSE_WAIT: u32 = 4;
pub const SOCK_STATE_FIN_WAIT: u32 = 5;
pub const SOCK_STATE_TIME_WAIT: u32 = 6;

pub const SHUTDOWN_RD: u32 = 0;
pub const SHUTDOWN_WR: u32 = 1;
pub const SHUTDOWN_RDWR: u32 = 2;

pub const LISTENER_OPT_REUSE_ADDR: u32 = 1;
pub const LISTENER_OPT_IPV6_V6ONLY: u32 = 2;

pub const STREAM_OPT_TCP_NODELAY: u32 = 1;
pub const STREAM_OPT_KEEPALIVE_MS: u32 = 2;
pub const STREAM_OPT_RCVTIMEO_MS: u32 = 3;
pub const STREAM_OPT_SNDTIMEO_MS: u32 = 4;

pub const UDP_OPT_REUSE_ADDR: u32 = 1;
pub const UDP_OPT_RCVTIMEO_MS: u32 = 2;
pub const UDP_OPT_SNDTIMEO_MS: u32 = 3;
pub const UDP_OPT_IPV6_V6ONLY: u32 = 4;

pub const ENOENT: i64 = -2;
pub const EIO: i64 = -5;
pub const EAGAIN: i64 = -11;
pub const ENOMEM: i64 = -12;
pub const EACCES: i64 = -13;
pub const EINVAL: i64 = -22;
pub const EMFILE: i64 = -24;
pub const EPIPE: i64 = -32;
pub const EMSGSIZE: i64 = -90;
pub const ENOPROTOOPT: i64 = -92;
pub const EAFNOSUPPORT: i64 = -97;
pub const EADDRINUSE: i64 = -98;
pub const EADDRNOTAVAIL: i64 = -99;
pub const ENETUNREACH: i64 = -101;
pub const ECONNABORTED: i64 = -103;
pub const ECONNRESET: i64 = -104;
pub const EISCONN: i64 = -106;
pub const ENOTCONN: i64 = -107;
pub const ETIMEDOUT: i64 = -110;
pub const ECONNREFUSED: i64 = -111;
pub const EINPROGRESS: i64 = -115;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IpAddrRepr {
    pub family: u32,
    pub bytes: [u8; 16],
}

impl Default for IpAddrRepr {
    fn default() -> Self {
        Self::unspecified()
    }
}

impl IpAddrRepr {
    pub const fn unspecified() -> Self {
        Self {
            family: FAMILY_UNSPEC,
            bytes: [0; 16],
        }
    }

    pub const fn from_ipv4(addr: Ipv4Address) -> Self {
        let o = addr.octets();
        let mut bytes = [0u8; 16];
        bytes[0] = o[0];
        bytes[1] = o[1];
        bytes[2] = o[2];
        bytes[3] = o[3];
        Self {
            family: FAMILY_IPV4,
            bytes,
        }
    }

    pub const fn from_ipv6(addr: Ipv6Address) -> Self {
        Self {
            family: FAMILY_IPV6,
            bytes: addr.octets(),
        }
    }

    pub const fn from_smol_ip(addr: IpAddress) -> Self {
        match addr {
            IpAddress::Ipv4(v4) => Self::from_ipv4(v4),
            IpAddress::Ipv6(v6) => Self::from_ipv6(v6),
        }
    }

    pub fn as_ipv4(self) -> Option<Ipv4Address> {
        if self.family == FAMILY_IPV4 {
            Some(Ipv4Address::new(
                self.bytes[0],
                self.bytes[1],
                self.bytes[2],
                self.bytes[3],
            ))
        } else {
            None
        }
    }

    pub fn as_ipv6(self) -> Option<Ipv6Address> {
        if self.family == FAMILY_IPV6 {
            Some(Ipv6Address::from(self.bytes))
        } else {
            None
        }
    }

    pub fn as_smol_ip(self) -> Option<IpAddress> {
        match self.family {
            FAMILY_IPV4 => self.as_ipv4().map(IpAddress::Ipv4),
            FAMILY_IPV6 => self.as_ipv6().map(IpAddress::Ipv6),
            _ => None,
        }
    }

    pub fn format_string(self) -> String {
        match self.family {
            FAMILY_IPV4 => format!(
                "{}.{}.{}.{}",
                self.bytes[0], self.bytes[1], self.bytes[2], self.bytes[3]
            ),
            FAMILY_IPV6 => std::net::Ipv6Addr::from(self.bytes).to_string(),
            _ => String::from("0.0.0.0"),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SocketAddrRepr {
    pub ip: IpAddrRepr,
    pub port: u16,
    pub scope_id: u16,
}

impl SocketAddrRepr {
    pub const fn new(ip: IpAddrRepr, port: u16) -> Self {
        Self {
            ip,
            port,
            scope_id: 0,
        }
    }

    pub const fn from_ipv4(ip: Ipv4Address, port: u16) -> Self {
        Self {
            ip: IpAddrRepr::from_ipv4(ip),
            port,
            scope_id: 0,
        }
    }

    pub const fn from_ipv6(ip: Ipv6Address, port: u16) -> Self {
        Self {
            ip: IpAddrRepr::from_ipv6(ip),
            port,
            scope_id: 0,
        }
    }

    pub const fn from_smol(ip: IpAddress, port: u16) -> Self {
        Self {
            ip: IpAddrRepr::from_smol_ip(ip),
            port,
            scope_id: 0,
        }
    }

    pub fn format_string(self) -> String {
        if self.ip.family == FAMILY_IPV6 {
            format!("[{}]:{}", self.ip.format_string(), self.port)
        } else {
            format!("{}:{}", self.ip.format_string(), self.port)
        }
    }
}

pub fn parse_ipv4_str(s: &str) -> Option<Ipv4Address> {
    let mut parts = s.trim().split('.');
    let a: u8 = parts.next()?.parse().ok()?;
    let b: u8 = parts.next()?.parse().ok()?;
    let c: u8 = parts.next()?.parse().ok()?;
    let d: u8 = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some(Ipv4Address::new(a, b, c, d))
}

pub fn parse_ipv6_str(s: &str) -> Option<Ipv6Address> {
    let parsed: std::net::Ipv6Addr = s.trim().parse().ok()?;
    Some(Ipv6Address::from(parsed.octets()))
}

pub fn parse_ip_str(s: &str) -> Option<IpAddrRepr> {
    if let Some(v4) = parse_ipv4_str(s) {
        return Some(IpAddrRepr::from_ipv4(v4));
    }
    if let Some(v6) = parse_ipv6_str(s) {
        return Some(IpAddrRepr::from_ipv6(v6));
    }
    None
}

/// Derive a standard EUI-64 IPv6 link-local address (`fe80::/64`) from a 48-bit MAC.
pub fn mac_to_ipv6_link_local(mac: [u8; 6]) -> Ipv6Address {
    Ipv6Address::new(
        0xfe80,
        0,
        0,
        0,
        u16::from_be_bytes([mac[0] ^ 0x02, mac[1]]),
        u16::from_be_bytes([mac[2], 0xff]),
        u16::from_be_bytes([0xfe, mac[3]]),
        u16::from_be_bytes([mac[4], mac[5]]),
    )
}

pub fn copy_name_fixed<const N: usize>(name: &str) -> ([u8; N], u32) {
    let mut buf = [0u8; N];
    let bytes = name.as_bytes();
    let len = bytes.len().min(N);
    buf[..len].copy_from_slice(&bytes[..len]);
    (buf, len as u32)
}

macro_rules! impl_net_ip_conv {
    ($mod_name:ident) => {
        impl From<IpAddrRepr> for naos_idl::$mod_name::NetIpAddr {
            fn from(v: IpAddrRepr) -> Self {
                Self {
                    family: v.family,
                    bytes: v.bytes,
                }
            }
        }
        impl From<naos_idl::$mod_name::NetIpAddr> for IpAddrRepr {
            fn from(v: naos_idl::$mod_name::NetIpAddr) -> Self {
                Self {
                    family: v.family,
                    bytes: v.bytes,
                }
            }
        }
        impl From<SocketAddrRepr> for naos_idl::$mod_name::NetSocketAddr {
            fn from(v: SocketAddrRepr) -> Self {
                Self {
                    ip: v.ip.into(),
                    port: v.port,
                    scope_id: v.scope_id,
                }
            }
        }
        impl From<naos_idl::$mod_name::NetSocketAddr> for SocketAddrRepr {
            fn from(v: naos_idl::$mod_name::NetSocketAddr) -> Self {
                Self {
                    ip: v.ip.into(),
                    port: v.port,
                    scope_id: v.scope_id,
                }
            }
        }
    };
}

impl_net_ip_conv!(net_stack);
impl_net_ip_conv!(net_admin);
impl_net_ip_conv!(net_firewall);
impl_net_ip_conv!(tcp_listener);
impl_net_ip_conv!(tcp_stream);
impl_net_ip_conv!(udp_socket);
