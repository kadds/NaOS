//! OS-independent BSD `flock` lock table.
//!
//! `LockTable` owns lock state only; endpoint lifetime, blocking, and
//! responder delivery stay in the filesystem worker. A `FileSessionId` is an
//! open file description identity, so `dup`/`fork` naturally share one holder
//! while the final endpoint close releases it.

#![no_std]

extern crate alloc;

use alloc::collections::{BTreeMap, VecDeque};
use alloc::vec::Vec;

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct LockKey {
    pub mount_id: u64,
    pub inode_id: u64,
}

impl LockKey {
    pub const fn new(mount_id: u64, inode_id: u64) -> Self {
        Self { mount_id, inode_id }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LockMode {
    Shared,
    Exclusive,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LockOperation {
    Shared,
    Exclusive,
    Unlock,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LockError {
    WouldBlock,
    Interrupted,
    Invalid,
    BadHandle,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Waiter {
    pub session_id: u64,
    pub mode: LockMode,
    pub request_id: u64,
    pub responder: u64,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct LockEntry {
    pub holders: BTreeMap<u64, LockMode>,
    pub waiters: VecDeque<Waiter>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Grant {
    pub key: LockKey,
    pub session_id: u64,
    pub mode: LockMode,
    pub request_id: u64,
    pub responder: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AcquireOutcome {
    Acquired,
    WouldBlock,
    Queued { request_id: u64 },
}

impl AcquireOutcome {
    pub fn queued_request(&self) -> Option<u64> {
        match self {
            Self::Queued { request_id } => Some(*request_id),
            _ => None,
        }
    }
}

#[derive(Default)]
pub struct LockTable {
    entries: BTreeMap<LockKey, LockEntry>,
    deferred_grants: Vec<Grant>,
    next_request_id: u64,
}

impl LockTable {
    pub fn new() -> Self {
        Self {
            entries: BTreeMap::new(),
            deferred_grants: Vec::new(),
            next_request_id: 1,
        }
    }

    /// Acquire, upgrade, downgrade, or idempotently re-acquire a lock.
    ///
    /// Blocking requesters that cannot be granted immediately are appended to
    /// the entry's FIFO wait queue. Grants produced by an atomic downgrade are
    /// returned by [`LockTable::acquire_with_grants`] or
    /// [`LockTable::take_grants`].
    pub fn acquire(
        &mut self,
        key: LockKey,
        session_id: u64,
        mode: LockMode,
        nonblock: bool,
        responder: u64,
    ) -> AcquireOutcome {
        let request_id = self.next_request_id.max(1);
        let entry = self.entries.entry(key).or_default();
        let current = entry.holders.get(&session_id).copied();
        match (current, mode) {
            (Some(LockMode::Shared), LockMode::Shared)
            | (Some(LockMode::Exclusive), LockMode::Exclusive) => AcquireOutcome::Acquired,
            (Some(LockMode::Exclusive), LockMode::Shared) => {
                // Atomic downgrade wakes as many consecutive shared waiters as
                // the new state permits, stopping before an exclusive waiter.
                entry.holders.insert(session_id, LockMode::Shared);
                let woken = Self::wake_compatible(key, entry);
                self.deferred_grants.extend(woken);
                AcquireOutcome::Acquired
            }
            (Some(LockMode::Shared), LockMode::Exclusive) => {
                let sole_holder = entry.holders.len() == 1
                    && entry.holders.get(&session_id) == Some(&LockMode::Shared);
                if sole_holder {
                    entry.holders.insert(session_id, LockMode::Exclusive);
                    return AcquireOutcome::Acquired;
                }
                // BSD/Linux flock upgrade semantics: release our shared hold
                // before waiting so two shared holders cannot deadlock each
                // other while both wait for exclusivity.
                entry.holders.remove(&session_id);
                if nonblock {
                    return AcquireOutcome::WouldBlock;
                }
                entry.waiters.push_back(Waiter {
                    session_id,
                    mode: LockMode::Exclusive,
                    request_id,
                    responder,
                });
                self.next_request_id = request_id.wrapping_add(1).max(1);
                AcquireOutcome::Queued { request_id }
            }
            (None, _) => {
                let compatible = match mode {
                    LockMode::Shared => Self::shared_compatible(entry),
                    LockMode::Exclusive => entry.holders.is_empty(),
                };
                if compatible && entry.waiters.is_empty() {
                    entry.holders.insert(session_id, mode);
                    return AcquireOutcome::Acquired;
                }
                if nonblock {
                    return AcquireOutcome::WouldBlock;
                }
                entry.waiters.push_back(Waiter {
                    session_id,
                    mode,
                    request_id,
                    responder,
                });
                self.next_request_id = request_id.wrapping_add(1).max(1);
                AcquireOutcome::Queued { request_id }
            }
        }
    }

    /// Like [`LockTable::acquire`], but also returns waiters granted by an
    /// atomic exclusive-to-shared downgrade.
    pub fn acquire_with_grants(
        &mut self,
        key: LockKey,
        session_id: u64,
        mode: LockMode,
        nonblock: bool,
        responder: u64,
    ) -> (AcquireOutcome, Vec<Grant>) {
        let mutable = self.acquire(key, session_id, mode, nonblock, responder);
        let grants = core::mem::take(&mut self.deferred_grants);
        (mutable, grants)
    }

    pub fn take_grants(&mut self) -> Vec<Grant> {
        core::mem::take(&mut self.deferred_grants)
    }

    pub fn unlock(&mut self, key: LockKey, session_id: u64) -> Vec<Grant> {
        let mut grants = Vec::new();
        if let Some(entry) = self.entries.get_mut(&key) {
            if entry.holders.remove(&session_id).is_some() {
                grants = Self::wake_compatible(key, entry);
            }
            Self::prune(&mut self.entries, key);
        }
        grants
    }

    /// Remove one queued request (for example after caller cancellation) and
    /// wake waiters that become compatible when a queue head disappears.
    pub fn cancel_wait(&mut self, key: LockKey, session_id: u64, request_id: u64) -> Vec<Grant> {
        let mut grants = Vec::new();
        if let Some(entry) = self.entries.get_mut(&key) {
            if let Some(position) = entry
                .waiters
                .iter()
                .position(|waiter| waiter.session_id == session_id && waiter.request_id == request_id)
            {
                entry.waiters.remove(position);
                grants = Self::wake_compatible(key, entry);
            }
            Self::prune(&mut self.entries, key);
        }
        grants
    }

    /// Release every lock and pending request owned by `session_id`.
    ///
    /// This is the endpoint-close/crash cleanup path. Returned grants must be
    /// answered on their registered responders before the waiter is dropped.
    pub fn release_session(&mut self, session_id: u64) -> Vec<Grant> {
        let mut grants = Vec::new();
        let keys: Vec<LockKey> = self.entries.keys().copied().collect();
        for key in keys {
            let mut changed = false;
            if let Some(entry) = self.entries.get_mut(&key) {
                if entry.holders.remove(&session_id).is_some() {
                    changed = true;
                }
                let before = entry.waiters.len();
                entry.waiters.retain(|waiter| waiter.session_id != session_id);
                if entry.waiters.len() != before {
                    changed = true;
                }
                if changed {
                    grants.append(&mut Self::wake_compatible(key, entry));
                }
                Self::prune(&mut self.entries, key);
            }
        }
        grants
    }

    pub fn entry(&self, key: LockKey) -> Option<&LockEntry> {
        self.entries.get(&key)
    }

    pub fn holder_mode(&self, key: LockKey, session_id: u64) -> Option<LockMode> {
        self.entries
            .get(&key)
            .and_then(|entry| entry.holders.get(&session_id).copied())
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn pending_count(&self) -> usize {
        self.entries.values().map(|entry| entry.waiters.len()).sum()
    }

    fn shared_compatible(entry: &LockEntry) -> bool {
        !entry
            .holders
            .values()
            .any(|mode| *mode == LockMode::Exclusive)
    }

    fn wake_compatible(key: LockKey, entry: &mut LockEntry) -> Vec<Grant> {
        let mut grants = Vec::new();
        if entry.waiters.is_empty() {
            return grants;
        }
        if entry.holders.is_empty() {
            if let Some(waiter) = entry.waiters.front() {
                if waiter.mode == LockMode::Exclusive {
                    let waiter = entry.waiters.pop_front().expect("front exists");
                    entry.holders.insert(waiter.session_id, LockMode::Exclusive);
                    grants.push(Grant {
                        key,
                        session_id: waiter.session_id,
                        mode: waiter.mode,
                        request_id: waiter.request_id,
                        responder: waiter.responder,
                    });
                    return grants;
                }
            }
        }
        while Self::shared_compatible(entry) {
            let Some(front) = entry.waiters.front() else {
                break;
            };
            if front.mode != LockMode::Shared {
                break;
            }
            let waiter = entry.waiters.pop_front().expect("front exists");
            entry
                .holders
                .entry(waiter.session_id)
                .or_insert(LockMode::Shared);
            grants.push(Grant {
                key,
                session_id: waiter.session_id,
                mode: waiter.mode,
                request_id: waiter.request_id,
                responder: waiter.responder,
            });
        }
        grants
    }

    fn prune(entries: &mut BTreeMap<LockKey, LockEntry>, key: LockKey) {
        if entries
            .get(&key)
            .is_some_and(|entry| entry.holders.is_empty() && entry.waiters.is_empty())
        {
            entries.remove(&key);
        }
    }

}

impl core::fmt::Debug for LockTable {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        formatter
            .debug_struct("LockTable")
            .field("entries", &self.entries)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(inode: u64) -> LockKey {
        LockKey::new(1, inode)
    }

    #[test]
    fn shared_and_exclusive_acquire_and_wake_in_fifo_order() {
        let mut table = LockTable::new();
        assert_eq!(
            table.acquire(key(1), 1, LockMode::Shared, false, 0),
            AcquireOutcome::Acquired
        );
        assert_eq!(
            table.acquire(key(1), 2, LockMode::Shared, false, 0),
            AcquireOutcome::Acquired
        );
        assert_eq!(
            table.acquire(key(1), 3, LockMode::Exclusive, true, 0),
            AcquireOutcome::WouldBlock
        );
        let queued = table.acquire(key(1), 3, LockMode::Exclusive, false, 31);
        let request = queued.queued_request().expect("queued");
        assert_eq!(table.entry(key(1)).unwrap().waiters.len(), 1);

        let grants = table
            .acquire_with_grants(key(1), 4, LockMode::Shared, false, 41)
            .1;
        assert!(grants.is_empty());
        assert_eq!(table.entry(key(1)).unwrap().waiters.len(), 2);

        let grants = table.unlock(key(1), 1);
        assert!(grants.is_empty());
        let grants = table.unlock(key(1), 2);
        assert_eq!(grants.len(), 1);
        assert_eq!(grants[0].session_id, 3);
        assert_eq!(grants[0].request_id, request);
        assert_eq!(grants[0].responder, 31);
        assert_eq!(table.holder_mode(key(1), 3), Some(LockMode::Exclusive));

        let grants = table.unlock(key(1), 3);
        assert_eq!(grants.len(), 1);
        assert_eq!(grants[0].session_id, 4);
        assert_eq!(table.holder_mode(key(1), 4), Some(LockMode::Shared));
    }

    #[test]
    fn repeated_locks_are_idempotent() {
        let mut table = LockTable::new();
        assert_eq!(
            table.acquire(key(1), 1, LockMode::Shared, true, 0),
            AcquireOutcome::Acquired
        );
        assert_eq!(
            table.acquire(key(1), 1, LockMode::Shared, true, 0),
            AcquireOutcome::Acquired
        );
        assert_eq!(
            table.acquire(key(1), 2, LockMode::Exclusive, false, 20),
            AcquireOutcome::Queued { request_id: 1 }
        );
        assert_eq!(
            table.acquire(key(1), 1, LockMode::Shared, false, 10),
            AcquireOutcome::Acquired
        );
    }

    #[test]
    fn downgrade_wakes_consecutive_shared_waiters_but_stops_at_exclusive() {
        let mut table = LockTable::new();
        assert_eq!(
            table.acquire(key(1), 1, LockMode::Exclusive, false, 0),
            AcquireOutcome::Acquired
        );
        assert_eq!(
            table.acquire(key(1), 2, LockMode::Shared, false, 20),
            AcquireOutcome::Queued { request_id: 1 }
        );
        assert_eq!(
            table.acquire(key(1), 3, LockMode::Shared, false, 30),
            AcquireOutcome::Queued { request_id: 2 }
        );
        assert_eq!(
            table.acquire(key(1), 4, LockMode::Exclusive, false, 40),
            AcquireOutcome::Queued { request_id: 3 }
        );
        assert_eq!(
            table.acquire(key(1), 5, LockMode::Shared, false, 50),
            AcquireOutcome::Queued { request_id: 4 }
        );
        let (outcome, grants) = table.acquire_with_grants(key(1), 1, LockMode::Shared, false, 0);
        assert_eq!(outcome, AcquireOutcome::Acquired);
        assert_eq!(grants.len(), 2);
        assert_eq!(grants[0].session_id, 2);
        assert_eq!(grants[1].session_id, 3);
        assert_eq!(table.holder_mode(key(1), 1), Some(LockMode::Shared));
        assert_eq!(table.holder_mode(key(1), 2), Some(LockMode::Shared));
        assert_eq!(table.entry(key(1)).unwrap().waiters.len(), 2);
    }

    #[test]
    fn upgrade_of_sole_holder_is_atomic_and_multiple_holder_upgrade_releases_shared() {
        let mut table = LockTable::new();
        assert_eq!(
            table.acquire(key(1), 1, LockMode::Shared, false, 0),
            AcquireOutcome::Acquired
        );
        assert_eq!(
            table.acquire(key(1), 1, LockMode::Exclusive, true, 0),
            AcquireOutcome::Acquired
        );
        assert_eq!(table.holder_mode(key(1), 1), Some(LockMode::Exclusive));

        assert_eq!(
            table.acquire(key(2), 1, LockMode::Shared, false, 0),
            AcquireOutcome::Acquired
        );
        assert_eq!(
            table.acquire(key(2), 2, LockMode::Shared, false, 0),
            AcquireOutcome::Acquired
        );
        assert_eq!(
            table.acquire(key(2), 1, LockMode::Exclusive, true, 0),
            AcquireOutcome::WouldBlock
        );
        assert_eq!(table.holder_mode(key(2), 1), None);
        assert_eq!(table.holder_mode(key(2), 2), Some(LockMode::Shared));

        let queued = table.acquire(key(2), 1, LockMode::Exclusive, false, 11);
        assert_eq!(queued.queued_request(), Some(1));
        let grants = table.unlock(key(2), 2);
        assert_eq!(grants.len(), 1);
        assert_eq!(grants[0].session_id, 1);
        assert_eq!(table.holder_mode(key(2), 1), Some(LockMode::Exclusive));
    }

    #[test]
    fn session_crash_cleanup_removes_holder_and_pending_waiter() {
        let mut table = LockTable::new();
        assert_eq!(
            table.acquire(key(1), 1, LockMode::Exclusive, false, 0),
            AcquireOutcome::Acquired
        );
        assert_eq!(
            table.acquire(key(1), 2, LockMode::Shared, false, 20),
            AcquireOutcome::Queued { request_id: 1 }
        );
        assert_eq!(
            table.acquire(key(1), 3, LockMode::Exclusive, false, 30),
            AcquireOutcome::Queued { request_id: 2 }
        );
        assert_eq!(
            table
                .acquire(key(1), 2, LockMode::Shared, false, 21)
                .queued_request(),
            Some(3)
        );
        let grants = table.release_session(2);
        assert!(grants.is_empty());
        assert_eq!(table.entry(key(1)).unwrap().waiters.len(), 1);
        assert_eq!(table.entry(key(1)).unwrap().waiters[0].session_id, 3);

        let grants = table.release_session(1);
        assert_eq!(grants.len(), 1);
        assert_eq!(grants[0].session_id, 3);
        assert_eq!(grants[0].mode, LockMode::Exclusive);
        assert_eq!(table.entry(key(1)).unwrap().waiters.len(), 0);
    }

    #[test]
    fn canceling_head_waiter_lets_next_shared_waiter_run() {
        let mut table = LockTable::new();
        assert_eq!(
            table.acquire(key(1), 1, LockMode::Exclusive, false, 0),
            AcquireOutcome::Acquired
        );
        let first = table
            .acquire(key(1), 2, LockMode::Shared, false, 20)
            .queued_request()
            .unwrap();
        let second = table
            .acquire(key(1), 3, LockMode::Shared, false, 30)
            .queued_request()
            .unwrap();
        assert!(table.cancel_wait(key(1), 2, first).is_empty());
        let grants = table.unlock(key(1), 1);
        assert_eq!(grants.len(), 1);
        assert_eq!(grants[0].session_id, 3);
        assert_eq!(grants[0].request_id, second);
    }

    #[test]
    fn distinct_inodes_are_independent() {
        let mut table = LockTable::new();
        assert_eq!(
            table.acquire(key(1), 1, LockMode::Exclusive, false, 0),
            AcquireOutcome::Acquired
        );
        assert_eq!(
            table.acquire(key(2), 2, LockMode::Exclusive, false, 0),
            AcquireOutcome::Acquired
        );
        let grants = table.take_grants();
        assert!(grants.is_empty());
        assert!(table.unlock(key(1), 1).is_empty());
        assert_eq!(table.holder_mode(key(2), 2), Some(LockMode::Exclusive));
        assert!(table.entry(key(1)).is_none());
    }
}
