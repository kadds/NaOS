use std::collections::VecDeque;
use std::io::{self, Write};

use crate::cli::ColorMode;
use crate::source::RingInfo;

pub const KERNEL_LOG_READ_NONBLOCK: u64 = 1 << 0;
pub const KERNEL_LOG_READ_COLOR: u64 = 1 << 1;

pub fn resolve_color(mode: ColorMode, is_tty: bool) -> bool {
    match mode {
        ColorMode::Auto => is_tty,
        ColorMode::Always => true,
        ColorMode::Never => false,
    }
}

#[allow(dead_code)]
pub fn read_flags(nonblock: bool, color: bool) -> u64 {
    let mut flags = 0u64;
    if nonblock {
        flags |= KERNEL_LOG_READ_NONBLOCK;
    }
    if color {
        flags |= KERNEL_LOG_READ_COLOR;
    }
    flags
}

pub fn format_dropped_warning(dropped: u64) -> String {
    format!("[dmesg] warning: {dropped} kernel log record(s) dropped\n")
}

#[allow(dead_code)]
pub fn format_ring_info(info: &RingInfo) -> String {
    format!(
        "oldest_sequence: {}\n\
committed_sequence: {}\n\
capacity_slots: {}\n\
retained_slots: {}\n\
total_dropped: {}\n",
        info.oldest_sequence,
        info.committed_sequence,
        info.capacity_slots,
        info.retained_slots,
        info.total_dropped
    )
}

/// Keeps only the last `limit` lines across arbitrary chunk boundaries.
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

    pub fn push_chunk(&mut self, bytes: &[u8]) {
        if self.limit == 0 || bytes.is_empty() {
            return;
        }
        for &b in bytes {
            self.partial.push(b);
            if b == b'\n' {
                let line = std::mem::take(&mut self.partial);
                self.push_complete_line(line);
            }
        }
    }

    fn push_complete_line(&mut self, line: Vec<u8>) {
        if self.limit == 0 {
            return;
        }
        if self.lines.len() == self.limit {
            self.lines.pop_front();
        }
        self.lines.push_back(line);
    }

    pub fn drain_into<W: Write>(&mut self, out: &mut W) -> io::Result<()> {
        if self.limit == 0 {
            self.lines.clear();
            self.partial.clear();
            return Ok(());
        }
        if !self.partial.is_empty() {
            let trailing = std::mem::take(&mut self.partial);
            self.push_complete_line(trailing);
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
    fn color_resolution_and_flags() {
        assert!(resolve_color(ColorMode::Auto, true));
        assert!(!resolve_color(ColorMode::Auto, false));
        assert!(resolve_color(ColorMode::Always, false));
        assert!(!resolve_color(ColorMode::Never, true));

        assert_eq!(read_flags(false, false), 0);
        assert_eq!(read_flags(true, false), KERNEL_LOG_READ_NONBLOCK);
        assert_eq!(read_flags(false, true), KERNEL_LOG_READ_COLOR);
        assert_eq!(
            read_flags(true, true),
            KERNEL_LOG_READ_NONBLOCK | KERNEL_LOG_READ_COLOR
        );
    }

    #[test]
    fn tail_buffer_handles_chunk_splits_and_limits() {
        let mut buf = TailLineBuffer::new(2);
        buf.push_chunk(b"line1\nli");
        buf.push_chunk(b"ne2\n\nline4\n");
        let mut out = Vec::new();
        buf.drain_into(&mut out).unwrap();
        assert_eq!(out, b"\nline4\n");
    }

    #[test]
    fn tail_buffer_handles_fewer_than_limit_and_partial_trailing() {
        let mut buf = TailLineBuffer::new(5);
        buf.push_chunk(b"alpha\nbeta");
        let mut out = Vec::new();
        buf.drain_into(&mut out).unwrap();
        assert_eq!(out, b"alpha\nbeta");
    }

    #[test]
    fn tail_buffer_zero_limit_outputs_nothing() {
        let mut buf = TailLineBuffer::new(0);
        buf.push_chunk(b"a\nb\nc\n");
        let mut out = Vec::new();
        buf.drain_into(&mut out).unwrap();
        assert!(out.is_empty());
    }
}
