//! ext4d: the NaOS userspace ext2/ext3/ext4 filesystem worker
//! (doc/USERSPACE_EXT4_ADR.md).
//!
//! Layering (bottom-up):
//! - [`block`]: `BlockClient` seam plus host `RamBlockDevice` / `FileBlockDevice`.
//! - [`partition`]: MBR (`0x83`), GPT (Linux Filesystem Data), and raw ext4
//!   superblock probing (UUID / label / partition selection).
//! - [`block_adapter`]: bridges `BlockClient` + partition window to
//!   `fs_ext4::block_io::BlockDevice`, adding a 64 KiB read-ahead cache,
//!   `relaxed`/`strict` flush policy, and backend I/O metrics.
//! - [`orphan`]: open-handle reference counting and `/.naos-orphan` deferred
//!   reclamation for POSIX open-but-unlinked semantics.
//! - [`worker`]: `Ext4Worker` wrapping `fs_ext4::Filesystem` with full POSIX
//!   metadata, hard links, symlinks, truncate/allocate, and directory caching.
//! - [`core`]: transport-neutral `Ext4Service` (open descriptions, BSD flock,
//!   and stat conversion).
//! - [`mount_control`]: NaOS `MountControl` / `Directory` / `File` protocol server.

extern crate alloc;

pub mod block;
pub mod block_adapter;
pub mod core;
pub mod errno;
pub mod mount_control;
pub(crate) mod namespace_binding;
pub mod orphan;
pub mod partition;
pub mod worker;
