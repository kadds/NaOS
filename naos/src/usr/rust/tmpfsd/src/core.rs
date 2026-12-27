//! Transport-independent tmpfs filesystem model.
//!
//! The model implements the POSIX semantics the PRD requires from `/tmp`:
//! permissions and ownership metadata, symlinks, hard links, rename/unlink,
//! unlink-after-open keepalive, byte/inode quotas, and BSD flock integrated
//! with open-description lifetimes.

use naos_file_lock::{AcquireOutcome, Grant, LockKey, LockMode, LockTable};
use std::collections::BTreeMap;

pub type InodeId = u64;
pub type FileSessionId = u64;

pub const ROOT_INODE: InodeId = 1;
pub const PIPE_BUF: usize = 4096;

pub const S_IFMT: u32 = 0o170000;
pub const S_IFREG: u32 = 0o100000;
pub const S_IFDIR: u32 = 0o040000;
pub const S_IFLNK: u32 = 0o120000;
pub const S_IFIFO: u32 = 0o010000;
pub const S_IFSOCK: u32 = 0o140000;

pub const EPERM: i64 = -1;
pub const ENOENT: i64 = -2;
pub const EIO: i64 = -5;
pub const EBADF: i64 = -9;
pub const EAGAIN: i64 = -11;
pub const ENOMEM: i64 = -12;
pub const EACCES: i64 = -13;
pub const EBUSY: i64 = -16;
pub const EEXIST: i64 = -17;
pub const EXDEV: i64 = -18;
pub const ENOTDIR: i64 = -20;
pub const EISDIR: i64 = -21;
pub const EINVAL: i64 = -22;
pub const ENFILE: i64 = -23;
pub const EMFILE: i64 = -24;
pub const EFBIG: i64 = -27;
pub const ENOSPC: i64 = -28;
pub const ESPIPE: i64 = -29;
pub const EROFS: i64 = -30;
pub const EMLINK: i64 = -31;
pub const ERANGE: i64 = -34;
pub const ENAMETOOLONG: i64 = -36;
pub const ENOTEMPTY: i64 = -39;
pub const ELOOP: i64 = -40;
pub const EOPNOTSUPP: i64 = -95;

pub const OPEN_RDONLY: u32 = 0;
pub const OPEN_WRONLY: u32 = 1;
pub const OPEN_RDWR: u32 = 2;
pub const OPEN_ACCMODE: u32 = 3;
pub const OPEN_CREATE: u32 = 1 << 6;
pub const OPEN_EXCL: u32 = 1 << 7;
pub const OPEN_TRUNC: u32 = 1 << 9;
pub const OPEN_APPEND: u32 = 1 << 10;
pub const OPEN_NONBLOCK: u32 = 1 << 11;

pub const SEEK_SET: i32 = 0;
pub const SEEK_CUR: i32 = 1;
pub const SEEK_END: i32 = 2;

pub const AT_SYMLINK_NOFOLLOW: u32 = 0x100;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NodeKind {
    File,
    Directory,
    Symlink,
    Fifo,
    Socket,
}

