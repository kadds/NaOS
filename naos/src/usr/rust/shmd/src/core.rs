//! Transport-independent shared-memory registry.

use std::collections::BTreeMap;

pub const O_RDONLY: u32 = 0o0;
pub const O_WRONLY: u32 = 0o1;
pub const O_RDWR: u32 = 0o2;
pub const O_ACCMODE: u32 = 0o3;
pub const O_CREAT: u32 = 0o100;
pub const O_EXCL: u32 = 0o200;
pub const O_TRUNC: u32 = 0o1000;

pub const ENOENT: i64 = -2;
pub const EINTR: i64 = -4;
pub const EIO: i64 = -5;
pub const EACCES: i64 = -13;
pub const EEXIST: i64 = -17;
pub const EINVAL: i64 = -22;
pub const ENOSPC: i64 = -28;
pub const ENOMEM: i64 = -12;
pub const EMFILE: i64 = -24;

pub const MAX_NAME_BYTES: usize = 255;
pub const DEFAULT_MAX_OBJECTS: usize = 256;
pub const DEFAULT_MAX_OBJECT_BYTES: u64 = 64 * 1024 * 1024;
pub const DEFAULT_MAX_TOTAL_BYTES: u64 = 128 * 1024 * 1024;

/// Backing storage shared by all opens of one named object. The kernel
/// implementation wraps a MemoryObject capability; host tests use an
/// in-memory vector behind a mutex.
pub trait SharedRegion: Sized {
    fn create(size: u64) -> Result<Self, i64>;
    fn resize(&self, size: u64) -> Result<(), i64>;
    fn size(&self) -> u64;
    /// Return a duplicate capability without memory_object_write.
    fn read_only(&self) -> Result<Self, i64>;
    /// Return a duplicate capability with write rights when the object was
    /// created writable.
    fn duplicate(&self) -> Result<Self, i64>;
}

pub fn normalize_name(raw: &[u8]) -> Result<String, i64> {
    let raw = match raw.iter().position(|byte| *byte == 0) {
        Some(index) => &raw[..index],
        None => raw,
    };
    let name = if let Some(rest) = raw.strip_prefix(b"/") {
        rest
    } else {
        raw
    };
    if name.is_empty() || name.len() > MAX_NAME_BYTES {
        return Err(EINVAL);
    }
    if name.iter().any(|byte| *byte == b'/' || *byte == 0) {
        return Err(EINVAL);
    }
    if name == b"." || name == b".." {
        return Err(EINVAL);
    }
    core::str::from_utf8(name).map(str::to_owned).map_err(|_| EINVAL)
}

#[derive(Clone, Debug)]
pub struct Quota {
    pub max_objects: usize,
    pub max_object_bytes: u64,
    pub max_total_bytes: u64,
}

impl Default for Quota {
    fn default() -> Self {
        Self {
            max_objects: DEFAULT_MAX_OBJECTS,
            max_object_bytes: DEFAULT_MAX_OBJECT_BYTES,
            max_total_bytes: DEFAULT_MAX_TOTAL_BYTES,
        }
    }
}

struct Entry<R> {
    region: R,
    uid: u32,
    gid: u32,
    mode: u32,
    writable: bool,
}

#[derive(Debug)]
pub struct OpenResult<R> {
    pub object: R,
    pub size: u64,
}

pub struct SharedMemoryManager<R: SharedRegion> {
    entries: BTreeMap<String, Entry<R>>,
    quota: Quota,
}

