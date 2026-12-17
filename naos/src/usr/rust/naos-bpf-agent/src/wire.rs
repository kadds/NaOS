pub const MAX_BATCH: usize = 16;
pub const MAX_FRAME: usize = 8 + 40 + MAX_BATCH * 72;
const VERSION: u16 = 1;
const MAX_REASON: usize = 256;

/// Encoded explicitly, matching bpf_event.h including the reserved zero word.
#[derive(Debug, Default, Copy, Clone, PartialEq, Eq)]
pub struct Event {
    pub time_ns: u64,
    pub cpu: u32,
    pub tid: u64,
    pub probe_id: u64,
    pub exec_generation: u64,
    pub entry: u64,
    pub sequence: u64,
}

impl Event {
    pub fn bytes(self) -> [u8; 64] {
        let words = [
            64 | (1u64 << 32),
            self.time_ns,
            self.cpu as u64,
            self.tid,
            self.probe_id,
            self.exec_generation,
            self.entry,
            self.sequence,
        ];
        let mut bytes = [0; 64];
        for (chunk, word) in bytes.chunks_exact_mut(8).zip(words) {
            chunk.copy_from_slice(&word.to_le_bytes());
        }
        bytes
    }

    pub fn decode(mut bytes: &[u8]) -> Option<Self> {
        if bytes.len() != 64 || word(&mut bytes)? != (64 | (1u64 << 32)) {
            return None;
        }
        Some(Self {
            time_ns: word(&mut bytes)?,
            cpu: word(&mut bytes)?.try_into().ok()?,
            tid: word(&mut bytes)?,
            probe_id: word(&mut bytes)?,
            exec_generation: word(&mut bytes)?,
            entry: word(&mut bytes)?,
            sequence: word(&mut bytes)?,
        })
    }
}

#[derive(Debug, Default, Copy, Clone, PartialEq, Eq)]
pub struct Stats {
    pub kernel_dropped: u64,
    pub filtered: u64,
    pub output_dropped: u64,
    pub delivered: u64,
}

impl Stats {
    pub fn total(self) -> Option<u64> {
        self.kernel_dropped
            .checked_add(self.filtered)?
            .checked_add(self.output_dropped)?
            .checked_add(self.delivered)
    }

    fn encode(self, out: &mut Vec<u8>) {
        for count in [
            self.kernel_dropped,
            self.filtered,
            self.output_dropped,
            self.delivered,
        ] {
            out.extend(count.to_le_bytes());
        }
    }

    fn decode(bytes: &mut &[u8]) -> Option<Self> {
        let stats = Self {
            kernel_dropped: word(bytes)?,
            filtered: word(bytes)?,
            output_dropped: word(bytes)?,
            delivered: word(bytes)?,
        };
        stats.total()?;
        Some(stats)
    }
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
#[repr(u32)]
pub enum Stage {
    Object = 1,
    Verify = 2,
    Compile = 3,
    Publish = 4,
    Execute = 5,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Message {
    Ready {
        instructions: u32,
    },
    Error {
        stage: Stage,
        reason: String,
    },
    Results {
        sequence: u64,
        stats: Stats,
        kept: Vec<(Event, u64)>,
    },
    Stop,
    Done(Stats),
}

fn word(bytes: &mut &[u8]) -> Option<u64> {
    Some(u64::from_le_bytes(
        *bytes.split_off(..8)?.first_chunk::<8>()?,
    ))
}

impl Message {
    pub fn encode(&self) -> Option<Vec<u8>> {
        let mut out = vec![0; 8];
        let kind: u16 = match self {
            Self::Ready { instructions } if (1..=4096).contains(instructions) => {
                out.extend(instructions.to_le_bytes());
                1
            }
            Self::Error { stage, reason } if (1..=MAX_REASON).contains(&reason.len()) => {
                out.extend((*stage as u32).to_le_bytes());
                out.extend(reason.as_bytes());
                2
            }
            Self::Results {
                sequence,
                stats,
                kept,
            } if (1..=MAX_BATCH).contains(&kept.len())
                && *sequence != 0
                && stats.delivered >= kept.len() as u64 =>
            {
                stats.total()?;
                out.extend(sequence.to_le_bytes());
                stats.encode(&mut out);
                for (event, value) in kept {
                    if *value == 0 {
                        return None;
                    }
                    out.extend(event.bytes());
                    out.extend(value.to_le_bytes());
                }
                3
            }
            Self::Stop => 4,
            Self::Done(stats) => {
                stats.total()?;
                stats.encode(&mut out);
                5
            }
            _ => return None,
        };
        let len = out.len() as u32;
        out[..2].copy_from_slice(&VERSION.to_le_bytes());
        out[2..4].copy_from_slice(&kind.to_le_bytes());
        out[4..8].copy_from_slice(&len.to_le_bytes());
        Some(out)
    }

