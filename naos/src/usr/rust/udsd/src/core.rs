//! Transport-independent Unix-domain socket namespace and accept queues.
//!
//! Data bytes never traverse this service: `connect` and `accept` pair two
//! kernel Channels created by a [`ChannelFactory`]. For blocking accepts the
//! core returns a waiter identity; a later `connect` pops that waiter and
//! returns the channel that must be delivered to the waiting request.

use std::collections::{BTreeMap, VecDeque};

pub const SOCK_STREAM: u32 = 1;
pub const SOCK_DGRAM: u32 = 2;
pub const SOCK_SEQPACKET: u32 = 3;
pub const ADDR_PATH: u32 = 1;
pub const ADDR_ABSTRACT: u32 = 2;

pub const ENOENT: i64 = -2;
pub const EINTR: i64 = -4;
pub const EIO: i64 = -5;
pub const ENXIO: i64 = -6;
pub const EAGAIN: i64 = -11;
pub const ENOMEM: i64 = -12;
pub const EACCES: i64 = -13;
pub const EINVAL: i64 = -22;
pub const EADDRINUSE: i64 = -98;
pub const ENOTSOCK: i64 = -88;
pub const EPROTOTYPE: i64 = -91;
pub const EOPNOTSUPP: i64 = -95;
pub const EAFNOSUPPORT: i64 = -97;
pub const ECONNABORTED: i64 = -103;
pub const ECONNREFUSED: i64 = -111;

pub const MAX_ADDRESS_BYTES: usize = 255;