impl<R: SharedRegion> SharedMemoryManager<R> {
    pub fn new(quota: Quota) -> Self {
        Self {
            entries: BTreeMap::new(),
            quota,
        }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn total_bytes(&self) -> u64 {
        self.entries
            .values()
            .fold(0_u64, |total, entry| total.saturating_add(entry.region.size()))
    }

    pub fn size(&self, name: &[u8]) -> Result<u64, i64> {
        let name = normalize_name(name)?;
        self.entries
            .get(&name)
            .map(|entry| entry.region.size())
            .ok_or(ENOENT)
    }

    pub fn resize(&mut self, name: &[u8], new_size: u64) -> Result<u64, i64> {
        let name = normalize_name(name)?;
        if new_size > self.quota.max_object_bytes {
            return Err(ENOSPC);
        }
        let entry = self.entries.get(&name).ok_or(ENOENT)?;
        if !entry.writable {
            return Err(EACCES);
        }
        let old_size = entry.region.size();
        let total_without = self.total_bytes().saturating_sub(old_size);
        if total_without.saturating_add(new_size) > self.quota.max_total_bytes {
            return Err(ENOSPC);
        }
        entry.region.resize(new_size)?;
        Ok(new_size)
    }

    pub fn open(&mut self, raw_name: &[u8], flags: u32, mode: u32) -> Result<OpenResult<R>, i64> {
        self.open_with_cred(raw_name, flags, mode, &naos_dac::Credentials::root())
    }

    pub fn open_with_cred(
        &mut self,
        raw_name: &[u8],
        flags: u32,
        mode: u32,
        cred: &naos_dac::Credentials,
    ) -> Result<OpenResult<R>, i64> {
        let name = normalize_name(raw_name)?;
        let access = flags & O_ACCMODE;
        if access != O_RDONLY && access != O_RDWR {
            return Err(EACCES);
        }
        if (flags & !(O_ACCMODE | O_CREAT | O_EXCL | O_TRUNC)) != 0 {
            return Err(EINVAL);
        }
        let writable = access == O_RDWR;

        let total_bytes = self.total_bytes();
        if let Some(entry) = self.entries.get_mut(&name) {
            if (flags & O_CREAT) != 0 && (flags & O_EXCL) != 0 {
                return Err(EEXIST);
            }
            let perms = naos_dac::NodePerms::new(entry.uid, entry.gid, entry.mode, false);
            naos_dac::check_open(cred, &perms, true, writable, false, 0)
                .map_err(|e| e as i64)?;
            if (flags & O_TRUNC) != 0 {
                if !writable || !entry.writable {
                    return Err(EACCES);
                }
                let old_size = entry.region.size();
                let total_without = total_bytes.saturating_sub(old_size);
                if total_without > self.quota.max_total_bytes {
                    return Err(ENOSPC);
                }
                entry.region.resize(0)?;
            }
            let size = entry.region.size();
            let object = if writable {
                if !entry.writable {
                    return Err(EACCES);
                }
                entry.region.duplicate()?
            } else {
                entry.region.read_only()?
            };
            return Ok(OpenResult { object, size });
        }

        if (flags & O_CREAT) == 0 {
            return Err(ENOENT);
        }
        if self.entries.len() >= self.quota.max_objects {
            return Err(ENOSPC);
        }
        if total_bytes > self.quota.max_total_bytes {
            return Err(ENOSPC);
        }
        let region = R::create(0).map_err(|_| ENOMEM)?;
        let object = if writable {
            region.duplicate()?
        } else {
            region.read_only()?
        };
        self.entries.insert(
            name,
            Entry {
                region,
                uid: cred.euid,
                gid: cred.egid,
                mode: if mode == 0 { 0o666 } else { mode & 0o777 },
                writable,
            },
        );
        Ok(OpenResult { object, size: 0 })
    }

    pub fn unlink(&mut self, raw_name: &[u8]) -> Result<(), i64> {
        let name = normalize_name(raw_name)?;
        self.entries.remove(&name).map(|_| ()).ok_or(ENOENT)
    }

    pub fn unlink_with_cred(
        &mut self,
        raw_name: &[u8],
        cred: &naos_dac::Credentials,
    ) -> Result<(), i64> {
        let name = normalize_name(raw_name)?;
        let Some(entry) = self.entries.get(&name) else {
            return Err(ENOENT);
        };
        if cred.euid != 0 && cred.euid != entry.uid {
            return Err(EACCES);
        }
        self.entries.remove(&name);
        Ok(())
    }

    /// Creator/cleanup check used by the daemon after an unlinked object has
    /// no open capabilities left (the backing is already released by Drop).
    pub fn trim_empty(&mut self) {
        self.entries.retain(|_, entry| entry.region.size() != 0);
    }

    pub fn object_mode(&self, raw_name: &[u8]) -> Result<u32, i64> {
        let name = normalize_name(raw_name)?;
        self.entries.get(&name).map(|entry| entry.mode).ok_or(ENOENT)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Debug)]
    struct TestRegion {
        bytes: Arc<Mutex<Vec<u8>>>,
        writable: bool,
    }

    impl SharedRegion for TestRegion {
        fn create(size: u64) -> Result<Self, i64> {
            let bytes = usize::try_from(size).map_err(|_| ENOMEM)?;
            Ok(Self {
                bytes: Arc::new(Mutex::new(vec![0; bytes])),
                writable: true,
            })
        }

        fn resize(&self, size: u64) -> Result<(), i64> {
            if !self.writable {
                return Err(EACCES);
            }
            let size = usize::try_from(size).map_err(|_| ENOMEM)?;
            self.bytes.lock().unwrap().resize(size, 0);
            Ok(())
        }

        fn size(&self) -> u64 {
            self.bytes.lock().unwrap().len() as u64
        }

        fn read_only(&self) -> Result<Self, i64> {
            Ok(Self {
                bytes: self.bytes.clone(),
                writable: false,
            })
        }