    pub fn decode(bytes: &[u8]) -> Option<Self> {
        if !(8..=MAX_FRAME).contains(&bytes.len())
            || bytes[..2] != VERSION.to_le_bytes()
            || bytes[4..8] != (bytes.len() as u32).to_le_bytes()
        {
            return None;
        }
        let mut payload = &bytes[8..];
        match u16::from_le_bytes(bytes[2..4].try_into().ok()?) {
            1 => {
                let instructions = u32::from_le_bytes(payload.try_into().ok()?);
                (1..=4096)
                    .contains(&instructions)
                    .then_some(Self::Ready { instructions })
            }
            2 if (5..=MAX_REASON + 4).contains(&payload.len()) => {
                let stage = match u32::from_le_bytes(payload[..4].try_into().ok()?) {
                    1 => Stage::Object,
                    2 => Stage::Verify,
                    3 => Stage::Compile,
                    4 => Stage::Publish,
                    5 => Stage::Execute,
                    _ => return None,
                };
                Some(Self::Error {
                    stage,
                    reason: str::from_utf8(&payload[4..]).ok()?.to_owned(),
                })
            }
            3 => {
                let sequence = word(&mut payload)?;
                let stats = Stats::decode(&mut payload)?;
                let count = payload.len() / 72;
                if sequence == 0
                    || !payload.len().is_multiple_of(72)
                    || !(1..=MAX_BATCH).contains(&count)
                    || stats.delivered < count as u64
                {
                    return None;
                }
                let mut kept = Vec::with_capacity(count);
                for row in payload.chunks_exact(72) {
                    let value = u64::from_le_bytes(row[64..].try_into().ok()?);
                    if value == 0 {
                        return None;
                    }
                    kept.push((Event::decode(&row[..64])?, value));
                }
                Some(Self::Results {
                    sequence,
                    stats,
                    kept,
                })
            }
            4 if payload.is_empty() => Some(Self::Stop),
            5 if payload.len() == 32 => Some(Self::Done(Stats::decode(&mut payload)?)),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_batch_rejects_corrupt_or_truncated_frames() {
        let message = Message::Results {
            sequence: 1,
            stats: Stats {
                delivered: MAX_BATCH as u64,
                ..Default::default()
            },
            kept: vec![(Event::default(), 1); MAX_BATCH],
        };
        let bytes = message.encode().unwrap();
        assert_eq!(bytes.len(), MAX_FRAME);
        assert_eq!(Message::decode(&bytes), Some(message));
        for n in 0..bytes.len() {
            assert!(Message::decode(&bytes[..n]).is_none());
        }
        for offset in [0, 2, 4, 8, 40, 48, 52, 68, 112] {
            let mut bad = bytes.clone();
            bad[offset] ^= if offset == 40 { MAX_BATCH as u8 } else { 1 };
            assert!(Message::decode(&bad).is_none(), "offset {offset}");
        }
        assert!(
            Message::Done(Stats {
                filtered: u64::MAX,
                delivered: 1,
                ..Default::default()
            })
            .encode()
            .is_none()
        );
    }
}
