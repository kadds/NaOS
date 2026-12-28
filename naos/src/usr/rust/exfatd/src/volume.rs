//! Volume adapter: maps byte-granular filesystem I/O onto block-client
//! sector I/O (VFS ADR §6.1 → appendix A flush/FUA mapping).
//!
//! The FAT library issues unaligned, byte-granular reads/writes/seeks. The
//! real `BlockDevice` client only accepts sector-aligned ranges. This
//! adapter closes that gap with bounded read-ahead and a single-sector
//! scratch buffer for read-modify-write on partial edge sectors.
//!
//! Mapping decisions recorded here (ADR appendix A "fsync 持久化" row):
//! - filesystem-level flush (`Write::flush`, i.e. FAT metadata sync) maps
//!   to `BlockClient::flush(false)`;
//! - POSIX `fsync`/`fdatasync` on a file or directory maps to
//!   [`VolumeAdapter::sync_fua`] — `flush(true)` — which must not return
//!   before data survives restart.

use crate::block::{BlockClient, BlockError, BlockInfo, BlockReadRange, MAX_BLOCK_READ_RANGES};
use alloc::rc::Rc;
use core::cell::{Cell, RefCell};
use std::io::{Read, Result as IoResult, Seek, SeekFrom, Write};

pub struct ReadAheadCache {
    offsets: [Option<u64>; READ_AHEAD_CACHE_WINDOWS],
    lengths: [usize; READ_AHEAD_CACHE_WINDOWS],
    next: usize,
    buffers: [alloc::vec::Vec<u8>; READ_AHEAD_CACHE_WINDOWS],
    batch: alloc::vec::Vec<u8>,
    window_bytes: usize,
    small_window_misses: u64,
    max_transfer_bytes: usize,
}

impl ReadAheadCache {
    fn new(max_transfer_bytes: usize) -> Self {
        Self {
            offsets: [None; READ_AHEAD_CACHE_WINDOWS],
            lengths: [0; READ_AHEAD_CACHE_WINDOWS],
            next: 0,
            buffers: core::array::from_fn(|_| alloc::vec![0u8; max_transfer_bytes]),
            batch: alloc::vec![0u8; max_transfer_bytes * MAX_BLOCK_READ_RANGES],
            window_bytes: max_transfer_bytes.min(READ_AHEAD_INITIAL_WINDOW_BYTES),
            small_window_misses: 0,
            max_transfer_bytes,
        }
    }

    fn invalidate(&mut self) {
        self.offsets = [None; READ_AHEAD_CACHE_WINDOWS];
        self.lengths = [0; READ_AHEAD_CACHE_WINDOWS];
        self.next = 0;
    }

    fn slot(&self, offset: u64, length: usize) -> Option<usize> {
        self.offsets
            .iter()
            .zip(self.lengths.iter())
            .enumerate()
            .find_map(|(slot, (start, cached_length))| {
                let start = (*start)?;
                let end = start.checked_add(*cached_length as u64)?;
                (offset >= start && offset.checked_add(length as u64)? <= end).then_some(slot)
            })
    }

    /// Reclaim cached read-ahead buffers under memory pressure.
    /// Returns the number of heap bytes released back to the allocator.
    pub fn trim(&mut self, critical: bool) -> usize {
        self.invalidate();
        self.window_bytes = self.max_transfer_bytes.min(READ_AHEAD_INITIAL_WINDOW_BYTES);
        self.small_window_misses = 0;
        let mut freed = 0usize;
        let count = if critical {
            self.buffers.len()
        } else {
            self.buffers.len() / 2
        };
        for buf in self.buffers.iter_mut().take(count) {
            freed += buf.capacity();
            buf.clear();
            buf.shrink_to_fit();
        }
        if critical {
            freed += self.batch.capacity();
            self.batch.clear();
            self.batch.shrink_to_fit();
        }
        freed
    }
}