pub trait ChannelFactory {
    type Channel;
    /// Create a connected channel pair: `(client_side, server_side)`.
    fn create(&mut self) -> Result<(Self::Channel, Self::Channel), i64>;
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct UnixAddress {
    pub kind: u32,
    pub bytes: Vec<u8>,
}

impl UnixAddress {
    pub fn parse(kind: u32, raw: &[u8]) -> Result<Self, i64> {
        if kind != ADDR_PATH && kind != ADDR_ABSTRACT {
            return Err(EINVAL);
        }
        let bytes = match raw.iter().position(|byte| *byte == 0) {
            // Abstract addresses are length-delimited and may contain NUL;
            // pathname addresses are C strings.
            Some(index) if kind == ADDR_PATH => raw[..index].to_vec(),
            _ => raw.to_vec(),
        };
        if bytes.is_empty() || bytes.len() > MAX_ADDRESS_BYTES {
            return Err(EINVAL);
        }
        if kind == ADDR_PATH && (bytes.contains(&0) || core::str::from_utf8(&bytes).is_err()) {
            return Err(EINVAL);
        }
        Ok(Self { kind, bytes })
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct PeerCred {
    pub pid: u32,
    pub uid: u32,
    pub gid: u32,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AcceptWaiter {
    pub request_id: u64,
    pub responder: u64,
}

#[derive(Debug, Eq, PartialEq)]
pub struct AcceptWake<C> {
    pub waiter: AcceptWaiter,
    pub channel: C,
    pub peer_cred: PeerCred,
}

#[derive(Debug, Eq, PartialEq)]
pub enum AcceptOutcome<C> {
    Accepted(C, PeerCred),
    WouldBlock,
    Wait { request_id: u64, responder: u64 },
}

#[derive(Debug, Eq, PartialEq)]
pub enum ConnectOutcome<C> {
    Connected {
        client: C,
        peer_cred: PeerCred,
        accepted: Option<AcceptWake<C>>,
    },
}

struct Listener<C> {
    sock_type: u32,
    owner_cred: PeerCred,
    listening: bool,
    backlog: usize,
    pending: VecDeque<(C, PeerCred)>,
    accept_waiters: VecDeque<AcceptWaiter>,
}

pub struct UnixSocketTable<F: ChannelFactory> {
    factory: F,
    addresses: BTreeMap<UnixAddress, u64>,
    listeners: BTreeMap<u64, Listener<F::Channel>>,
    bindings: BTreeMap<u64, UnixAddress>,
    next_listener_id: u64,
    next_request_id: u64,
}

impl<F: ChannelFactory> UnixSocketTable<F> {
    pub fn new(factory: F) -> Self {
        Self {
            factory,
            addresses: BTreeMap::new(),
            listeners: BTreeMap::new(),
            bindings: BTreeMap::new(),
            next_listener_id: 1,
            next_request_id: 1,
        }
    }

    pub fn factory(&mut self) -> &mut F {
        &mut self.factory
    }

    pub fn bind(
        &mut self,
        sock_type: u32,
        addr_kind: u32,
        raw_address: &[u8],
        owner_cred: PeerCred,
    ) -> Result<u64, i64> {
        if !matches!(sock_type, SOCK_STREAM | SOCK_DGRAM | SOCK_SEQPACKET) {
            return Err(EINVAL);
        }
        let address = UnixAddress::parse(addr_kind, raw_address)?;
        if self.addresses.contains_key(&address) {
            return Err(EADDRINUSE);
        }
        let id = self.next_listener_id.max(1);
        self.next_listener_id = id.wrapping_add(1).max(1);
        self.addresses.insert(address.clone(), id);
        self.bindings.insert(id, address);
        self.listeners.insert(
            id,
            Listener {
                sock_type,
                owner_cred,
                listening: false,
                backlog: 1,
                pending: VecDeque::new(),
                accept_waiters: VecDeque::new(),
            },
        );
        Ok(id)
    }

    pub fn listen(&mut self, listener_id: u64, backlog: u32) -> Result<(), i64> {
        let listener = self.listeners.get_mut(&listener_id).ok_or(EINVAL)?;
        listener.listening = true;
        listener.backlog = if backlog == 0 {
            16
        } else {
            usize::try_from(backlog).unwrap_or(usize::MAX)
        };
        Ok(())
    }

    pub fn connect(
        &mut self,
        sock_type: u32,
        addr_kind: u32,
        raw_address: &[u8],
        caller_cred: PeerCred,
    ) -> Result<ConnectOutcome<F::Channel>, i64> {
        let address = UnixAddress::parse(addr_kind, raw_address)?;
        let Some(&listener_id) = self.addresses.get(&address) else {
            return Err(ENOENT);
        };
        let listener = self.listeners.get_mut(&listener_id).ok_or(ENOENT)?;
        if listener.sock_type != sock_type {
            return Err(EPROTOTYPE);
        }
        if sock_type == SOCK_DGRAM {
            // Connected DGRAM is also a direct kernel channel pair. There is
            // no listener accept queue; the first connect creates a peer
            // channel that subsequent sends use through the returned handle.
        } else if !listener.listening {
            return Err(ECONNREFUSED);
        }
        if sock_type != SOCK_DGRAM
            && listener.accept_waiters.is_empty()
            && listener.pending.len() >= listener.backlog
        {
            return Err(EAGAIN);
        }
        let owner_cred = listener.owner_cred;
        let (client, server) = self.factory.create()?;
        let accepted = if let Some(waiter) = listener.accept_waiters.pop_front() {
            Some(AcceptWake {
                waiter,
                channel: server,
                peer_cred: caller_cred,
            })
        } else {
            if sock_type != SOCK_DGRAM {
                listener.pending.push_back((server, caller_cred));
            }
            None
        };
        Ok(ConnectOutcome::Connected {
            client,
            peer_cred: owner_cred,
            accepted,
        })
    }

    pub fn accept(
        &mut self,
        listener_id: u64,
        nonblock: bool,
        request_id: u64,
        responder: u64,
    ) -> Result<AcceptOutcome<F::Channel>, i64> {
        let listener = self.listeners.get_mut(&listener_id).ok_or(EINVAL)?;
        if let Some((channel, peer_cred)) = listener.pending.pop_front() {
            return Ok(AcceptOutcome::Accepted(channel, peer_cred));
        }
        if nonblock {
            return Ok(AcceptOutcome::WouldBlock);
        }
        let request_id = if request_id == 0 {
            let id = self.next_request_id.max(1);
            self.next_request_id = id.wrapping_add(1).max(1);
            id
        } else {
            request_id
        };
        listener.accept_waiters.push_back(AcceptWaiter {
            request_id,
            responder,
        });
        Ok(AcceptOutcome::Wait {
            request_id,
            responder,
        })
    }

    pub fn cancel_accept(&mut self, listener_id: u64, request_id: u64) -> bool {
        let Some(listener) = self.listeners.get_mut(&listener_id) else {
            return false;
        };
        if let Some(position) = listener
            .accept_waiters
            .iter()
            .position(|waiter| waiter.request_id == request_id)
        {
            listener.accept_waiters.remove(position);
            true
        } else {
            false
        }
    }

    /// Drop the listener endpoint; the pathname/abstract address becomes
    /// immediately available and any blocked accept callers are returned.
    pub fn close_listener(&mut self, listener_id: u64) -> Vec<AcceptWaiter> {
        let waiters = self
            .listeners
            .remove(&listener_id)
            .map(|listener| listener.accept_waiters.into_iter().collect())
            .unwrap_or_default();
        if let Some(address) = self.bindings.remove(&listener_id) {
            self.addresses.remove(&address);
        }
        waiters
    }

    pub fn listener_sock_type(&self, listener_id: u64) -> Option<u32> {
        self.listeners.get(&listener_id).map(|listener| listener.sock_type)
    }

    pub fn pending_accepts(&self, listener_id: u64) -> Option<usize> {
        self.listeners.get(&listener_id).map(|listener| listener.pending.len())
    }

    pub fn waiting_accepts(&self, listener_id: u64) -> Option<usize> {
        self.listeners
            .get(&listener_id)
            .map(|listener| listener.accept_waiters.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone, Debug, Eq, PartialEq)]
    struct FakeChannel(u64);

    struct FakeFactory {
        next: u64,
    }

    impl ChannelFactory for FakeFactory {
        type Channel = FakeChannel;

        fn create(&mut self) -> Result<(Self::Channel, Self::Channel), i64> {
            let id = self.next;
            self.next += 1;
            Ok((FakeChannel(id * 2), FakeChannel(id * 2 + 1)))
        }
    }

    fn table() -> UnixSocketTable<FakeFactory> {
        UnixSocketTable::new(FakeFactory { next: 1 })
    }

    #[test]
    fn bind_listen_connect_accept_pair_one_channel() {
        let mut table = table();
        let server_cred = PeerCred { pid: 10, uid: 0, gid: 0 };
        let client_cred = PeerCred { pid: 42, uid: 1000, gid: 1000 };
        let listener = table.bind(SOCK_STREAM, ADDR_PATH, b"/tmp/sock", server_cred).unwrap();
        assert_eq!(table.listen(listener, 4), Ok(()));
        let connected = table.connect(SOCK_STREAM, ADDR_PATH, b"/tmp/sock", client_cred).unwrap();
        let ConnectOutcome::Connected { client, peer_cred, accepted } = connected else {
            unreachable!();
        };
        assert_eq!(peer_cred, server_cred);
        assert_eq!(accepted, None);
        assert_eq!(table.pending_accepts(listener), Some(1));
        let AcceptOutcome::Accepted(server, got_client_cred) = table.accept(listener, true, 0, 0).unwrap() else {
            panic!("pending connection must be accepted");
        };
        assert_eq!(client.0 + 1, server.0);
        assert_eq!(got_client_cred, client_cred);
    }

    #[test]
    fn blocking_accept_is_answered_by_later_connect() {
        let mut table = table();
        let cred = PeerCred { pid: 7, uid: 500, gid: 500 };
        let listener = table.bind(SOCK_SEQPACKET, ADDR_ABSTRACT, b"svc", PeerCred::default()).unwrap();
        table.listen(listener, 1).unwrap();
        let AcceptOutcome::Wait {
            request_id,
            responder,
        } = table.accept(listener, false, 0, 77).unwrap()
        else {
            panic!("accept must block");
        };
        let ConnectOutcome::Connected { client, accepted, .. } =
            table.connect(SOCK_SEQPACKET, ADDR_ABSTRACT, b"svc", cred).unwrap()
        else {
            unreachable!();
        };
        let wake = accepted.expect("waiter must be answered");
        assert_eq!(wake.waiter.request_id, request_id);
        assert_eq!(wake.waiter.responder, responder);
        assert_eq!(wake.channel.0, client.0 + 1);
        assert_eq!(wake.peer_cred, cred);
        assert_eq!(table.waiting_accepts(listener), Some(0));
    }

    #[test]
    fn duplicate_bind_and_type_mismatch_errors() {
        let mut table = table();
        let listener = table.bind(SOCK_STREAM, ADDR_PATH, b"/tmp/a", PeerCred::default()).unwrap();
        assert_eq!(table.bind(SOCK_STREAM, ADDR_PATH, b"/tmp/a", PeerCred::default()), Err(EADDRINUSE));
        // Abstract namespace can reuse the same bytes.
        assert!(table.bind(SOCK_STREAM, ADDR_ABSTRACT, b"/tmp/a", PeerCred::default()).is_ok());
        assert_eq!(
            table.connect(SOCK_SEQPACKET, ADDR_PATH, b"/tmp/a", PeerCred::default()),
            Err(EPROTOTYPE)
        );
        assert_eq!(
            table.connect(SOCK_STREAM, ADDR_PATH, b"/tmp/missing", PeerCred::default()),
            Err(ENOENT)
        );
        // Bound but not listening refuses.
        assert_eq!(
            table.connect(SOCK_STREAM, ADDR_PATH, b"/tmp/a", PeerCred::default()),
            Err(ECONNREFUSED)
        );
        table.listen(listener, 1).unwrap();
        assert!(table.connect(SOCK_STREAM, ADDR_PATH, b"/tmp/a", PeerCred::default()).is_ok());
    }

    #[test]
    fn backlog_bounds_unaccepted_connections() {
        let mut table = table();
        let listener = table.bind(SOCK_STREAM, ADDR_PATH, b"/tmp/q", PeerCred::default()).unwrap();
        table.listen(listener, 1).unwrap();
        table.connect(SOCK_STREAM, ADDR_PATH, b"/tmp/q", PeerCred::default()).unwrap();
        assert_eq!(
            table.connect(SOCK_STREAM, ADDR_PATH, b"/tmp/q", PeerCred::default()).unwrap_err(),
            EAGAIN
        );
        let _ = table.accept(listener, true, 0, 0).unwrap();
        assert!(table.connect(SOCK_STREAM, ADDR_PATH, b"/tmp/q", PeerCred::default()).is_ok());
    }

    #[test]
    fn close_listener_releases_address_and_wakes_blocked_accepts() {
        let mut table = table();
        let listener = table.bind(SOCK_STREAM, ADDR_PATH, b"/tmp/close", PeerCred::default()).unwrap();
        table.listen(listener, 2).unwrap();
        let AcceptOutcome::Wait { request_id, .. } =
            table.accept(listener, false, 0, 3).unwrap()
        else {
            panic!();
        };
        let waiters = table.close_listener(listener);
        assert_eq!(waiters.len(), 1);
        assert_eq!(waiters[0].request_id, request_id);
        assert_eq!(
            table.connect(SOCK_STREAM, ADDR_PATH, b"/tmp/close", PeerCred::default()),
            Err(ENOENT)
        );
        let fresh = table.bind(SOCK_STREAM, ADDR_PATH, b"/tmp/close", PeerCred::default()).unwrap();
        assert_ne!(fresh, listener);
    }

    #[test]
    fn nonblock_accept_returns_would_block_and_cancel_removes_waiter() {
        let mut table = table();
        let listener = table.bind(SOCK_STREAM, ADDR_PATH, b"/tmp/nb", PeerCred::default()).unwrap();
        table.listen(listener, 1).unwrap();
        assert!(matches!(
            table.accept(listener, true, 0, 0).unwrap(),
            AcceptOutcome::WouldBlock
        ));
        let AcceptOutcome::Wait { request_id, .. } =
            table.accept(listener, false, 0, 9).unwrap()
        else {
            panic!();
        };
        assert!(table.cancel_accept(listener, request_id));
        assert_eq!(table.waiting_accepts(listener), Some(0));
        let ConnectOutcome::Connected { accepted, .. } =
            table.connect(SOCK_STREAM, ADDR_PATH, b"/tmp/nb", PeerCred::default()).unwrap()
        else {
            unreachable!();
        };
        assert!(accepted.is_none());
        assert_eq!(table.pending_accepts(listener), Some(1));
    }

    #[test]
    fn address_validation_distinguishes_path_and_abstract() {
        assert!(UnixAddress::parse(ADDR_PATH, b"").is_err());
        assert!(UnixAddress::parse(ADDR_PATH, b"/tmp/a\0ignored").is_ok());
        assert!(UnixAddress::parse(ADDR_ABSTRACT, b"a\0b").is_ok());
        assert!(UnixAddress::parse(9, b"a").is_err());
        assert!(UnixAddress::parse(ADDR_PATH, &[0xff]).is_err());
    }
}
