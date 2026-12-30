//! Buffered disk writer with size/startup rotation and exponential-backoff degradation.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub const DEFAULT_LOG_DIR: &str = "/var/log";
pub const DEFAULT_DMESG_MAX_BYTES: u64 = 2 * 1024 * 1024;
pub const DEFAULT_SYSTEM_MAX_BYTES: u64 = 4 * 1024 * 1024;
pub const DEFAULT_UNIT_MAX_BYTES: u64 = 1024 * 1024;
pub const FLUSH_BATCH_BYTES: usize = 8 * 1024;
pub const FLUSH_INTERVAL: Duration = Duration::from_millis(200);

pub const ROTATE_ALL: u8 = 0;
pub const ROTATE_DMESG: u8 = 1;
pub const ROTATE_SYSTEM: u8 = 2;

const BACKOFF_STEPS: [Duration; 3] = [
    Duration::from_secs(1),
    Duration::from_secs(5),
    Duration::from_secs(30),
];

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct DiskStats {
    pub kernel_bytes_written: u64,
    pub system_bytes_written: u64,
    pub disk_write_errors: u64,
    pub disk_healthy: bool,
}

struct ManagedFile {
    path: PathBuf,
    max_bytes: u64,
    file: Option<File>,
    current_size: u64,
    buf: Vec<u8>,
    last_flush: Instant,
    startup_rotated: bool,
    rotate_on_startup: bool,
}

impl ManagedFile {
    fn new(path: PathBuf, max_bytes: u64, rotate_on_startup: bool, now: Instant) -> Self {
        Self {
            path,
            max_bytes: max_bytes.max(128),
            file: None,
            current_size: 0,
            buf: Vec::new(),
            last_flush: now,
            startup_rotated: false,
            rotate_on_startup,
        }
    }

    fn archive_path(&self) -> PathBuf {
        let mut s = self.path.as_os_str().to_os_string();
        s.push(".1");
        PathBuf::from(s)
    }

    fn ensure_open(&mut self) -> std::io::Result<()> {
        if self.file.is_some() {
            return Ok(());
        }
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }
        if self.rotate_on_startup && !self.startup_rotated {
            self.startup_rotated = true;
            if let Ok(meta) = fs::metadata(&self.path) {
                if meta.len() > 0 {
                    let archive = self.archive_path();
                    let _ = fs::remove_file(&archive);
                    let _ = fs::rename(&self.path, &archive);
                }
            }
        }
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)?;
        let size = file.metadata().map(|m| m.len()).unwrap_or(0);
        self.current_size = size;
        self.file = Some(file);
        Ok(())
    }

    fn rotate(&mut self) -> std::io::Result<()> {
        if let Some(mut f) = self.file.take() {
            let _ = f.flush();
        }
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }
        let archive = self.archive_path();
        if self.path.exists() {
            let _ = fs::remove_file(&archive);
            fs::rename(&self.path, &archive)?;
        }
        let file = OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(&self.path)?;
        self.current_size = 0;
        self.file = Some(file);
        Ok(())
    }

    fn flush_now(&mut self, now: Instant) -> std::io::Result<u64> {
        if self.buf.is_empty() {
            self.last_flush = now;
            return Ok(0);
        }
        self.ensure_open()?;
        if self.current_size + self.buf.len() as u64 > self.max_bytes && self.current_size > 0 {
            self.rotate()?;
        }
        let written = self.buf.len() as u64;
        if let Some(ref mut f) = self.file {
            if let Err(e) = f.write_all(&self.buf).and_then(|()| f.flush()) {
                self.file = None;
                return Err(e);
            }
            self.current_size += written;
        }
        self.buf.clear();
        self.last_flush = now;
        Ok(written)
    }

    fn enqueue(&mut self, bytes: &[u8]) {
        // Bound pending memory buffer during prolonged disk outages.
        const MAX_PENDING_BYTES: usize = 256 * 1024;
        if self.buf.len() + bytes.len() > MAX_PENDING_BYTES {
            let excess = (self.buf.len() + bytes.len()) - MAX_PENDING_BYTES;
            let drop_len = excess.min(self.buf.len());
            self.buf.drain(..drop_len);
        }
        self.buf.extend_from_slice(bytes);
    }

    fn needs_flush(&self, now: Instant) -> bool {
        !self.buf.is_empty()
            && (self.buf.len() >= FLUSH_BATCH_BYTES
                || now.saturating_duration_since(self.last_flush) >= FLUSH_INTERVAL)
    }
}

pub struct DiskWriter {
    log_dir: PathBuf,
    dmesg: ManagedFile,
    system: ManagedFile,
    per_unit_files: bool,
    unit_files: BTreeMap<String, ManagedFile>,
    kernel_bytes_written: u64,
    system_bytes_written: u64,
    disk_write_errors: u64,
    disk_healthy: bool,
    backoff_index: usize,
    retry_after: Option<Instant>,
}

