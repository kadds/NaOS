//! Bridge between `ext4d`'s [`BlockClient`] and `fs_ext4::block_io::BlockDevice`.
//!
//! Responsibilities (USERSPACE_EXT4_ADR §5.1):
//! - Bounds-check all I/O strictly within the leased partition window.
//! - Align arbitrary byte-range reads/writes onto `logical_block_bytes` sectors
//!   and chunk transfers to `max_transfer_bytes`.
//! - Provide a 64 KiB read-ahead cache so 4 KiB sequential reads from
//!   `rust-fs-ext4` coalesce into 16x fewer cross-process block IPC calls.
//! - Enforce `SyncMode::Relaxed` vs `SyncMode::Strict` flush policy so
//!   non-`fsync` JBD2 internal barriers do not stall VirtIO-blk with 4x
//!   hardware flushes per write.
//! - Record backend read/write/flush/cache statistics for `MountMetrics`.

use std::io;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use fs_ext4::block_io::BlockDevice as Ext4BlockDevice;
use fs_ext4::error::{Error as Ext4Error, Result as Ext4Result};

use crate::block::{BlockClient, BlockError, BlockInfo, FEATURE_FLUSH};

/// Read-ahead window size: 64 KiB (16 × 4 KiB ext4 blocks).
pub const READ_AHEAD_BYTES: usize = 64 * 1024;

/// Controls how `fs_ext4`'s internal `BlockDevice::flush()` barriers map to
/// hardware `BlockClient::flush()`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum SyncMode {
    /// Normal writes rely on NaOS synchronous `BlockDevice.write` ordering;
    /// hardware `BlockClient::flush()` is issued only on explicit
    /// `File.sync` / `Directory.sync` / `Vfs.sync` / `unmount` (`sync_hardware`).
    #[default]
    Relaxed,
    /// Every `fs_ext4` internal JBD2 barrier flushes through to hardware.
    Strict,
}

/// Snapshot of backend block I/O and read-ahead cache statistics.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct BackendStats {
    pub cache_hits: u64,
    pub cache_misses: u64,
    pub backend_read_ops: u64,
    pub backend_read_bytes: u64,
    pub backend_write_ops: u64,
    pub backend_write_bytes: u64,
    pub backend_flush_ops: u64,
    pub backend_errors: u64,
}

struct ReadAheadWindow {
    /// Start byte offset (relative to partition start) of the cached window.
    start: u64,
    data: Vec<u8>,
}

impl ReadAheadWindow {
    fn empty() -> Self {
        Self {
            start: 0,
            data: Vec::new(),
        }
    }

    fn contains(&self, offset: u64, len: usize) -> bool {
        if self.data.is_empty() {
            return false;
        }
        let Some(req_end) = offset.checked_add(len as u64) else {
            return false;
        };
        let win_end = self.start + self.data.len() as u64;
        offset >= self.start && req_end <= win_end
    }

    fn overlaps(&self, offset: u64, len: usize) -> bool {
        if self.data.is_empty() || len == 0 {
            return false;
        }
        let Some(req_end) = offset.checked_add(len as u64) else {
            return true;
        };
        let win_end = self.start + self.data.len() as u64;
        offset < win_end && self.start < req_end
    }

    fn clear(&mut self) {
        self.data.clear();
        self.start = 0;
    }
}

/// Adapter exposing a `BlockClient` partition window as an `fs_ext4::block_io::BlockDevice`.
pub struct BlockClientAdapter<D: BlockClient> {
    client: D,
    info: BlockInfo,
    /// Byte offset from the start of `client` where the partition begins.
    base_offset: u64,
    /// Total partition length in bytes.
    size_bytes: u64,
    read_only: bool,
    sync_mode: SyncMode,
    read_ahead: Mutex<ReadAheadWindow>,
    cache_hits: AtomicU64,
    cache_misses: AtomicU64,
    backend_read_ops: AtomicU64,
    backend_read_bytes: AtomicU64,
    backend_write_ops: AtomicU64,
    backend_write_bytes: AtomicU64,
    backend_flush_ops: AtomicU64,
    backend_errors: AtomicU64,
}