/// Sector-aligned block I/O view over a [`BlockClient`], implementing the
/// io traits the FAT library requires.
pub struct VolumeAdapter<D: BlockClient> {
    client: D,
    info: BlockInfo,
    pos: u64,
    scratch: alloc::vec::Vec<u8>,
    pending_offset: Option<u64>,
    pending: alloc::vec::Vec<u8>,
    cached_sectors: [Option<u64>; 2],
    cached_buffers: [alloc::vec::Vec<u8>; 2],
    cached_dirty: [bool; 2],
    read_ahead_cache: Rc<RefCell<ReadAheadCache>>,
    read_cache_stats: Rc<Cell<ReadCacheStats>>,
    write_back: bool,
    max_transfer_bytes: usize,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ReadCacheStats {
    pub hits: u64,
    pub misses: u64,
    pub block_read_us: u64,
    pub block_read_bytes: u64,
    pub block_read_ops: u64,
    pub block_read_time_ns: u64,
    pub block_write_ops: u64,
    pub block_write_bytes: u64,
    pub block_write_time_ns: u64,
    pub block_flush_ops: u64,
    pub block_flush_time_ns: u64,
    pub backend_errors: u64,
}

/// Keep the transport request within the block protocol's advertised limit
/// and the MemoryObject implementation's bounded transfer size.
const MEMORY_OBJECT_TRANSFER_LIMIT: usize = 127 * 512;
const READ_AHEAD_WINDOW_BYTES: usize = MEMORY_OBJECT_TRANSFER_LIMIT;
const READ_AHEAD_INITIAL_WINDOW_BYTES: usize = 4096;
const READ_AHEAD_PROMOTE_AFTER_MISSES: u64 = 16;
// Retain the fragmented FAT directory scan across the subsequent open and
// materialize operations. Cache slots use at most 16 MiB at the transfer cap,
// plus the 1 MiB readv staging buffer below.
const READ_AHEAD_CACHE_WINDOWS: usize = 256;
const READ_AHEAD_BATCH_RANGES: usize = 8;

fn record_backend_read(
    stats: &Cell<ReadCacheStats>,
    started: std::time::Instant,
    bytes: u64,
    success: bool,
) {
    let elapsed_ns = started.elapsed().as_nanos().min(u128::from(u64::MAX)) as u64;
    let mut snapshot = stats.get();
    snapshot.block_read_ops = snapshot.block_read_ops.saturating_add(1);
    snapshot.block_read_time_ns = snapshot.block_read_time_ns.saturating_add(elapsed_ns);
    snapshot.block_read_us = snapshot.block_read_us.saturating_add(elapsed_ns / 1_000);
    if success {
        snapshot.block_read_bytes = snapshot.block_read_bytes.saturating_add(bytes);
    } else {
        snapshot.backend_errors = snapshot.backend_errors.saturating_add(1);
    }
    stats.set(snapshot);
}

fn block_read<D: BlockClient>(
    client: &D,
    stats: &Cell<ReadCacheStats>,
    offset: u64,
    buffer: &mut [u8],
) -> Result<(), BlockError> {
    let started = std::time::Instant::now();
    let result = client.read(offset, buffer);
    record_backend_read(stats, started, buffer.len() as u64, result.is_ok());
    result
}

fn block_read_many<D: BlockClient>(
    client: &D,
    stats: &Cell<ReadCacheStats>,
    ranges: &[BlockReadRange],
    buffer: &mut [u8],
) -> Result<(), BlockError> {
    let started = std::time::Instant::now();
    let result = client.read_many(ranges, buffer);
    record_backend_read(stats, started, buffer.len() as u64, result.is_ok());
    result
}

fn block_write<D: BlockClient>(
    client: &D,
    stats: &Cell<ReadCacheStats>,
    offset: u64,
    buffer: &[u8],
) -> Result<(), BlockError> {
    let started = std::time::Instant::now();
    let result = client.write(offset, buffer);
    let elapsed_ns = started.elapsed().as_nanos().min(u128::from(u64::MAX)) as u64;
    let mut snapshot = stats.get();
    snapshot.block_write_ops = snapshot.block_write_ops.saturating_add(1);
    snapshot.block_write_time_ns = snapshot.block_write_time_ns.saturating_add(elapsed_ns);
    if result.is_ok() {
        snapshot.block_write_bytes = snapshot
            .block_write_bytes
            .saturating_add(buffer.len() as u64);
    } else {
        snapshot.backend_errors = snapshot.backend_errors.saturating_add(1);
    }
    stats.set(snapshot);
    result
}

fn block_flush<D: BlockClient>(
    client: &D,
    stats: &Cell<ReadCacheStats>,
    fua: bool,
) -> Result<(), BlockError> {
    let started = std::time::Instant::now();
    let result = client.flush(fua);
    let elapsed_ns = started.elapsed().as_nanos().min(u128::from(u64::MAX)) as u64;
    let mut snapshot = stats.get();
    snapshot.block_flush_ops = snapshot.block_flush_ops.saturating_add(1);
    snapshot.block_flush_time_ns = snapshot.block_flush_time_ns.saturating_add(elapsed_ns);
    if result.is_err() {
        snapshot.backend_errors = snapshot.backend_errors.saturating_add(1);
    }
    stats.set(snapshot);
    result
}

impl<D: BlockClient> VolumeAdapter<D> {
    pub fn new(client: D) -> Result<Self, BlockError> {
        let info = client.get_info()?;
        let ss = info.sector_size;
        if ss < 512 || ss > 4096 || !ss.is_power_of_two() {
            return Err(BlockError::OutOfRange);
        }
        let block_limit = info
            .max_transfer_blocks
            .checked_mul(u64::from(ss))
            .ok_or(BlockError::OutOfRange)?;
        let max_transfer_bytes = usize::try_from(
            info.max_transfer_bytes
                .min(block_limit)
                .min(MEMORY_OBJECT_TRANSFER_LIMIT as u64),
        )
        .map_err(|_| BlockError::OutOfRange)?
            / ss as usize
            * ss as usize;
        if max_transfer_bytes == 0 {
            return Err(BlockError::OutOfRange);
        }
        Ok(Self {
            client,
            info,
            pos: 0,
            scratch: alloc::vec![0u8; ss as usize],
            pending_offset: None,
            pending: alloc::vec::Vec::new(),
            cached_sectors: [None; 2],
            cached_buffers: [alloc::vec![0u8; ss as usize], alloc::vec![0u8; ss as usize]],
            cached_dirty: [false; 2],
            read_ahead_cache: Rc::new(RefCell::new(ReadAheadCache::new(max_transfer_bytes))),
            read_cache_stats: Rc::new(Cell::new(ReadCacheStats::default())),
            write_back: false,
            max_transfer_bytes,
        })
    }

