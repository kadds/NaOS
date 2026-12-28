//! Open-handle reference tracking and `/.naos-orphan` deferred reclamation
//! (USERSPACE_EXT4_ADR §5.3).
//!
//! `rust-fs-ext4`'s `apply_unlink_at` immediately frees an inode's data blocks
//! when its link count hits zero. To preserve POSIX open-but-unlinked
//! semantics (an open `File` descriptor remains readable/writable/fstat-able
//! after its last directory entry is removed until the final handle closes),
//! `OrphanTracker` moves open last-link targets into a hidden `/.naos-orphan`
//! directory and unlinks them only when the last open reference drops.

use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use fs_ext4::Filesystem;

use crate::errno::{FsError, map_ext4_error};

/// Internal hidden directory at the mount root used to hold open-but-unlinked
/// inodes until their final descriptor closes.
pub const ORPHAN_DIR_NAME: &[u8] = b".naos-orphan";
const ROOT_INO: u32 = 2;

#[derive(Default)]
pub struct OrphanTracker {
    /// Active open file descriptor counts per inode.
    open_counts: BTreeMap<u32, usize>,
    /// Inodes currently parked inside `/.naos-orphan`, mapped to their entry name.
    parked: BTreeMap<u32, String>,
    /// Cached inode number of `/.naos-orphan`, if it exists on disk.
    orphan_dir_ino: Option<u32>,
    next_seq: u64,
}

impl OrphanTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record an open descriptor on `ino`.
    pub fn acquire_open(&mut self, ino: u32) {
        *self.open_counts.entry(ino).or_insert(0) += 1;
    }

    /// True if any open descriptor currently references `ino`.
    pub fn is_open(&self, ino: u32) -> bool {
        self.open_counts.get(&ino).copied().unwrap_or(0) > 0
    }

    /// True if `ino` is parked in `/.naos-orphan` (so `stat` must report
    /// `st_nlink == 0` to POSIX callers).
    pub fn is_parked(&self, ino: u32) -> bool {
        self.parked.contains_key(&ino)
    }

    /// True if `ino` is the internal `/.naos-orphan` directory itself.
    pub fn is_orphan_dir(&self, ino: u32) -> bool {
        self.orphan_dir_ino == Some(ino)
    }

    /// Returns true if `(parent_ino, name)` names the hidden orphan directory.
    pub fn is_hidden_entry(parent_ino: u32, name: &[u8]) -> bool {
        parent_ino == ROOT_INO && name == ORPHAN_DIR_NAME
    }

    /// Recover on writable mount: if `/.naos-orphan` exists from a previous
    /// unclean shutdown, unlink every entry left inside it.
    pub fn recover_on_mount(&mut self, fs: &Filesystem) -> Result<usize, FsError> {
        let orphan_ino = match fs.lookup_at(ROOT_INO, ORPHAN_DIR_NAME) {
            Ok(ino) => ino,
            Err(fs_ext4::Error::NotFound) => return Ok(0),
            Err(err) => return Err(map_ext4_error(err)),
        };
        self.orphan_dir_ino = Some(orphan_ino);
        let entries = fs.read_dir_ino(orphan_ino).map_err(map_ext4_error)?;
        let mut cleaned = 0usize;
        for entry in entries {
            if entry.name == b"." || entry.name == b".." {
                continue;
            }
            fs.apply_unlink_at(orphan_ino, &entry.name)
                .map_err(map_ext4_error)?;
            cleaned += 1;
        }
        Ok(cleaned)
    }

    /// Ensure `/.naos-orphan` exists and return its inode number.
    fn ensure_orphan_dir(&mut self, fs: &Filesystem) -> Result<u32, FsError> {
        if let Some(ino) = self.orphan_dir_ino {
            return Ok(ino);
        }
        let ino = match fs.lookup_at(ROOT_INO, ORPHAN_DIR_NAME) {
            Ok(ino) => ino,
            Err(fs_ext4::Error::NotFound) => fs
                .apply_mkdir_at(ROOT_INO, ORPHAN_DIR_NAME, 0o700)
                .map_err(map_ext4_error)?,
            Err(err) => return Err(map_ext4_error(err)),
        };
        self.orphan_dir_ino = Some(ino);
        Ok(ino)
    }

    /// Park an open last-link file `(dir_ino, name)` with inode `target_ino`
    /// into `/.naos-orphan` instead of freeing it immediately.
    pub fn park_open_target(
        &mut self,
        fs: &Filesystem,
        dir_ino: u32,
        name: &[u8],
        target_ino: u32,
    ) -> Result<(), FsError> {
        let orphan_dir = self.ensure_orphan_dir(fs)?;
        self.next_seq = self.next_seq.wrapping_add(1);
        let parked_name = format!("{target_ino}-{}", self.next_seq);
        fs.apply_rename_at(dir_ino, name, orphan_dir, parked_name.as_bytes(), true)
            .map_err(map_ext4_error)?;
        self.parked.insert(target_ino, parked_name);
        Ok(())
    }

    /// Release one open descriptor on `ino`. If this was the last reference
    /// and the inode was parked in `/.naos-orphan`, unlink it now to reclaim
    /// its disk blocks and inode slot.
    pub fn release_open(&mut self, fs: &Filesystem, ino: u32) -> Result<bool, FsError> {
        let Some(count) = self.open_counts.get_mut(&ino) else {
            return Ok(false);
        };
        if *count > 1 {
            *count -= 1;
            return Ok(false);
        }
        self.open_counts.remove(&ino);
        let Some(parked_name) = self.parked.remove(&ino) else {
            return Ok(false);
        };
        if let Some(orphan_dir) = self.orphan_dir_ino {
            fs.apply_unlink_at(orphan_dir, parked_name.as_bytes())
                .map_err(map_ext4_error)?;
            return Ok(true);
        }
        Ok(false)
    }

    /// Remove the empty `/.naos-orphan` directory on clean unmount if nothing
    /// remains parked.
    pub fn cleanup_empty_orphan_dir(&mut self, fs: &Filesystem) -> Result<(), FsError> {
        if !self.parked.is_empty() {
            return Ok(());
        }
        if let Some(orphan_dir) = self.orphan_dir_ino {
            let entries: Vec<_> = fs
                .read_dir_ino(orphan_dir)
                .map_err(map_ext4_error)?
                .into_iter()
                .filter(|e| e.name != b"." && e.name != b"..")
                .collect();
            if entries.is_empty() {
                let _ = fs.apply_rmdir_at(ROOT_INO, ORPHAN_DIR_NAME);
                self.orphan_dir_ino = None;
            }
        }
        Ok(())
    }
}
