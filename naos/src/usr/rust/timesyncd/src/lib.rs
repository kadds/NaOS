//! NaOS SNTP time synchronization library (`timesyncd`) built on `sntpc`.

#![allow(unexpected_cfgs)]

use std::fmt;
use std::io;
use std::net::{SocketAddr, ToSocketAddrs, UdpSocket};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use sntpc::{NtpContext, NtpTimestampGenerator, NtpUdpSocket};

/// Default NTP server and poll interval.
pub const DEFAULT_NTP_SERVER: &str = "pool.ntp.org:123";
pub const DEFAULT_POLL_INTERVAL_SECS: u64 = 3600;
pub const DEFAULT_CONFIG_PATH: &str = "/etc/timesyncd.conf";

/// Errors returned by `timesyncd`.
#[derive(Debug)]
pub enum TimeSyncError {
    Io(io::Error),
    Resolve(String),
    Ntp(String),
    Rtc(String),
}

impl fmt::Display for TimeSyncError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "I/O error: {e}"),
            Self::Resolve(m) => write!(f, "DNS resolution error: {m}"),
            Self::Ntp(m) => write!(f, "SNTP error: {m}"),
            Self::Rtc(m) => write!(f, "RTC update error: {m}"),
        }
    }
}

impl std::error::Error for TimeSyncError {}

impl From<io::Error> for TimeSyncError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

/// UTC calendar breakdown compatible with `naos_idl::rtc_clock::RtcTime`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UtcCalendarTime {
    pub year: u16,
    pub month: u8,
    pub day: u8,
    pub hour: u8,
    pub minute: u8,
    pub second: u8,
    pub weekday: u8,
}

/// Convert Unix epoch seconds to UTC calendar date/time (Howard Hinnant algorithm).
pub fn unix_secs_to_utc(seconds: i64) -> UtcCalendarTime {
    let days = seconds.div_euclid(86_400);
    let day_seconds = seconds.rem_euclid(86_400);
    let weekday = (days + 4).rem_euclid(7) as u8; // 1970-01-01 = Thursday (4)
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = mp + if mp < 10 { 3 } else { -9 };
    let final_year = year + if month <= 2 { 1 } else { 0 };
    UtcCalendarTime {
        year: final_year.clamp(1970, 9999) as u16,
        month: month as u8,
        day: day as u8,
        hour: (day_seconds / 3600) as u8,
        minute: ((day_seconds % 3600) / 60) as u8,
        second: (day_seconds % 60) as u8,
        weekday,
    }
}

/// Configuration for `timesyncd`.
#[derive(Clone, Debug)]
pub struct TimeSyncConfig {
    pub servers: Vec<String>,
    pub poll_interval: Duration,
    pub timeout: Duration,
}

impl Default for TimeSyncConfig {
    fn default() -> Self {
        Self {
            servers: vec![DEFAULT_NTP_SERVER.to_string()],
            poll_interval: Duration::from_secs(DEFAULT_POLL_INTERVAL_SECS),
            timeout: Duration::from_secs(5),
        }
    }
}

impl TimeSyncConfig {
    pub fn parse_conf(content: &str) -> Self {
        let mut cfg = Self::default();
        let mut servers = Vec::new();
        for raw in content.lines() {
            let line = raw.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if let Some((k, v)) = line.split_once('=') {
                let key = k.trim().to_ascii_lowercase();
                let val = v.trim();
                match key.as_str() {
                    "ntp" | "servers" => {
                        for tok in val.split_whitespace() {
                            if tok.contains(':') {
                                servers.push(tok.to_string());
                            } else {
                                servers.push(format!("{tok}:123"));
                            }
                        }
                    }
                    "poll_interval_secs" => {
                        if let Ok(secs) = val.parse::<u64>() {
                            cfg.poll_interval = Duration::from_secs(secs.max(60));
                        }
                    }
                    _ => {}
                }
            }
        }
        if !servers.is_empty() {
            cfg.servers = servers;
        }
        cfg
    }
}

#[derive(Copy, Clone, Default)]
struct StdTimestampGen {
    duration: Duration,
}

impl NtpTimestampGenerator for StdTimestampGen {
    fn init(&mut self) {
        self.duration = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
    }

    fn timestamp_sec(&self) -> u64 {
        self.duration.as_secs()
    }

    fn timestamp_subsec_micros(&self) -> u32 {
        self.duration.subsec_micros()
    }
}

struct UdpSocketWrapper(UdpSocket);

impl NtpUdpSocket for UdpSocketWrapper {
    async fn send_to(&self, buf: &[u8], addr: SocketAddr) -> sntpc::Result<usize> {
        self.0.send_to(buf, addr).map_err(|_| sntpc::Error::Network)
    }

    async fn recv_from(&self, buf: &mut [u8]) -> sntpc::Result<(usize, SocketAddr)> {
        self.0.recv_from(buf).map_err(|_| sntpc::Error::Network)
    }
}

/// Result of a single SNTP query.
#[derive(Clone, Copy, Debug)]
pub struct SntpSample {
    pub unix_secs: u32,
    pub offset_us: i64,
    pub roundtrip_us: u64,
    pub utc: UtcCalendarTime,
}