    /// Enable write-back for metadata-heavy operations such as formatting.
    ///
    /// The default adapter preserves ordinary `Write` visibility: once a
    /// write returns, the block client has received it.  Formatting is the
    /// one operation that deliberately benefits from coalescing many small
    /// FAT entry writes into sector writes.
    pub fn with_write_back(mut self) -> Self {
        self.write_back = true;
        self
    }

    pub fn info(&self) -> &BlockInfo {
        &self.info
    }

    pub fn read_cache_stats(&self) -> Rc<Cell<ReadCacheStats>> {
        Rc::clone(&self.read_cache_stats)
    }

    pub fn read_ahead_cache(&self) -> Rc<RefCell<ReadAheadCache>> {
        Rc::clone(&self.read_ahead_cache)
    }

    fn flush_pending(&mut self) -> Result<(), BlockError> {
        let Some(offset) = self.pending_offset.take() else {
            return Ok(());
        };
        let pending = core::mem::take(&mut self.pending);
        if let Err(error) = block_write(&self.client, &self.read_cache_stats, offset, &pending) {
            self.pending_offset = Some(offset);
            self.pending = pending;
            return Err(error);
        }
        self.invalidate_read_cache();
        Ok(())
    }

    fn cached_slot(&self, offset: u64) -> Option<usize> {
        self.cached_sectors
            .iter()
            .position(|sector| *sector == Some(offset))
    }

    fn invalidate_read_cache(&mut self) {
        self.read_ahead_cache.borrow_mut().invalidate();
    }

    fn read_cache_slot(&self, offset: u64, length: usize) -> Option<usize> {
        self.read_ahead_cache.borrow().slot(offset, length)
    }

