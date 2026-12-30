//! Structured account, group, credential, and privilege-elevation policy store
//! for `authd` (replaces /etc/passwd, /etc/group, /etc/shadow, and /etc/sudoers).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::crypto;

pub const USER_FLAG_LOCKED: u32 = 1 << 0;
pub const USER_FLAG_NO_LOGIN: u32 = 1 << 1;
pub const USER_FLAG_ADMIN: u32 = 1 << 2;

pub const WHEEL_GID: u32 = 10;
pub const TTY_GID: u32 = 5;
pub const NOGROUP_GID: u32 = 65534;
pub const NOBODY_UID: u32 = 65534;

pub const EPERM: i64 = 1;
pub const ENOENT: i64 = 2;
pub const EAGAIN: i64 = 11;
pub const EACCES: i64 = 13;
pub const EBUSY: i64 = 16;
pub const EEXIST: i64 = 17;
pub const EINVAL: i64 = 22;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct UserRecord {
    pub uid: u32,
    pub primary_gid: u32,
    pub flags: u32,
    pub name: String,
    pub home: String,
    pub shell: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct GroupRecord {
    pub gid: u32,
    pub name: String,
    pub members: Vec<u32>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum CredentialKind {
    /// Empty password allowed for local login (dev / bootstrap default for root).
    NoPasswordLocal,
    /// PBKDF2-HMAC-SHA256 encoded password hash.
    PasswordHash(String),
    /// Ed25519 public key (hex) reserved for future SSH/key auth.
    Ed25519PubKey(String),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CredentialRecord {
    pub uid: u32,
    pub kind: CredentialKind,
    #[serde(default)]
    pub failed_attempts: u32,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct AuthDatabaseSnapshot {
    pub users: Vec<UserRecord>,
    pub groups: Vec<GroupRecord>,
    pub credentials: Vec<CredentialRecord>,
}

pub struct AuthStore {
    users: BTreeMap<u32, UserRecord>,
    groups: BTreeMap<u32, GroupRecord>,
    credentials: BTreeMap<u32, CredentialRecord>,
    next_uid: u32,
}

impl AuthStore {
    /// Construct a store pre-populated with standard NaOS system accounts.
    pub fn with_defaults() -> Self {
        let mut store = Self {
            users: BTreeMap::new(),
            groups: BTreeMap::new(),
            credentials: BTreeMap::new(),
            next_uid: 1000,
        };
        store.insert_default_records();
        store
    }

    fn insert_default_records(&mut self) {
        let default_users = [
            UserRecord {
                uid: 0,
                primary_gid: 0,
                flags: USER_FLAG_ADMIN,
                name: "root".into(),
                home: "/root".into(),
                shell: "/bin/sh".into(),
            },
            UserRecord {
                uid: 1,
                primary_gid: 1,
                flags: USER_FLAG_NO_LOGIN,
                name: "_authd".into(),
                home: "/".into(),
                shell: "/bin/false".into(),
            },
            UserRecord {
                uid: 2,
                primary_gid: 2,
                flags: USER_FLAG_NO_LOGIN,
                name: "_vfsd".into(),
                home: "/".into(),
                shell: "/bin/false".into(),
            },
            UserRecord {
                uid: 3,
                primary_gid: 3,
                flags: USER_FLAG_NO_LOGIN,
                name: "_netd".into(),
                home: "/".into(),
                shell: "/bin/false".into(),
            },
            UserRecord {
                uid: 4,
                primary_gid: 4,
                flags: USER_FLAG_NO_LOGIN,
                name: "_udsd".into(),
                home: "/".into(),
                shell: "/bin/false".into(),
            },
            UserRecord {
                uid: NOBODY_UID,
                primary_gid: NOGROUP_GID,
                flags: USER_FLAG_NO_LOGIN,
                name: "nobody".into(),
                home: "/".into(),
                shell: "/bin/false".into(),
            },
        ];
        for u in default_users {
            self.users.insert(u.uid, u);
        }

        let default_groups = [
            GroupRecord {
                gid: 0,
                name: "root".into(),
                members: vec![0],
            },
            GroupRecord {
                gid: TTY_GID,
                name: "tty".into(),
                members: vec![0],
            },
            GroupRecord {
                gid: WHEEL_GID,
                name: "wheel".into(),
                members: vec![0],
            },
            GroupRecord {
                gid: NOGROUP_GID,
                name: "nogroup".into(),
                members: vec![NOBODY_UID],
            },
        ];
        for g in default_groups {
            self.groups.insert(g.gid, g);
        }

        // Root defaults to local passwordless until `passwd` sets a password.
        self.credentials.insert(
            0,
            CredentialRecord {
                uid: 0,
                kind: CredentialKind::NoPasswordLocal,
                failed_attempts: 0,
            },
        );
    }

    pub fn to_toml(&self) -> Result<String, String> {
        let snap = AuthDatabaseSnapshot {
            users: self.users.values().cloned().collect(),
            groups: self.groups.values().cloned().collect(),
            credentials: self.credentials.values().cloned().collect(),
        };
        toml::to_string_pretty(&snap).map_err(|e| e.to_string())
    }

    pub fn from_toml(text: &str) -> Result<Self, String> {
        let snap: AuthDatabaseSnapshot = toml::from_str(text).map_err(|e| e.to_string())?;
        let mut store = Self {
            users: BTreeMap::new(),
            groups: BTreeMap::new(),
            credentials: BTreeMap::new(),
            next_uid: 1000,
        };
        for u in snap.users {
            if u.uid >= store.next_uid && u.uid < NOBODY_UID {
                store.next_uid = u.uid + 1;
            }
            store.users.insert(u.uid, u);
        }
        for g in snap.groups {
            store.groups.insert(g.gid, g);
        }
        for c in snap.credentials {
            store.credentials.insert(c.uid, c);
        }
        if !store.users.contains_key(&0) {
            store.insert_default_records();
        }
        Ok(store)
    }

    pub fn lookup_user_by_uid(&self, uid: u32) -> Option<&UserRecord> {
        self.users.get(&uid)
    }

    pub fn lookup_user_by_name(&self, name: &str) -> Option<&UserRecord> {
        self.users.values().find(|u| u.name == name)
    }

    pub fn lookup_group_by_gid(&self, gid: u32) -> Option<&GroupRecord> {
        self.groups.get(&gid)
    }

    pub fn lookup_group_by_name(&self, name: &str) -> Option<&GroupRecord> {
        self.groups.values().find(|g| g.name == name)
    }

    pub fn list_users(&self, after_uid: u32, max_count: usize) -> Vec<UserRecord> {
        self.users
            .values()
            .filter(|u| after_uid == 0 || u.uid > after_uid)
            .take(max_count)
            .cloned()
            .collect()
    }

    pub fn groups_for_uid(&self, uid: u32) -> Vec<u32> {
        let mut out = Vec::new();
        for g in self.groups.values() {
            if g.members.contains(&uid) {
                out.push(g.gid);
            }
        }
        out
    }

    pub fn create_user(
        &mut self,
        mut spec: UserRecord,
        initial_password: Option<&[u8]>,
        salt: &[u8],
    ) -> Result<u32, i64> {
        if spec.name.is_empty() || spec.name.len() > 64 {
            return Err(EINVAL);
        }
        if self.lookup_user_by_name(&spec.name).is_some() {
            return Err(EEXIST);
        }
        if spec.uid == 0 {
            while self.users.contains_key(&self.next_uid) {
                self.next_uid += 1;
            }
            spec.uid = self.next_uid;
            self.next_uid += 1;
        } else if self.users.contains_key(&spec.uid) {
            return Err(EEXIST);
        }
        if spec.primary_gid == 0 {
            spec.primary_gid = spec.uid;
        }
        if spec.home.is_empty() {
            spec.home = format!("/home/{}", spec.name);
        }
        if spec.shell.is_empty() {
            spec.shell = "/bin/sh".into();
        }
        let uid = spec.uid;
        let gid = spec.primary_gid;
        let name = spec.name.clone();
        self.users.insert(uid, spec);
        self.groups.entry(gid).or_insert_with(|| GroupRecord {
            gid,
            name,
            members: vec![uid],
        });
        let kind = match initial_password {
            Some(pw) if !pw.is_empty() => {
                CredentialKind::PasswordHash(crypto::hash_password(pw, salt, crypto::DEFAULT_ITERATIONS))
            }
            _ => CredentialKind::NoPasswordLocal,
        };
        self.credentials.insert(
            uid,
            CredentialRecord {
                uid,
                kind,
                failed_attempts: 0,
            },
        );
        Ok(uid)
    }

    pub fn update_user(
        &mut self,
        uid: u32,
        mask: u32,
        primary_gid: u32,
        flags: u32,
        name: &str,
        home: &str,
        shell: &str,
    ) -> Result<(), i64> {
        const MASK_PRIMARY_GID: u32 = 1 << 0;
        const MASK_HOME: u32 = 1 << 1;
        const MASK_SHELL: u32 = 1 << 2;
        const MASK_FLAGS: u32 = 1 << 3;
        const MASK_NAME: u32 = 1 << 4;

        if !self.users.contains_key(&uid) {
            return Err(ENOENT);
        }
        if (mask & MASK_NAME) != 0 {
            if name.is_empty() || name.len() > 64 {
                return Err(EINVAL);
            }
            if self
                .users
                .values()
                .any(|u| u.uid != uid && u.name == name)
            {
                return Err(EEXIST);
            }
        }
        let user = self.users.get_mut(&uid).ok_or(ENOENT)?;
        if (mask & MASK_PRIMARY_GID) != 0 {
            user.primary_gid = primary_gid;
        }
        if (mask & MASK_HOME) != 0 && !home.is_empty() {
            user.home = home.to_string();
        }
        if (mask & MASK_SHELL) != 0 && !shell.is_empty() {
            user.shell = shell.to_string();
        }
        if (mask & MASK_FLAGS) != 0 {
            user.flags = flags;
        }
        if (mask & MASK_NAME) != 0 {
            user.name = name.to_string();
        }
        Ok(())
    }

    pub fn delete_user(&mut self, uid: u32) -> Result<(), i64> {
        if uid == 0 {
            return Err(EBUSY);
        }
        if self.users.remove(&uid).is_none() {
            return Err(ENOENT);
        }
        self.credentials.remove(&uid);
        for g in self.groups.values_mut() {
            g.members.retain(|&m| m != uid);
        }
        Ok(())
    }

    pub fn set_group_membership(&mut self, gid: u32, uid: u32, present: bool) -> Result<(), i64> {
        if !self.users.contains_key(&uid) {
            return Err(ENOENT);
        }
        let group = self.groups.get_mut(&gid).ok_or(ENOENT)?;
        if present {
            if !group.members.contains(&uid) {
                group.members.push(uid);
            }
        } else {
            group.members.retain(|&m| m != uid);
        }
        Ok(())
    }

    pub fn verify_credentials(&mut self, name: &str, secret: &[u8]) -> Result<u32, i64> {
        let user = self.lookup_user_by_name(name).ok_or(ENOENT)?.clone();
        if (user.flags & (USER_FLAG_LOCKED | USER_FLAG_NO_LOGIN)) != 0 {
            return Err(EACCES);
        }
        let cred = self.credentials.get_mut(&user.uid).ok_or(EACCES)?;
        if cred.failed_attempts >= 8 {
            return Err(EAGAIN);
        }
        let ok = match &cred.kind {
            CredentialKind::NoPasswordLocal => secret.is_empty(),
            CredentialKind::PasswordHash(encoded) => crypto::verify_password(secret, encoded),
            CredentialKind::Ed25519PubKey(_) => false,
        };
        if ok {
            cred.failed_attempts = 0;
            Ok(user.uid)
        } else {
            cred.failed_attempts = cred.failed_attempts.saturating_add(1);
            Err(EACCES)
        }
    }

    pub fn change_password(
        &mut self,
        caller_euid: u32,
        target_uid: u32,
        old_secret: &[u8],
        new_secret: &[u8],
        salt: &[u8],
    ) -> Result<(), i64> {
        if !self.users.contains_key(&target_uid) {
            return Err(ENOENT);
        }
        if caller_euid != 0 && caller_euid != target_uid {
            return Err(EPERM);
        }
        if caller_euid != 0 {
            let name = self.users.get(&target_uid).ok_or(ENOENT)?.name.clone();
            self.verify_credentials(&name, old_secret)?;
        }
        let kind = if new_secret.is_empty() {
            if caller_euid != 0 {
                return Err(EINVAL);
            }
            CredentialKind::NoPasswordLocal
        } else {
            CredentialKind::PasswordHash(crypto::hash_password(
                new_secret,
                salt,
                crypto::DEFAULT_ITERATIONS,
            ))
        };
        self.credentials.insert(
            target_uid,
            CredentialRecord {
                uid: target_uid,
                kind,
                failed_attempts: 0,
            },
        );
        Ok(())
    }

    /// Authorize `open_session`:
    /// - `sudo_policy`: caller must be `root`, `ADMIN`, or member of `wheel` group,
    ///   and verify caller's own password (unless caller is already root).
    /// - normal `login`/`su`: if caller is root, allow without password; otherwise verify
    ///   target user's password.
    pub fn authorize_session(
        &mut self,
        caller_euid: u32,
        target_name: &str,
        secret: &[u8],
        sudo_policy: bool,
    ) -> Result<UserRecord, i64> {
        let target = self.lookup_user_by_name(target_name).ok_or(ENOENT)?.clone();
        if (target.flags & (USER_FLAG_LOCKED | USER_FLAG_NO_LOGIN)) != 0 {
            return Err(EACCES);
        }
        if caller_euid == 0 {
            return Ok(target);
        }
        if sudo_policy {
            let caller = self.lookup_user_by_uid(caller_euid).ok_or(EPERM)?.clone();
            let in_wheel = self
                .groups
                .get(&WHEEL_GID)
                .map(|g| g.members.contains(&caller_euid))
                .unwrap_or(false);
            if (caller.flags & USER_FLAG_ADMIN) == 0 && !in_wheel {
                return Err(EPERM);
            }
            self.verify_credentials(&caller.name, secret)?;
            return Ok(target);
        }
        self.verify_credentials(target_name, secret)?;
        Ok(target)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn create_verify_passwd_and_sudo_policy() {
        let mut store = AuthStore::with_defaults();
        let salt = [0x11u8; 16];

        let alice_uid = store
            .create_user(
                UserRecord {
                    uid: 0,
                    primary_gid: 0,
                    flags: 0,
                    name: "alice".into(),
                    home: String::new(),
                    shell: String::new(),
                },
                Some(b"alice-pass"),
                &salt,
            )
            .unwrap();
        assert_eq!(alice_uid, 1000);

        // Wrong password fails, correct password succeeds.
        assert_eq!(store.verify_credentials("alice", b"wrong"), Err(EACCES));
        assert_eq!(store.verify_credentials("alice", b"alice-pass"), Ok(1000));

        // Non-wheel user cannot sudo to root.
        assert_eq!(
            store.authorize_session(alice_uid, "root", b"alice-pass", true),
            Err(EPERM)
        );

        // Adding alice to wheel enables sudo with alice's own password.
        store
            .set_group_membership(WHEEL_GID, alice_uid, true)
            .unwrap();
        let target = store
            .authorize_session(alice_uid, "root", b"alice-pass", true)
            .unwrap();
        assert_eq!(target.uid, 0);

        // Alice can change her own password with old password, cannot change root's.
        assert_eq!(
            store.change_password(alice_uid, 0, b"", b"hacked", &salt),
            Err(EPERM)
        );
        store
            .change_password(alice_uid, alice_uid, b"alice-pass", b"new-pass", &salt)
            .unwrap();
        assert_eq!(store.verify_credentials("alice", b"new-pass"), Ok(1000));

        // Roundtrip TOML persistence.
        let toml_text = store.to_toml().unwrap();
        let restored = AuthStore::from_toml(&toml_text).unwrap();
        assert_eq!(restored.lookup_user_by_name("alice").unwrap().uid, 1000);
    }
}
