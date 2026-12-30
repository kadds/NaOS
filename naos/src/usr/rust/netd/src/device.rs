//! Bounded-queue Ethernet device adapter for smoltcp.

use smoltcp::phy::{ChecksumCapabilities, Device, DeviceCapabilities, Medium, RxToken, TxToken};
use smoltcp::time::Instant;
use std::collections::VecDeque;

pub const DEFAULT_QUEUE_CAPACITY: usize = 64;
pub const ETHERNET_HEADER_LEN: usize = 14;

#[derive(Clone, Copy, Debug, Default)]
pub struct DeviceStats {
    pub rx_packets: u64,
    pub rx_bytes: u64,
    pub rx_drops: u64,
    pub tx_packets: u64,
    pub tx_bytes: u64,
    pub tx_drops: u64,
}

/// Bridges an asynchronous L2 frame backend (virtionetd or an in-memory mock switch)
/// to smoltcp's synchronous `Device` trait.
pub struct ChannelDevice {
    medium: Medium,
    mtu: usize,
    rx_queue: VecDeque<Vec<u8>>,
    tx_queue: VecDeque<Vec<u8>>,
    max_rx: usize,
    max_tx: usize,
    pub stats: DeviceStats,
}

impl ChannelDevice {
    pub fn new(mtu: usize) -> Self {
        Self::with_medium(Medium::Ethernet, mtu)
    }

    pub fn new_ip(mtu: usize) -> Self {
        Self::with_medium(Medium::Ip, mtu)
    }

    fn with_medium(medium: Medium, mtu: usize) -> Self {
        Self {
            medium,
            mtu: mtu.max(68),
            rx_queue: VecDeque::with_capacity(DEFAULT_QUEUE_CAPACITY),
            tx_queue: VecDeque::with_capacity(DEFAULT_QUEUE_CAPACITY),
            max_rx: DEFAULT_QUEUE_CAPACITY,
            max_tx: DEFAULT_QUEUE_CAPACITY,
            stats: DeviceStats::default(),
        }
    }

    pub fn push_rx(&mut self, frame: Vec<u8>) -> bool {
        if self.rx_queue.len() >= self.max_rx {
            self.stats.rx_drops += 1;
            return false;
        }
        self.stats.rx_packets += 1;
        self.stats.rx_bytes += frame.len() as u64;
        self.rx_queue.push_back(frame);
        true
    }

    pub fn pop_tx(&mut self) -> Option<Vec<u8>> {
        self.tx_queue.pop_front()
    }

    /// Push a pre-built L2 frame directly into the TX queue (for forwarding, ICMP errors, RS/DAD).
    pub fn push_rx_tx_bypass(&mut self, frame: Vec<u8>) -> bool {
        if self.tx_queue.len() >= self.max_tx {
            self.stats.tx_drops += 1;
            return false;
        }
        self.stats.tx_packets += 1;
        self.stats.tx_bytes += frame.len() as u64;
        self.tx_queue.push_back(frame);
        true
    }

    pub fn has_tx(&self) -> bool {
        !self.tx_queue.is_empty()
    }

    pub fn mtu(&self) -> usize {
        self.mtu
    }

    pub fn set_mtu(&mut self, mtu: usize) {
        self.mtu = mtu.clamp(68, 9000);
    }
}

pub struct ChannelRxToken(Vec<u8>);

impl RxToken for ChannelRxToken {
    fn consume<R, F>(self, f: F) -> R
    where
        F: FnOnce(&[u8]) -> R,
    {
        f(&self.0)
    }
}

pub struct ChannelTxToken<'a> {
    tx_queue: &'a mut VecDeque<Vec<u8>>,
    max_tx: usize,
    stats: &'a mut DeviceStats,
}

impl<'a> TxToken for ChannelTxToken<'a> {
    fn consume<R, F>(self, len: usize, f: F) -> R
    where
        F: FnOnce(&mut [u8]) -> R,
    {
        let mut buf = vec![0u8; len];
        let result = f(&mut buf);
        if self.tx_queue.len() >= self.max_tx {
            self.stats.tx_drops += 1;
        } else {
            self.stats.tx_packets += 1;
            self.stats.tx_bytes += len as u64;
            self.tx_queue.push_back(buf);
        }
        result
    }
}

impl Device for ChannelDevice {
    type RxToken<'a> = ChannelRxToken;
    type TxToken<'a> = ChannelTxToken<'a>;

    fn receive(&mut self, _timestamp: Instant) -> Option<(Self::RxToken<'_>, Self::TxToken<'_>)> {
        let frame = self.rx_queue.pop_front()?;
        let rx = ChannelRxToken(frame);
        let tx = ChannelTxToken {
            tx_queue: &mut self.tx_queue,
            max_tx: self.max_tx,
            stats: &mut self.stats,
        };
        Some((rx, tx))
    }

    fn transmit(&mut self, _timestamp: Instant) -> Option<Self::TxToken<'_>> {
        if self.tx_queue.len() >= self.max_tx {
            self.stats.tx_drops += 1;
            return None;
        }
        Some(ChannelTxToken {
            tx_queue: &mut self.tx_queue,
            max_tx: self.max_tx,
            stats: &mut self.stats,
        })
    }

    fn capabilities(&self) -> DeviceCapabilities {
        let mut caps = DeviceCapabilities::default();
        caps.medium = self.medium;
        caps.max_transmission_unit = match self.medium {
            Medium::Ethernet => self.mtu + ETHERNET_HEADER_LEN,
            Medium::Ip => self.mtu,
        };
        caps.checksum = ChecksumCapabilities::default();
        caps
    }
}