    fn read_ahead(&mut self, offset: u64) -> Result<usize, BlockError> {
        let mut cache_guard = self.read_ahead_cache.borrow_mut();
        let cache = &mut *cache_guard;
        if let Some(slot) = cache.slot(offset, self.scratch.len()) {
            return Ok(slot);
        }
        let sector_size = u64::from(self.info.sector_size);
        let medium_bytes = sector_size
            .checked_mul(self.info.block_count)
            .ok_or(BlockError::OutOfRange)?;
        let remaining = medium_bytes
            .checked_sub(offset)
            .ok_or(BlockError::OutOfRange)?;
        let window = self
            .max_transfer_bytes
            .min(cache.window_bytes)
            .min(usize::try_from(remaining).unwrap_or(usize::MAX));
        let length = window / self.scratch.len() * self.scratch.len();
        if length == 0 {
            return Err(BlockError::OutOfRange);
        }
        let max_batch_len = self.max_transfer_bytes * MAX_BLOCK_READ_RANGES;
        let mut ranges = [BlockReadRange {
            offset: 0,
            length: 0,
            buffer_offset: 0,
        }; READ_AHEAD_BATCH_RANGES];
        let mut slots = [0usize; READ_AHEAD_BATCH_RANGES];
        let mut range_count = 0usize;
        let mut batch_bytes = 0usize;
        let mut next_offset = offset;
        for _ in 0..READ_AHEAD_BATCH_RANGES {
            let range_remaining = medium_bytes
                .checked_sub(next_offset)
                .ok_or(BlockError::OutOfRange)?;
            if range_remaining == 0 {
                break;
            }
            if let Some(cached_slot) = cache.slot(next_offset, self.scratch.len()) {
                let cached_offset = cache.offsets[cached_slot]
                    .expect("read-cache hit has a start offset");
                next_offset = cached_offset
                    .checked_add(cache.lengths[cached_slot] as u64)
                    .ok_or(BlockError::OutOfRange)?;
                continue;
            }
            let range_window = self
                .max_transfer_bytes
                .min(cache.window_bytes)
                .min(usize::try_from(range_remaining).unwrap_or(usize::MAX));
            let range_length = range_window / self.scratch.len() * self.scratch.len();
            if range_length == 0 {
                break;
            }
            let batch_end = batch_bytes
                .checked_add(range_length)
                .ok_or(BlockError::OutOfRange)?;
            if batch_end > max_batch_len {
                return Err(BlockError::OutOfRange);
            }
            let slot = (cache.next + range_count) % cache.buffers.len();
            slots[range_count] = slot;
            ranges[range_count] = BlockReadRange {
                offset: next_offset,
                length: range_length,
                buffer_offset: batch_bytes,
            };
            range_count += 1;
            batch_bytes = batch_end;
            next_offset = next_offset
                .checked_add(range_length as u64)
                .ok_or(BlockError::OutOfRange)?;
        }
        if range_count == 0 {
            return cache.slot(offset, self.scratch.len()).ok_or(BlockError::Io);
        }

        if cache.batch.len() < batch_bytes {
            cache.batch.resize(batch_bytes, 0);
        }
        block_read_many(
            &self.client,
            &self.read_cache_stats,
            &ranges[..range_count],
            &mut cache.batch[..batch_bytes],
        )?;
        for index in 0..range_count {
            let range = ranges[index];
            let batch_end = range
                .buffer_offset
                .checked_add(range.length)
                .ok_or(BlockError::OutOfRange)?;
            let slot = slots[index];
            if cache.buffers[slot].len() < range.length {
                cache.buffers[slot].resize(range.length, 0);
            }
            let src = range.buffer_offset..batch_end;
            let (buffers, batch) = (&mut cache.buffers, &cache.batch);
            buffers[slot][..range.length].copy_from_slice(&batch[src]);
            cache.offsets[slot] = Some(range.offset);
            cache.lengths[slot] = range.length;
        }
        cache.next = (cache.next + range_count) % cache.buffers.len();
        if cache.window_bytes < READ_AHEAD_WINDOW_BYTES {
            cache.small_window_misses = cache.small_window_misses.saturating_add(range_count as u64);
            if cache.small_window_misses >= READ_AHEAD_PROMOTE_AFTER_MISSES {
                cache.window_bytes = self.max_transfer_bytes.min(READ_AHEAD_WINDOW_BYTES);
            }
        }
        let mut stats = self.read_cache_stats.get();
        stats.misses = stats.misses.saturating_add(range_count as u64);
        self.read_cache_stats.set(stats);
        cache.slot(offset, self.scratch.len()).ok_or(BlockError::Io)
    }

