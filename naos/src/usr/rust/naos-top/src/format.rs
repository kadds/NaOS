//! Human-readable formatting helpers for bytes, rates, durations, and affinity masks.

pub fn fmt_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GIB {
        format!("{:.1}G", b / GIB)
    } else if b >= MIB {
        format!("{:.1}M", b / MIB)
    } else if b >= KIB {
        format!("{:.1}K", b / KIB)
    } else {
        format!("{bytes}B")
    }
}

pub fn fmt_rate_bps(bps: f64) -> String {
    if bps <= 0.5 {
        return "0".into();
    }
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    if bps >= MIB {
        format!("{:.1}M/s", bps / MIB)
    } else if bps >= KIB {
        format!("{:.1}K/s", bps / KIB)
    } else {
        format!("{:.0}B/s", bps)
    }
}

pub fn fmt_time_us(us: u64) -> String {
    let total_cs = us / 10_000;
    let cs = total_cs % 100;
    let total_secs = total_cs / 100;
    let secs = total_secs % 60;
    let mins = total_secs / 60;
    format!("{mins:02}:{secs:02}.{cs:02}")
}

pub fn fmt_uptime_ns(ns: u64) -> String {
    let secs = ns / 1_000_000_000;
    let days = secs / 86_400;
    let hours = (secs % 86_400) / 3600;
    let mins = (secs % 3600) / 60;
    let rem_s = secs % 60;
    if days > 0 {
        format!("{days}d {hours:02}:{mins:02}:{rem_s:02}")
    } else {
        format!("{hours:02}:{mins:02}:{rem_s:02}")
    }
}

pub fn fmt_affinity(mask: u64) -> String {
    if mask == 0 || mask == u64::MAX {
        "all".into()
    } else {
        format!("{mask:#x}")
    }
}

pub fn fmt_mac(mac: &[u8; 6]) -> String {
    format!(
        "{:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
        mac[0], mac[1], mac[2], mac[3], mac[4], mac[5]
    )
}