impl DiskWriter {
    pub fn new(
        log_dir: impl Into<PathBuf>,
        dmesg_max_bytes: u64,
        system_max_bytes: u64,
        per_unit_files: bool,
    ) -> Self {
        let log_dir = log_dir.into();
        let now = Instant::now();
        let dmesg = ManagedFile::new(log_dir.join("dmesg"), dmesg_max_bytes, true, now);
        let system = ManagedFile::new(log_dir.join("system.log"), system_max_bytes, false, now);
        Self {
            log_dir,
            dmesg,
            system,
            per_unit_files,
            unit_files: BTreeMap::new(),
            kernel_bytes_written: 0,
            system_bytes_written: 0,
            disk_write_errors: 0,
            disk_healthy: true,
            backoff_index: 0,
            retry_after: None,
        }
    }

    pub fn default_paths(per_unit_files: bool) -> Self {
        Self::new(
            DEFAULT_LOG_DIR,
            DEFAULT_DMESG_MAX_BYTES,
            DEFAULT_SYSTEM_MAX_BYTES,
            per_unit_files,
        )
    }

    pub fn stats(&self) -> DiskStats {
        DiskStats {
            kernel_bytes_written: self.kernel_bytes_written,
            system_bytes_written: self.system_bytes_written,
            disk_write_errors: self.disk_write_errors,
            disk_healthy: self.disk_healthy,
        }
    }

    fn can_attempt_io(&self, now: Instant) -> bool {
        match self.retry_after {
            Some(until) => now >= until,
            None => true,
        }
    }

    fn record_error(&mut self, now: Instant) {
        self.disk_write_errors += 1;
        self.disk_healthy = false;
        let delay = BACKOFF_STEPS[self.backoff_index.min(BACKOFF_STEPS.len() - 1)];
        self.backoff_index = (self.backoff_index + 1).min(BACKOFF_STEPS.len() - 1);
        self.retry_after = Some(now + delay);
    }

    fn record_success(&mut self) {
        self.disk_healthy = true;
        self.backoff_index = 0;
        self.retry_after = None;
    }

    pub fn write_kernel(&mut self, line: &[u8], now: Instant) {
        self.dmesg.enqueue(line);
        if self.dmesg.needs_flush(now) && self.can_attempt_io(now) {
            match self.dmesg.flush_now(now) {
                Ok(n) => {
                    self.kernel_bytes_written += n;
                    self.record_success();
                }
                Err(_) => self.record_error(now),
            }
        }
    }

    pub fn write_system(&mut self, unit: &str, line: &[u8], now: Instant) {
        self.system.enqueue(line);
        if self.system.needs_flush(now) && self.can_attempt_io(now) {
            match self.system.flush_now(now) {
                Ok(n) => {
                    self.system_bytes_written += n;
                    self.record_success();
                }
                Err(_) => self.record_error(now),
            }
        }

        if self.per_unit_files {
            let can_io = self.can_attempt_io(now);
            let safe_unit = sanitize_unit_filename(unit);
            let path = self.log_dir.join("services").join(format!("{safe_unit}.log"));
            let entry = self
                .unit_files
                .entry(safe_unit)
                .or_insert_with(|| ManagedFile::new(path, DEFAULT_UNIT_MAX_BYTES, false, now));
            entry.enqueue(line);
            let mut failed = false;
            if entry.needs_flush(now) && can_io {
                if entry.flush_now(now).is_err() {
                    failed = true;
                }
            }
            if failed {
                self.record_error(now);
            }
        }
    }

    pub fn flush_due(&mut self, now: Instant) {
        if !self.can_attempt_io(now) {
            return;
        }
        let mut any_ok = false;
        let mut any_err = false;
        if self.dmesg.needs_flush(now) {
            match self.dmesg.flush_now(now) {
                Ok(n) => {
                    self.kernel_bytes_written += n;
                    any_ok = true;
                }
                Err(_) => any_err = true,
            }
        }
        if self.system.needs_flush(now) {
            match self.system.flush_now(now) {
                Ok(n) => {
                    self.system_bytes_written += n;
                    any_ok = true;
                }
                Err(_) => any_err = true,
            }
        }
        if self.per_unit_files {
            for f in self.unit_files.values_mut() {
                if f.needs_flush(now) {
                    if f.flush_now(now).is_err() {
                        any_err = true;
                    } else {
                        any_ok = true;
                    }
                }
            }
        }
        if any_err {
            self.record_error(now);
        } else if any_ok {
            self.record_success();
        }
    }