    fn flush_cached_slot(&mut self, slot: usize) -> Result<(), BlockError> {
        if !self.cached_dirty[slot] {
            return Ok(());
        }
        let offset = self.cached_sectors[slot].expect("dirty sector has an offset");
        block_write(
            &self.client,
            &self.read_cache_stats,
            offset,
            &self.cached_buffers[slot],
        )?;
        self.cached_dirty[slot] = false;
        self.invalidate_read_cache();
        Ok(())
    }

    fn flush_cached_sectors(&mut self) -> Result<(), BlockError> {
        for slot in 0..self.cached_sectors.len() {
            self.flush_cached_slot(slot)?;
        }
        Ok(())
    }

    fn flush_all(&mut self) -> Result<(), BlockError> {
        self.flush_cached_sectors()?;
        self.flush_pending()
    }

    fn load_sector(&mut self, offset: u64) -> Result<usize, BlockError> {
        if let Some(slot) = self.cached_slot(offset) {
            return Ok(slot);
        }
        self.flush_pending()?;
        let slot = self
            .cached_sectors
            .iter()
            .position(Option::is_none)
            .or_else(|| self.cached_dirty.iter().position(|dirty| !dirty))
            .unwrap_or(0);
        self.flush_cached_slot(slot)?;
        block_read(
            &self.client,
            &self.read_cache_stats,
            offset,
            &mut self.cached_buffers[slot],
        )?;
        self.cached_sectors[slot] = Some(offset);
        self.cached_dirty[slot] = false;
        Ok(slot)
    }

    fn queue_full_sectors(&mut self, offset: u64, data: &[u8]) -> Result<(), BlockError> {
        if !self.write_back {
            return block_write(&self.client, &self.read_cache_stats, offset, data);
        }
        self.flush_cached_sectors()?;
        if self.pending_offset.is_none() {
            self.pending_offset = Some(offset);
        } else if self
            .pending_offset
            .unwrap()
            .saturating_add(self.pending.len() as u64)
            != offset
        {
            self.flush_pending()?;
            self.pending_offset = Some(offset);
        }
        self.pending.extend_from_slice(data);
        if self.pending.len() == self.max_transfer_bytes {
            self.flush_pending()?;
        }
        Ok(())
    }

    /// Read exactly `buf.len()` bytes at `offset`; every touched range is
    /// served from full sectors so the block client only ever sees aligned
    /// requests. `offset + buf.len()` must not exceed medium end; the FAT
    /// library never reads past the volume it computed from `get_info`.
    fn read_exact_at(&mut self, mut offset: u64, mut buf: &mut [u8]) -> Result<(), BlockError> {
        if self.write_back {
            // FAT metadata commonly reads an entry immediately after a
            // previous entry write in the same sector. Keep that sector
            // cached; pending full-sector writes still become visible first.
            self.flush_pending()?;
        } else {
            self.flush_all()?;
        }
        while !buf.is_empty() {
            let in_sector = (offset % self.info.sector_size as u64) as usize;
            if !self.write_back && in_sector == 0 {
                let full_bytes = (buf.len() / self.scratch.len() * self.scratch.len())
                    .min(self.max_transfer_bytes);
                if full_bytes >= self.max_transfer_bytes {
                    self.invalidate_read_cache();
                    block_read(
                        &self.client,
                        &self.read_cache_stats,
                        offset,
                        &mut buf[..full_bytes],
                    )?;
                    offset += full_bytes as u64;
                    buf = &mut buf[full_bytes..];
                    continue;
                }
            }
            let take = core::cmp::min(buf.len(), self.scratch.len() - in_sector);
            let sector_base = offset - in_sector as u64;
            if self.write_back {
                let slot = self.load_sector(sector_base)?;
                buf[..take]
                    .copy_from_slice(&self.cached_buffers[slot][in_sector..in_sector + take]);
            } else {
                let slot = match self.read_cache_slot(sector_base, take) {
                    Some(slot) => {
                        let mut stats = self.read_cache_stats.get();
                        stats.hits = stats.hits.saturating_add(1);
                        self.read_cache_stats.set(stats);
                        slot
                    }
                    None => self.read_ahead(sector_base)?,
                };
                let cache = self.read_ahead_cache.borrow();
                let cache_start = cache.offsets[slot].expect("read-ahead sets cache offset");
                let cache_offset =
                    usize::try_from(offset - cache_start).map_err(|_| BlockError::OutOfRange)?;
                buf[..take]
                    .copy_from_slice(&cache.buffers[slot][cache_offset..cache_offset + take]);
            }
            offset += take as u64;
            buf = &mut buf[take..];
        }
        Ok(())
    }

