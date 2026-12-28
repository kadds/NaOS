//! Host integration and contract tests for `ext4d`
//! (doc/USERSPACE_EXT4_ADR.md §8.1).

use std::fs::OpenOptions;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use ext4d::block::{FileBlockDevice, RamBlockDevice};
use ext4d::block_adapter::SyncMode;
use ext4d::errno::Errno;
use ext4d::partition::{
    PartitionError, parse_gpt_linux_partitions, parse_mbr_linux_partitions, probe_ext4_superblock,
};
use ext4d::worker::{
    DEFAULT_CACHE_BLOCKS, Ext4Worker, META_MASK_ATIME, META_MASK_GID, META_MASK_MODE,
    META_MASK_MTIME, META_MASK_UID, MetadataUpdateSpec, NodeKind, ROOT_INO,
};

static NEXT_IMG_ID: AtomicU64 = AtomicU64::new(1);

struct TempExt4Image {
    path: PathBuf,
    size_bytes: u64,
}

impl TempExt4Image {
    fn create(size_mib: u64, label: &str, block_size: u32) -> Self {
        let id = NEXT_IMG_ID.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let path = std::env::temp_dir().join(format!("naos-ext4d-test-{pid}-{id}.img"));
        let size_bytes = size_mib * 1024 * 1024;
        let file = OpenOptions::new()
            .create(true)
            .truncate(true)
            .read(true)
            .write(true)
            .open(&path)
            .expect("create temp image");
        file.set_len(size_bytes).expect("set temp image length");
        drop(file);

        let status = Command::new("mkfs.ext4")
            .args([
                "-F",
                "-q",
                "-b",
                &block_size.to_string(),
                "-L",
                label,
                path.to_str().unwrap(),
            ])
            .status()
            .expect("run mkfs.ext4");
        assert!(status.success(), "mkfs.ext4 failed");
        Self { path, size_bytes }
    }

