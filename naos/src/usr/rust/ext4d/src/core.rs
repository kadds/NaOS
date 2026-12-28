//! Transport-independent ext4 service state: open descriptions, BSD flock
//! table, and wire `Stat` conversion.

extern crate alloc;

use alloc::collections::BTreeMap;
use alloc::vec::Vec;

use naos_file_lock::{AcquireOutcome, Grant, LockKey, LockMode, LockTable};
use naos_idl::{directory, file};

use crate::block::BlockClient;
use crate::block_adapter::BackendStats;
use crate::errno::{Errno, FsError};
use crate::worker::{Ext4Worker, NodeKind, NodeStat};

pub const OPEN_READ: u64 = 1;
pub const OPEN_WRITE: u64 = 2;
pub const OPEN_APPEND: u64 = 8;
pub const OPEN_DIRECTORY: u64 = 16;
pub const OPEN_CREATE: u64 = 1;
pub const OPEN_EXCL: u64 = 128;
pub const OPEN_TRUNC: u64 = 256;
pub const CREATE_DIRECTORY: u64 = 1;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LockRequestOutcome {
    Granted,
    WouldBlock,
    Queued { request_id: u64 },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OpenDescription {
    pub ino: u32,
    pub generation: u64,
    pub kind: NodeKind,
    pub offset: i64,
    pub flags: u64,
}

pub struct Ext4Service<D: BlockClient + 'static> {
    worker: Ext4Worker<D>,
    open_descriptions: BTreeMap<u64, OpenDescription>,
    next_description: u64,
    locks: LockTable,
    pending_grants: Vec<Grant>,
}

