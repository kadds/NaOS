//! Line splitting, ANSI stripping, heuristic level detection, and log line rendering.

pub const SOURCE_ALL: u8 = 0;
pub const SOURCE_KERNEL: u8 = 1;
pub const SOURCE_USER_STREAM: u8 = 2;
pub const SOURCE_USER_STRUCTURED: u8 = 3;

pub const LEVEL_TRACE: u8 = 0;
pub const LEVEL_DEBUG: u8 = 1;
pub const LEVEL_INFO: u8 = 2;
pub const LEVEL_WARN: u8 = 3;
pub const LEVEL_ERROR: u8 = 4;
pub const LEVEL_PANIC: u8 = 5;

pub const QUERY_FLAG_NONBLOCK: u64 = 1 << 0;
pub const QUERY_FLAG_COLOR: u64 = 1 << 1;

pub const STREAM_KIND_STDOUT: u8 = 1;
pub const STREAM_KIND_STDERR: u8 = 2;

pub const MAX_LINE_BYTES: usize = 1024;
pub const MAX_UNIT_BYTES: usize = 32;

pub fn level_name(level: u8) -> &'static str {
    match level {
        LEVEL_TRACE => "TRACE",
        LEVEL_DEBUG => "DEBUG",
        LEVEL_INFO => "INFO",
        LEVEL_WARN => "WARN",
        LEVEL_ERROR => "ERROR",
        _ => "PANIC",
    }
}

pub fn level_color(level: u8) -> &'static str {
    match level {
        LEVEL_TRACE => "\x1b[90m",
        LEVEL_DEBUG => "\x1b[36m",
        LEVEL_INFO => "\x1b[32m",
        LEVEL_WARN => "\x1b[33m",
        LEVEL_ERROR => "\x1b[31m",
        _ => "\x1b[1;31m",
    }
}

/// Strip ANSI escape sequences (CSI, OSC, and 2-byte ESC sequences) from raw bytes.
pub fn strip_ansi(input: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len());
    let mut i = 0;
    while i < input.len() {
        if input[i] == 0x1b {
            i += 1;
            if i >= input.len() {
                break;
            }
            match input[i] {
                b'[' => {
                    // CSI: ESC [ params intermediates final_byte (0x40..=0x7E)
                    i += 1;
                    while i < input.len() {
                        let b = input[i];
                        i += 1;
                        if (0x40..=0x7e).contains(&b) {
                            break;
                        }
                    }
                }
                b']' => {
                    // OSC: ESC ] ... BEL or ST (ESC \)
                    i += 1;
                    while i < input.len() {
                        if input[i] == 0x07 {
                            i += 1;
                            break;
                        }
                        if input[i] == 0x1b && i + 1 < input.len() && input[i + 1] == b'\\' {
                            i += 2;
                            break;
                        }
                        i += 1;
                    }
                }
                _ => {
                    // 2-byte escape sequence
                    i += 1;
                }
            }
        } else {
            out.push(input[i]);
            i += 1;
        }
    }
    out
}

/// Detect log level from common prefixes (kernel ring, tidy_log, standard log prefixes).
pub fn detect_level(line: &str, default_level: u8) -> u8 {
    let trimmed = line.trim_start();

    // Check kernel format: "[000001417443] INFO ..." or "[123.456] WARN ..."
    let after_ts = if trimmed.starts_with('[') {
        if let Some(close) = trimmed.find(']') {
            let inside = &trimmed[1..close];
            if !inside.is_empty()
                && inside
                    .bytes()
                    .all(|b| b.is_ascii_digit() || b == b'.' || b == b' ')
            {
                trimmed[close + 1..].trim_start()
            } else {
                trimmed
            }
        } else {
            trimmed
        }
    } else {
        trimmed
    };

    // Check tidy_log / bracketed / prefixed tokens
    let probe = after_ts.as_bytes();
    if let Some(lvl) = match_level_token(probe) {
        return lvl;
    }

    // Check after "unit: " or "[unit] " prefix (e.g. "sshd: WARN: ...")
    if let Some(colon) = after_ts.find(": ") {
        if colon <= 40 {
            let rest = after_ts[colon + 2..].trim_start();
            if let Some(lvl) = match_level_token(rest.as_bytes()) {
                return lvl;
            }
        }
    }

    if after_ts.contains("panicked at") || after_ts.contains("PANIC:") {
        return LEVEL_PANIC;
    }

    default_level.min(LEVEL_PANIC)
}

