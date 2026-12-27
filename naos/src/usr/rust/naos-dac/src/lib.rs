//! Transport-neutral POSIX Discretionary Access Control (DAC) and
//! Capability-scoped directory policy engine for NaOS userland services
//! (`vfsd`, `shmd`, `fifod`, etc.).

#![cfg_attr(not(test), no_std)]

pub const EPERM: i32 = 1;
pub const EACCES: i32 = 13;
pub const EINVAL: i32 = 22;
pub const EROFS: i32 = 30;

pub const S_ISUID: u32 = 0o4000;
pub const S_ISGID: u32 = 0o2000;
pub const S_ISVTX: u32 = 0o1000;
pub const S_PERM_MASK: u32 = 0o7777;
pub const S_EXEC_BITS: u32 = 0o0111;

pub const R_OK: u32 = 4;
pub const W_OK: u32 = 2;
pub const X_OK: u32 = 1;

pub const DIR_SCOPE_CONFINED: u64 = 1 << 0;
pub const DIR_SCOPE_READ_ONLY: u64 = 1 << 1;
pub const DIR_SCOPE_NOEXEC: u64 = 1 << 2;

pub const MAX_GROUPS: usize = 32;
pub const MAX_ACL_ENTRIES: usize = 8;

/// Kernel-stamped caller identity snapshot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Credentials {
    pub ruid: u32,
    pub euid: u32,
    pub rgid: u32,
    pub egid: u32,
    pub groups: [u32; MAX_GROUPS],
    pub group_count: usize,
}

impl Default for Credentials {
    fn default() -> Self {
        Self::root()
    }
}

impl Credentials {
    pub const fn root() -> Self {
        Self {
            ruid: 0,
            euid: 0,
            rgid: 0,
            egid: 0,
            groups: [0; MAX_GROUPS],
            group_count: 0,
        }
    }

    pub const fn from_ids(ruid: u32, euid: u32, rgid: u32, egid: u32) -> Self {
        Self {
            ruid,
            euid,
            rgid,
            egid,
            groups: [0; MAX_GROUPS],
            group_count: 0,
        }
    }

    pub fn with_groups(mut self, list: &[u32]) -> Self {
        let n = list.len().min(MAX_GROUPS);
        self.groups[..n].copy_from_slice(&list[..n]);
        self.group_count = n;
        self
    }

    pub const fn is_effective_root(&self) -> bool {
        self.euid == 0
    }

    pub const fn is_real_root(&self) -> bool {
        self.ruid == 0
    }

    pub fn in_effective_group(&self, gid: u32) -> bool {
        if self.egid == gid {
            return true;
        }
        self.groups[..self.group_count].contains(&gid)
    }

    pub fn in_real_group(&self, gid: u32) -> bool {
        if self.rgid == gid {
            return true;
        }
        self.groups[..self.group_count].contains(&gid)
    }
}

/// Optional lightweight per-node extended grant entry (no POSIX.1e mask complexity).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AclEntry {
    pub is_group: bool,
    pub id: u32,
    /// Low 3 bits: r=4, w=2, x=1.
    pub perms: u8,
}

/// Target node permission metadata.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NodePerms {
    pub uid: u32,
    pub gid: u32,
    pub mode: u32,
    pub is_dir: bool,
    pub acl: [AclEntry; MAX_ACL_ENTRIES],
    pub acl_count: usize,
}

impl NodePerms {
    pub const fn new(uid: u32, gid: u32, mode: u32, is_dir: bool) -> Self {
        Self {
            uid,
            gid,
            mode,
            is_dir,
            acl: [AclEntry {
                is_group: false,
                id: 0,
                perms: 0,
            }; MAX_ACL_ENTRIES],
            acl_count: 0,
        }
    }

    pub fn with_acl(mut self, entries: &[AclEntry]) -> Self {
        let n = entries.len().min(MAX_ACL_ENTRIES);
        self.acl[..n].copy_from_slice(&entries[..n]);
        self.acl_count = n;
        self
    }
}