impl<D: BlockClient + 'static> Ext4Service<D> {
    pub fn new(worker: Ext4Worker<D>) -> Self {
        Self {
            worker,
            open_descriptions: BTreeMap::new(),
            next_description: 1,
            locks: LockTable::new(),
            pending_grants: Vec::new(),
        }
    }

    pub fn worker(&self) -> &Ext4Worker<D> {
        &self.worker
    }

    pub fn worker_mut(&mut self) -> &mut Ext4Worker<D> {
        &mut self.worker
    }

    pub fn into_worker(self) -> Ext4Worker<D> {
        self.worker
    }

    pub fn device_id(&self) -> u64 {
        self.worker.dev()
    }

    pub fn backend_stats(&self) -> BackendStats {
        self.worker.backend_stats()
    }

    pub fn trim_caches(&self, critical: bool) -> (usize, usize) {
        self.worker.trim_caches(critical)
    }

    pub fn allocate_resource_id(&mut self) -> u64 {
        let id = self.next_description;
        self.next_description = self.next_description.saturating_add(1);
        id
    }

    pub fn open_description_with_id(
        &mut self,
        id: u64,
        ino: u32,
        generation: u64,
        kind: NodeKind,
        flags: u64,
    ) {
        if kind != NodeKind::Directory {
            self.worker.acquire_open(ino);
        }
        self.open_descriptions.insert(
            id,
            OpenDescription {
                ino,
                generation,
                kind,
                offset: 0,
                flags,
            },
        );
        self.next_description = self.next_description.max(id.saturating_add(1));
    }

    pub fn description(&self, id: u64) -> Option<&OpenDescription> {
        self.open_descriptions.get(&id)
    }

    pub fn description_mut(&mut self, id: u64) -> Option<&mut OpenDescription> {
        self.open_descriptions.get_mut(&id)
    }

    pub fn remove_description(&mut self, id: u64) -> bool {
        let Some(desc) = self.open_descriptions.remove(&id) else {
            return false;
        };
        self.release_session_locks(id);
        if desc.kind != NodeKind::Directory {
            let _ = self.worker.release_open(desc.ino);
        }
        true
    }

    pub fn flock(
        &mut self,
        session_id: u64,
        operation: u32,
        flags: u32,
        responder: u64,
    ) -> Result<LockRequestOutcome, FsError> {
        if (flags & !1) != 0 {
            return Err(FsError::new(Errno::EInval));
        }
        let desc = self
            .open_descriptions
            .get(&session_id)
            .ok_or_else(|| FsError::new(Errno::EBadf))?;
        let key = LockKey::new(self.worker.dev(), u64::from(desc.ino));
        let nonblocking = (flags & 1) != 0;
        let result = match operation {
            1 => self
                .locks
                .acquire(key, session_id, LockMode::Shared, nonblocking, responder),
            2 => self
                .locks
                .acquire(key, session_id, LockMode::Exclusive, nonblocking, responder),
            3 => {
                let grants = self.locks.unlock(key, session_id);
                self.pending_grants.extend(grants);
                let woken = self.locks.take_grants();
                self.pending_grants.extend(woken);
                return Ok(LockRequestOutcome::Granted);
            }
            _ => return Err(FsError::new(Errno::EInval)),
        };
        let woken = self.locks.take_grants();
        self.pending_grants.extend(woken);
        Ok(match result {
            AcquireOutcome::Acquired => LockRequestOutcome::Granted,
            AcquireOutcome::WouldBlock => LockRequestOutcome::WouldBlock,
            AcquireOutcome::Queued { request_id } => LockRequestOutcome::Queued { request_id },
        })
    }

    pub fn take_pending_grants(&mut self) -> Vec<Grant> {
        let mut grants = core::mem::take(&mut self.pending_grants);
        grants.extend(self.locks.take_grants());
        grants
    }

    fn release_session_locks(&mut self, session_id: u64) {
        let grants = self.locks.release_session(session_id);
        self.pending_grants.extend(grants);
    }

    /// Encode one page of directory entries into the caller's mapped region
    /// window using the NaOS wire record layout (`[ino:u64][kind:u32][len:u32][name\0]`).
    pub fn list_dir_page(
        &self,
        dir_ino: u32,
        offset: u64,
        requested_bytes: u64,
        out: &mut [u8],
    ) -> Result<(u64, u64, u64), FsError> {
        let entries = self.worker.read_dir_ino(dir_ino)?;
        let budget = if requested_bytes == 0 {
            65_536
        } else {
            (requested_bytes as usize).min(65_536)
        }
        .min(out.len());

        let mut position = 0_u64;
        let mut count = 0_u64;
        let mut written = 0_usize;
        for entry in entries {
            if position < offset {
                position += 1;
                continue;
            }
            let name = &entry.name;
            let required = 16 + name.len() + 1;
            if written + required > budget {
                break;
            }
            out[written..written + 8].copy_from_slice(&entry.ino.to_le_bytes());
            let kind: u32 = if entry.kind == NodeKind::Directory { 1 } else { 0 };
            out[written + 8..written + 12].copy_from_slice(&kind.to_le_bytes());
            out[written + 12..written + 16]
                .copy_from_slice(&((name.len() + 1) as u32).to_le_bytes());
            out[written + 16..written + 16 + name.len()].copy_from_slice(name);
            out[written + 16 + name.len()] = 0;
            written += required;
            count += 1;
            position += 1;
        }
        Ok((position, count, written as u64))
    }
}

pub fn stat_value(st: NodeStat) -> directory::Stat {
    directory::Stat {
        device: st.dev,
        inode: st.ino,
        links: st.links,
        mode: st.mode,
        uid: st.uid,
        gid: st.gid,
        padding: 0,
        device_id: 0,
        size: st.size as i64,
        block_size: st.block_size as i64,
        blocks: st.blocks as i64,
        access_seconds: st.atime_sec,
        access_nanoseconds: st.atime_nsec,
        modify_seconds: st.mtime_sec,
        modify_nanoseconds: st.mtime_nsec,
        change_seconds: st.ctime_sec,
        change_nanoseconds: st.ctime_nsec,
        unused0: 0,
        unused1: 0,
        unused2: 0,
    }
}

pub fn file_stat(st: NodeStat) -> file::Stat {
    file::Stat {
        device: st.dev,
        inode: st.ino,
        links: st.links,
        mode: st.mode,
        uid: st.uid,
        gid: st.gid,
        padding: 0,
        device_id: 0,
        size: st.size as i64,
        block_size: st.block_size as i64,
        blocks: st.blocks as i64,
        access_seconds: st.atime_sec,
        access_nanoseconds: st.atime_nsec,
        modify_seconds: st.mtime_sec,
        modify_nanoseconds: st.mtime_nsec,
        change_seconds: st.ctime_sec,
        change_nanoseconds: st.ctime_nsec,
        unused0: 0,
        unused1: 0,
        unused2: 0,
    }
}
