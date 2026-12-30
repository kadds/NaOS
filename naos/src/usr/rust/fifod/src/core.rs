//! Transport-independent FIFO namespace and open-pairing state machine.
//!
//! `fifod` performs control-plane pairing only. The actual byte stream lives
//! in kernel pipe endpoints created through a [`PipeFactory`].

use std::collections::{BTreeMap, VecDeque};

pub const OPEN_READ: u32 = 1 << 0;
pub const OPEN_WRITE: u32 = 1 << 1;
pub const OPEN_NONBLOCK: u32 = 1 << 2;

pub const ENOENT: i64 = -2;
pub const EINTR: i64 = -4;
pub const EIO: i64 = -5;
pub const ENXIO: i64 = -6;
pub const EACCES: i64 = -13;
pub const EEXIST: i64 = -17;
pub const EINVAL: i64 = -22;
pub const ENOSPC: i64 = -28;

pub type RequestId = u64;

pub trait PipeFactory {
    type Endpoint;
    /// Create one kernel pipe, returning `(read_end, write_end)`.
    fn create(&mut self) -> Result<(Self::Endpoint, Self::Endpoint), i64>;
    fn duplicate_read(&mut self, endpoint: &Self::Endpoint) -> Result<Self::Endpoint, i64>;
    fn duplicate_write(&mut self, endpoint: &Self::Endpoint) -> Result<Self::Endpoint, i64>;
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Waiter {
    pub request_id: RequestId,
    pub responder: u64,
    pub flags: u32,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Wake {
    pub request_id: RequestId,
    pub responder: u64,
    pub is_read: bool,
}

#[derive(Debug, Eq, PartialEq)]
pub struct Ready<P> {
    pub primary: P,
    pub write_end: P,
    pub is_read: bool,
    /// Waiters answered by this operation; each receives the duplicated end
    /// selected by `is_read`.
    pub wake: Vec<(Wake, P)>,
    pub read_count: u32,
    pub write_count: u32,
}

#[derive(Debug)]
pub enum OpenAction<P> {
    Ready(Ready<P>),
    Wait { request_id: RequestId, responder: u64 },
}

struct PipeInstance<P> {
    read_end: P,
    write_end: P,
    readers: u32,
    writers: u32,
}

enum State<P> {
    Idle,
    ReaderWaiting {
        waiters: VecDeque<Waiter>,
    },
    WriterWaiting {
        waiters: VecDeque<Waiter>,
    },
    Connected {
        instance: PipeInstance<P>,
    },
}

struct Entry<P> {
    uid: u32,
    gid: u32,
    mode: u32,
    state: State<P>,
}

pub struct FifoTable<F: PipeFactory> {
    factory: F,
    entries: BTreeMap<String, Entry<F::Endpoint>>,
    next_request_id: RequestId,
}

pub fn normalize_name(raw: &[u8]) -> Result<String, i64> {
    let raw = match raw.iter().position(|byte| *byte == 0) {
        Some(index) => &raw[..index],
        None => raw,
    };
    if raw.is_empty() || raw.len() > 255 || raw.last() == Some(&b'/') {
        return Err(EINVAL);
    }
    if raw.iter().any(|byte| *byte == b'\\' || *byte == 0) {
        return Err(EINVAL);
    }
    let text = core::str::from_utf8(raw).map_err(|_| EINVAL)?;
    for component in text.split('/') {
        if component == "." || component == ".." {
            return Err(EINVAL);
        }
    }
    Ok(text.to_owned())
}

impl<F: PipeFactory> FifoTable<F> {
    pub fn new(factory: F) -> Self {
        Self {
            factory,
            entries: BTreeMap::new(),
            next_request_id: 1,
        }
    }

    pub fn factory(&mut self) -> &mut F {
        &mut self.factory
    }

    pub fn mkfifo(&mut self, raw_name: &[u8], mode: u32) -> Result<(), i64> {
        self.mkfifo_with_cred(raw_name, mode, &naos_dac::Credentials::root())
    }

    pub fn mkfifo_with_cred(
        &mut self,
        raw_name: &[u8],
        mode: u32,
        cred: &naos_dac::Credentials,
    ) -> Result<(), i64> {
        let name = normalize_name(raw_name)?;
        if self.entries.contains_key(&name) {
            return Err(EEXIST);
        }
        self.entries.insert(
            name,
            Entry {
                uid: cred.euid,
                gid: cred.egid,
                mode: if mode == 0 { 0o666 } else { mode & 0o777 },
                state: State::Idle,
            },
        );
        Ok(())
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

    pub fn stat(&self, raw_name: &[u8]) -> Result<(u32, u32), i64> {
        let name = normalize_name(raw_name)?;
        let entry = self.entries.get(&name).ok_or(ENOENT)?;
        let flags = match entry.state {
            State::Connected { .. } => 1,
            _ => 0,
        };
        Ok((entry.mode, flags))
    }

    pub fn exists(&self, raw_name: &[u8]) -> bool {
        normalize_name(raw_name)
            .ok()
            .is_some_and(|name| self.entries.contains_key(&name))
    }

    pub fn is_idle(&self, raw_name: &[u8]) -> Option<bool> {
        let name = normalize_name(raw_name).ok()?;
        self.entries
            .get(&name)
            .map(|entry| matches!(entry.state, State::Idle))
    }

    pub fn pending_waiters(&self, raw_name: &[u8]) -> Option<usize> {
        let name = normalize_name(raw_name).ok()?;
        self.entries.get(&name).map(|entry| match &entry.state {
            State::ReaderWaiting { waiters } | State::WriterWaiting { waiters } => waiters.len(),
            _ => 0,
        })
    }

    pub fn waiter_flags(&self, raw_name: &[u8]) -> Option<Vec<u32>> {
        let name = normalize_name(raw_name).ok()?;
        match &self.entries.get(&name)?.state {
            State::ReaderWaiting { waiters } | State::WriterWaiting { waiters } => {
                Some(waiters.iter().map(|waiter| waiter.flags).collect())
            }
            _ => Some(Vec::new()),
        }
    }

    /// Open one end (or both ends for O_RDWR) of a named FIFO.
    ///
    /// A blocking open that has no counterpart queues a waiter and returns
    /// [`OpenAction::Wait`] with the request identity that must be answered
    /// later from [`Ready::wake`] or removed with [`FifoTable::cancel_wait`].
    pub fn open(
        &mut self,
        raw_name: &[u8],
        flags: u32,
        request_id: RequestId,
        responder: u64,
    ) -> Result<OpenAction<F::Endpoint>, i64> {
        self.open_with_cred(
            raw_name,
            flags,
            request_id,
            responder,
            &naos_dac::Credentials::root(),
        )
    }

    pub fn open_with_cred(
        &mut self,
        raw_name: &[u8],
        flags: u32,
        request_id: RequestId,
        responder: u64,
        cred: &naos_dac::Credentials,
    ) -> Result<OpenAction<F::Endpoint>, i64> {
        let name = normalize_name(raw_name)?;
        if (flags & !(OPEN_READ | OPEN_WRITE | OPEN_NONBLOCK)) != 0 {
            return Err(EINVAL);
        }
        let want_read = (flags & OPEN_READ) != 0;
        let want_write = (flags & OPEN_WRITE) != 0;
        if !want_read && !want_write {
            return Err(EINVAL);
        }
        let nonblock = (flags & OPEN_NONBLOCK) != 0;
        let request_id = if request_id == 0 {
            self.allocate_request_id()
        } else {
            request_id
        };
        let entry = self.entries.get_mut(&name).ok_or(ENOENT)?;
        let perms = naos_dac::NodePerms::new(entry.uid, entry.gid, entry.mode, false);
        naos_dac::check_open(cred, &perms, want_read, want_write, false, 0)
            .map_err(|e| e as i64)?;

        match &mut entry.state {
            State::Connected { instance } => {
                let mut readers = instance.readers;
                let mut writers = instance.writers;
                if want_read {
                    readers = readers.saturating_add(1);
                }
                if want_write {
                    writers = writers.saturating_add(1);
                }
                let primary = if want_read {
                    self.factory.duplicate_read(&instance.read_end)?
                } else {
                    self.factory.duplicate_write(&instance.write_end)?
                };
                let secondary = if want_read && want_write {
                    self.factory.duplicate_write(&instance.write_end)?
                } else if want_read {
                    self.factory.duplicate_read(&instance.read_end)?
                } else {
                    self.factory.duplicate_write(&instance.write_end)?
                };
                instance.readers = readers;
                instance.writers = writers;
                return Ok(OpenAction::Ready(Ready {
                    primary,
                    write_end: secondary,
                    is_read: want_read,
                    wake: Vec::new(),
                    read_count: readers,
                    write_count: writers,
                }));
            }
            State::Idle => {
                if want_read && want_write {
                    let (read_end, write_end) = self.factory.create()?;
                    let primary = self.factory.duplicate_read(&read_end)?;
                    let secondary = self.factory.duplicate_write(&write_end)?;
                    entry.state = State::Connected {
                        instance: PipeInstance {
                            read_end,
                            write_end,
                            readers: 1,
                            writers: 1,
                        },
                    };
                    return Ok(OpenAction::Ready(Ready {
                        primary,
                        write_end: secondary,
                        is_read: true,
                        wake: Vec::new(),
                        read_count: 1,
                        write_count: 1,
                    }));
                }
                if !want_read && nonblock {
                    return Err(ENXIO);
                }
                if nonblock {
                    // O_RDONLY|O_NONBLOCK succeeds immediately and installs the
                    // pipe that later writers will join.
                    let (read_end, write_end) = self.factory.create()?;
                    let primary = self.factory.duplicate_read(&read_end)?;
                    let secondary = self.factory.duplicate_read(&read_end)?;
                    entry.state = State::Connected {
                        instance: PipeInstance {
                            read_end,
                            write_end,
                            readers: 1,
                            writers: 0,
                        },
                    };
                    return Ok(OpenAction::Ready(Ready {
                        primary,
                        write_end: secondary,
                        is_read: true,
                        wake: Vec::new(),
                        read_count: 1,
                        write_count: 0,
                    }));
                }
                let waiter = Waiter {
                    request_id,
                    responder,
                    flags,
                };
                if want_read {
                    entry.state = State::ReaderWaiting {
                        waiters: VecDeque::from([waiter]),
                    };
                } else {
                    entry.state = State::WriterWaiting {
                        waiters: VecDeque::from([waiter]),
                    };
                }
                return Ok(OpenAction::Wait {
                    request_id,
                    responder,
                });
            }
            State::ReaderWaiting { waiters } => {
                // Another blocking reader joins the queue; a writer or
                // O_RDWR opener completes the pair and wakes every reader.
                if want_read && !want_write && !nonblock {
                    waiters.push_back(Waiter {
                        request_id,
                        responder,
                        flags,
                    });
                    return Ok(OpenAction::Wait {
                        request_id,
                        responder,
                    });
                }
                if !want_write {
                    return Err(EINVAL);
                }
                let (read_end, write_end) = self.factory.create()?;
                let mut readers = 0_u32;
                let mut writers = 0_u32;
                let mut wake = Vec::new();
                for waiter in waiters.drain(..) {
                    readers = readers.saturating_add(1);
                    let endpoint = self.factory.duplicate_read(&read_end)?;
                    wake.push((
                        Wake {
                            request_id: waiter.request_id,
                            responder: waiter.responder,
                            is_read: true,
                        },
                        endpoint,
                    ));
                }
                if want_read {
                    readers = readers.saturating_add(1);
                }
                writers = writers.saturating_add(1);
                let primary = if want_read {
                    self.factory.duplicate_read(&read_end)?
                } else {
                    self.factory.duplicate_write(&write_end)?
                };
                let secondary = if want_read {
                    self.factory.duplicate_write(&write_end)?
                } else {
                    self.factory.duplicate_write(&write_end)?
                };
                entry.state = State::Connected {
                    instance: PipeInstance {
                        read_end,
                        write_end,
                        readers,
                        writers,
                    },
                };
                return Ok(OpenAction::Ready(Ready {
                    primary,
                    write_end: secondary,
                    is_read: want_read,
                    wake,
                    read_count: readers,
                    write_count: writers,
                }));
            }
            State::WriterWaiting { waiters } => {
                if !want_read && !nonblock {
                    waiters.push_back(Waiter {
                        request_id,
                        responder,
                        flags,
                    });
                    return Ok(OpenAction::Wait {
                        request_id,
                        responder,
                    });
                }
                if !want_read {
                    return Err(ENXIO);
                }
                let (read_end, write_end) = self.factory.create()?;
                let mut readers = 0_u32;
                let mut writers = 0_u32;
                let mut wake = Vec::new();
                for waiter in waiters.drain(..) {
                    writers = writers.saturating_add(1);
                    let endpoint = self.factory.duplicate_write(&write_end)?;
                    wake.push((
                        Wake {
                            request_id: waiter.request_id,
                            responder: waiter.responder,
                            is_read: false,
                        },
                        endpoint,
                    ));
                }
                readers = readers.saturating_add(1);
                if want_write {
                    writers = writers.saturating_add(1);
                }
                let primary = self.factory.duplicate_read(&read_end)?;
                let secondary = if want_write {
                    self.factory.duplicate_write(&write_end)?
                } else {
                    self.factory.duplicate_read(&read_end)?
                };
                entry.state = State::Connected {
                    instance: PipeInstance {
                        read_end,
                        write_end,
                        readers,
                        writers,
                    },
                };
                return Ok(OpenAction::Ready(Ready {
                    primary,
                    write_end: secondary,
                    is_read: true,
                    wake,
                    read_count: readers,
                    write_count: writers,
                }));
            }
        }
    }

    pub fn cancel_wait(&mut self, raw_name: &[u8], request_id: RequestId) -> Result<bool, i64> {
        let name = normalize_name(raw_name)?;
        let entry = self.entries.get_mut(&name).ok_or(ENOENT)?;
        let removed = match &mut entry.state {
            State::ReaderWaiting { waiters } | State::WriterWaiting { waiters } => {
                if let Some(position) = waiters.iter().position(|w| w.request_id == request_id) {
                    waiters.remove(position);
                    true
                } else {
                    false
                }
            }
            _ => false,
        };
        if removed {
            let empty = match &entry.state {
                State::ReaderWaiting { waiters } | State::WriterWaiting { waiters } => {
                    waiters.is_empty()
                }
                _ => false,
            };
            if empty {
                entry.state = State::Idle;
            }
        }
        Ok(removed)
    }

    /// Close one reference to a connected FIFO. When both reader and writer
    /// counts reach zero the name returns to Idle and the next open creates a
    /// fresh kernel pipe.
    pub fn close(&mut self, raw_name: &[u8], read_side: bool) -> Result<(), i64> {
        let name = normalize_name(raw_name)?;
        let entry = self.entries.get_mut(&name).ok_or(ENOENT)?;
        if let State::Connected { instance } = &mut entry.state {
            if read_side {
                instance.readers = instance.readers.saturating_sub(1);
            } else {
                instance.writers = instance.writers.saturating_sub(1);
            }
            if instance.readers == 0 && instance.writers == 0 {
                entry.state = State::Idle;
            }
        }
        Ok(())
    }

    pub fn connected_counts(&self, raw_name: &[u8]) -> Option<(u32, u32)> {
        let name = normalize_name(raw_name).ok()?;
        match &self.entries.get(&name)?.state {
            State::Connected { instance } => Some((instance.readers, instance.writers)),
            _ => None,
        }
    }

    fn allocate_request_id(&mut self) -> RequestId {
        let id = self.next_request_id.max(1);
        self.next_request_id = id.wrapping_add(1).max(1);
        id
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone, Debug, Eq, PartialEq)]
    struct FakeEndpoint(u64);

    struct FakeFactory {
        next: u64,
    }

    impl PipeFactory for FakeFactory {
        type Endpoint = FakeEndpoint;

        fn create(&mut self) -> Result<(Self::Endpoint, Self::Endpoint), i64> {
            let id = self.next;
            self.next += 1;
            Ok((FakeEndpoint(id * 2), FakeEndpoint(id * 2 + 1)))
        }

        fn duplicate_read(&mut self, endpoint: &Self::Endpoint) -> Result<Self::Endpoint, i64> {
            Ok(FakeEndpoint(endpoint.0))
        }

        fn duplicate_write(&mut self, endpoint: &Self::Endpoint) -> Result<Self::Endpoint, i64> {
            Ok(FakeEndpoint(endpoint.0))
        }
    }

    fn table() -> FifoTable<FakeFactory> {
        let mut table = FifoTable::new(FakeFactory { next: 1 });
        table.mkfifo(b"/tmp/f", 0o600).unwrap();
        table
    }

    #[test]
    fn blocking_writer_wakes_all_waiting_readers_with_one_pipe() {
        let mut table = table();
        let first = match table.open(b"/tmp/f", OPEN_READ, 0, 101).unwrap() {
            OpenAction::Wait { request_id, .. } => request_id,
            _ => panic!("reader must block"),
        };
        let second = match table.open(b"/tmp/f", OPEN_READ, 0, 102).unwrap() {
            OpenAction::Wait { request_id, .. } => request_id,
            _ => panic!("reader must block"),
        };
        assert_eq!(table.pending_waiters(b"/tmp/f"), Some(2));
        let action = table.open(b"/tmp/f", OPEN_WRITE, 0, 201).unwrap();
        let OpenAction::Ready(ready) = action else {
            panic!("writer must complete immediately");
        };
        assert!(!ready.is_read);
        assert_eq!(ready.wake.len(), 2);
        assert_eq!(ready.wake[0].0.request_id, first);
        assert_eq!(ready.wake[1].0.request_id, second);
        assert_eq!(ready.wake[0].1, ready.wake[1].1);
        assert_eq!(ready.read_count, 2);
        assert_eq!(ready.write_count, 1);
        assert_eq!(table.connected_counts(b"/tmp/f"), Some((2, 1)));
    }

    #[test]
    fn nonblocking_rules_match_posix() {
        let mut table = table();
        assert_eq!(
            table
                .open(b"/tmp/f", OPEN_WRITE | OPEN_NONBLOCK, 0, 1)
                .unwrap_err(),
            ENXIO
        );
        let action = table
            .open(b"/tmp/f", OPEN_READ | OPEN_NONBLOCK, 0, 1)
            .unwrap();
        let OpenAction::Ready(ready) = action else {
            panic!("nonblocking read open succeeds immediately");
        };
        assert!(ready.is_read);
        assert_eq!(ready.read_count, 1);
        assert_eq!(ready.write_count, 0);
        assert_eq!(table.connected_counts(b"/tmp/f"), Some((1, 0)));
        let writer = table.open(b"/tmp/f", OPEN_WRITE, 0, 2).unwrap();
        let OpenAction::Ready(writer) = writer else {
            panic!();
        };
        assert_ne!(writer.primary, ready.primary);
        assert_eq!(table.connected_counts(b"/tmp/f"), Some((1, 1)));
    }

    #[test]
    fn reader_wakes_all_waiting_writers() {
        let mut table = table();
        let first = match table.open(b"/tmp/f", OPEN_WRITE, 0, 1).unwrap() {
            OpenAction::Wait { request_id, .. } => request_id,
            _ => panic!(),
        };
        let second = match table.open(b"/tmp/f", OPEN_WRITE, 0, 2).unwrap() {
            OpenAction::Wait { request_id, .. } => request_id,
            _ => panic!(),
        };
        let action = table.open(b"/tmp/f", OPEN_READ, 0, 3).unwrap();
        let OpenAction::Ready(ready) = action else {
            panic!();
        };
        assert_eq!(ready.wake.len(), 2);
        assert_eq!(ready.wake[0].0.request_id, first);
        assert_eq!(ready.wake[1].0.request_id, second);
        assert_eq!(ready.wake[0].0.is_read, false);
    }

    #[test]
    fn read_write_open_is_nonblocking_and_returns_both_ends() {
        let mut table = table();
        let action = table
            .open(b"/tmp/f", OPEN_READ | OPEN_WRITE, 0, 4)
            .unwrap();
        let OpenAction::Ready(ready) = action else {
            panic!();
        };
        assert!(ready.is_read);
        assert_ne!(ready.primary, ready.write_end);
        assert_eq!(ready.read_count, 1);
        assert_eq!(ready.write_count, 1);
        let subsequent = table.open(b"/tmp/f", OPEN_READ, 0, 5).unwrap();
        let OpenAction::Ready(subsequent) = subsequent else {
            panic!();
        };
        assert_eq!(subsequent.primary, ready.primary);
        assert_eq!(subsequent.read_count, 2);
    }

    #[test]
    fn read_write_open_wakes_waiting_reader_and_writer() {
        let mut readers = table();
        let first = match readers.open(b"/tmp/f", OPEN_READ, 0, 1).unwrap() {
            OpenAction::Wait { request_id, .. } => request_id,
            _ => panic!(),
        };
        let OpenAction::Ready(ready) = readers
            .open(b"/tmp/f", OPEN_READ | OPEN_WRITE, 0, 2)
            .unwrap()
        else {
            panic!();
        };
        assert_eq!(ready.wake.len(), 1);
        assert_eq!(ready.wake[0].0.request_id, first);
        assert_eq!(ready.read_count, 2);
        assert_eq!(ready.write_count, 1);

        let mut writers = table();
        let first = match writers.open(b"/tmp/f", OPEN_WRITE, 0, 3).unwrap() {
            OpenAction::Wait { request_id, .. } => request_id,
            _ => panic!(),
        };
        let OpenAction::Ready(ready) = writers
            .open(b"/tmp/f", OPEN_READ | OPEN_WRITE, 0, 4)
            .unwrap()
        else {
            panic!();
        };
        assert_eq!(ready.wake.len(), 1);
        assert_eq!(ready.wake[0].0.request_id, first);
        assert_eq!(ready.read_count, 1);
        assert_eq!(ready.write_count, 2);
    }

    #[test]
    fn closing_all_ends_returns_name_to_idle_and_new_pipe() {
        let mut table = table();
        let first = table
            .open(b"/tmp/f", OPEN_READ | OPEN_WRITE, 0, 1)
            .unwrap();
        let OpenAction::Ready(first) = first else {
            panic!();
        };
        table.close(b"/tmp/f", true).unwrap();
        assert_eq!(table.connected_counts(b"/tmp/f"), Some((0, 1)));
        table.close(b"/tmp/f", false).unwrap();
        assert_eq!(table.is_idle(b"/tmp/f"), Some(true));
        let second = table
            .open(b"/tmp/f", OPEN_READ | OPEN_WRITE, 0, 2)
            .unwrap();
        let OpenAction::Ready(second) = second else {
            panic!();
        };
        assert_ne!(first.primary, second.primary);
    }

    #[test]
    fn cancel_wait_removes_abandoned_request_and_restores_idle() {
        let mut table = table();
        let request = match table.open(b"/tmp/f", OPEN_READ, 0, 7).unwrap() {
            OpenAction::Wait { request_id, .. } => request_id,
            _ => panic!(),
        };
        assert!(table.cancel_wait(b"/tmp/f", request).unwrap());
        assert_eq!(table.is_idle(b"/tmp/f"), Some(true));
        assert_eq!(table.pending_waiters(b"/tmp/f"), Some(0));
        assert_eq!(
            table
                .open(b"/tmp/f", OPEN_WRITE | OPEN_NONBLOCK, 0, 8)
                .unwrap_err(),
            ENXIO
        );
    }

    #[test]
    fn namespace_errors_and_unlink() {
        let mut table = table();
        assert_eq!(table.mkfifo(b"/tmp/f", 0), Err(EEXIST));
        assert_eq!(
            table.open(b"missing", OPEN_READ, 0, 0).unwrap_err(),
            ENOENT
        );
        assert_eq!(table.mkfifo(b"/tmp/../f", 0), Err(EINVAL));
        table.unlink(b"/tmp/f").unwrap();
        assert!(!table.exists(b"/tmp/f"));
        assert_eq!(table.unlink(b"/tmp/f"), Err(ENOENT));
    }
}
