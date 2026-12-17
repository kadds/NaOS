//! Agent/CLI channel protocol. Event input is separate from this result channel.
//! The Linux JIT backend exercises the pinned upstream VM in the host fixture.
mod wire;
pub use wire::*;

#[cfg(all(any(target_os = "linux", target_os = "naos"), target_arch = "x86_64"))]
mod entry;
#[cfg(all(any(target_os = "linux", target_os = "naos"), target_arch = "x86_64"))]
mod jit;
#[cfg(all(any(target_os = "linux", target_os = "naos"), target_arch = "x86_64"))]
pub use jit::{Progress, Session};

#[cfg(target_os = "naos")]
pub mod channel;
#[cfg(all(target_os = "naos", feature = "naos-cdylib"))]
mod naos_shim;

/// A send succeeds only once the complete frame has been enqueued. Backpressure
/// on results is lossy. READY, ERROR and DONE must instead wait for writability.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendError {
    Full,
    InvalidBatch,
    Closed,
    Transport(u32),
}

#[derive(Default)]
pub struct Output {
    stats: Stats,
    sequence: u64,
}

impl Output {
    pub fn stats(&self) -> Stats {
        self.stats
    }

    /// Submit one bounded batch. No queue or retained event data on the agent
    /// side. The event reader reports a cumulative kernel loss count.
    pub fn submit(
        &mut self,
        events: &[(Event, u64)],
        kernel_dropped: u64,
        send: impl FnOnce(&Message) -> Result<(), SendError>,
    ) -> Result<(), SendError> {
        if events.len() > MAX_BATCH || kernel_dropped < self.stats.kernel_dropped {
            return Err(SendError::InvalidBatch);
        }
        let mut next = self.stats;
        next.kernel_dropped = kernel_dropped;
        let kept: Vec<_> = events
            .iter()
            .copied()
            .filter(|(_, value)| *value != 0)
            .collect();
        let n = kept.len() as u64;
        next.filtered = next
            .filtered
            .checked_add(events.len() as u64 - n)
            .ok_or(SendError::InvalidBatch)?;
        next.delivered = next
            .delivered
            .checked_add(n)
            .ok_or(SendError::InvalidBatch)?;
        if next.total().is_none() {
            return Err(SendError::InvalidBatch);
        }
        if n != 0 {
            let sequence = self
                .sequence
                .checked_add(1)
                .ok_or(SendError::InvalidBatch)?;
            match send(&Message::Results {
                sequence,
                stats: next,
                kept,
            }) {
                Ok(()) => self.sequence = sequence,
                Err(SendError::Full) => {
                    next.delivered -= n;
                    next.output_dropped += n;
                }
                Err(e) => return Err(e),
            }
        }
        self.stats = next;
        Ok(())
    }

    /// Consume the producer before handing the final report to the control
    /// path. A blocked DONE can be retried without re-running the filter.
    pub fn finish(self) -> Message {
        Message::Done(self.stats)
    }
}