fn check_acl_override(
    cred: &Credentials,
    node: &NodePerms,
    uid: u32,
    use_real_ids: bool,
) -> Option<u32> {
    if node.acl_count == 0 {
        return None;
    }
    // Explicit user entry has highest priority.
    for entry in &node.acl[..node.acl_count] {
        if !entry.is_group && entry.id == uid {
            return Some((entry.perms & 0x7) as u32);
        }
    }
    // Otherwise union matching group entries.
    let mut matched = false;
    let mut union_bits = 0u32;
    for entry in &node.acl[..node.acl_count] {
        if entry.is_group {
            let in_grp = if use_real_ids {
                cred.in_real_group(entry.id)
            } else {
                cred.in_effective_group(entry.id)
            };
            if in_grp {
                matched = true;
                union_bits |= (entry.perms & 0x7) as u32;
            }
        }
    }
    if matched { Some(union_bits) } else { None }
}

/// Core POSIX DAC access check (`mask` is a bitmask of `R_OK`, `W_OK`, `X_OK`).
pub fn check_access(
    cred: &Credentials,
    node: &NodePerms,
    mask: u32,
    use_real_ids: bool,
) -> Result<(), i32> {
    let want = mask & (R_OK | W_OK | X_OK);
    if want == 0 {
        return Ok(());
    }

    let uid = if use_real_ids { cred.ruid } else { cred.euid };
    if uid == 0 {
        // Root bypasses R/W and directory search, but executing a regular file
        // still requires at least one execute bit to be set.
        if (want & X_OK) != 0 && !node.is_dir && (node.mode & S_EXEC_BITS) == 0 {
            return Err(EACCES);
        }
        return Ok(());
    }

    if let Some(acl_bits) = check_acl_override(cred, node, uid, use_real_ids) {
        return if (acl_bits & want) == want {
            Ok(())
        } else {
            Err(EACCES)
        };
    }

    let granted = if uid == node.uid {
        (node.mode >> 6) & 0x7
    } else {
        let in_grp = if use_real_ids {
            cred.in_real_group(node.gid)
        } else {
            cred.in_effective_group(node.gid)
        };
        if in_grp {
            (node.mode >> 3) & 0x7
        } else {
            node.mode & 0x7
        }
    };

    if (granted & want) == want {
        Ok(())
    } else {
        Err(EACCES)
    }
}

/// Check directory traversal (`X_OK`).
pub fn check_traverse(cred: &Credentials, dir: &NodePerms) -> Result<(), i32> {
    check_access(cred, dir, X_OK, false)
}

/// Check `Directory.open` permission with directory-handle scope attenuation.
pub fn check_open(
    cred: &Credentials,
    node: &NodePerms,
    read: bool,
    write: bool,
    exec: bool,
    scope_flags: u64,
) -> Result<(), i32> {
    if write && (scope_flags & DIR_SCOPE_READ_ONLY) != 0 {
        return Err(EROFS);
    }
    if exec && (scope_flags & DIR_SCOPE_NOEXEC) != 0 {
        return Err(EACCES);
    }
    let mut mask = 0u32;
    if read {
        mask |= R_OK;
    }
    if write {
        mask |= W_OK;
    }
    if exec {
        mask |= X_OK;
    }
    check_access(cred, node, mask, false)
}

/// Check creating a new entry inside `parent`.
pub fn check_create(cred: &Credentials, parent: &NodePerms, scope_flags: u64) -> Result<(), i32> {
    if (scope_flags & DIR_SCOPE_READ_ONLY) != 0 {
        return Err(EROFS);
    }
    check_access(cred, parent, W_OK | X_OK, false)
}

/// Check unlinking or renaming `target` out of `parent` (enforces Sticky Bit).
pub fn check_remove(
    cred: &Credentials,
    parent: &NodePerms,
    target: &NodePerms,
    scope_flags: u64,
) -> Result<(), i32> {
    if (scope_flags & DIR_SCOPE_READ_ONLY) != 0 {
        return Err(EROFS);
    }
    check_access(cred, parent, W_OK | X_OK, false)?;
    if (parent.mode & S_ISVTX) != 0
        && cred.euid != 0
        && cred.euid != parent.uid
        && cred.euid != target.uid
    {
        return Err(EPERM);
    }
    Ok(())
}