    /// Write exactly `buf.len()` bytes at `offset`. Full interior sectors
    /// go straight through; partial edge sectors are read, merged and
    /// rewritten (read-modify-write).
    fn write_exact_at(&mut self, mut offset: u64, mut buf: &[u8]) -> Result<(), BlockError> {
        if self.info.read_only {
            return Err(BlockError::ReadOnly);
        }
        self.invalidate_read_cache();
        let ss = self.scratch.len();
        while !buf.is_empty() {
            let in_sector = (offset % ss as u64) as usize;
            if in_sector == 0 {
                let full_bytes = (buf.len() / ss * ss).min(self.max_transfer_bytes);
                if full_bytes != 0 {
                    self.queue_full_sectors(offset, &buf[..full_bytes])?;
                    offset += full_bytes as u64;
                    buf = &buf[full_bytes..];
                    continue;
                }
            }
            let take = core::cmp::min(buf.len(), ss - in_sector);
            let sector_base = offset - in_sector as u64;
            if take == ss {
                // Full sector: no read needed.
                block_write(
                    &self.client,
                    &self.read_cache_stats,
                    sector_base,
                    &buf[..take],
                )?;
            } else if !self.write_back {
                // Keep the ordinary adapter write-through.  The formatter
                // opts into write-back explicitly below.
                block_read(
                    &self.client,
                    &self.read_cache_stats,
                    sector_base,
                    &mut self.scratch,
                )?;
                self.scratch[in_sector..in_sector + take].copy_from_slice(&buf[..take]);
                block_write(
                    &self.client,
                    &self.read_cache_stats,
                    sector_base,
                    &self.scratch,
                )?;
            } else {
                self.flush_pending()?;
                let slot = self.load_sector(sector_base)?;
                self.cached_buffers[slot][in_sector..in_sector + take]
                    .copy_from_slice(&buf[..take]);
                self.cached_dirty[slot] = true;
            }
            offset += take as u64;
            buf = &buf[take..];
        }
        Ok(())
    }

    /// Plain persistence barrier (filesystem metadata sync).
    pub fn flush_plain(&mut self) -> Result<(), BlockError> {
        self.flush_all()?;
        block_flush(&self.client, &self.read_cache_stats, false)
    }

    /// FUA persistence barrier: POSIX fsync/fdatasync mapping. Must not
    /// return before written data survives restart.
    pub fn sync_fua(&mut self) -> Result<(), BlockError> {
        self.flush_all()?;
        block_flush(&self.client, &self.read_cache_stats, true)
    }
}

impl<D: BlockClient> Read for VolumeAdapter<D> {
    fn read(&mut self, buf: &mut [u8]) -> IoResult<usize> {
        // The FAT library drives reads through seek+read_exact; a short
        // read at EOF is signalled by returning Ok(0) past medium end.
        let remaining = (self.info.sector_size as u64)
            .checked_mul(self.info.block_count)
            .unwrap_or(u64::MAX)
            .saturating_sub(self.pos);
        if remaining == 0 || buf.is_empty() {
            return Ok(0);
        }
        let take = core::cmp::min(buf.len() as u64, remaining) as usize;
        self.read_exact_at(self.pos, &mut buf[..take])
            .map_err(io_err)?;
        self.pos += take as u64;
        Ok(take)
    }
}

impl<D: BlockClient> Write for VolumeAdapter<D> {
    fn write(&mut self, buf: &[u8]) -> IoResult<usize> {
        self.write_exact_at(self.pos, buf).map_err(io_err)?;
        self.pos += buf.len() as u64;
        Ok(buf.len())
    }

