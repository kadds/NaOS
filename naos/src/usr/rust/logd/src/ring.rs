//! Byte-budgeted in-memory ring store with per-unit metadata and filtered cursor queries.

use std::collections::{BTreeMap, VecDeque};

use crate::parser::{
    LEVEL_PANIC, LEVEL_TRACE, QUERY_FLAG_COLOR, SOURCE_ALL, render_line,
};

/// Default memory budget: 4 MiB.
pub const DEFAULT_MAX_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_UNITS_REPORTED: usize = 64;

#[derive(Clone, Debug)]
pub struct NewRecord {
    pub timestamp_us: u64,
    pub pid: u32,
    pub level: u8,
    pub source: u8,
    pub unit: String,
    pub message: String,
}

#[derive(Clone, Debug)]
pub struct LogRecord {
    pub sequence: u64,
    pub timestamp_us: u64,
    pub pid: u32,
    pub level: u8,
    pub source: u8,
    pub unit: String,
    pub message: String,
}

impl LogRecord {
    fn approx_bytes(&self) -> usize {
        64 + self.unit.len() + self.message.len()
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UnitSummary {
    pub unit: String,
    pub record_count: u64,
    pub dropped_count: u64,
    pub last_sequence: u64,
    pub min_level: u8,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct RingStats {
    pub oldest_sequence: u64,
    pub committed_sequence: u64,
    pub retained_records: u64,
    pub total_dropped: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct QueryResult {
    pub next_cursor: u64,
    pub data: Vec<u8>,
    pub dropped: u64,
}

struct UnitState {
    record_count: u64,
    dropped_count: u64,
    last_sequence: u64,
    min_level: Option<u8>,
}

pub struct RingStore {
    max_bytes: usize,
    used_bytes: usize,
    next_sequence: u64,
    total_dropped: u64,
    global_min_level: u8,
    records: VecDeque<LogRecord>,
    units: BTreeMap<String, UnitState>,
}

impl RingStore {
    pub fn new(max_bytes: usize) -> Self {
        Self {
            max_bytes: max_bytes.max(1024),
            used_bytes: 0,
            next_sequence: 1,
            total_dropped: 0,
            global_min_level: LEVEL_TRACE,
            records: VecDeque::new(),
            units: BTreeMap::new(),
        }
    }

    pub fn effective_min_level(&self, unit: &str) -> u8 {
        self.units
            .get(unit)
            .and_then(|u| u.min_level)
            .unwrap_or(self.global_min_level)
    }

    pub fn set_level(&mut self, unit: Option<&str>, min_level: u8) {
        let clamped = min_level.min(LEVEL_PANIC);
        match unit {
            None | Some("") => {
                self.global_min_level = clamped;
            }
            Some(name) => {
                let entry = self.units.entry(name.to_string()).or_insert(UnitState {
                    record_count: 0,
                    dropped_count: 0,
                    last_sequence: 0,
                    min_level: None,
                });
                entry.min_level = Some(clamped);
            }
        }
    }

    pub fn record_unit_dropped(&mut self, unit: &str, count: u64) {
        let entry = self.units.entry(unit.to_string()).or_insert(UnitState {
            record_count: 0,
            dropped_count: 0,
            last_sequence: 0,
            min_level: None,
        });
        entry.dropped_count = entry.dropped_count.saturating_add(count);
        self.total_dropped = self.total_dropped.saturating_add(count);
    }

    /// Push a record into the ring store. Returns `Some(sequence)` if retained,
    /// or `None` if filtered out by configured `min_level`.
    pub fn push(&mut self, new: NewRecord) -> Option<u64> {
        let level = new.level.min(LEVEL_PANIC);
        if level < self.effective_min_level(&new.unit) {
            return None;
        }

        let seq = self.next_sequence;
        self.next_sequence += 1;

        let record = LogRecord {
            sequence: seq,
            timestamp_us: new.timestamp_us,
            pid: new.pid,
            level,
            source: new.source,
            unit: new.unit,
            message: new.message,
        };
        let bytes = record.approx_bytes();

        let unit_entry = self
            .units
            .entry(record.unit.clone())
            .or_insert(UnitState {
                record_count: 0,
                dropped_count: 0,
                last_sequence: 0,
                min_level: None,
            });
        unit_entry.record_count += 1;
        unit_entry.last_sequence = seq;

        self.records.push_back(record);
        self.used_bytes += bytes;

        while self.used_bytes > self.max_bytes && self.records.len() > 1 {
            if let Some(evicted) = self.records.pop_front() {
                self.used_bytes = self.used_bytes.saturating_sub(evicted.approx_bytes());
                self.total_dropped += 1;
                if let Some(u) = self.units.get_mut(&evicted.unit) {
                    u.dropped_count += 1;
                }
            }
        }

        Some(seq)
    }

    pub fn oldest_sequence(&self) -> u64 {
        self.records
            .front()
            .map_or(self.next_sequence, |r| r.sequence)
    }

    pub fn committed_sequence(&self) -> u64 {
        self.next_sequence.saturating_sub(1)
    }

    pub fn stats(&self) -> RingStats {
        RingStats {
            oldest_sequence: self.oldest_sequence(),
            committed_sequence: self.committed_sequence(),
            retained_records: self.records.len() as u64,
            total_dropped: self.total_dropped,
        }
    }

    pub fn list_units(&self) -> Vec<UnitSummary> {
        self.units
            .iter()
            .take(MAX_UNITS_REPORTED)
            .map(|(name, st)| UnitSummary {
                unit: name.clone(),
                record_count: st.record_count,
                dropped_count: st.dropped_count,
                last_sequence: st.last_sequence,
                min_level: st.min_level.unwrap_or(self.global_min_level),
            })
            .collect()
    }

    /// Query rendered records starting at `cursor` into a byte buffer up to `max_bytes`.
    pub fn query(
        &self,
        cursor: u64,
        max_bytes: usize,
        flags: u64,
        min_level: u8,
        source_filter: u8,
        unit_filter: &str,
    ) -> QueryResult {
        let oldest = self.oldest_sequence();
        let (start_seq, dropped) = if cursor == 0 {
            (oldest, 0)
        } else if cursor < oldest {
            (oldest, oldest - cursor)
        } else {
            (cursor, 0)
        };

        if self.records.is_empty() || start_seq >= self.next_sequence {
            return QueryResult {
                next_cursor: self.next_sequence,
                data: Vec::new(),
                dropped,
            };
        }

        let start_idx = (start_seq - oldest) as usize;
        let color = (flags & QUERY_FLAG_COLOR) != 0;
        let mut data = Vec::new();
        let mut next_cursor = start_seq;

        for record in self.records.iter().skip(start_idx) {
            if !matches_filter(record, min_level, source_filter, unit_filter) {
                next_cursor = record.sequence + 1;
                continue;
            }
            let rendered = render_line(
                record.timestamp_us,
                record.pid,
                record.level,
                record.source,
                &record.unit,
                &record.message,
                color,
            );
            let bytes = rendered.as_bytes();
            if data.len() + bytes.len() > max_bytes {
                if data.is_empty() && max_bytes > 0 {
                    // Ensure forward progress even if a single line > caller buffer.
                    data.extend_from_slice(&bytes[..max_bytes]);
                    next_cursor = record.sequence + 1;
                }
                break;
            }
            data.extend_from_slice(bytes);
            next_cursor = record.sequence + 1;
        }

        QueryResult {
            next_cursor,
            data,
            dropped,
        }
    }
}

fn matches_filter(
    record: &LogRecord,
    min_level: u8,
    source_filter: u8,
    unit_filter: &str,
) -> bool {
    if record.level < min_level {
        return false;
    }
    if source_filter != SOURCE_ALL && record.source != source_filter {
        return false;
    }
    if !unit_filter.is_empty() && record.unit != unit_filter {
        return false;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::{LEVEL_ERROR, LEVEL_INFO, LEVEL_WARN, SOURCE_KERNEL, SOURCE_USER_STREAM};

    fn make_rec(unit: &str, level: u8, source: u8, msg: &str) -> NewRecord {
        NewRecord {
            timestamp_us: 100,
            pid: 7,
            level,
            source,
            unit: unit.to_string(),
            message: msg.to_string(),
        }
    }

    #[test]
    fn ring_evicts_by_byte_budget_and_tracks_dropped() {
        let mut ring = RingStore::new(1024);
        for i in 0..40 {
            ring.push(make_rec("sshd", LEVEL_INFO, SOURCE_USER_STREAM, &format!("msg-{i:04}-padding-0123456789")));
        }
        let stats = ring.stats();
        assert!(stats.total_dropped > 0);
        assert!(stats.oldest_sequence > 1);
        assert_eq!(stats.committed_sequence, 40);

        // Cursor behind oldest reports dropped count
        let q = ring.query(1, 65536, 0, LEVEL_TRACE, SOURCE_ALL, "");
        assert_eq!(q.dropped, stats.oldest_sequence - 1);
        assert!(!q.data.is_empty());
        assert_eq!(q.next_cursor, 41);
    }

    #[test]
    fn ring_filters_by_unit_level_and_source() {
        let mut ring = RingStore::new(65536);
        ring.push(make_rec("kernel", LEVEL_INFO, SOURCE_KERNEL, "[000000000001] INFO boot"));
        ring.push(make_rec("sshd", LEVEL_INFO, SOURCE_USER_STREAM, "accepted"));
        ring.push(make_rec("sshd", LEVEL_ERROR, SOURCE_USER_STREAM, "auth failed"));
        ring.push(make_rec("netd", LEVEL_WARN, SOURCE_USER_STREAM, "link down"));

        let q_sshd = ring.query(0, 65536, 0, LEVEL_WARN, SOURCE_USER_STREAM, "sshd");
        let text = String::from_utf8(q_sshd.data).unwrap();
        assert!(text.contains("auth failed"));
        assert!(!text.contains("accepted"));
        assert!(!text.contains("link down"));
        assert!(!text.contains("boot"));

        let q_kern = ring.query(0, 65536, 0, LEVEL_TRACE, SOURCE_KERNEL, "");
        let ktext = String::from_utf8(q_kern.data).unwrap();
        assert_eq!(ktext, "[000000000001] INFO boot\n");
    }

    #[test]
    fn set_level_filters_subsequent_ingested_records() {
        let mut ring = RingStore::new(65536);
        ring.set_level(Some("netd"), LEVEL_ERROR);
        assert!(ring.push(make_rec("netd", LEVEL_INFO, SOURCE_USER_STREAM, "skip")).is_none());
        assert!(ring.push(make_rec("netd", LEVEL_ERROR, SOURCE_USER_STREAM, "keep")).is_some());
        assert!(ring.push(make_rec("sshd", LEVEL_INFO, SOURCE_USER_STREAM, "keep2")).is_some());
    }
}