/// Validate `chmod` and return the effective permission bits (preserving file type bits).
pub fn check_chmod(
    cred: &Credentials,
    target: &NodePerms,
    requested_mode: u32,
    scope_flags: u64,
) -> Result<u32, i32> {
    if (scope_flags & DIR_SCOPE_READ_ONLY) != 0 {
        return Err(EROFS);
    }
    if cred.euid != 0 && cred.euid != target.uid {
        return Err(EPERM);
    }
    let mut perm = requested_mode & S_PERM_MASK;
    if cred.euid != 0 && !cred.in_effective_group(target.gid) {
        perm &= !S_ISGID;
    }
    let file_type = target.mode & !S_PERM_MASK;
    Ok(file_type | perm)
}

/// Validate `chown` and return `(effective_uid, effective_gid, effective_mode)`.
pub fn check_chown(
    cred: &Credentials,
    target: &NodePerms,
    new_uid: Option<u32>,
    new_gid: Option<u32>,
    scope_flags: u64,
) -> Result<(u32, u32, u32), i32> {
    if (scope_flags & DIR_SCOPE_READ_ONLY) != 0 {
        return Err(EROFS);
    }
    let eff_uid = new_uid.unwrap_or(target.uid);
    let eff_gid = new_gid.unwrap_or(target.gid);
    if cred.euid != 0 {
        if eff_uid != target.uid {
            return Err(EPERM);
        }
        if cred.euid != target.uid {
            return Err(EPERM);
        }
        if eff_gid != target.gid && !cred.in_effective_group(eff_gid) {
            return Err(EPERM);
        }
    }
    let mut eff_mode = target.mode;
    if !target.is_dir && (eff_uid != target.uid || eff_gid != target.gid) {
        eff_mode &= !(S_ISUID | S_ISGID);
    }
    Ok((eff_uid, eff_gid, eff_mode))
}

/// Compute `(uid, gid, mode)` for a newly created node inside `parent`.
pub fn new_node_ownership(
    cred: &Credentials,
    parent: &NodePerms,
    requested_mode: u32,
    is_dir: bool,
) -> (u32, u32, u32) {
    let uid = cred.euid;
    let gid = if (parent.mode & S_ISGID) != 0 {
        parent.gid
    } else {
        cred.egid
    };
    let mut perm = requested_mode & S_PERM_MASK;
    if is_dir && (parent.mode & S_ISGID) != 0 {
        perm |= S_ISGID;
    }
    let file_type = requested_mode & !S_PERM_MASK;
    (uid, gid, file_type | perm)
}

/// Clear `S_ISUID`/`S_ISGID` on non-root data writes/truncates.
pub const fn mode_after_data_write(cred: &Credentials, current_mode: u32, is_dir: bool) -> u32 {
    if is_dir || cred.euid == 0 {
        current_mode
    } else {
        current_mode & !(S_ISUID | S_ISGID)
    }
}