    fn flush(&mut self) -> IoResult<()> {
        self.flush_plain().map_err(io_err)
    }
}

impl<D: BlockClient> Seek for VolumeAdapter<D> {
    fn seek(&mut self, pos: SeekFrom) -> IoResult<u64> {
        let medium_bytes = (self.info.sector_size as u64).saturating_mul(self.info.block_count);
        let new_pos = match pos {
            SeekFrom::Start(p) => p as i64,
            SeekFrom::End(d) => medium_bytes as i64 + d,
            SeekFrom::Current(d) => self.pos as i64 + d,
        };
        if new_pos < 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "Seek to a negative offset",
            ));
        }
        let new_pos = new_pos as u64;
        let sector_base = new_pos - new_pos % self.info.sector_size as u64;
        if self.cached_slot(sector_base).is_none() {
            self.flush_all().map_err(io_err)?;
        }
        self.pos = new_pos;
        Ok(self.pos)
    }
}

/// Map a block-client failure onto the io error surface the FAT library
/// understands.
fn io_err(err: BlockError) -> std::io::Error {
    let kind = match err {
        BlockError::OutOfRange => std::io::ErrorKind::InvalidData,
        BlockError::ReadOnly => std::io::ErrorKind::PermissionDenied,
        BlockError::Io => std::io::ErrorKind::Other,
    };
    std::io::Error::new(kind, "block device failure")
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;
    use crate::block::RamBlockDevice;
    use alloc::vec;

    fn device() -> RamBlockDevice {
        RamBlockDevice::new(vec![0u8; 8 * 512], 512)
    }

    #[test]
    fn rejects_bad_sector_size() {
        let dev = RamBlockDevice::new(vec![0u8; 4096], 100);
        assert!(VolumeAdapter::new(dev).is_err());
        let dev = RamBlockDevice::new(vec![0u8; 4096], 128);
        assert!(VolumeAdapter::new(dev).is_err()); // < 512
    }

    #[test]
    fn unaligned_write_does_read_modify_write() {
        let dev = device();
        // Pre-fill sector 0 pattern through the raw client.
        let pattern: alloc::vec::Vec<u8> = (0..512u32).map(|i| i as u8).collect();
        crate::block::BlockClient::write(&dev, 0, &pattern).unwrap();

        let mut ad = VolumeAdapter::new(dev.clone()).unwrap();
        Seek::seek(&mut ad, SeekFrom::Start(510)).unwrap();
        Write::write(&mut ad, &[0xAA, 0xBB, 0xCC]).unwrap();

        let img = dev.snapshot();
        assert_eq!(&img[508..510], &[252, 253]); // preserved tail of pattern
        assert_eq!(&img[510..513], &[0xAA, 0xBB, 0xCC]);
        assert_eq!(img[513], 0); // next sector byte untouched
    }

    #[test]
    fn unaligned_read_spans_sectors() {
        let dev = device();
        crate::block::BlockClient::write(&dev, 0, &[1u8; 512]).unwrap();
        crate::block::BlockClient::write(&dev, 512, &[2u8; 512]).unwrap();

        let mut ad = VolumeAdapter::new(dev.clone()).unwrap();
        Seek::seek(&mut ad, SeekFrom::Start(511)).unwrap();
        let mut buf = [0u8; 3];
        assert_eq!(Read::read(&mut ad, &mut buf).unwrap(), 3);
        assert_eq!(&buf, &[1, 2, 2]);
    }

    #[test]
    fn read_ahead_keeps_interleaved_ranges_cached() {
        let dev = RamBlockDevice::new(vec![0u8; 256 * 1024], 512);
        let mut ad = VolumeAdapter::new(dev).unwrap();
        let second_range = READ_AHEAD_INITIAL_WINDOW_BYTES as u64 * READ_AHEAD_BATCH_RANGES as u64;
        let first_slot = ad.read_ahead(0).unwrap();
        let second_slot = ad.read_ahead(second_range).unwrap();
        assert_ne!(first_slot, second_slot);
        let misses = ad.read_cache_stats.get().misses;
        assert_eq!(ad.read_ahead(512).unwrap(), first_slot);
        assert_eq!(ad.read_ahead(second_range + 512).unwrap(), second_slot);
        assert_eq!(ad.read_cache_stats.get().misses, misses);
    }

    #[test]
    fn read_ahead_cache_is_invalidated_after_write() {
        let dev = device();
        crate::block::BlockClient::write(&dev, 0, &[1u8; 512]).unwrap();
        crate::block::BlockClient::write(&dev, 512, &[2u8; 512]).unwrap();

        let mut ad = VolumeAdapter::new(dev).unwrap();
        Seek::seek(&mut ad, SeekFrom::Start(0)).unwrap();
        let mut first = [0u8; 1];
        Read::read_exact(&mut ad, &mut first).unwrap();
        assert_eq!(first, [1]);

        Seek::seek(&mut ad, SeekFrom::Start(512)).unwrap();
        Write::write_all(&mut ad, &[9u8; 512]).unwrap();
        Seek::seek(&mut ad, SeekFrom::Start(512)).unwrap();
        let mut updated = [0u8; 1];
        Read::read_exact(&mut ad, &mut updated).unwrap();
        assert_eq!(updated, [9]);
    }

    #[test]
    fn read_at_eof_returns_zero() {
        let dev = device();
        let mut ad = VolumeAdapter::new(dev).unwrap();
        Seek::seek(&mut ad, SeekFrom::End(-4)).unwrap();
        let mut buf = [0u8; 8];
        assert_eq!(Read::read(&mut ad, &mut buf).unwrap(), 4);
        assert_eq!(Read::read(&mut ad, &mut buf).unwrap(), 0);
    }

    #[test]
    fn write_on_read_only_medium_fails() {
        let dev = RamBlockDevice::with_medium(vec![0u8; 1024], 512, true, 1);
        let mut ad = VolumeAdapter::new(dev).unwrap();
        Seek::seek(&mut ad, SeekFrom::Start(0)).unwrap();
        assert!(Write::write(&mut ad, &[0u8; 512]).is_err());
    }

    #[test]
    fn fua_barrier_reaches_client() {
        let dev = device();
        let before = dev.fua_flushes();
        let mut ad = VolumeAdapter::new(dev.clone()).unwrap();
        ad.sync_fua().unwrap();
        assert_eq!(dev.fua_flushes(), before + 1);
    }

    #[test]
    fn read_ahead_cache_trim_releases_memory_and_recovers_on_next_read() {
        let dev = device();
        crate::block::BlockClient::write(&dev, 0, &[0xAB; 512]).unwrap();
        crate::block::BlockClient::write(&dev, 512, &[0xCD; 512]).unwrap();

        let mut ad = VolumeAdapter::new(dev).unwrap();
        let cache = ad.read_ahead_cache();

        Seek::seek(&mut ad, SeekFrom::Start(0)).unwrap();
        let mut buf = [0u8; 512];
        Read::read_exact(&mut ad, &mut buf).unwrap();
        assert_eq!(buf[0], 0xAB);

        let freed_low = cache.borrow_mut().trim(false);
        assert!(freed_low > 0);
        let freed_critical = cache.borrow_mut().trim(true);
        assert!(freed_critical > 0);

        // Subsequent reads seamlessly re-grow buffers on demand.
        Seek::seek(&mut ad, SeekFrom::Start(512)).unwrap();
        Read::read_exact(&mut ad, &mut buf).unwrap();
        assert_eq!(buf[0], 0xCD);
    }
}