    fn assert_e2fsck_clean(&self) {
        let out = Command::new("e2fsck")
            .args(["-fn", self.path.to_str().unwrap()])
            .output()
            .expect("run e2fsck");
        assert!(
            out.status.success(),
            "e2fsck -fn failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        );
    }
}

impl Drop for TempExt4Image {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

#[test]
fn posix_matrix_and_e2fsck_clean() {
    let img = TempExt4Image::create(32, "NAOS_TEST", 4096);
    {
        let dev = FileBlockDevice::open(&img.path, false).expect("open image");
        let worker = Ext4Worker::mount(
            dev,
            0,
            img.size_bytes,
            false,
            SyncMode::Relaxed,
            DEFAULT_CACHE_BLOCKS,
        )
        .expect("mount ext4");

        let dir_a = worker
            .mkdir_at(ROOT_INO, b"dir_a", 0o755, 0, 0)
            .expect("mkdir dir_a");
        let dir_b = worker
            .mkdir_at(ROOT_INO, b"dir_b", 0o750, 1000, 1000)
            .expect("mkdir dir_b");
        let dir_b_st = worker.stat_ino(dir_b).expect("stat dir_b");
        assert_eq!(dir_b_st.kind, NodeKind::Directory);
        assert_eq!(dir_b_st.uid, 1000);
        assert_eq!(dir_b_st.gid, 1000);

        let f1 = worker
            .create_at(dir_a, b"hello.txt", 0o644, 500, 500)
            .expect("create hello.txt");
        let payload = b"NaOS ext4d POSIX contract payload!\n";
        assert_eq!(
            worker.pwrite_ino(f1, 0, payload).expect("pwrite") as usize,
            payload.len()
        );
        let mut rbuf = vec![0u8; payload.len()];
        assert_eq!(
            worker.read_ino(f1, 0, &mut rbuf).expect("read"),
            payload.len()
        );
        assert_eq!(&rbuf, payload);

        // Metadata update: mode + uid + gid + nanosecond timestamps
        worker
            .set_metadata_ino(
                f1,
                MetadataUpdateSpec {
                    mask: META_MASK_MODE
                        | META_MASK_UID
                        | META_MASK_GID
                        | META_MASK_ATIME
                        | META_MASK_MTIME,
                    mode: 0o600,
                    uid: 1001,
                    gid: 1002,
                    atime_sec: 1_700_000_000,
                    atime_nsec: 123_456_789,
                    mtime_sec: 1_700_000_001,
                    mtime_nsec: 987_654_321,
                },
            )
            .expect("set_metadata");
        let st = worker.stat_ino(f1).expect("stat f1");
        assert_eq!(st.mode & 0o7777, 0o600);
        assert_eq!(st.uid, 1001);
        assert_eq!(st.gid, 1002);
        assert_eq!(st.links, 1);

        // Hard link across directories + directory hard-link rejection
        worker
            .link_at(f1, dir_b, b"hardlink.txt")
            .expect("link_at");
        assert_eq!(worker.stat_ino(f1).unwrap().links, 2);
        assert_eq!(
            worker.link_at(dir_a, dir_b, b"bad_dir_link").unwrap_err().errno,
            Errno::EPerm
        );

        // Short fast symlink + long block symlink
        let sym_short = worker
            .symlink_at(ROOT_INO, b"sym_short", b"dir_a/hello.txt")
            .expect("symlink short");
        assert_eq!(worker.read_link_ino(sym_short).unwrap(), b"dir_a/hello.txt");
        let long_target = vec![b'a'; 120];
        let sym_long = worker
            .symlink_at(ROOT_INO, b"sym_long", &long_target)
            .expect("symlink long");
        assert_eq!(worker.read_link_ino(sym_long).unwrap(), long_target);

        // Allocate + truncate grow/shrink
        worker.allocate_ino(f1, 0, 12288).expect("allocate");
        assert_eq!(worker.stat_ino(f1).unwrap().size, 12288);
        worker
            .truncate_ino(f1, payload.len() as u64)
            .expect("truncate shrink");
        assert_eq!(worker.stat_ino(f1).unwrap().size, payload.len() as u64);

        // Rename across directories preserves stable inode number
        worker
            .rename_at(dir_a, b"hello.txt", dir_b, b"moved.txt", false)
            .expect("rename_at");
        assert_eq!(worker.lookup_at(dir_b, b"moved.txt").unwrap(), f1);

        // Unlink hardlink, rmdir empty dir_a
        worker
            .unlink_at(dir_b, b"hardlink.txt")
            .expect("unlink hardlink");
        assert_eq!(worker.stat_ino(f1).unwrap().links, 1);
        worker.rmdir_at(ROOT_INO, b"dir_a").expect("rmdir dir_a");

        // Directory listing
        let entries = worker.read_dir_ino(dir_b).expect("read_dir_ino");
        assert!(entries.iter().any(|e| e.name == b"moved.txt"));

        worker.sync().expect("sync");
        worker.shutdown().expect("shutdown");
    }
    img.assert_e2fsck_clean();
}

#[test]
fn open_but_unlinked_and_crash_orphan_cleanup() {
    let img = TempExt4Image::create(32, "NAOS_ORPH", 4096);
    {
        let dev = FileBlockDevice::open(&img.path, false).expect("open");
        let worker = Ext4Worker::mount(
            dev,
            0,
            img.size_bytes,
            false,
            SyncMode::Relaxed,
            DEFAULT_CACHE_BLOCKS,
        )
        .expect("mount");

        let f = worker
            .create_at(ROOT_INO, b"temp.dat", 0o644, 0, 0)
            .expect("create");
        worker.acquire_open(f);
        worker.pwrite_ino(f, 0, b"initial").expect("write 1");

        // Unlink while open: path disappears, hidden dir not visible, handle stays live.
        worker.unlink_at(ROOT_INO, b"temp.dat").expect("unlink");
        assert_eq!(
            worker.lookup_at(ROOT_INO, b"temp.dat").unwrap_err().errno,
            Errno::ENoent
        );
        assert_eq!(
            worker
                .lookup_at(ROOT_INO, b".naos-orphan")
                .unwrap_err()
                .errno,
            Errno::ENoent
        );
        let root_entries = worker.read_dir_ino(ROOT_INO).expect("list root");
        assert!(!root_entries.iter().any(|e| e.name == b".naos-orphan"));

        // Stat reports links == 0; read/write continue to work.
        assert_eq!(worker.stat_ino(f).unwrap().links, 0);
        worker.pwrite_ino(f, 7, b"-appended").expect("write 2");
        let mut buf = [0u8; 16];
        let n = worker.read_ino(f, 0, &mut buf).expect("read back");
        assert_eq!(&buf[..n], b"initial-appended");

        // Closing final handle reclaims the parked orphan entry.
        assert!(worker.release_open(f).expect("release_open"));
        worker.shutdown().expect("shutdown");
    }
    img.assert_e2fsck_clean();
}

#[test]
fn read_ahead_coalescing_and_sync_mode_policy() {
    let img = TempExt4Image::create(64, "NAOS_PERF", 4096);
    let dev = FileBlockDevice::open(&img.path, false).expect("open");
    {
        let worker = Ext4Worker::mount(
            dev.clone(),
            0,
            img.size_bytes,
            false,
            SyncMode::Relaxed,
            DEFAULT_CACHE_BLOCKS,
        )
        .expect("mount");

        // In Relaxed mode, normal writes must NOT spam hardware flushes.
        dev.reset_counters();
        let big = worker
            .create_at(ROOT_INO, b"big.bin", 0o644, 0, 0)
            .expect("create big");
        let chunk = vec![0x5Au8; 65536];
        for i in 0..32u64 {
            worker.pwrite_ino(big, i * 65536, &chunk).expect("pwrite");
        }
        assert_eq!(
            dev.counters().flushes,
            0,
            "Relaxed mode should defer hardware flush until explicit sync"
        );
        worker.sync().expect("explicit sync");
        assert_eq!(dev.counters().flushes, 1);

        // Sequential 2 MiB read: 512 x 4 KiB blocks should coalesce via 64 KiB
        // read-ahead into far fewer than 512 backend reads.
        worker.trim_caches(false);
        dev.reset_counters();
        let mut rbuf = vec![0u8; 65536];
        for i in 0..32u64 {
            let n = worker.read_ino(big, i * 65536, &mut rbuf).expect("read");
            assert_eq!(n, 65536);
            assert!(rbuf.iter().all(|&b| b == 0x5A));
        }
        let reads = dev.counters().reads;
        assert!(
            reads <= 64,
            "expected 64 KiB read-ahead to coalesce 512 block reads, got {reads}"
        );
        worker.shutdown().expect("shutdown");
    }
    img.assert_e2fsck_clean();
}

#[test]
fn read_only_mount_performs_zero_writes() {
    let img = TempExt4Image::create(16, "NAOS_RO", 4096);
    {
        let dev = FileBlockDevice::open(&img.path, false).expect("open rw");
        let worker = Ext4Worker::mount(
            dev,
            0,
            img.size_bytes,
            false,
            SyncMode::Strict,
            DEFAULT_CACHE_BLOCKS,
        )
        .expect("mount rw");
        let f = worker
            .create_at(ROOT_INO, b"readme.txt", 0o644, 0, 0)
            .expect("create");
        worker.pwrite_ino(f, 0, b"readonly-data").expect("write");
        worker.shutdown().expect("shutdown");
    }

    let bytes = std::fs::read(&img.path).expect("read image");
    let ram = RamBlockDevice::from_bytes(bytes, 512, true);
    let worker = Ext4Worker::mount(
        ram.clone(),
        0,
        img.size_bytes,
        true,
        SyncMode::Strict,
        DEFAULT_CACHE_BLOCKS,
    )
    .expect("mount ro");

    let f = worker.lookup_at(ROOT_INO, b"readme.txt").expect("lookup");
    let mut buf = [0u8; 13];
    let n = worker.read_ino(f, 0, &mut buf).expect("read");
    assert_eq!(&buf[..n], b"readonly-data");
    assert_eq!(
        worker
            .create_at(ROOT_INO, b"fail.txt", 0o644, 0, 0)
            .unwrap_err()
            .errno,
        Errno::ERofs
    );
    worker.shutdown().expect("shutdown ro");
    assert_eq!(ram.counters().writes, 0);
    assert_eq!(ram.counters().flushes, 0);
}

#[test]
fn partition_and_superblock_probing() {
    let img = TempExt4Image::create(16, "MY_EXT4_VOL", 4096);
    let bytes = std::fs::read(&img.path).expect("read image");
    let sb = probe_ext4_superblock(&bytes[1024..2048]).expect("probe superblock");
    assert_eq!(sb.label, "MY_EXT4_VOL");
    assert_eq!(sb.block_size, 4096);
    assert_eq!(sb.uuid_string.len(), 36);

    // Build synthetic MBR with p1 FAT32 (0x0c) and p2 Linux (0x83).
    let mut mbr = [0u8; 512];
    mbr[510] = 0x55;
    mbr[511] = 0xaa;
    // p1: FAT32 at LBA 2048, 4096 sectors
    mbr[446 + 4] = 0x0c;
    mbr[446 + 8..446 + 12].copy_from_slice(&2048u32.to_le_bytes());
    mbr[446 + 12..446 + 16].copy_from_slice(&4096u32.to_le_bytes());
    // p2: Linux 0x83 at LBA 6144, 32768 sectors
    mbr[462 + 4] = 0x83;
    mbr[462 + 8..462 + 12].copy_from_slice(&6144u32.to_le_bytes());
    mbr[462 + 12..462 + 16].copy_from_slice(&32768u32.to_le_bytes());

    let parts = parse_mbr_linux_partitions(&mbr, 100_000).expect("parse mbr");
    assert_eq!(parts.len(), 1);
    assert_eq!(parts[0].index, 2);
    assert_eq!(parts[0].start_lba, 6144);
    assert_eq!(parts[0].sector_count, 32768);

    // Overlapping partitions must be rejected.
    mbr[462 + 8..462 + 12].copy_from_slice(&4096u32.to_le_bytes());
    assert_eq!(
        parse_mbr_linux_partitions(&mbr, 100_000).unwrap_err(),
        PartitionError::OverlappingPartitions
    );

    // Synthetic GPT header + Linux FS entry.
    let mut hdr = [0u8; 512];
    hdr[0..8].copy_from_slice(b"EFI PART");
    hdr[80..84].copy_from_slice(&4u32.to_le_bytes());
    hdr[84..88].copy_from_slice(&128u32.to_le_bytes());
    let mut entries = vec![0u8; 512];
    let linux_guid: [u8; 16] = [
        0xaf, 0x3d, 0xc6, 0x0f, 0x83, 0x84, 0x72, 0x47, 0x8e, 0x79, 0x3d, 0x69, 0xd8, 0x47, 0x7d,
        0xe4,
    ];
    entries[0..16].copy_from_slice(&linux_guid);
    entries[32..40].copy_from_slice(&2048u64.to_le_bytes());
    entries[40..48].copy_from_slice(&67583u64.to_le_bytes());
    let gpt_parts = parse_gpt_linux_partitions(&hdr, &entries, 100_000).expect("parse gpt");
    assert_eq!(gpt_parts.len(), 1);
    assert_eq!(gpt_parts[0].start_lba, 2048);
    assert_eq!(gpt_parts[0].sector_count, 65536);
}
