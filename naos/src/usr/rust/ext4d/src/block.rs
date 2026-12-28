//! Block-device integration seam between `ext4d` and the NaOS `BlockDevice`
//! object (VFS ADR §6.1, USERSPACE_EXT4_ADR §5.1).

use core::fmt;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::{Arc, Mutex};

/// Static description returned by `BlockDevice.get_info`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BlockInfo {
    pub sector_size: u32,
    pub physical_sector_size: u32,
    pub block_count: u64,
    pub max_transfer_blocks: u64,
    pub max_transfer_bytes: u64,
    pub max_in_flight: u64,
    pub features: u64,
    pub media_generation: u64,
    pub medium_id: u64,
    pub read_only: bool,
}

pub const FEATURE_READ_ONLY: u64 = 1 << 0;
pub const FEATURE_FLUSH: u64 = 1 << 1;
pub const FEATURE_FUA: u64 = 1 << 2;
pub const FEATURE_DISCARD: u64 = 1 << 3;
pub const FEATURE_VOLATILE_WRITE_CACHE: u64 = 1 << 4;

/// Client-side failure modes of a block request.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BlockError {
    OutOfRange,
    ReadOnly,
    Io,
}

impl fmt::Display for BlockError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let message = match self {
            Self::OutOfRange => "block range out of range or unaligned",
            Self::ReadOnly => "medium is read-only",
            Self::Io => "block I/O failure",
        };
        f.write_str(message)
    }
}

impl core::error::Error for BlockError {}

/// Sector-aligned byte-range block client trait.
pub trait BlockClient: Send + Sync {
    fn get_info(&self) -> Result<BlockInfo, BlockError>;
    fn read(&self, offset: u64, buf: &mut [u8]) -> Result<(), BlockError>;
    fn write(&self, offset: u64, buf: &[u8]) -> Result<(), BlockError>;
    fn flush(&self, fua: bool) -> Result<(), BlockError>;
}

/// Bookkeeping counters for host test devices.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct DeviceCounters {
    pub reads: u64,
    pub read_bytes: u64,
    pub writes: u64,
    pub write_bytes: u64,
    pub flushes: u64,
    pub fua_flushes: u64,
}

struct RamInner {
    data: Vec<u8>,
    info: BlockInfo,
    counters: DeviceCounters,
}

/// Host-runnable in-memory block device for deterministic contract tests.
#[derive(Clone)]
pub struct RamBlockDevice {
    inner: Arc<Mutex<RamInner>>,
}

impl RamBlockDevice {
    pub fn from_bytes(data: Vec<u8>, sector_size: u32, read_only: bool) -> Self {
        let block_count = (data.len() as u64) / u64::from(sector_size);
        let features = FEATURE_FLUSH | if read_only { FEATURE_READ_ONLY } else { 0 };
        let info = BlockInfo {
            sector_size,
            physical_sector_size: sector_size,
            block_count,
            max_transfer_blocks: 256,
            max_transfer_bytes: 256 * u64::from(sector_size),
            max_in_flight: 16,
            features,
            media_generation: 1,
            medium_id: 1,
            read_only,
        };
        Self {
            inner: Arc::new(Mutex::new(RamInner {
                data,
                info,
                counters: DeviceCounters::default(),
            })),
        }
    }

    pub fn counters(&self) -> DeviceCounters {
        self.inner.lock().unwrap().counters
    }

    pub fn reset_counters(&self) {
        self.inner.lock().unwrap().counters = DeviceCounters::default();
    }

    pub fn snapshot_bytes(&self) -> Vec<u8> {
        self.inner.lock().unwrap().data.clone()
    }
}

impl BlockClient for RamBlockDevice {
    fn get_info(&self) -> Result<BlockInfo, BlockError> {
        Ok(self.inner.lock().unwrap().info)
    }

    fn read(&self, offset: u64, buf: &mut [u8]) -> Result<(), BlockError> {
        let mut inner = self.inner.lock().unwrap();
        let sector = u64::from(inner.info.sector_size);
        if offset % sector != 0 || (buf.len() as u64) % sector != 0 {
            return Err(BlockError::OutOfRange);
        }
        let end = offset
            .checked_add(buf.len() as u64)
            .ok_or(BlockError::OutOfRange)? as usize;
        if end > inner.data.len() {
            return Err(BlockError::OutOfRange);
        }
        buf.copy_from_slice(&inner.data[offset as usize..end]);
        inner.counters.reads += 1;
        inner.counters.read_bytes += buf.len() as u64;
        Ok(())
    }