impl<D: BlockClient> BlockClientAdapter<D> {
    /// Wrap the full leased `BlockClient` (base_offset = 0) or a sub-range.
    pub fn new(
        client: D,
        base_offset: u64,
        size_bytes: u64,
        force_read_only: bool,
        sync_mode: SyncMode,
    ) -> Result<Self, BlockError> {
        let info = client.get_info()?;
        let sector = u64::from(info.sector_size);
        if sector == 0 || !sector.is_power_of_two() {
            return Err(BlockError::OutOfRange);
        }
        let device_bytes = info
            .block_count
            .checked_mul(sector)
            .ok_or(BlockError::OutOfRange)?;
        let end = base_offset
            .checked_add(size_bytes)
            .ok_or(BlockError::OutOfRange)?;
        if base_offset % sector != 0 || size_bytes == 0 || size_bytes % sector != 0 || end > device_bytes
        {
            return Err(BlockError::OutOfRange);
        }
        Ok(Self {
            client,
            info,
            base_offset,
            size_bytes,
            read_only: info.read_only || force_read_only,
            sync_mode,
            read_ahead: Mutex::new(ReadAheadWindow::empty()),
            cache_hits: AtomicU64::new(0),
            cache_misses: AtomicU64::new(0),
            backend_read_ops: AtomicU64::new(0),
            backend_read_bytes: AtomicU64::new(0),
            backend_write_ops: AtomicU64::new(0),
            backend_write_bytes: AtomicU64::new(0),
            backend_flush_ops: AtomicU64::new(0),
            backend_errors: AtomicU64::new(0),
        })
    }

    pub fn info(&self) -> BlockInfo {
        self.info
    }

    pub fn is_read_only(&self) -> bool {
        self.read_only
    }

    pub fn sync_mode(&self) -> SyncMode {
        self.sync_mode
    }

    pub fn stats(&self) -> BackendStats {
        BackendStats {
            cache_hits: self.cache_hits.load(Ordering::Relaxed),
            cache_misses: self.cache_misses.load(Ordering::Relaxed),
            backend_read_ops: self.backend_read_ops.load(Ordering::Relaxed),
            backend_read_bytes: self.backend_read_bytes.load(Ordering::Relaxed),
            backend_write_ops: self.backend_write_ops.load(Ordering::Relaxed),
            backend_write_bytes: self.backend_write_bytes.load(Ordering::Relaxed),
            backend_flush_ops: self.backend_flush_ops.load(Ordering::Relaxed),
            backend_errors: self.backend_errors.load(Ordering::Relaxed),
        }
    }

    /// Drop the read-ahead cache (e.g. under memory pressure).
    pub fn clear_read_ahead(&self) -> usize {
        let mut ra = self.read_ahead.lock().unwrap();
        let freed = ra.data.len();
        ra.clear();
        freed
    }

    /// Issue an explicit hardware flush (`File.sync`, `Directory.sync`,
    /// `Vfs.sync`, or clean `unmount`), regardless of `SyncMode`.
    pub fn sync_hardware(&self) -> Ext4Result<()> {
        if self.read_only {
            return Ok(());
        }
        if (self.info.features & FEATURE_FLUSH) == 0 {
            return Ok(());
        }
        match self.client.flush(false) {
            Ok(()) => {
                self.backend_flush_ops.fetch_add(1, Ordering::Relaxed);
                Ok(())
            }
            Err(err) => {
                self.backend_errors.fetch_add(1, Ordering::Relaxed);
                Err(map_block_err(err))
            }
        }
    }

    fn max_transfer(&self) -> usize {
        let sector = self.info.sector_size as usize;
        let max_by_bytes = self.info.max_transfer_bytes.min(usize::MAX as u64) as usize;
        let max_by_blocks = self
            .info
            .max_transfer_blocks
            .saturating_mul(u64::from(self.info.sector_size))
            .min(usize::MAX as u64) as usize;
        let raw = max_by_bytes.min(max_by_blocks);
        (raw / sector).max(1) * sector
    }

    fn read_sectors_raw(&self, rel_offset: u64, buf: &mut [u8]) -> Ext4Result<()> {
        let max_chunk = self.max_transfer();
        let mut done = 0usize;
        while done < buf.len() {
            let chunk = (buf.len() - done).min(max_chunk);
            let abs_off = self.base_offset + rel_offset + done as u64;
            if let Err(err) = self.client.read(abs_off, &mut buf[done..done + chunk]) {
                self.backend_errors.fetch_add(1, Ordering::Relaxed);
                return Err(map_block_err(err));
            }
            self.backend_read_ops.fetch_add(1, Ordering::Relaxed);
            self.backend_read_bytes
                .fetch_add(chunk as u64, Ordering::Relaxed);
            done += chunk;
        }
        Ok(())
    }

    fn write_sectors_raw(&self, rel_offset: u64, buf: &[u8]) -> Ext4Result<()> {
        let max_chunk = self.max_transfer();
        let mut done = 0usize;
        while done < buf.len() {
            let chunk = (buf.len() - done).min(max_chunk);
            let abs_off = self.base_offset + rel_offset + done as u64;
            if let Err(err) = self.client.write(abs_off, &buf[done..done + chunk]) {
                self.backend_errors.fetch_add(1, Ordering::Relaxed);
                return Err(map_block_err(err));
            }
            self.backend_write_ops.fetch_add(1, Ordering::Relaxed);
            self.backend_write_bytes
                .fetch_add(chunk as u64, Ordering::Relaxed);
            done += chunk;
        }
        Ok(())
    }
}

