//! `Ext4Worker`: POSIX-complete wrapper around `fs_ext4::Filesystem`
//! (doc/USERSPACE_EXT4_ADR.md §5).

use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::vec::Vec;
use core::cell::RefCell;
use std::sync::Arc;

use fs_ext4::Filesystem;
use fs_ext4::dir::DirEntryType;
use fs_ext4::inode::{S_IFBLK, S_IFCHR, S_IFDIR, S_IFIFO, S_IFLNK, S_IFMT, S_IFREG, S_IFSOCK};

use crate::block::BlockClient;
use crate::block_adapter::{BackendStats, BlockClientAdapter, SyncMode};
use crate::errno::{Errno, FsError, map_ext4_error};
use crate::orphan::OrphanTracker;

pub const ROOT_INO: u32 = 2;
pub const DEFAULT_CACHE_BLOCKS: usize = 1024;

pub const META_MASK_MODE: u64 = 1 << 0;
pub const META_MASK_ATIME: u64 = 1 << 1;
pub const META_MASK_MTIME: u64 = 1 << 2;
pub const META_MASK_UID: u64 = 1 << 3;
pub const META_MASK_GID: u64 = 1 << 4;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NodeKind {
    Regular,
    Directory,
    Symlink,
    Fifo,
    CharDev,
    BlockDev,
    Socket,
    Unknown,
}

impl NodeKind {
    pub fn from_mode(mode: u16) -> Self {
        match mode & S_IFMT {
            S_IFREG => Self::Regular,
            S_IFDIR => Self::Directory,
            S_IFLNK => Self::Symlink,
            S_IFIFO => Self::Fifo,
            S_IFCHR => Self::CharDev,
            S_IFBLK => Self::BlockDev,
            S_IFSOCK => Self::Socket,
            _ => Self::Unknown,
        }
    }

    pub fn from_dir_type(dt: DirEntryType) -> Self {
        match dt {
            DirEntryType::RegFile => Self::Regular,
            DirEntryType::Directory => Self::Directory,
            DirEntryType::Symlink => Self::Symlink,
            DirEntryType::Fifo => Self::Fifo,
            DirEntryType::CharDev => Self::CharDev,
            DirEntryType::BlockDev => Self::BlockDev,
            DirEntryType::Socket => Self::Socket,
            DirEntryType::Unknown => Self::Unknown,
        }
    }