    pub fn flush_all(&mut self, now: Instant) -> std::io::Result<()> {
        let mut last_err = None;
        match self.dmesg.flush_now(now) {
            Ok(n) => self.kernel_bytes_written += n,
            Err(e) => last_err = Some(e),
        }
        match self.system.flush_now(now) {
            Ok(n) => self.system_bytes_written += n,
            Err(e) => last_err = Some(e),
        }
        if self.per_unit_files {
            for f in self.unit_files.values_mut() {
                if let Err(e) = f.flush_now(now) {
                    last_err = Some(e);
                }
            }
        }
        if let Some(e) = last_err {
            self.record_error(now);
            Err(e)
        } else {
            self.record_success();
            Ok(())
        }
    }

    pub fn rotate(&mut self, target: u8, now: Instant) -> std::io::Result<()> {
        let _ = self.flush_all(now);
        let result = match target {
            ROTATE_ALL => {
                let r1 = self.dmesg.rotate();
                let r2 = self.system.rotate();
                r1.and(r2)
            }
            ROTATE_DMESG => self.dmesg.rotate(),
            ROTATE_SYSTEM => self.system.rotate(),
            _ => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "invalid rotate target",
                ));
            }
        };
        match result {
            Ok(()) => {
                self.record_success();
                Ok(())
            }
            Err(e) => {
                self.record_error(now);
                Err(e)
            }
        }
    }

    pub fn log_dir(&self) -> &Path {
        &self.log_dir
    }
}

fn sanitize_unit_filename(unit: &str) -> String {
    let s: String = unit
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if s.is_empty() {
        String::from("unknown")
    } else {
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let mut p = std::env::temp_dir();
        p.push(format!("naos-logd-test-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn startup_rotation_and_size_rotation() {
        let dir = temp_dir("rotate");
        // Seed pre-existing dmesg from a previous boot
        fs::write(dir.join("dmesg"), b"previous boot log\n").unwrap();

        let now = Instant::now();
        let mut writer = DiskWriter::new(&dir, 200, 200, false);
        writer.write_kernel(b"[000000000001] INFO current boot\n", now);
        writer.flush_all(now).unwrap();

        assert_eq!(
            fs::read_to_string(dir.join("dmesg.1")).unwrap(),
            "previous boot log\n"
        );
        assert_eq!(
            fs::read_to_string(dir.join("dmesg")).unwrap(),
            "[000000000001] INFO current boot\n"
        );

        // Trigger size rotation on system.log
        let chunk = format!("{}\n", "a".repeat(120));
        writer.write_system("sshd", chunk.as_bytes(), now);
        writer.flush_all(now).unwrap();
        writer.write_system("sshd", chunk.as_bytes(), now);
        writer.flush_all(now).unwrap();

        assert!(dir.join("system.log.1").exists());
        assert_eq!(fs::read_to_string(dir.join("system.log")).unwrap(), chunk);
        assert_eq!(fs::read_to_string(dir.join("system.log.1")).unwrap(), chunk);

        // Explicit rotate all
        writer.rotate(ROTATE_ALL, now).unwrap();
        assert!(dir.join("dmesg.1").exists());
        assert!(dir.join("system.log.1").exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_error_backoff_and_recovery() {
        let dir = temp_dir("backoff");
        // Place a regular file where the log directory is expected to force create_dir_all failure.
        let blocked_dir = dir.join("not-a-dir");
        fs::write(&blocked_dir, b"blocker").unwrap();

        let t0 = Instant::now();
        let mut writer = DiskWriter::new(&blocked_dir, 1024, 1024, false);
        writer.write_system("netd", b"hello\n", t0);
        assert!(writer.flush_all(t0).is_err());
        assert!(!writer.stats().disk_healthy);
        assert_eq!(writer.stats().disk_write_errors, 1);

        // Within 1s backoff window, flush_due skips I/O without incrementing error count
        writer.flush_due(t0 + Duration::from_millis(250));
        assert_eq!(writer.stats().disk_write_errors, 1);

        // Remove blocker and advance past backoff -> recovers cleanly
        fs::remove_file(&blocked_dir).unwrap();
        let t1 = t0 + Duration::from_secs(2);
        writer.flush_due(t1);
        assert!(writer.stats().disk_healthy);
        assert!(blocked_dir.join("system.log").exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn per_unit_files_optional_writing() {
        let dir = temp_dir("per-unit");
        let now = Instant::now();
        let mut writer = DiskWriter::new(&dir, 4096, 4096, true);
        writer.write_system("sshd", b"sshd line\n", now);
        writer.flush_all(now).unwrap();
        assert_eq!(
            fs::read_to_string(dir.join("services/sshd.log")).unwrap(),
            "sshd line\n"
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