fn match_level_token(bytes: &[u8]) -> Option<u8> {
    let s = core::str::from_utf8(bytes).ok()?;
    let upper: String = s.chars().take(12).map(|c| c.to_ascii_uppercase()).collect();
    let checks: &[(&str, u8)] = &[
        ("[PANIC]", LEVEL_PANIC),
        ("[FATAL]", LEVEL_PANIC),
        ("PANIC:", LEVEL_PANIC),
        ("PANIC ", LEVEL_PANIC),
        ("FATAL:", LEVEL_PANIC),
        ("FATAL ", LEVEL_PANIC),
        ("[ERROR]", LEVEL_ERROR),
        ("[ERR]", LEVEL_ERROR),
        ("[E]", LEVEL_ERROR),
        ("ERROR:", LEVEL_ERROR),
        ("ERROR ", LEVEL_ERROR),
        ("ERR:", LEVEL_ERROR),
        ("[WARNING]", LEVEL_WARN),
        ("[WARN]", LEVEL_WARN),
        ("[W]", LEVEL_WARN),
        ("WARNING:", LEVEL_WARN),
        ("WARNING ", LEVEL_WARN),
        ("WARN:", LEVEL_WARN),
        ("WARN ", LEVEL_WARN),
        ("[INFO]", LEVEL_INFO),
        ("[I]", LEVEL_INFO),
        ("INFO:", LEVEL_INFO),
        ("INFO ", LEVEL_INFO),
        ("[DEBUG]", LEVEL_DEBUG),
        ("[D]", LEVEL_DEBUG),
        ("DEBUG:", LEVEL_DEBUG),
        ("DEBUG ", LEVEL_DEBUG),
        ("[TRACE]", LEVEL_TRACE),
        ("[T]", LEVEL_TRACE),
        ("TRACE:", LEVEL_TRACE),
        ("TRACE ", LEVEL_TRACE),
    ];
    for &(prefix, lvl) in checks {
        if upper.starts_with(prefix) {
            return Some(lvl);
        }
    }
    None
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ParsedLine {
    pub text: String,
    pub level: u8,
    pub truncated: bool,
}

/// Stateful per-stream line splitter that handles arbitrary chunk boundaries,
/// truncates lines over `MAX_LINE_BYTES`, strips ANSI codes, and flushes on EOF.
pub struct LineSplitter {
    pub unit: String,
    pub pid: u32,
    pub stream_kind: u8,
    pub default_level: u8,
    buf: Vec<u8>,
    truncated_current: bool,
}

impl LineSplitter {
    pub fn new(unit: String, pid: u32, stream_kind: u8, default_level: u8) -> Self {
        Self {
            unit,
            pid,
            stream_kind,
            default_level: default_level.min(LEVEL_PANIC),
            buf: Vec::new(),
            truncated_current: false,
        }
    }

    pub fn push_bytes(&mut self, data: &[u8]) -> Vec<ParsedLine> {
        let mut out = Vec::new();
        for &b in data {
            if b == b'\n' {
                if let Some(line) = self.finish_line() {
                    out.push(line);
                }
            } else if b == b'\r' {
                continue;
            } else if self.buf.len() < MAX_LINE_BYTES {
                self.buf.push(b);
            } else {
                self.truncated_current = true;
            }
        }
        out
    }

    pub fn flush_eof(&mut self) -> Option<ParsedLine> {
        if self.buf.is_empty() && !self.truncated_current {
            return None;
        }
        self.finish_line()
    }

    fn finish_line(&mut self) -> Option<ParsedLine> {
        let raw = core::mem::take(&mut self.buf);
        let truncated = core::mem::replace(&mut self.truncated_current, false);
        let cleaned = strip_ansi(&raw);
        let text = String::from_utf8_lossy(&cleaned).into_owned();
        if text.is_empty() && !truncated {
            return None;
        }
        let level = detect_level(&text, self.default_level);
        Some(ParsedLine {
            text,
            level,
            truncated,
        })
    }
}

/// Render a user or kernel record into a single `\n`-terminated text line.
pub fn render_line(
    timestamp_us: u64,
    pid: u32,
    level: u8,
    source: u8,
    unit: &str,
    message: &str,
    color: bool,
) -> String {
    if source == SOURCE_KERNEL {
        let clean = message.trim_end_matches(&['\r', '\n'][..]);
        if !color {
            return format!("{clean}\n");
        }
        // Colorize the kernel line header if it starts with "[timestamp] LEVEL ..."
        if let Some(close) = clean.find(']') {
            let ts = &clean[..=close];
            let rest = &clean[close + 1..];
            let lc = level_color(level);
            return format!("\x1b[90m{ts}\x1b[0m{lc}{rest}\x1b[0m\n");
        }
        let lc = level_color(level);
        return format!("{lc}{clean}\x1b[0m\n");
    }

    let lvl = level_name(level);
    let clean = message.trim_end_matches(&['\r', '\n'][..]);
    if color {
        let lc = level_color(level);
        format!(
            "\x1b[90m[{timestamp_us:012}]\x1b[0m pid={pid} {lc}{lvl}\x1b[0m \x1b[36m{unit}\x1b[0m: {clean}\n"
        )
    } else {
        format!("[{timestamp_us:012}] pid={pid} {lvl} {unit}: {clean}\n")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_ansi_removes_csi_and_osc() {
        let input = b"\x1b[32mINFO\x1b[0m hello \x1b]0;title\x07world\x1b[1;31m!\x1b[0m";
        assert_eq!(strip_ansi(input), b"INFO hello world!");
    }

    #[test]
    fn detect_level_heuristics() {
        assert_eq!(detect_level("[WARN] low memory", LEVEL_INFO), LEVEL_WARN);
        assert_eq!(detect_level("ERROR: disk full", LEVEL_INFO), LEVEL_ERROR);
        assert_eq!(detect_level("sshd: [DEBUG] handshake", LEVEL_INFO), LEVEL_DEBUG);
        assert_eq!(detect_level("[000001417443] INFO kernel ready", LEVEL_WARN), LEVEL_INFO);
        assert_eq!(detect_level("plain stdout line", LEVEL_INFO), LEVEL_INFO);
        assert_eq!(detect_level("plain stderr line", LEVEL_WARN), LEVEL_WARN);
        assert_eq!(detect_level("thread 'main' panicked at foo", LEVEL_INFO), LEVEL_PANIC);
    }

    #[test]
    fn line_splitter_handles_chunks_truncation_and_eof() {
        let mut s = LineSplitter::new(String::from("sshd"), 8, STREAM_KIND_STDOUT, LEVEL_INFO);
        assert!(s.push_bytes(b"hello ").is_empty());
        let lines = s.push_bytes(b"world\r\n\x1b[33mWARN:\x1b[0m watch out\ntail");
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].text, "hello world");
        assert_eq!(lines[0].level, LEVEL_INFO);
        assert!(!lines[0].truncated);
        assert_eq!(lines[1].text, "WARN: watch out");
        assert_eq!(lines[1].level, LEVEL_WARN);

        let eof = s.flush_eof().expect("residual line");
        assert_eq!(eof.text, "tail");
        assert!(s.flush_eof().is_none());

        // Overlong line truncation
        let long = vec![b'x'; MAX_LINE_BYTES + 200];
        let mut payload = long;
        payload.push(b'\n');
        let lines = s.push_bytes(&payload);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].text.len(), MAX_LINE_BYTES);
        assert!(lines[0].truncated);
    }

    #[test]
    fn render_line_plain_and_color() {
        let plain = render_line(1417443, 8, LEVEL_INFO, SOURCE_USER_STREAM, "sshd", "listening", false);
        assert_eq!(plain, "[000001417443] pid=8 INFO sshd: listening\n");

        let colored = render_line(1417443, 8, LEVEL_WARN, SOURCE_USER_STREAM, "sshd", "warn", true);
        assert!(colored.contains("\x1b[33mWARN\x1b[0m"));
        assert!(colored.contains("\x1b[36msshd\x1b[0m"));
    }
}