    fn write(&self, offset: u64, buf: &[u8]) -> Result<(), BlockError> {
        let mut inner = self.inner.lock().unwrap();
        if inner.info.read_only {
            return Err(BlockError::ReadOnly);
        }
        let sector = u64::from(inner.info.sector_size);
        if offset % sector != 0 || (buf.len() as u64) % sector != 0 {
            return Err(BlockError::OutOfRange);
        }
        let end = offset
            .checked_add(buf.len() as u64)
            .ok_or(BlockError::OutOfRange)? as usize;
        if end > inner.data.len() {
            return Err(BlockError::OutOfRange);
        }
        inner.data[offset as usize..end].copy_from_slice(buf);
        inner.counters.writes += 1;
        inner.counters.write_bytes += buf.len() as u64;
        Ok(())
    }

    fn flush(&self, fua: bool) -> Result<(), BlockError> {
        let mut inner = self.inner.lock().unwrap();
        if inner.info.read_only {
            return Err(BlockError::ReadOnly);
        }
        inner.counters.flushes += 1;
        if fua {
            inner.counters.fua_flushes += 1;
        }
        Ok(())
    }
}

struct FileInner {
    file: File,
    info: BlockInfo,
    counters: DeviceCounters,
}

/// Host file-backed block device for `mkfs.ext4` / `e2fsck` interop tests.
#[derive(Clone)]
pub struct FileBlockDevice {
    inner: Arc<Mutex<FileInner>>,
}

impl FileBlockDevice {
    pub fn open(path: impl AsRef<Path>, read_only: bool) -> std::io::Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(!read_only)
            .open(path)?;
        let len = file.metadata()?.len();
        let sector_size = 512u32;
        let features = FEATURE_FLUSH | if read_only { FEATURE_READ_ONLY } else { 0 };
        let info = BlockInfo {
            sector_size,
            physical_sector_size: 4096,
            block_count: len / u64::from(sector_size),
            max_transfer_blocks: 256,
            max_transfer_bytes: 256 * u64::from(sector_size),
            max_in_flight: 16,
            features,
            media_generation: 1,
            medium_id: 1,
            read_only,
        };
        Ok(Self {
            inner: Arc::new(Mutex::new(FileInner {
                file,
                info,
                counters: DeviceCounters::default(),
            })),
        })
    }

    pub fn counters(&self) -> DeviceCounters {
        self.inner.lock().unwrap().counters
    }

    pub fn reset_counters(&self) {
        self.inner.lock().unwrap().counters = DeviceCounters::default();
    }
}

impl BlockClient for FileBlockDevice {
    fn get_info(&self) -> Result<BlockInfo, BlockError> {
        Ok(self.inner.lock().unwrap().info)
    }

    fn read(&self, offset: u64, buf: &mut [u8]) -> Result<(), BlockError> {
        let mut inner = self.inner.lock().unwrap();
        let sector = u64::from(inner.info.sector_size);
        let limit = inner.info.block_count * sector;
        if offset % sector != 0
            || (buf.len() as u64) % sector != 0
            || offset.checked_add(buf.len() as u64).is_none_or(|e| e > limit)
        {
            return Err(BlockError::OutOfRange);
        }
        inner
            .file
            .seek(SeekFrom::Start(offset))
            .map_err(|_| BlockError::Io)?;
        inner.file.read_exact(buf).map_err(|_| BlockError::Io)?;
        inner.counters.reads += 1;
        inner.counters.read_bytes += buf.len() as u64;
        Ok(())
    }

    fn write(&self, offset: u64, buf: &[u8]) -> Result<(), BlockError> {
        let mut inner = self.inner.lock().unwrap();
        if inner.info.read_only {
            return Err(BlockError::ReadOnly);
        }
        let sector = u64::from(inner.info.sector_size);
        let limit = inner.info.block_count * sector;
        if offset % sector != 0
            || (buf.len() as u64) % sector != 0
            || offset.checked_add(buf.len() as u64).is_none_or(|e| e > limit)
        {
            return Err(BlockError::OutOfRange);
        }
        inner
            .file
            .seek(SeekFrom::Start(offset))
            .map_err(|_| BlockError::Io)?;
        inner.file.write_all(buf).map_err(|_| BlockError::Io)?;
        inner.counters.writes += 1;
        inner.counters.write_bytes += buf.len() as u64;
        Ok(())
    }

    fn flush(&self, fua: bool) -> Result<(), BlockError> {
        let mut inner = self.inner.lock().unwrap();
        if inner.info.read_only {
            return Err(BlockError::ReadOnly);
        }
        inner.file.sync_data().map_err(|_| BlockError::Io)?;
        inner.counters.flushes += 1;
        if fua {
            inner.counters.fua_flushes += 1;
        }
        Ok(())
    }
}
