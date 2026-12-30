//! Formatting helpers for `/bin/logctl` (tail line ring, units table, stats display).

use std::collections::VecDeque;
use std::io::Write;

use crate::cli::{ColorMode, LogLevel};

#[allow(dead_code)]
pub const QUERY_FLAG_NONBLOCK: u64 = 1 << 0;
#[allow(dead_code)]
pub const QUERY_FLAG_COLOR: u64 = 1 << 1;

pub fn resolve_color(mode: ColorMode, is_tty: bool) -> bool {
    match mode {
        ColorMode::Auto => is_tty,
        ColorMode::Always => true,
        ColorMode::Never => false,
    }
}

#[allow(dead_code)]
pub fn query_flags(nonblock: bool, color: bool) -> u64 {
    let mut f = 0u64;
    if nonblock {
        f |= QUERY_FLAG_NONBLOCK;
    }
    if color {
        f |= QUERY_FLAG_COLOR;
    }
    f
}

pub fn format_dropped_warning(dropped: u64) -> String {
    format!("logctl: warning: {dropped} log record(s) dropped\n")
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UnitRow {
    pub unit: String,
    pub record_count: u64,
    pub dropped_count: u64,
    pub last_sequence: u64,
    pub min_level: u8,
}

pub fn format_units_table(units: &[UnitRow]) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "{:<24} {:>10} {:>10} {:<8} {:>10}\n",
        "UNIT", "RECORDS", "DROPPED", "LEVEL", "LAST_SEQ"
    ));
    for u in units {
        out.push_str(&format!(
            "{:<24} {:>10} {:>10} {:<8} {:>10}\n",
            u.unit,
            u.record_count,
            u.dropped_count,
            LogLevel::name(u.min_level),
            u.last_sequence
        ));
    }
    out
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct StatsSummary {
    pub oldest_sequence: u64,
    pub committed_sequence: u64,
    pub retained_records: u64,
    pub total_dropped: u64,
    pub kernel_bytes_written: u64,
    pub system_bytes_written: u64,
    pub disk_write_errors: u64,
    pub disk_healthy: u8,
}

pub fn format_stats(stats: &StatsSummary) -> String {
    format!(
        "\
oldest_sequence:      {}
committed_sequence:   {}
retained_records:     {}
total_dropped:        {}
kernel_bytes_written: {}
system_bytes_written: {}
disk_write_errors:    {}
disk_healthy:         {}
",
        stats.oldest_sequence,
        stats.committed_sequence,
        stats.retained_records,
        stats.total_dropped,
        stats.kernel_bytes_written,
        stats.system_bytes_written,
        stats.disk_write_errors,
        stats.disk_healthy,
    )
}

pub struct TailLineBuffer {
    limit: usize,
    lines: VecDeque<Vec<u8>>,
    partial: Vec<u8>,
}

impl TailLineBuffer {
    pub fn new(limit: usize) -> Self {
        Self {
            limit,
            lines: VecDeque::with_capacity(limit.min(1024)),
            partial: Vec::new(),
        }
    }

    pub fn push_chunk(&mut self, chunk: &[u8]) {
        if self.limit == 0 {
            return;
        }
        for &b in chunk {
            self.partial.push(b);
            if b == b'\n' {
                let line = core::mem::take(&mut self.partial);
                if self.lines.len() == self.limit {
                    self.lines.pop_front();
                }
                self.lines.push_back(line);
            }
        }
    }

    pub fn drain_into<W: Write>(&mut self, out: &mut W) -> std::io::Result<()> {
        if !self.partial.is_empty() && self.limit > 0 {
            let line = core::mem::take(&mut self.partial);
            if self.lines.len() == self.limit {
                self.lines.pop_front();
            }
            self.lines.push_back(line);
        }
        while let Some(line) = self.lines.pop_front() {
            out.write_all(&line)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tail_buffer_keeps_last_n_lines() {
        let mut tb = TailLineBuffer::new(2);
        tb.push_chunk(b"line1\nline2\nline3\n");
        let mut out = Vec::new();
        tb.drain_into(&mut out).unwrap();
        assert_eq!(out, b"line2\nline3\n");
    }

    #[test]
    fn format_units_and_stats() {
        let table = format_units_table(&[UnitRow {
            unit: String::from("sshd"),
            record_count: 12,
            dropped_count: 0,
            last_sequence: 45,
            min_level: 2,
        }]);
        assert!(table.contains("UNIT"));
        assert!(table.contains("sshd"));
        assert!(table.contains("info"));

        let s = format_stats(&StatsSummary {
            oldest_sequence: 1,
            committed_sequence: 50,
            retained_records: 50,
            total_dropped: 0,
            kernel_bytes_written: 1024,
            system_bytes_written: 2048,
            disk_write_errors: 0,
            disk_healthy: 1,
        });
        assert!(s.contains("disk_healthy:         1"));
        assert!(s.contains("kernel_bytes_written: 1024"));
    }
}