impl NodeKind {
    pub fn file_type(self) -> u32 {
        match self {
            Self::File => S_IFREG,
            Self::Directory => S_IFDIR,
            Self::Symlink => S_IFLNK,
            Self::Fifo => S_IFIFO,
            Self::Socket => S_IFSOCK,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Inode {
    pub id: InodeId,
    pub kind: NodeKind,
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub nlink: u64,
    pub open_count: u64,
    pub atime_sec: i64,
    pub atime_nsec: i64,
    pub mtime_sec: i64,
    pub mtime_nsec: i64,
    pub ctime_sec: i64,
    pub ctime_nsec: i64,
    pub data: NodeData,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum NodeData {
    File(Vec<u8>),
    Directory(BTreeMap<String, InodeId>),
    Symlink(String),
    Fifo,
    Socket,
}

impl Inode {
    pub fn size(&self) -> u64 {
        match &self.data {
            NodeData::File(bytes) => bytes.len() as u64,
            NodeData::Symlink(target) => target.len() as u64,
            NodeData::Directory(_) | NodeData::Fifo | NodeData::Socket => 0,
        }
    }

    pub fn is_dir(&self) -> bool {
        self.kind == NodeKind::Directory
    }

    pub fn is_file(&self) -> bool {
        self.kind == NodeKind::File
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Quota {
    pub max_bytes: u64,
    pub max_inodes: usize,
}

impl Quota {
    pub fn default_limits() -> Self {
        Self {
            max_bytes: 64 * 1024 * 1024,
            max_inodes: 8192,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Stat {
    pub inode: InodeId,
    pub links: u64,
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub size: i64,
    pub block_size: i64,
    pub blocks: i64,
    pub atime_sec: i64,
    pub atime_nsec: i64,
    pub mtime_sec: i64,
    pub mtime_nsec: i64,
    pub ctime_sec: i64,
    pub ctime_nsec: i64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DirEntry {
    pub name: String,
    pub inode: InodeId,
    pub kind: NodeKind,
}

#[derive(Clone, Debug)]
pub struct OpenDescription {
    pub session_id: FileSessionId,
    pub inode: InodeId,
    pub flags: u32,
    pub offset: i64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum LockRequestOutcome {
    Granted,
    WouldBlock,
    Queued { request_id: u64 },
}

pub struct TmpFs {
    quota: Quota,
    inodes: BTreeMap<InodeId, Inode>,
    next_inode: InodeId,
    next_session: FileSessionId,
    open: BTreeMap<FileSessionId, OpenDescription>,
    locks: LockTable,
    pending_grants: Vec<Grant>,
    clock_seconds: i64,
}

impl TmpFs {
    pub fn new(quota: Quota) -> Self {
        let mut inodes = BTreeMap::new();
        inodes.insert(
            ROOT_INODE,
            Inode {
                id: ROOT_INODE,
                kind: NodeKind::Directory,
                mode: S_IFDIR | 0o755,
                uid: 0,
                gid: 0,
                nlink: 2,
                open_count: 0,
                atime_sec: 0,
                atime_nsec: 0,
                mtime_sec: 0,
                mtime_nsec: 0,
                ctime_sec: 0,
                ctime_nsec: 0,
                data: NodeData::Directory(BTreeMap::new()),
            },
        );
        Self {
            quota,
            inodes,
            next_inode: ROOT_INODE + 1,
            next_session: 1,
            open: BTreeMap::new(),
            locks: LockTable::new(),
            pending_grants: Vec::new(),
            clock_seconds: 0,
        }
    }

    pub fn with_clock(quota: Quota, clock_seconds: i64) -> Self {
        let mut fs = Self::new(quota);
        fs.clock_seconds = clock_seconds;
        fs.touch_root_time();
        fs
    }

    pub fn set_clock(&mut self, clock_seconds: i64) {
        self.clock_seconds = clock_seconds;
    }

    pub fn inode_count(&self) -> usize {
        self.inodes.len()
    }

    pub fn total_bytes(&self) -> u64 {
        self.inodes
            .values()
            .filter_map(|inode| match &inode.data {
                NodeData::File(bytes) => Some(bytes.len() as u64),
                _ => None,
            })
            .sum()
    }

    fn touch_root_time(&mut self) {
        if let Some(root) = self.inodes.get_mut(&ROOT_INODE) {
            let now = self.clock_seconds;
            root.atime_sec = now;
            root.mtime_sec = now;
            root.ctime_sec = now;
        }
    }

    fn now(&mut self) -> (i64, i64, i64) {
        let now = self.clock_seconds;
        (now, now, now)
    }

    fn allocate_inode_id(&mut self) -> InodeId {
        let mut id = self.next_inode.max(ROOT_INODE + 1);
        while self.inodes.contains_key(&id) {
            id = id.wrapping_add(1).max(ROOT_INODE + 1);
        }
        self.next_inode = id.wrapping_add(1).max(ROOT_INODE + 1);
        id
    }

    fn new_inode(
        &mut self,
        kind: NodeKind,
        mode: u32,
        data: NodeData,
    ) -> Result<InodeId, i64> {
        if self.inodes.len() >= self.quota.max_inodes {
            return Err(ENOSPC);
        }
        let id = self.allocate_inode_id();
        let (atime, mtime, ctime) = self.now();
        self.inodes.insert(
            id,
            Inode {
                id,
                kind,
                mode: kind.file_type() | (mode & 0o7777),
                uid: 0,
                gid: 0,
                nlink: if kind == NodeKind::Directory { 2 } else { 1 },
                open_count: 0,
                atime_sec: atime,
                atime_nsec: 0,
                mtime_sec: mtime,
                mtime_nsec: 0,
                ctime_sec: ctime,
                ctime_nsec: 0,
                data,
            },
        );
        Ok(id)
    }

    fn split_path(path: &str) -> Result<Vec<String>, i64> {
        if path.is_empty() {
            return Err(ENOENT);
        }
        if path.len() > 4095 {
            return Err(ENAMETOOLONG);
        }
        if path.as_bytes().contains(&0) {
            return Err(EINVAL);
        }
        let mut components = Vec::new();
        for component in path.split('/') {
            if component.is_empty() || component == "." {
                continue;
            }
            if component == ".." {
                components.push(String::from(".."));
                continue;
            }
            if component.len() > 255 {
                return Err(ENAMETOOLONG);
            }
            components.push(component.to_owned());
        }
        Ok(components)
    }

    /// Resolve a path relative to the root. Returns parent directory and final
    /// name for creation/unlink, or the inode itself for lookup.
    fn resolve_parent(
        &self,
        path: &str,
        follow_symlinks: bool,
        depth: u32,
    ) -> Result<(InodeId, String), i64> {
        if depth > 8 {
            return Err(ELOOP);
        }
        let components = Self::split_path(path)?;
        if components.is_empty() {
            return Err(EINVAL);
        }
        let (name, parent_components) = components.split_last().unwrap();
        let parent = self.walk_components(parent_components, true, depth)?;
        let parent_inode = self.inodes.get(&parent).ok_or(ENOENT)?;
        if !parent_inode.is_dir() {
            return Err(ENOTDIR);
        }
        if follow_symlinks {
            if let NodeData::Directory(entries) = &parent_inode.data {
                if let Some(&child_id) = entries.get(name) {
                    if let Some(child) = self.inodes.get(&child_id) {
                        if child.kind == NodeKind::Symlink {
                            let target = match &child.data {
                                NodeData::Symlink(target) => target.clone(),
                                _ => return Err(EIO),
                            };
                            let combined = if target.starts_with('/') {
                                target
                            } else {
                                let parent_path = if parent_components.is_empty() {
                                    String::from("/")
                                } else {
                                    format!("/{}", parent_components.join("/"))
                                };
                                if parent_path == "/" {
                                    format!("/{target}")
                                } else {
                                    format!("{parent_path}/{target}")
                                }
                            };
                            return self.resolve_parent(&combined, follow_symlinks, depth + 1);
                        }
                    }
                }
            }
        }
        Ok((parent, name.clone()))
    }

    fn walk_components(
        &self,
        components: &[String],
        follow_final_symlink: bool,
        depth: u32,
    ) -> Result<InodeId, i64> {
        let mut current = ROOT_INODE;
        let mut stack: Vec<InodeId> = Vec::new();
        for (index, component) in components.iter().enumerate() {
            if component == "." || component.is_empty() {
                continue;
            }
            if component == ".." {
                current = stack.pop().unwrap_or(ROOT_INODE);
                continue;
            }
            let inode = self.inodes.get(&current).ok_or(ENOENT)?;
            let NodeData::Directory(entries) = &inode.data else {
                return Err(ENOTDIR);
            };
            let Some(&child_id) = entries.get(component) else {
                return Err(ENOENT);
            };
            let follows = follow_final_symlink || index + 1 < components.len();
            let child = self.inodes.get(&child_id).ok_or(ENOENT)?;
            if child.kind == NodeKind::Symlink && follows {
                let target = match &child.data {
                    NodeData::Symlink(target) => target.clone(),
                    _ => return Err(EIO),
                };
                if depth >= 8 {
                    return Err(ELOOP);
                }
                let target_id = if target.starts_with('/') {
                    self.walk_path_follow(&target, depth + 1)?
                } else {
                    self.walk_relative(current, &target, depth + 1)?
                };
                current = target_id;
                continue;
            }
            stack.push(current);
            current = child_id;
        }
        Ok(current)
    }

    fn walk_path_follow(&self, path: &str, depth: u32) -> Result<InodeId, i64> {
        let components = Self::split_path(path)?;
        self.walk_components(&components, true, depth)
    }

    fn walk_relative(&self, start: InodeId, target: &str, depth: u32) -> Result<InodeId, i64> {
        let mut components = Vec::new();
        for component in target.split('/') {
            if component.is_empty() || component == "." {
                continue;
            }
            components.push(component.to_owned());
        }
        let mut current = start;
        let mut stack = Vec::new();
        for (index, component) in components.iter().enumerate() {
            if component == ".." {
                current = stack.pop().unwrap_or(ROOT_INODE);
                continue;
            }
            let inode = self.inodes.get(&current).ok_or(ENOENT)?;
            let NodeData::Directory(entries) = &inode.data else {
                return Err(ENOTDIR);
            };
            let child_id = *entries.get(component).ok_or(ENOENT)?;
            let child = self.inodes.get(&child_id).ok_or(ENOENT)?;
            if child.kind == NodeKind::Symlink && index + 1 == components.len() {
                let target = match &child.data {
                    NodeData::Symlink(target) => target.clone(),
                    _ => return Err(EIO),
                };
                if depth >= 8 {
                    return Err(ELOOP);
                }
                return if target.starts_with('/') {
                    self.walk_path_follow(&target, depth + 1)
                } else {
                    self.walk_relative(current, &target, depth + 1)
                };
            }
            stack.push(current);
            current = child_id;
        }
        Ok(current)
    }

    pub fn lookup(&self, path: &str) -> Result<Stat, i64> {
        let inode_id = self.walk_path_follow(path, 0)?;
        self.stat_inode(inode_id)
    }

    pub fn lstat(&self, path: &str) -> Result<Stat, i64> {
        let components = Self::split_path(path)?;
        let inode_id = self.walk_components(&components, false, 0)?;
        self.stat_inode(inode_id)
    }

    pub fn stat_inode(&self, inode_id: InodeId) -> Result<Stat, i64> {
        let inode = self.inodes.get(&inode_id).ok_or(ENOENT)?;
        let size = inode.size() as i64;
        Ok(Stat {
            inode: inode.id,
            links: inode.nlink,
            mode: inode.mode,
            uid: inode.uid,
            gid: inode.gid,
            size,
            block_size: 4096,
            blocks: (size + 511) / 512,
            atime_sec: inode.atime_sec,
            atime_nsec: inode.atime_nsec,
            mtime_sec: inode.mtime_sec,
            mtime_nsec: inode.mtime_nsec,
            ctime_sec: inode.ctime_sec,
            ctime_nsec: inode.ctime_nsec,
        })
    }

    fn add_entry(&mut self, parent: InodeId, name: &str, child: InodeId) -> Result<(), i64> {
        let child_is_dir = self.inodes.get(&child).is_some_and(Inode::is_dir);
        {
            let parent_inode = self.inodes.get_mut(&parent).ok_or(ENOENT)?;
            let NodeData::Directory(entries) = &mut parent_inode.data else {
                return Err(ENOTDIR);
            };
            if entries.contains_key(name) {
                return Err(EEXIST);
            }
            entries.insert(name.to_owned(), child);
            parent_inode.mtime_sec = self.clock_seconds;
            parent_inode.ctime_sec = self.clock_seconds;
            parent_inode.atime_sec = self.clock_seconds;
            if child_is_dir {
                parent_inode.nlink += 1;
            }
        }
        if let Some(child_inode) = self.inodes.get_mut(&child) {
            child_inode.nlink = child_inode.nlink.max(1);
        }
        Ok(())
    }

    fn remove_entry(&mut self, parent: InodeId, name: &str) -> Result<InodeId, i64> {
        let inode_id = {
            let parent_inode = self.inodes.get_mut(&parent).ok_or(ENOENT)?;
            let NodeData::Directory(entries) = &mut parent_inode.data else {
                return Err(ENOTDIR);
            };
            let inode_id = entries.remove(name).ok_or(ENOENT)?;
            parent_inode.ctime_sec = self.clock_seconds;
            parent_inode.mtime_sec = self.clock_seconds;
            inode_id
        };
        let child_is_dir = self.inodes.get(&inode_id).is_some_and(Inode::is_dir);
        if child_is_dir {
            if let Some(parent_inode) = self.inodes.get_mut(&parent) {
                parent_inode.nlink = parent_inode.nlink.saturating_sub(1);
            }
        }
        if let Some(child) = self.inodes.get_mut(&inode_id) {
            child.nlink = child.nlink.saturating_sub(1);
            child.ctime_sec = self.clock_seconds;
            let reclaim = child.nlink == 0 && child.open_count == 0;
            if reclaim {
                self.inodes.remove(&inode_id);
            }
        }
        Ok(inode_id)
    }

    pub fn mkdir(&mut self, path: &str, mode: u32) -> Result<InodeId, i64> {
        if self.inodes.len() >= self.quota.max_inodes {
            return Err(ENOSPC);
        }
        let (parent, name) = self.resolve_parent(path, false, 0)?;
        if self
            .inodes
            .get(&parent)
            .and_then(|inode| match &inode.data {
                NodeData::Directory(entries) => entries.get(&name).copied(),
                _ => None,
            })
            .is_some()
        {
            return Err(EEXIST);
        }
        let id = self.new_inode(NodeKind::Directory, mode | 0o111, NodeData::Directory(BTreeMap::new()))?;
        self.add_entry(parent, &name, id)?;
        Ok(id)
    }

    pub fn symlink(&mut self, target: &str, link_path: &str) -> Result<InodeId, i64> {
        if target.is_empty() || target.len() > 4095 {
            return Err(EINVAL);
        }
        if self.inodes.len() >= self.quota.max_inodes {
            return Err(ENOSPC);
        }
        let (parent, name) = self.resolve_parent(link_path, false, 0)?;
        let id = self.new_inode(NodeKind::Symlink, 0o777, NodeData::Symlink(target.to_owned()))?;
        if let Err(error) = self.add_entry(parent, &name, id) {
            self.inodes.remove(&id);
            return Err(error);
        }
        Ok(id)
    }

    pub fn readlink(&self, path: &str) -> Result<String, i64> {
        let components = Self::split_path(path)?;
        let inode_id = self.walk_components(&components, false, 0)?;
        let inode = self.inodes.get(&inode_id).ok_or(ENOENT)?;
        match &inode.data {
            NodeData::Symlink(target) => Ok(target.clone()),
            _ => Err(EINVAL),
        }
    }

    pub fn link(&mut self, old_path: &str, new_path: &str) -> Result<(), i64> {
        let inode_id = self.walk_path_follow(old_path, 0)?;
        let inode = self.inodes.get(&inode_id).ok_or(ENOENT)?;
        if inode.is_dir() {
            return Err(EPERM);
        }
        if inode.nlink >= u32::MAX as u64 {
            return Err(EMLINK);
        }
        let (parent, name) = self.resolve_parent(new_path, false, 0)?;
        self.add_entry(parent, &name, inode_id)?;
        if let Some(inode) = self.inodes.get_mut(&inode_id) {
            inode.nlink = inode.nlink.saturating_add(1);
            inode.ctime_sec = self.clock_seconds;
        }
        Ok(())
    }

    pub fn unlink(&mut self, path: &str) -> Result<(), i64> {
        let (parent, name) = self.resolve_parent(path, false, 0)?;
        let target = {
            let parent_inode = self.inodes.get(&parent).ok_or(ENOENT)?;
            let NodeData::Directory(entries) = &parent_inode.data else {
                return Err(ENOTDIR);
            };
            *entries.get(&name).ok_or(ENOENT)?
        };
        if self.inodes.get(&target).is_some_and(Inode::is_dir) {
            return Err(EISDIR);
        }
        self.remove_entry(parent, &name)?;
        Ok(())
    }

    pub fn rmdir(&mut self, path: &str) -> Result<(), i64> {
        let (parent, name) = self.resolve_parent(path, false, 0)?;
        let target = {
            let parent_inode = self.inodes.get(&parent).ok_or(ENOENT)?;
            let NodeData::Directory(entries) = &parent_inode.data else {
                return Err(ENOTDIR);
            };
            *entries.get(&name).ok_or(ENOENT)?
        };
        let inode = self.inodes.get(&target).ok_or(ENOENT)?;
        if !inode.is_dir() {
            return Err(ENOTDIR);
        }
        if let NodeData::Directory(entries) = &inode.data {
            if !entries.is_empty() {
                return Err(ENOTEMPTY);
            }
        }
        if target == ROOT_INODE {
            return Err(EBUSY);
        }
        self.remove_entry(parent, &name)?;
        Ok(())
    }

    pub fn rename(&mut self, old_path: &str, new_path: &str, flags: u32) -> Result<(), i64> {
        if flags & !1 != 0 {
            return Err(EINVAL);
        }
        let (old_parent, old_name) = self.resolve_parent(old_path, false, 0)?;
        let (new_parent, new_name) = self.resolve_parent(new_path, false, 0)?;
        if old_parent == new_parent && old_name == new_name {
            return Ok(());
        }
        let source = {
            let old = self.inodes.get(&old_parent).ok_or(ENOENT)?;
            let NodeData::Directory(entries) = &old.data else {
                return Err(ENOTDIR);
            };
            *entries.get(&old_name).ok_or(ENOENT)?
        };
        let existing = {
            let new_dir = self.inodes.get(&new_parent).ok_or(ENOENT)?;
            let NodeData::Directory(entries) = &new_dir.data else {
                return Err(ENOTDIR);
            };
            entries.get(&new_name).copied()
        };
        if existing == Some(source) {
            return Ok(());
        }
        if let Some(existing_id) = existing {
            if flags & 1 != 0 {
                return Err(EEXIST);
            }
            let existing_inode = self.inodes.get(&existing_id).ok_or(ENOENT)?;
            let source_inode = self.inodes.get(&source).ok_or(ENOENT)?;
            if existing_inode.is_dir() != source_inode.is_dir() {
                return Err(if existing_inode.is_dir() {
                    EISDIR
                } else {
                    ENOTDIR
                });
            }
            if existing_inode.is_dir() {
                if let NodeData::Directory(entries) = &existing_inode.data {
                    if !entries.is_empty() {
                        return Err(ENOTEMPTY);
                    }
                }
                if new_parent == source {
                    return Err(EINVAL);
                }
            }
        }
        // Refuse moving a directory into its own subtree.
        if self.inodes.get(&source).is_some_and(Inode::is_dir) {
            let mut cursor = Some(new_parent);
            while let Some(id) = cursor {
                if id == source {
                    return Err(EINVAL);
                }
                cursor = self.parent_of(id);
            }
        }
        // Remove source entry without decrementing the source link count;
        // rename preserves the moved inode and its other hard links.
        {
            let old = self.inodes.get_mut(&old_parent).ok_or(ENOENT)?;
            let NodeData::Directory(entries) = &mut old.data else {
                return Err(ENOTDIR);
            };
            entries.remove(&old_name);
        }
        if let Some(existing_id) = existing {
            {
                let new_dir = self.inodes.get_mut(&new_parent).ok_or(ENOENT)?;
                let NodeData::Directory(entries) = &mut new_dir.data else {
                    return Err(ENOTDIR);
                };
                entries.remove(&new_name);
            }
            if let Some(existing_inode) = self.inodes.get_mut(&existing_id) {
                existing_inode.nlink = existing_inode.nlink.saturating_sub(1);
                if existing_inode.is_dir() {
                    if let Some(new_dir) = self.inodes.get_mut(&new_parent) {
                        new_dir.nlink = new_dir.nlink.saturating_sub(1);
                    }
                }
            }
            if self
                .inodes
                .get(&existing_id)
                .is_some_and(|inode| inode.nlink == 0 && inode.open_count == 0)
            {
                self.inodes.remove(&existing_id);
            }
        }
        if self.inodes.get(&source).is_some_and(Inode::is_dir) {
            if let Some(old) = self.inodes.get_mut(&old_parent) {
                old.nlink = old.nlink.saturating_sub(1);
            }
        }
        self.add_entry(new_parent, &new_name, source)?;
        if let Some(inode) = self.inodes.get_mut(&source) {
            inode.ctime_sec = self.clock_seconds;
        }
        Ok(())
    }

    fn parent_of(&self, target: InodeId) -> Option<InodeId> {
        for inode in self.inodes.values() {
            if let NodeData::Directory(entries) = &inode.data {
                if entries.values().any(|child| *child == target) {
                    return Some(inode.id);
                }
            }
        }
        None
    }

    pub fn open(&mut self, path: &str, flags: u32) -> Result<FileSessionId, i64> {
        let access = flags & OPEN_ACCMODE;
        if access == 3 {
            return Err(EINVAL);
        }
        let writable = access == OPEN_WRONLY || access == OPEN_RDWR;
        let mut created = false;
        let inode_id = match self.walk_path_follow(path, 0) {
            Ok(id) => id,
            Err(ENOENT) if flags & OPEN_CREATE != 0 => {
                let (parent, name) = self.resolve_parent(path, false, 0)?;
                if let Some(parent_inode) = self.inodes.get(&parent) {
                    if !parent_inode.is_dir() {
                        return Err(ENOTDIR);
                    }
                }
                let id = self.new_inode(NodeKind::File, 0o644, NodeData::File(Vec::new()))?;
                if let Err(error) = self.add_entry(parent, &name, id) {
                    self.inodes.remove(&id);
                    return Err(error);
                }
                created = true;
                id
            }
            Err(error) => return Err(error),
        };
        if !created && flags & OPEN_CREATE != 0 && flags & OPEN_EXCL != 0 {
            return Err(EEXIST);
        }
        let inode = self.inodes.get(&inode_id).ok_or(ENOENT)?;
        if inode.is_dir() && writable {
            return Err(EISDIR);
        }
        if inode.kind == NodeKind::Symlink {
            return Err(ELOOP);
        }
        if flags & OPEN_TRUNC != 0 {
            if !writable {
                return Err(EACCES);
            }
            let kind = self.inodes.get(&inode_id).ok_or(ENOENT)?.kind;
            if kind != NodeKind::File {
                return Err(if kind == NodeKind::Directory {
                    EISDIR
                } else {
                    EINVAL
                });
            }
            let old = self.inodes.get(&inode_id).map(Inode::size).unwrap_or(0);
            let total_without = self.total_bytes().saturating_sub(old);
            if total_without > self.quota.max_bytes {
                return Err(ENOSPC);
            }
            if let Some(inode) = self.inodes.get_mut(&inode_id) {
                if let NodeData::File(bytes) = &mut inode.data {
                    bytes.clear();
                }
                inode.mtime_sec = self.clock_seconds;
                inode.ctime_sec = self.clock_seconds;
            }
        }
        if self.open.len() >= 4096 {
            return Err(EMFILE);
        }
        let session_id = self.next_session.max(1);
        self.next_session = session_id.wrapping_add(1).max(1);
        if let Some(inode) = self.inodes.get_mut(&inode_id) {
            inode.open_count = inode.open_count.saturating_add(1);
        }
        self.open.insert(
            session_id,
            OpenDescription {
                session_id,
                inode: inode_id,
                flags,
                offset: 0,
            },
        );
        Ok(session_id)
    }

    pub fn description(&self, session_id: FileSessionId) -> Option<&OpenDescription> {
        self.open.get(&session_id)
    }

    pub fn set_flags(&mut self, session_id: FileSessionId, flags: u32) -> Result<(), i64> {
        self.open.get_mut(&session_id).ok_or(EBADF)?.flags = flags;
        Ok(())
    }

    pub fn close(&mut self, session_id: FileSessionId) -> Result<(), i64> {
        let description = self.open.remove(&session_id).ok_or(EBADF)?;
        let grants = self.locks.release_session(session_id);
        self.pending_grants.extend(grants);
        if let Some(inode) = self.inodes.get_mut(&description.inode) {
            inode.open_count = inode.open_count.saturating_sub(1);
            if inode.nlink == 0 && inode.open_count == 0 {
                self.inodes.remove(&description.inode);
            }
        }
        Ok(())
    }

    pub fn seek(&mut self, session_id: FileSessionId, offset: i64, whence: i32) -> Result<i64, i64> {
        let description = self.open.get(&session_id).ok_or(EBADF)?;
        let inode = self.inodes.get(&description.inode).ok_or(ENOENT)?;
        if inode.is_dir() {
            return Err(EISDIR);
        }
        let base = match whence {
            SEEK_SET => 0,
            SEEK_CUR => description.offset,
            SEEK_END => inode.size() as i64,
            _ => return Err(EINVAL),
        };
        let next = base.checked_add(offset).ok_or(EOVERFLOW)?;
        if next < 0 {
            return Err(EINVAL);
        }
        self.open.get_mut(&session_id).ok_or(EBADF)?.offset = next;
        Ok(next)
    }

    pub fn read_at(
        &mut self,
        session_id: FileSessionId,
        offset: i64,
        buffer: &mut [u8],
    ) -> Result<usize, i64> {
        let description = self.open.get(&session_id).ok_or(EBADF)?;
        let access = description.flags & OPEN_ACCMODE;
        if access == OPEN_WRONLY {
            return Err(EBADF);
        }
        if offset < 0 {
            return Err(EINVAL);
        }
        let inode = self.inodes.get_mut(&description.inode).ok_or(ENOENT)?;
        if inode.is_dir() {
            return Err(EISDIR);
        }
        let NodeData::File(bytes) = &inode.data else {
            return Err(EINVAL);
        };
        let start = usize::try_from(offset).map_err(|_| EINVAL)?;
        if start >= bytes.len() {
            return Ok(0);
        }
        let count = (bytes.len() - start).min(buffer.len());
        buffer[..count].copy_from_slice(&bytes[start..start + count]);
        Ok(count)
    }

    pub fn read(&mut self, session_id: FileSessionId, buffer: &mut [u8]) -> Result<usize, i64> {
        let offset = self.open.get(&session_id).ok_or(EBADF)?.offset;
        let count = self.read_at(session_id, offset, buffer)?;
        if let Some(description) = self.open.get_mut(&session_id) {
            description.offset = description.offset.saturating_add(count as i64);
        }
        Ok(count)
    }

    pub fn write_at(
        &mut self,
        session_id: FileSessionId,
        offset: i64,
        data: &[u8],
    ) -> Result<usize, i64> {
        let description = self.open.get(&session_id).ok_or(EBADF)?;
        let access = description.flags & OPEN_ACCMODE;
        if access == OPEN_RDONLY {
            return Err(EBADF);
        }
        if offset < 0 {
            return Err(EINVAL);
        }
        let inode_id = description.inode;
        let old_size = self.inodes.get(&inode_id).ok_or(ENOENT)?.size();
        let start = usize::try_from(offset).map_err(|_| EINVAL)?;
        let end = start.checked_add(data.len()).ok_or(EFBIG)?;
        let old_size_usize = usize::try_from(old_size).map_err(|_| EFBIG)?;
        let new_size = old_size_usize.max(end);
        let growth = new_size.saturating_sub(old_size_usize) as u64;
        let total_without = self.total_bytes().saturating_sub(old_size);
        if total_without.saturating_add(new_size as u64) > self.quota.max_bytes
            || growth > self.quota.max_bytes
        {
            return Err(ENOSPC);
        }
        let inode = self.inodes.get_mut(&inode_id).ok_or(ENOENT)?;
        if inode.is_dir() {
            return Err(EISDIR);
        }
        let NodeData::File(bytes) = &mut inode.data else {
            return Err(EINVAL);
        };
        if new_size > bytes.len() {
            bytes.resize(new_size, 0);
        }
        bytes[start..start + data.len()].copy_from_slice(data);
        inode.mtime_sec = self.clock_seconds;
        inode.ctime_sec = self.clock_seconds;
        Ok(data.len())
    }

    pub fn write(&mut self, session_id: FileSessionId, data: &[u8]) -> Result<usize, i64> {
        let description = self.open.get(&session_id).ok_or(EBADF)?;
        let offset = if description.flags & OPEN_APPEND != 0 {
            let inode = self.inodes.get(&description.inode).ok_or(ENOENT)?;
            inode.size() as i64
        } else {
            description.offset
        };
        let count = self.write_at(session_id, offset, data)?;
        if let Some(description) = self.open.get_mut(&session_id) {
            description.offset = offset.saturating_add(count as i64);
        }
        Ok(count)
    }

    pub fn ftruncate(&mut self, session_id: FileSessionId, size: u64) -> Result<(), i64> {
        let description = self.open.get(&session_id).ok_or(EBADF)?;
        let access = description.flags & OPEN_ACCMODE;
        if access == OPEN_RDONLY {
            return Err(EBADF);
        }
        let inode_id = description.inode;
        let inode = self.inodes.get(&inode_id).ok_or(ENOENT)?;
        if inode.is_dir() {
            return Err(EISDIR);
        }
        if !inode.is_file() {
            return Err(EINVAL);
        }
        let old_size = inode.size();
        let total_without = self.total_bytes().saturating_sub(old_size);
        if total_without.saturating_add(size) > self.quota.max_bytes {
            return Err(ENOSPC);
        }
        let size_usize = usize::try_from(size).map_err(|_| EFBIG)?;
        let inode = self.inodes.get_mut(&inode_id).ok_or(ENOENT)?;
        if let NodeData::File(bytes) = &mut inode.data {
            bytes.resize(size_usize, 0);
        }
        inode.mtime_sec = self.clock_seconds;
        inode.ctime_sec = self.clock_seconds;
        Ok(())
    }

    pub fn set_metadata_path(
        &mut self,
        path: &str,
        mask: u64,
        mode: u32,
        access: (i64, i64),
        modify: (i64, i64),
        uid: u32,
        gid: u32,
        nofollow: bool,
    ) -> Result<(), i64> {
        if mask & !0x1f != 0 {
            return Err(EINVAL);
        }
        if mask & 1 != 0 && mode & !0o7777 != 0 {
            return Err(EINVAL);
        }
        if mask & 2 != 0 && !(0..1_000_000_000).contains(&access.1) {
            return Err(EINVAL);
        }
        if mask & 4 != 0 && !(0..1_000_000_000).contains(&modify.1) {
            return Err(EINVAL);
        }
        let inode_id = if nofollow {
            let components = Self::split_path(path)?;
            self.walk_components(&components, false, 0)?
        } else {
            self.walk_path_follow(path, 0)?
        };
        let inode = self.inodes.get_mut(&inode_id).ok_or(ENOENT)?;
        if mask & 1 != 0 {
            inode.mode = (inode.mode & S_IFMT) | (mode & 0o7777);
        }
        if mask & 2 != 0 {
            inode.atime_sec = access.0;
            inode.atime_nsec = access.1;
        }
        if mask & 4 != 0 {
            inode.mtime_sec = modify.0;
            inode.mtime_nsec = modify.1;
        }
        if mask & 8 != 0 {
            inode.uid = uid;
        }
        if mask & 16 != 0 {
            inode.gid = gid;
        }
        inode.ctime_sec = self.clock_seconds;
        Ok(())
    }

    pub fn fset_metadata(
        &mut self,
        session_id: FileSessionId,
        mask: u64,
        mode: u32,
        access: (i64, i64),
        modify: (i64, i64),
        uid: u32,
        gid: u32,
    ) -> Result<(), i64> {
        if mask & !0x1f != 0 {
            return Err(EINVAL);
        }
        if mask & 1 != 0 && mode & !0o7777 != 0 {
            return Err(EINVAL);
        }
        if mask & 2 != 0 && !(0..1_000_000_000).contains(&access.1) {
            return Err(EINVAL);
        }
        if mask & 4 != 0 && !(0..1_000_000_000).contains(&modify.1) {
            return Err(EINVAL);
        }
        let inode_id = self.open.get(&session_id).ok_or(EBADF)?.inode;
        let inode = self.inodes.get_mut(&inode_id).ok_or(ENOENT)?;
        if mask & 1 != 0 {
            inode.mode = (inode.mode & S_IFMT) | (mode & 0o7777);
        }
        if mask & 2 != 0 {
            inode.atime_sec = access.0;
            inode.atime_nsec = access.1;
        }
        if mask & 4 != 0 {
            inode.mtime_sec = modify.0;
            inode.mtime_nsec = modify.1;
        }
        if mask & 8 != 0 {
            inode.uid = uid;
        }
        if mask & 16 != 0 {
            inode.gid = gid;
        }
        inode.ctime_sec = self.clock_seconds;
        Ok(())
    }

    pub fn fchmod(&mut self, session_id: FileSessionId, mode: u32) -> Result<(), i64> {
        let description = self.open.get(&session_id).ok_or(EBADF)?;
        let inode = self.inodes.get_mut(&description.inode).ok_or(ENOENT)?;
        inode.mode = (inode.mode & S_IFMT) | (mode & 0o7777);
        inode.ctime_sec = self.clock_seconds;
        Ok(())
    }

    pub fn chmod(&mut self, path: &str, mode: u32) -> Result<(), i64> {
        let id = self.walk_path_follow(path, 0)?;
        let inode = self.inodes.get_mut(&id).ok_or(ENOENT)?;
        inode.mode = (inode.mode & S_IFMT) | (mode & 0o7777);
        inode.ctime_sec = self.clock_seconds;
        Ok(())
    }

    pub fn chown(&mut self, path: &str, uid: u32, gid: u32) -> Result<(), i64> {
        let id = self.walk_path_follow(path, 0)?;
        let inode = self.inodes.get_mut(&id).ok_or(ENOENT)?;
        inode.uid = uid;
        inode.gid = gid;
        inode.ctime_sec = self.clock_seconds;
        Ok(())
    }

    pub fn readdir(&self, path: &str) -> Result<Vec<DirEntry>, i64> {
        let id = self.walk_path_follow(path, 0)?;
        let inode = self.inodes.get(&id).ok_or(ENOENT)?;
        let NodeData::Directory(entries) = &inode.data else {
            return Err(ENOTDIR);
        };
        let mut result = vec![
            DirEntry {
                name: String::from("."),
                inode: id,
                kind: NodeKind::Directory,
            },
            DirEntry {
                name: String::from(".."),
                inode: self.parent_of(id).unwrap_or(id),
                kind: NodeKind::Directory,
            },
        ];
        for (name, child_id) in entries {
            let kind = self
                .inodes
                .get(child_id)
                .map(|child| child.kind)
                .unwrap_or(NodeKind::File);
            result.push(DirEntry {
                name: name.clone(),
                inode: *child_id,
                kind,
            });
        }
        Ok(result)
    }

    pub fn flock(
        &mut self,
        session_id: FileSessionId,
        operation: u32,
        flags: u32,
        responder: u64,
    ) -> Result<LockRequestOutcome, i64> {
        if flags & !1 != 0 {
            return Err(EINVAL);
        }
        let description = self.open.get(&session_id).ok_or(EBADF)?;
        let inode = self.inodes.get(&description.inode).ok_or(ENOENT)?;
        let key = LockKey::new(1, inode.id);
        let nonblock = flags & 1 != 0;
        let result = match operation {
            1 => self
                .locks
                .acquire(key, session_id, LockMode::Shared, nonblock, responder),
            2 => self
                .locks
                .acquire(key, session_id, LockMode::Exclusive, nonblock, responder),
            3 => {
                let grants = self.locks.unlock(key, session_id);
                self.pending_grants.extend(grants);
                let woken = self.locks.take_grants();
                self.pending_grants.extend(woken);
                return Ok(LockRequestOutcome::Granted);
            }
            _ => return Err(EINVAL),
        };
        let woken = self.locks.take_grants();
        self.pending_grants.extend(woken);
        Ok(match result {
            AcquireOutcome::Acquired => LockRequestOutcome::Granted,
            AcquireOutcome::WouldBlock => LockRequestOutcome::WouldBlock,
            AcquireOutcome::Queued { request_id } => {
                LockRequestOutcome::Queued { request_id }
            }
        })
    }

    pub fn cancel_flock(
        &mut self,
        session_id: FileSessionId,
        request_id: u64,
    ) -> Result<(), i64> {
        let description = self.open.get(&session_id).ok_or(EBADF)?;
        let key = LockKey::new(1, description.inode);
        let grants = self.locks.cancel_wait(key, session_id, request_id);
        self.pending_grants.extend(grants);
        Ok(())
    }

    pub fn flush_lock_grants(&mut self) -> Vec<Grant> {
        let mut grants = core::mem::take(&mut self.pending_grants);
        grants.extend(self.locks.take_grants());
        grants
    }

    /// Release locks/waiters owned by a session whose reply could not be
    /// delivered (for example a canceled blocking flock request).
    pub fn release_session_locks(&mut self, session_id: FileSessionId) {
        let grants = self.locks.release_session(session_id);
        self.pending_grants.extend(grants);
    }

    pub fn lock_holders(&self, path: &str) -> Result<Vec<FileSessionId>, i64> {
        let id = self.walk_path_follow(path, 0)?;
        let Some(entry) = self.locks.entry(LockKey::new(1, id)) else {
            return Ok(Vec::new());
        };
        Ok(entry.holders.keys().copied().collect())
    }
}

const EOVERFLOW: i64 = -75;

#[cfg(test)]
mod tests {
    use super::*;

    fn fs() -> TmpFs {
        TmpFs::with_clock(Quota::default_limits(), 100)
    }

    #[test]
    fn symlinks_hardlinks_and_directory_listing() {
        let mut fs = fs();
        fs.mkdir("/dir", 0o755).unwrap();
        let file = fs.open("/dir/a", OPEN_CREATE | OPEN_RDWR).unwrap();
        fs.write(file, b"hello").unwrap();
        fs.close(file).unwrap();
        fs.symlink("/dir/a", "/link").unwrap();
        assert_eq!(fs.readlink("/link"), Ok("/dir/a".into()));
        assert_eq!(fs.lookup("/link").unwrap().size, 5);
        let lstat = fs.lstat("/link").unwrap();
        assert_eq!(lstat.mode & S_IFMT, S_IFLNK);
        fs.link("/dir/a", "/hard").unwrap();
        assert_eq!(fs.lookup("/hard").unwrap().links, 2);
        assert_eq!(fs.stat_inode(fs.lookup("/hard").unwrap().inode).unwrap().links, 2);
        let entries = fs.readdir("/dir").unwrap();
        assert!(entries.iter().any(|entry| entry.name == "a"));
        assert!(entries.iter().any(|entry| entry.name == ".."));
    }

    #[test]
    fn unlink_while_open_keeps_data_until_last_close() {
        let mut fs = fs();
        let fd = fs.open("/keep", OPEN_CREATE | OPEN_RDWR).unwrap();
        fs.write(fd, b"persistent").unwrap();
        let inode = fs.description(fd).unwrap().inode;
        fs.unlink("/keep").unwrap();
        assert_eq!(fs.lookup("/keep").unwrap_err(), ENOENT);
        fs.seek(fd, 0, SEEK_SET).unwrap();
        assert_eq!(fs.read(fd, &mut [0; 4]).unwrap(), 4);
        fs.seek(fd, 0, SEEK_SET).unwrap();
        let mut buffer = [0_u8; 10];
        assert_eq!(fs.read(fd, &mut buffer).unwrap(), 10);
        assert_eq!(&buffer, b"persistent");
        assert_eq!(fs.description(fd).unwrap().inode, inode);
        fs.close(fd).unwrap();
        assert_eq!(fs.inode_count(), 1);
        assert_eq!(fs.total_bytes(), 0);
    }

    #[test]
    fn quota_enforced_for_create_write_and_truncate() {
        let mut fs = TmpFs::new(Quota {
            max_bytes: 10,
            max_inodes: 3,
        });
        let fd = fs.open("/a", OPEN_CREATE | OPEN_RDWR).unwrap();
        assert_eq!(fs.write(fd, &[0_u8; 11]).unwrap_err(), ENOSPC);
        assert_eq!(fs.write(fd, &[0_u8; 10]).unwrap(), 10);
        assert_eq!(fs.total_bytes(), 10);
        let other = fs.open("/b", OPEN_CREATE | OPEN_RDWR).unwrap();
        assert_eq!(fs.write(other, &[1_u8; 1]).unwrap_err(), ENOSPC);
        fs.ftruncate(fd, 0).unwrap();
        assert_eq!(fs.total_bytes(), 0);
        assert_eq!(fs.write(other, &[1_u8; 1]).unwrap(), 1);
        fs.close(other).unwrap();
        fs.unlink("/b").unwrap();
        assert_eq!(fs.inode_count(), 2);

        let mut tiny = TmpFs::new(Quota {
            max_bytes: 100,
            max_inodes: 2,
        });
        let fd = tiny.open("/a", OPEN_CREATE | OPEN_RDWR).unwrap();
        tiny.close(fd).unwrap();
        assert_eq!(
            tiny.open("/b", OPEN_CREATE | OPEN_RDWR).unwrap_err(),
            ENOSPC
        );
    }

    #[test]
    fn rename_replaces_destination_and_moves_entries() {
        let mut fs = fs();
        let a = fs.open("/a", OPEN_CREATE | OPEN_RDWR).unwrap();
        fs.write(a, b"a").unwrap();
        let b = fs.open("/b", OPEN_CREATE | OPEN_RDWR).unwrap();
        fs.write(b, b"b").unwrap();
        fs.rename("/a", "/b", 0).unwrap();
        assert_eq!(fs.lookup("/a").unwrap_err(), ENOENT);
        assert_eq!(fs.lookup("/b").unwrap().size, 1);
        let mut buffer = [0_u8; 1];
        fs.seek(a, 0, SEEK_SET).unwrap();
        fs.read(a, &mut buffer).unwrap();
        assert_eq!(buffer[0], b'a');
        // open fd b still references the unlinked old inode.
        fs.seek(b, 0, SEEK_SET).unwrap();
        let mut old = [0_u8; 1];
        fs.read(b, &mut old).unwrap();
        assert_eq!(old[0], b'b');
        fs.rename("/b", "/a", 1).unwrap();
        let extra = fs.open("/b", OPEN_CREATE | OPEN_RDWR).unwrap();
        fs.close(extra).unwrap();
        assert_eq!(fs.rename("/a", "/b", 1).unwrap_err(), EEXIST);
        fs.unlink("/b").unwrap();
        fs.mkdir("/d", 0o755).unwrap();
        fs.open("/d/x", OPEN_CREATE | OPEN_RDWR).unwrap();
        fs.rename("/d", "/a", 0).unwrap_err(); // non-empty dir over file
    }

    #[test]
    fn flock_shared_exclusive_upgrade_downgrade_and_close_cleanup() {
        let mut fs = fs();
        fs.open("/lock", OPEN_CREATE | OPEN_RDWR).unwrap();
        let first = fs.open("/lock", OPEN_RDWR).unwrap();
        let second = fs.open("/lock", OPEN_RDWR).unwrap();
        assert_eq!(
            fs.flock(first, 1, 0, 0).unwrap(),
            LockRequestOutcome::Granted
        );
        assert_eq!(
            fs.flock(second, 1, 0, 0).unwrap(),
            LockRequestOutcome::Granted
        );
        assert_eq!(
            fs.flock(first, 2, 1, 0).unwrap(),
            LockRequestOutcome::WouldBlock
        );
        assert_eq!(
            fs.flock(first, 2, 0, 77).unwrap(),
            LockRequestOutcome::Queued { request_id: 1 }
        );
        assert_eq!(fs.flock(second, 3, 0, 0).unwrap(), LockRequestOutcome::Granted);
        let grants = fs.flush_lock_grants();
        assert_eq!(grants.len(), 1);
        assert_eq!(grants[0].session_id, first);
        assert_eq!(grants[0].responder, 77);
        assert!(fs.lock_holders("/lock").unwrap().contains(&first));
        // Crash/close of a holder automatically releases the lock.
        fs.close(first).unwrap();
        assert!(fs.lock_holders("/lock").unwrap().is_empty());
    }

    #[test]
    fn flock_waiting_queue_is_released_on_endpoint_close() {
        let mut fs = fs();
        fs.open("/l2", OPEN_CREATE | OPEN_RDWR).unwrap();
        let owner = fs.open("/l2", OPEN_RDWR).unwrap();
        let waiter = fs.open("/l2", OPEN_RDWR).unwrap();
        assert_eq!(fs.flock(owner, 2, 0, 0).unwrap(), LockRequestOutcome::Granted);
        assert_eq!(
            fs.flock(waiter, 1, 0, 9).unwrap(),
            LockRequestOutcome::Queued { request_id: 1 }
        );
        fs.close(waiter).unwrap();
        assert_eq!(fs.lock_holders("/l2").unwrap(), vec![owner]);
        fs.close(owner).unwrap();
        assert!(fs.lock_holders("/l2").unwrap().is_empty());
    }

    #[test]
    fn symlink_loop_is_reported_as_eloop() {
        let mut fs = fs();
        fs.symlink("/b", "/a").unwrap();
        fs.symlink("/a", "/b").unwrap();
        assert_eq!(fs.lookup("/a").unwrap_err(), ELOOP);
        assert_eq!(fs.lstat("/a").unwrap().mode & S_IFMT, S_IFLNK);
    }
}