        fn duplicate(&self) -> Result<Self, i64> {
            Ok(self.clone())
        }
    }

    #[test]
    fn name_normalization_enforces_posix_rules() {
        assert_eq!(normalize_name(b"/shm0"), Ok("shm0".into()));
        assert_eq!(normalize_name(b"shm0"), Ok("shm0".into()));
        assert_eq!(normalize_name(b"shm0\0junk"), Ok("shm0".into()));
        assert_eq!(normalize_name(b""), Err(EINVAL));
        assert_eq!(normalize_name(b"/"), Err(EINVAL));
        assert_eq!(normalize_name(b"//"), Err(EINVAL));
        assert_eq!(normalize_name(b"a/b"), Err(EINVAL));
        assert_eq!(normalize_name(b"."), Err(EINVAL));
        assert_eq!(normalize_name(b".."), Err(EINVAL));
        let long = vec![b'a'; MAX_NAME_BYTES + 1];
        assert_eq!(normalize_name(&long), Err(EINVAL));
    }

    #[test]
    fn create_truncate_unlink_cycle_shares_the_same_region() {
        let mut manager = SharedMemoryManager::<TestRegion>::new(Quota::default());
        let first = manager
            .open(b"/example", O_RDWR | O_CREAT | O_EXCL, 0o600)
            .unwrap();
        assert_eq!(first.size, 0);
        assert_eq!(manager.len(), 1);
        assert_eq!(manager.object_mode(b"example"), Ok(0o600));

        assert_eq!(
            manager.open(b"example", O_RDWR | O_CREAT | O_EXCL, 0o600).unwrap_err(),
            EEXIST
        );
        manager.resize(b"example", 4096).unwrap();
        let second = manager.open(b"example", O_RDWR, 0).unwrap();
        assert_eq!(second.size, 4096);
        second.object.resize(8192).unwrap();
        assert_eq!(manager.size(b"example"), Ok(8192));
        assert_eq!(manager.total_bytes(), 8192);
        second.object.bytes.lock().unwrap()[0] = 0x5a;
        assert_eq!(first.object.bytes.lock().unwrap()[0], 0x5a);

        manager.unlink(b"example").unwrap();
        assert_eq!(manager.unlink(b"example"), Err(ENOENT));
        assert_eq!(manager.open(b"example", O_RDWR, 0).unwrap_err(), ENOENT);
        assert_eq!(first.object.bytes.lock().unwrap()[0], 0x5a);
    }

    #[test]
    fn read_only_open_strips_write_access() {
        let mut manager = SharedMemoryManager::<TestRegion>::new(Quota::default());
        manager.open(b"ro", O_RDWR | O_CREAT, 0o600).unwrap();
        manager.resize(b"ro", 64).unwrap();
        let readonly = manager.open(b"ro", O_RDONLY, 0).unwrap();
        assert_eq!(readonly.object.resize(128), Err(EACCES));
        assert_eq!(readonly.object.size(), 64);
        assert_eq!(manager.open(b"ro", O_WRONLY, 0).unwrap_err(), EACCES);
    }

    #[test]
    fn quotas_limit_objects_total_size_and_object_size() {
        let mut manager = SharedMemoryManager::<TestRegion>::new(Quota {
            max_objects: 2,
            max_object_bytes: 100,
            max_total_bytes: 150,
        });
        manager.open(b"a", O_RDWR | O_CREAT, 0).unwrap();
        manager.resize(b"a", 100).unwrap();
        manager.open(b"b", O_RDWR | O_CREAT, 0).unwrap();
        assert_eq!(manager.resize(b"b", 100).unwrap_err(), ENOSPC);
        assert_eq!(manager.resize(b"b", 50).unwrap(), 50);
        assert_eq!(
            manager.open(b"c", O_RDWR | O_CREAT, 0).unwrap_err(),
            ENOSPC
        );
        assert_eq!(manager.resize(b"a", 101).unwrap_err(), ENOSPC);
        manager.unlink(b"a").unwrap();
        assert_eq!(manager.total_bytes(), 50);
        assert_eq!(manager.resize(b"b", 100).unwrap(), 100);
    }

    #[test]
    fn trunc_requires_write_and_resets_size() {
        let mut manager = SharedMemoryManager::<TestRegion>::new(Quota::default());
        manager.open(b"s", O_RDWR | O_CREAT, 0o600).unwrap();
        manager.resize(b"s", 1234).unwrap();
        assert_eq!(
            manager.open(b"s", O_RDONLY | O_TRUNC, 0).unwrap_err(),
            EACCES
        );
        let truncated = manager.open(b"s", O_RDWR | O_TRUNC, 0).unwrap();
        assert_eq!(truncated.size, 0);
        assert_eq!(manager.size(b"s"), Ok(0));
    }
}