/// Normalize an NTP server specification into `host:port` or `[ipv6]:port`.
pub fn normalize_ntp_addr(server: &str) -> String {
    let trimmed = server.trim();
    if let Ok(ip) = trimmed.parse::<std::net::IpAddr>() {
        return match ip {
            std::net::IpAddr::V4(v4) => format!("{v4}:123"),
            std::net::IpAddr::V6(v6) => format!("[{v6}]:123"),
        };
    }
    if trimmed.starts_with('[') {
        if trimmed.contains("]:") {
            trimmed.to_string()
        } else {
            format!("{trimmed}:123")
        }
    } else if trimmed.contains(':') {
        trimmed.to_string()
    } else {
        format!("{trimmed}:123")
    }
}

/// Query an SNTP server (e.g. `"pool.ntp.org:123"` or `"127.0.0.1:12345"`) using `sntpc`.
pub fn query_sntp_server(server: &str, timeout: Duration) -> Result<SntpSample, TimeSyncError> {
    let target = normalize_ntp_addr(server);
    let addr = target
        .to_socket_addrs()
        .map_err(|e| TimeSyncError::Resolve(format!("{target}: {e}")))?
        .next()
        .ok_or_else(|| TimeSyncError::Resolve(format!("no address for {target}")))?;

    let bind_addr = if addr.is_ipv6() {
        "[::]:0"
    } else {
        "0.0.0.0:0"
    };
    let sock = UdpSocket::bind(bind_addr)?;
    sock.set_read_timeout(Some(timeout))?;
    sock.set_write_timeout(Some(timeout))?;

    let wrapper = UdpSocketWrapper(sock);
    let context = NtpContext::new(StdTimestampGen::default());
    let res = sntpc::sync::get_time(addr, &wrapper, context)
        .map_err(|e| TimeSyncError::Ntp(format!("SNTP query to {addr} failed: {e:?}")))?;

    let unix_secs = res.sec();
    Ok(SntpSample {
        unix_secs,
        offset_us: res.offset(),
        roundtrip_us: res.roundtrip(),
        utc: unix_secs_to_utc(i64::from(unix_secs)),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    /// NTP epoch offset between 1900-01-01 and 1970-01-01 in seconds.
    const NTP_EPOCH_OFFSET: u32 = 2_208_988_800;

    #[test]
    fn calendar_conversion_matches_known_dates() {
        // 2026-12-30 12:34:56 UTC -> Wednesday (3)
        let utc = unix_secs_to_utc(1_798_634_096);
        assert_eq!(utc.year, 2026);
        assert_eq!(utc.month, 12);
        assert_eq!(utc.day, 30);
        assert_eq!(utc.hour, 12);
        assert_eq!(utc.minute, 34);
        assert_eq!(utc.second, 56);
        assert_eq!(utc.weekday, 3);

        assert_eq!(normalize_ntp_addr("pool.ntp.org"), "pool.ntp.org:123");
        assert_eq!(normalize_ntp_addr("10.0.2.2"), "10.0.2.2:123");
        assert_eq!(normalize_ntp_addr("2001:4860:4806::"), "[2001:4860:4806::]:123");
        assert_eq!(normalize_ntp_addr("[::1]:1234"), "[::1]:1234");
    }

    #[test]
    fn query_mock_ntp_server_returns_exact_utc_time() {
        let srv_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        let srv_addr = srv_sock.local_addr().unwrap();
        // Target Unix time: 2026-12-30 12:34:56 UTC
        let target_unix: u32 = 1_798_634_096;
        let ntp_sec = target_unix.wrapping_add(NTP_EPOCH_OFFSET);

        let srv = thread::spawn(move || {
            let mut req = [0u8; 48];
            let (n, peer) = srv_sock.recv_from(&mut req).unwrap();
            assert_eq!(n, 48);

            let mut resp = [0u8; 48];
            // LI=0, VN=4, Mode=4 (Server) => 0x24
            resp[0] = 0x24;
            resp[1] = 1; // Stratum 1
            resp[2] = req[2];
            resp[3] = 0xec; // Precision
            // Copy Originate Timestamp from client's Transmit Timestamp (bytes 40..48 -> 24..32)
            resp[24..32].copy_from_slice(&req[40..48]);
            // Reference, Receive, Transmit timestamps
            resp[16..20].copy_from_slice(&ntp_sec.to_be_bytes());
            resp[32..36].copy_from_slice(&ntp_sec.to_be_bytes());
            resp[40..44].copy_from_slice(&ntp_sec.to_be_bytes());
            let _ = srv_sock.send_to(&resp, peer);
        });

        let sample = query_sntp_server(&srv_addr.to_string(), Duration::from_secs(2))
            .expect("mock SNTP query should succeed");
        let _ = srv.join();

        assert_eq!(sample.unix_secs, target_unix);
        assert_eq!(sample.utc.year, 2026);
        assert_eq!(sample.utc.month, 12);
        assert_eq!(sample.utc.day, 30);
        assert_eq!(sample.utc.hour, 12);
        assert_eq!(sample.utc.minute, 34);
        assert_eq!(sample.utc.second, 56);
    }
}