    pub fn d_type(self) -> u8 {
        match self {
            Self::Fifo => 1,
            Self::CharDev => 2,
            Self::Directory => 4,
            Self::BlockDev => 6,
            Self::Regular => 8,
            Self::Symlink => 10,
            Self::Socket => 12,
            Self::Unknown => 0,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct NodeStat {
    pub dev: u64,
    pub ino: u64,
    pub generation: u64,
    pub kind: NodeKind,
    pub mode: u32,
    pub links: u64,
    pub uid: u32,
    pub gid: u32,
    pub size: u64,
    pub block_size: u64,
    pub blocks: u64,
    pub atime_sec: i64,
    pub atime_nsec: i64,
    pub mtime_sec: i64,
    pub mtime_nsec: i64,
    pub ctime_sec: i64,
    pub ctime_nsec: i64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DirEntryInfo {
    pub ino: u64,
    pub kind: NodeKind,
    pub name: Vec<u8>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct MetadataUpdateSpec {
    pub mask: u64,
    pub mode: u32,
    pub atime_sec: i64,
    pub atime_nsec: i64,
    pub mtime_sec: i64,
    pub mtime_nsec: i64,
    pub uid: u32,
    pub gid: u32,
}

pub struct Ext4Worker<D: BlockClient> {
    adapter: Arc<BlockClientAdapter<D>>,
    fs: RefCell<Option<Filesystem>>,
    orphans: RefCell<OrphanTracker>,
    dir_cache: RefCell<BTreeMap<u32, Vec<DirEntryInfo>>>,
    content_generations: RefCell<BTreeMap<u32, u64>>,
    device_id: u64,
    block_size: u32,
    root_generation: u64,
}

impl<D: BlockClient + 'static> Ext4Worker<D> {
    /// Mount an existing ext2/ext3/ext4 volume within `[base_offset, base_offset + size_bytes)`.
    ///
    /// Never formats or repairs corrupted volumes. On read-only mounts, any
    /// dirty JBD2 journal is replayed strictly in memory with zero writes to
    /// the underlying block device.
    pub fn mount(
        client: D,
        base_offset: u64,
        size_bytes: u64,
        force_read_only: bool,
        sync_mode: SyncMode,
        cache_blocks: usize,
    ) -> Result<Self, FsError> {
        let adapter = Arc::new(
            BlockClientAdapter::new(client, base_offset, size_bytes, force_read_only, sync_mode)
                .map_err(|_| FsError::new(Errno::EIo))?,
        );
        let device_id = adapter.info().medium_id.max(1);
        let fs = if adapter.is_read_only() {
            Filesystem::mount_with_cache(adapter.clone(), cache_blocks.max(64))
        } else {
            Filesystem::mount_recovering(adapter.clone())
        }
        .map_err(map_ext4_error)?;
        let root_inode = fs.stat_ino(ROOT_INO).map_err(map_ext4_error)?;
        if NodeKind::from_mode(root_inode.mode) != NodeKind::Directory {
            return Err(FsError::new(Errno::EIo));
        }

        let mut orphans = OrphanTracker::new();
        if !adapter.is_read_only() {
            // Best-effort orphan list recovery + leftover `/.naos-orphan` cleanup.
            let _ = fs.recover_orphans();
            let _ = orphans.recover_on_mount(&fs);
        }

        let block_size = fs.sb.block_size();
        Ok(Self {
            adapter,
            fs: RefCell::new(Some(fs)),
            orphans: RefCell::new(orphans),
            dir_cache: RefCell::new(BTreeMap::new()),
            content_generations: RefCell::new(BTreeMap::new()),
            device_id,
            block_size,
            root_generation: u64::from(root_inode.generation),
        })
    }

    pub fn dev(&self) -> u64 {
        self.device_id
    }

    pub fn set_device_id(&mut self, device_id: u64) {
        self.device_id = device_id;
    }

    pub fn is_read_only(&self) -> bool {
        self.adapter.is_read_only()
    }

    pub fn block_size(&self) -> u32 {
        self.block_size
    }

    pub fn root_ino(&self) -> u32 {
        ROOT_INO
    }

    pub fn root_generation(&self) -> u64 {
        self.root_generation
    }

    pub fn backend_stats(&self) -> BackendStats {
        self.adapter.stats()
    }

    fn with_fs<R>(&self, f: impl FnOnce(&Filesystem) -> Result<R, FsError>) -> Result<R, FsError> {
        let borrow = self.fs.borrow();
        let fs = borrow.as_ref().ok_or_else(|| FsError::new(Errno::ENodev))?;
        f(fs)
    }

    fn ensure_writable(&self) -> Result<(), FsError> {
        if self.adapter.is_read_only() {
            return Err(FsError::new(Errno::ERofs));
        }
        Ok(())
    }

    fn invalidate_dir_cache(&self, dir_ino: u32) {
        self.dir_cache.borrow_mut().remove(&dir_ino);
    }

    fn bump_content_generation(&self, ino: u32) -> u64 {
        let mut gens = self.content_generations.borrow_mut();
        let next = gens.get(&ino).copied().unwrap_or(1).saturating_add(1);
        gens.insert(ino, next);
        next
    }

    pub fn content_generation(&self, ino: u32) -> u64 {
        self.content_generations
            .borrow()
            .get(&ino)
            .copied()
            .unwrap_or(1)
    }

    pub fn acquire_open(&self, ino: u32) {
        self.orphans.borrow_mut().acquire_open(ino);
    }

    pub fn release_open(&self, ino: u32) -> Result<bool, FsError> {
        self.with_fs(|fs| self.orphans.borrow_mut().release_open(fs, ino))
    }

    /// Look up one direct child component inside `dir_ino`.
    pub fn lookup_at(&self, dir_ino: u32, name: &[u8]) -> Result<u32, FsError> {
        if name.is_empty() {
            return Err(FsError::new(Errno::EInval));
        }
        if OrphanTracker::is_hidden_entry(dir_ino, name) {
            return Err(FsError::new(Errno::ENoent));
        }
        self.with_fs(|fs| fs.lookup_at(dir_ino, name).map_err(map_ext4_error))
    }

    /// Resolve a path starting at `base_ino`, following symlinks for all
    /// intermediate components and optionally for the final component.
    pub fn resolve_path(
        &self,
        base_ino: u32,
        path: &str,
        follow_final: bool,
    ) -> Result<u32, FsError> {
        self.resolve_path_depth(base_ino, path, follow_final, 40)
    }

    fn resolve_path_depth(
        &self,
        base_ino: u32,
        path: &str,
        follow_final: bool,
        remaining_symlinks: u32,
    ) -> Result<u32, FsError> {
        let mut cur = if path.starts_with('/') {
            ROOT_INO
        } else {
            base_ino
        };
        let parts: Vec<&str> = path.split('/').filter(|c| !c.is_empty()).collect();
        let mut budget = remaining_symlinks;
        for (idx, comp) in parts.iter().enumerate() {
            if *comp == "." {
                continue;
            }
            let parent = cur;
            cur = self.lookup_at(cur, comp.as_bytes())?;
            let is_last = idx + 1 == parts.len();
            if !is_last || follow_final {
                let st = self.stat_ino(cur)?;
                if st.kind == NodeKind::Symlink {
                    if budget == 0 {
                        return Err(FsError::new(Errno::ELoop));
                    }
                    budget -= 1;
                    let target_bytes = self.read_link_ino(cur)?;
                    let target = core::str::from_utf8(&target_bytes)
                        .map_err(|_| FsError::new(Errno::EInval))?;
                    let link_base = if target.starts_with('/') {
                        ROOT_INO
                    } else {
                        parent
                    };
                    cur = self.resolve_path_depth(link_base, target, true, budget)?;
                }
            }
        }
        Ok(cur)
    }

    /// Resolve a normalized relative/absolute path inside this mount starting
    /// at `base_ino`, following symlinks.
    pub fn lookup_rel(&self, base_ino: u32, rel_path: &str) -> Result<u32, FsError> {
        self.resolve_path(base_ino, rel_path, true)
    }

    /// Return POSIX stat metadata for `ino`.
    pub fn stat_ino(&self, ino: u32) -> Result<NodeStat, FsError> {
        self.with_fs(|fs| {
            let st = fs.stat_ino(ino).map_err(map_ext4_error)?;
            let parked = self.orphans.borrow().is_parked(ino);
            Ok(NodeStat {
                dev: self.device_id,
                ino: u64::from(ino),
                generation: u64::from(st.generation),
                kind: NodeKind::from_mode(st.mode),
                mode: u32::from(st.mode),
                links: if parked { 0 } else { u64::from(st.links_count) },
                uid: st.uid,
                gid: st.gid,
                size: st.size,
                block_size: u64::from(self.block_size),
                blocks: st.blocks,
                atime_sec: st.atime,
                atime_nsec: i64::from(st.atime_nsec),
                mtime_sec: st.mtime,
                mtime_nsec: i64::from(st.mtime_nsec),
                ctime_sec: st.ctime,
                ctime_nsec: i64::from(st.ctime_nsec),
            })
        })
    }

    /// Read directory entries for `dir_ino` (cached, filtering out `/.naos-orphan`).
    pub fn read_dir_ino(&self, dir_ino: u32) -> Result<Vec<DirEntryInfo>, FsError> {
        if let Some(cached) = self.dir_cache.borrow().get(&dir_ino) {
            return Ok(cached.clone());
        }
        let entries = self.with_fs(|fs| {
            let raw = fs.read_dir_ino(dir_ino).map_err(map_ext4_error)?;
            let mut out = Vec::with_capacity(raw.len());
            for entry in raw {
                if entry.name == b"."
                    || entry.name == b".."
                    || OrphanTracker::is_hidden_entry(dir_ino, &entry.name)
                {
                    continue;
                }
                let kind = if entry.file_type != DirEntryType::Unknown {
                    NodeKind::from_dir_type(entry.file_type)
                } else {
                    fs.stat_ino(entry.inode)
                        .map(|s| NodeKind::from_mode(s.mode))
                        .unwrap_or(NodeKind::Unknown)
                };
                out.push(DirEntryInfo {
                    ino: u64::from(entry.inode),
                    kind,
                    name: entry.name,
                });
            }
            Ok(out)
        })?;
        self.dir_cache.borrow_mut().insert(dir_ino, entries.clone());
        Ok(entries)
    }

    pub fn create_at(
        &self,
        dir_ino: u32,
        name: &[u8],
        mode: u16,
        uid: u32,
        gid: u32,
    ) -> Result<u32, FsError> {
        self.ensure_writable()?;
        if OrphanTracker::is_hidden_entry(dir_ino, name) {
            return Err(FsError::new(Errno::EExist));
        }
        let perm = mode & 0o7777;
        let ino = self.with_fs(|fs| {
            let ino = fs
                .apply_create_at(dir_ino, name, perm)
                .map_err(map_ext4_error)?;
            if uid != 0 || gid != 0 {
                fs.apply_chown_ino(ino, uid, gid).map_err(map_ext4_error)?;
            }
            Ok(ino)
        })?;
        self.invalidate_dir_cache(dir_ino);
        self.bump_content_generation(ino);
        Ok(ino)
    }

    pub fn mkdir_at(
        &self,
        dir_ino: u32,
        name: &[u8],
        mode: u16,
        uid: u32,
        gid: u32,
    ) -> Result<u32, FsError> {
        self.ensure_writable()?;
        if OrphanTracker::is_hidden_entry(dir_ino, name) {
            return Err(FsError::new(Errno::EExist));
        }
        let perm = mode & 0o7777;
        let ino = self.with_fs(|fs| {
            let ino = fs
                .apply_mkdir_at(dir_ino, name, perm)
                .map_err(map_ext4_error)?;
            if uid != 0 || gid != 0 {
                fs.apply_chown_ino(ino, uid, gid).map_err(map_ext4_error)?;
            }
            Ok(ino)
        })?;
        self.invalidate_dir_cache(dir_ino);
        Ok(ino)
    }

    pub fn unlink_at(&self, dir_ino: u32, name: &[u8]) -> Result<(), FsError> {
        self.ensure_writable()?;
        if OrphanTracker::is_hidden_entry(dir_ino, name) {
            return Err(FsError::new(Errno::ENoent));
        }
        self.with_fs(|fs| {
            let target_ino = fs.lookup_at(dir_ino, name).map_err(map_ext4_error)?;
            let target_st = fs.stat_ino(target_ino).map_err(map_ext4_error)?;
            if NodeKind::from_mode(target_st.mode) == NodeKind::Directory {
                return Err(FsError::new(Errno::EIsDir));
            }
            let mut orphans = self.orphans.borrow_mut();
            if target_st.links_count <= 1 && orphans.is_open(target_ino) {
                orphans.park_open_target(fs, dir_ino, name, target_ino)?;
            } else {
                fs.apply_unlink_at(dir_ino, name).map_err(map_ext4_error)?;
            }
            Ok(())
        })?;
        self.invalidate_dir_cache(dir_ino);
        Ok(())
    }

    pub fn rmdir_at(&self, dir_ino: u32, name: &[u8]) -> Result<(), FsError> {
        self.ensure_writable()?;
        if OrphanTracker::is_hidden_entry(dir_ino, name) {
            return Err(FsError::new(Errno::ENoent));
        }
        let target_ino = self.lookup_at(dir_ino, name)?;
        self.with_fs(|fs| fs.apply_rmdir_at(dir_ino, name).map_err(map_ext4_error))?;
        self.invalidate_dir_cache(dir_ino);
        self.invalidate_dir_cache(target_ino);
        Ok(())
    }

    pub fn rename_at(
        &self,
        src_dir: u32,
        src_name: &[u8],
        dst_dir: u32,
        dst_name: &[u8],
        replace_if_exists: bool,
    ) -> Result<(), FsError> {
        self.ensure_writable()?;
        if OrphanTracker::is_hidden_entry(src_dir, src_name)
            || OrphanTracker::is_hidden_entry(dst_dir, dst_name)
        {
            return Err(FsError::new(Errno::ENoent));
        }
        self.with_fs(|fs| {
            // If overwriting an open last-link file, park the replaced target
            // first so existing File handles remain valid per POSIX.
            if replace_if_exists {
                if let Ok(dst_ino) = fs.lookup_at(dst_dir, dst_name) {
                    let src_ino = fs.lookup_at(src_dir, src_name).map_err(map_ext4_error)?;
                    if src_ino != dst_ino {
                        if let Ok(dst_st) = fs.stat_ino(dst_ino) {
                            let mut orphans = self.orphans.borrow_mut();
                            if NodeKind::from_mode(dst_st.mode) != NodeKind::Directory
                                && dst_st.links_count <= 1
                                && orphans.is_open(dst_ino)
                            {
                                orphans.park_open_target(fs, dst_dir, dst_name, dst_ino)?;
                            }
                        }
                    }
                }
            }
            fs.apply_rename_at(src_dir, src_name, dst_dir, dst_name, replace_if_exists)
                .map_err(map_ext4_error)
        })?;
        self.invalidate_dir_cache(src_dir);
        self.invalidate_dir_cache(dst_dir);
        Ok(())
    }

    pub fn link_at(&self, target_ino: u32, dst_dir: u32, dst_name: &[u8]) -> Result<(), FsError> {
        self.ensure_writable()?;
        if OrphanTracker::is_hidden_entry(dst_dir, dst_name) {
            return Err(FsError::new(Errno::EExist));
        }
        self.with_fs(|fs| {
            let st = fs.stat_ino(target_ino).map_err(map_ext4_error)?;
            if NodeKind::from_mode(st.mode) == NodeKind::Directory {
                return Err(FsError::new(Errno::EPerm));
            }
            fs.apply_link_at(target_ino, dst_dir, dst_name)
                .map_err(map_ext4_error)
        })?;
        self.invalidate_dir_cache(dst_dir);
        Ok(())
    }

    pub fn symlink_at(&self, dir_ino: u32, name: &[u8], target: &[u8]) -> Result<u32, FsError> {
        self.ensure_writable()?;
        if OrphanTracker::is_hidden_entry(dir_ino, name) {
            return Err(FsError::new(Errno::EExist));
        }
        let ino = self.with_fs(|fs| {
            fs.apply_symlink_at(dir_ino, name, target)
                .map_err(map_ext4_error)
        })?;
        self.invalidate_dir_cache(dir_ino);
        Ok(ino)
    }

    pub fn read_link_ino(&self, ino: u32) -> Result<Vec<u8>, FsError> {
        self.with_fs(|fs| fs.read_link_ino(ino).map_err(map_ext4_error))
    }

    pub fn read_ino(&self, ino: u32, offset: u64, out: &mut [u8]) -> Result<usize, FsError> {
        if out.is_empty() {
            return Ok(0);
        }
        self.with_fs(|fs| fs.read_ino(ino, offset, out).map_err(map_ext4_error))
    }

    pub fn pwrite_ino(&self, ino: u32, offset: u64, data: &[u8]) -> Result<u64, FsError> {
        self.ensure_writable()?;
        if data.is_empty() {
            return Ok(0);
        }
        // `rust_fs_ext4::Ext4::apply_pwrite_ino` returns the resulting file
        // size rather than the byte count written; POSIX pwrite/write returns
        // the number of bytes written (`data.len()`).
        let _new_size = self.with_fs(|fs| {
            fs.apply_pwrite_ino(ino, offset, data)
                .map_err(map_ext4_error)
        })?;
        self.bump_content_generation(ino);
        Ok(data.len() as u64)
    }

    pub fn truncate_ino(&self, ino: u32, new_size: u64) -> Result<(), FsError> {
        self.ensure_writable()?;
        self.with_fs(|fs| {
            fs.apply_truncate_ino(ino, new_size)
                .map_err(map_ext4_error)
        })?;
        self.bump_content_generation(ino);
        Ok(())
    }

    pub fn allocate_ino(&self, ino: u32, offset: u64, length: u64) -> Result<(), FsError> {
        self.ensure_writable()?;
        if length == 0 {
            return Ok(());
        }
        let end = offset
            .checked_add(length)
            .ok_or_else(|| FsError::new(Errno::EFbig))?;
        self.with_fs(|fs| {
            let st = fs.stat_ino(ino).map_err(map_ext4_error)?;
            if NodeKind::from_mode(st.mode) == NodeKind::Directory {
                return Err(FsError::new(Errno::EIsDir));
            }
            let bs = u64::from(self.block_size);
            let first_blk = offset / bs;
            let last_blk = end.div_ceil(bs);
            let mut run_start: Option<u64> = None;
            for blk in first_blk..=last_blk {
                let mapped = if blk < last_blk {
                    fs.map_inode_logical(&st, blk)
                        .map_err(map_ext4_error)?
                        .is_some()
                } else {
                    true
                };
                if !mapped {
                    if run_start.is_none() {
                        run_start = Some(blk);
                    }
                } else if let Some(start) = run_start.take() {
                    let run_len = (blk - start) * bs;
                    fs.apply_fallocate_keep_size(ino, start * bs, run_len)
                        .map_err(map_ext4_error)?;
                }
            }
            if end > st.size {
                fs.apply_truncate_ino(ino, end).map_err(map_ext4_error)?;
            }
            Ok(())
        })?;
        self.bump_content_generation(ino);
        Ok(())
    }

    pub fn set_metadata_ino(&self, ino: u32, update: MetadataUpdateSpec) -> Result<(), FsError> {
        self.ensure_writable()?;
        let allowed = META_MASK_MODE
            | META_MASK_ATIME
            | META_MASK_MTIME
            | META_MASK_UID
            | META_MASK_GID;
        if (update.mask & !allowed) != 0 {
            return Err(FsError::new(Errno::EInval));
        }
        if update.mask == 0 {
            return Ok(());
        }
        self.with_fs(|fs| {
            let st = fs.stat_ino(ino).map_err(map_ext4_error)?;
            if (update.mask & META_MASK_MODE) != 0 {
                fs.apply_chmod_ino(ino, (update.mode & 0o7777) as u16)
                    .map_err(map_ext4_error)?;
            }
            if (update.mask & (META_MASK_UID | META_MASK_GID)) != 0 {
                let uid = if (update.mask & META_MASK_UID) != 0 {
                    update.uid
                } else {
                    st.uid
                };
                let gid = if (update.mask & META_MASK_GID) != 0 {
                    update.gid
                } else {
                    st.gid
                };
                fs.apply_chown_ino(ino, uid, gid).map_err(map_ext4_error)?;
            }
            if (update.mask & (META_MASK_ATIME | META_MASK_MTIME)) != 0 {
                let (atime_sec, atime_nsec) = if (update.mask & META_MASK_ATIME) != 0 {
                    if !(0..1_000_000_000).contains(&update.atime_nsec) {
                        return Err(FsError::new(Errno::EInval));
                    }
                    (update.atime_sec, update.atime_nsec as u32)
                } else {
                    (st.atime, st.atime_nsec)
                };
                let (mtime_sec, mtime_nsec) = if (update.mask & META_MASK_MTIME) != 0 {
                    if !(0..1_000_000_000).contains(&update.mtime_nsec) {
                        return Err(FsError::new(Errno::EInval));
                    }
                    (update.mtime_sec, update.mtime_nsec as u32)
                } else {
                    (st.mtime, st.mtime_nsec)
                };
                fs.apply_utimens_ino(ino, atime_sec, atime_nsec, mtime_sec, mtime_nsec)
                    .map_err(map_ext4_error)?;
            }
            Ok(())
        })
    }

    /// Flush metadata/journal and issue a hardware `BlockDevice.flush()`.
    pub fn sync(&self) -> Result<(), FsError> {
        self.with_fs(|fs| fs.flush().map_err(map_ext4_error))?;
        self.adapter.sync_hardware().map_err(map_ext4_error)
    }

    /// Trim caches in response to memory pressure.
    pub fn trim_caches(&self, critical: bool) -> (usize, usize) {
        let ra_freed = self.adapter.clear_read_ahead();
        let dir_entries = self.dir_cache.borrow().len();
        self.dir_cache.borrow_mut().clear();
        if critical {
            let _ = self.with_fs(|fs| {
                let _ = fs.flush();
                Ok(())
            });
        }
        (ra_freed, dir_entries)
    }

    /// Cleanly unmount: remove empty `/.naos-orphan`, write `EXT4_VALID_FS`
    /// via `Filesystem::finish()`, and issue a final hardware flush.
    pub fn shutdown(&self) -> Result<(), FsError> {
        let Some(fs) = self.fs.borrow_mut().take() else {
            return Ok(());
        };
        if !self.adapter.is_read_only() {
            let _ = self.orphans.borrow_mut().cleanup_empty_orphan_dir(&fs);
        }
        let res = fs.finish().map_err(map_ext4_error);
        let flush_res = self.adapter.sync_hardware().map_err(map_ext4_error);
        res.and(flush_res)
    }

    pub fn statfs(&self) -> Result<(u64, u64, u64, u64, u64), FsError> {
        self.with_fs(|fs| {
            let block_size = 1024u64 << fs.sb.log_block_size;
            Ok((
                block_size,
                fs.sb.blocks_count,
                fs.sb.free_blocks_count,
                u64::from(fs.sb.inodes_count),
                u64::from(fs.sb.free_inodes_count),
            ))
        })
    }

    /// Split a path relative to `base_ino` into `(parent_ino, final_name)`,
    /// following symlinks in intermediate parent components.
    pub fn resolve_parent(&self, base_ino: u32, path: &str) -> Result<(u32, String), FsError> {
        let start = if path.starts_with('/') {
            ROOT_INO
        } else {
            base_ino
        };
        let trimmed = path.trim_matches('/');
        if trimmed.is_empty() {
            return Err(FsError::new(Errno::EInval));
        }
        let mut parts: Vec<&str> = trimmed.split('/').filter(|p| !p.is_empty()).collect();
        let leaf = parts.pop().ok_or_else(|| FsError::new(Errno::EInval))?;
        if leaf == "." || leaf == ".." {
            return Err(FsError::new(Errno::EInval));
        }
        let parent_ino = if parts.is_empty() {
            start
        } else {
            self.resolve_path(start, &parts.join("/"), true)?
        };
        Ok((parent_ino, String::from(leaf)))
    }
}

impl<D: BlockClient> Drop for Ext4Worker<D> {
    fn drop(&mut self) {
        if let Some(fs) = self.fs.borrow_mut().take() {
            if !self.adapter.is_read_only() {
                let _ = self.orphans.borrow_mut().cleanup_empty_orphan_dir(&fs);
            }
            let _ = fs.finish();
            let _ = self.adapter.sync_hardware();
        }
    }
}