/// Synthesize POSIX permission bits for filesystems without native metadata (FAT32/exFAT).
pub const fn synthesize_fat_mode(is_dir: bool, read_only: bool, dmask: u32, fmask: u32) -> u32 {
    let base = if is_dir {
        0o040000 | (0o777 & !dmask)
    } else {
        0o100000 | (0o777 & !fmask)
    };
    if read_only {
        base & !0o222
    } else {
        base
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn root_bypasses_rw_but_requires_exec_bit_for_regular_files() {
        let root = Credentials::root();
        let file = NodePerms::new(1000, 1000, 0o100600, false);
        assert_eq!(check_access(&root, &file, R_OK | W_OK, false), Ok(()));
        assert_eq!(check_access(&root, &file, X_OK, false), Err(EACCES));

        let exec_file = NodePerms::new(1000, 1000, 0o100601, false);
        assert_eq!(check_access(&root, &exec_file, X_OK, false), Ok(()));

        let dir = NodePerms::new(1000, 1000, 0o040000, true);
        assert_eq!(check_access(&root, &dir, X_OK, false), Ok(()));
    }

    #[test]
    fn owner_group_other_precedence_and_supplementary_groups() {
        let owner = Credentials::from_ids(1000, 1000, 1000, 1000);
        // Owner bits are 000 even though group/other allow rwx: owner must be denied!
        let node = NodePerms::new(1000, 1000, 0o100077, false);
        assert_eq!(check_access(&owner, &node, R_OK, false), Err(EACCES));

        let grp_user = Credentials::from_ids(1001, 1001, 1001, 1001).with_groups(&[200, 1000]);
        assert_eq!(check_access(&grp_user, &node, R_OK | W_OK, false), Ok(()));

        let other = Credentials::from_ids(1002, 1002, 1002, 1002);
        assert_eq!(check_access(&other, &node, R_OK, false), Ok(()));
    }

    #[test]
    fn real_vs_effective_ids_for_access() {
        let cred = Credentials::from_ids(1000, 0, 1000, 0);
        let root_file = NodePerms::new(0, 0, 0o100600, false);
        assert_eq!(check_access(&cred, &root_file, R_OK, false), Ok(()));
        assert_eq!(check_access(&cred, &root_file, R_OK, true), Err(EACCES));
    }

    #[test]
    fn sticky_bit_prevents_non_owner_unlink() {
        let tmp = NodePerms::new(0, 0, 0o041777, true);
        let alice_file = NodePerms::new(1000, 1000, 0o100644, false);
        let alice = Credentials::from_ids(1000, 1000, 1000, 1000);
        let bob = Credentials::from_ids(1001, 1001, 1001, 1001);
        let root = Credentials::root();

        assert_eq!(check_remove(&alice, &tmp, &alice_file, 0), Ok(()));
        assert_eq!(check_remove(&bob, &tmp, &alice_file, 0), Err(EPERM));
        assert_eq!(check_remove(&root, &tmp, &alice_file, 0), Ok(()));
    }

    #[test]
    fn scope_flags_enforce_ro_and_noexec() {
        let root = Credentials::root();
        let file = NodePerms::new(0, 0, 0o100755, false);
        assert_eq!(
            check_open(&root, &file, true, true, false, DIR_SCOPE_READ_ONLY),
            Err(EROFS)
        );
        assert_eq!(
            check_open(&root, &file, true, false, true, DIR_SCOPE_NOEXEC),
            Err(EACCES)
        );
        assert_eq!(
            check_open(&root, &file, true, false, false, DIR_SCOPE_READ_ONLY | DIR_SCOPE_NOEXEC),
            Ok(())
        );
    }

    #[test]
    fn chmod_chown_and_setgid_inheritance() {
        let alice = Credentials::from_ids(1000, 1000, 1000, 1000).with_groups(&[50]);
        let bob = Credentials::from_ids(1001, 1001, 1001, 1001);
        let file = NodePerms::new(1000, 1000, 0o104755, false);

        // Bob cannot chmod Alice's file.
        assert_eq!(check_chmod(&bob, &file, 0o644, 0), Err(EPERM));
        // Alice cannot chown to Bob.
        assert_eq!(check_chown(&alice, &file, Some(1001), None, 0), Err(EPERM));
        // Alice can chgrp to supplementary group 50, clearing S_ISUID.
        let (u, g, m) = check_chown(&alice, &file, None, Some(50), 0).unwrap();
        assert_eq!((u, g, m), (1000, 50, 0o100755));

        // Parent with S_ISGID propagates gid and S_ISGID to subdirs.
        let parent = NodePerms::new(0, 50, 0o042775, true);
        let (nu, ng, nm) = new_node_ownership(&alice, &parent, 0o040755, true);
        assert_eq!((nu, ng, nm), (1000, 50, 0o042755));
    }

    #[test]
    fn lightweight_acl_override() {
        let bob = Credentials::from_ids(1001, 1001, 1001, 1001);
        let node = NodePerms::new(1000, 1000, 0o100600, false).with_acl(&[AclEntry {
            is_group: false,
            id: 1001,
            perms: (R_OK | W_OK) as u8,
        }]);
        assert_eq!(check_access(&bob, &node, R_OK | W_OK, false), Ok(()));
        assert_eq!(check_access(&bob, &node, X_OK, false), Err(EACCES));
    }

    #[test]
    fn fat_mode_synthesis() {
        assert_eq!(synthesize_fat_mode(true, false, 0o022, 0o022), 0o040755);
        assert_eq!(synthesize_fat_mode(false, false, 0o022, 0o022), 0o100755);
        assert_eq!(synthesize_fat_mode(false, true, 0o022, 0o022), 0o100555);
    }
}