fn map_block_err(err: BlockError) -> Ext4Error {
    match err {
        BlockError::ReadOnly => Ext4Error::ReadOnly,
        BlockError::OutOfRange => Ext4Error::OutOfBounds,
        BlockError::Io => Ext4Error::Io(io::Error::other("block device I/O error")),
    }
}

impl<D: BlockClient> Ext4BlockDevice for BlockClientAdapter<D> {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Ext4Result<()> {
        if buf.is_empty() {
            return Ok(());
        }
        let end = offset
            .checked_add(buf.len() as u64)
            .ok_or(Ext4Error::OutOfBounds)?;
        if end > self.size_bytes {
            return Err(Ext4Error::OutOfBounds);
        }

        // Fast path: serve from the 64 KiB read-ahead window if covered.
        {
            let ra = self.read_ahead.lock().unwrap();
            if ra.contains(offset, buf.len()) {
                let start = (offset - ra.start) as usize;
                buf.copy_from_slice(&ra.data[start..start + buf.len()]);
                self.cache_hits.fetch_add(1, Ordering::Relaxed);
                return Ok(());
            }
        }

        self.cache_misses.fetch_add(1, Ordering::Relaxed);
        let sector = u64::from(self.info.sector_size);
        let aligned_start = (offset / sector) * sector;
        let aligned_end = end.div_ceil(sector) * sector;
        let req_aligned_len = (aligned_end - aligned_start) as usize;

        // If the request fits comfortably within the read-ahead window,
        // prefetch up to READ_AHEAD_BYTES aligned to sector boundaries.
        if req_aligned_len <= READ_AHEAD_BYTES {
            let max_win = READ_AHEAD_BYTES.min(self.max_transfer());
            let win_len = max_win
                .min((self.size_bytes - aligned_start) as usize)
                .max(req_aligned_len);
            let win_len = (win_len / sector as usize) * sector as usize;
            let mut window = vec![0u8; win_len];
            self.read_sectors_raw(aligned_start, &mut window)?;
            let slice_start = (offset - aligned_start) as usize;
            buf.copy_from_slice(&window[slice_start..slice_start + buf.len()]);
            let mut ra = self.read_ahead.lock().unwrap();
            ra.start = aligned_start;
            ra.data = window;
            return Ok(());
        }

        // Large read (> 64 KiB): read directly without thrashing read-ahead.
        if offset == aligned_start && end == aligned_end {
            return self.read_sectors_raw(aligned_start, buf);
        }
        let mut tmp = vec![0u8; req_aligned_len];
        self.read_sectors_raw(aligned_start, &mut tmp)?;
        let slice_start = (offset - aligned_start) as usize;
        buf.copy_from_slice(&tmp[slice_start..slice_start + buf.len()]);
        Ok(())
    }

    fn size_bytes(&self) -> u64 {
        self.size_bytes
    }

    fn write_at(&self, offset: u64, buf: &[u8]) -> Ext4Result<()> {
        if self.read_only {
            return Err(Ext4Error::ReadOnly);
        }
        if buf.is_empty() {
            return Ok(());
        }
        let end = offset
            .checked_add(buf.len() as u64)
            .ok_or(Ext4Error::OutOfBounds)?;
        if end > self.size_bytes {
            return Err(Ext4Error::OutOfBounds);
        }

        // Invalidate read-ahead window if it overlaps this write.
        {
            let mut ra = self.read_ahead.lock().unwrap();
            if ra.overlaps(offset, buf.len()) {
                ra.clear();
            }
        }

        let sector = u64::from(self.info.sector_size);
        let aligned_start = (offset / sector) * sector;
        let aligned_end = end.div_ceil(sector) * sector;

        if offset == aligned_start && end == aligned_end {
            return self.write_sectors_raw(aligned_start, buf);
        }

        // Unaligned sub-sector write: read-modify-write the spanning sectors.
        let span_len = (aligned_end - aligned_start) as usize;
        let mut tmp = vec![0u8; span_len];
        self.read_sectors_raw(aligned_start, &mut tmp)?;
        let slice_start = (offset - aligned_start) as usize;
        tmp[slice_start..slice_start + buf.len()].copy_from_slice(buf);
        self.write_sectors_raw(aligned_start, &tmp)
    }

    fn flush(&self) -> Ext4Result<()> {
        if self.read_only {
            return Ok(());
        }
        match self.sync_mode {
            SyncMode::Relaxed => Ok(()),
            SyncMode::Strict => self.sync_hardware(),
        }
    }

    fn is_writable(&self) -> bool {
        !self.read_only
    }
}
