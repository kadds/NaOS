//! Parser for `na_perf_sample_header_v1_t` sample batches produced by `ProfileSession.read_batch`.

use std::collections::HashMap;

use crate::model::HotspotSample;

pub const PERF_SAMPLE_HEADER_V1_SIZE: usize = 120;
pub const PERF_SAMPLE_VERSION: u16 = 1;
pub const PERF_FLAG_KERNEL_MODE: u16 = 1 << 0;
pub const PERF_FLAG_HAS_USER_REGS: u16 = 1 << 4;

#[derive(Clone, Debug)]
pub struct ParsedPerfSample {
    pub time_ns: u64,
    pub tid: u64,
    pub cpu: u32,
    pub flags: u16,
    pub user_rip: u64,
    pub kernel_pcs: Vec<u64>,
}

fn read_u16_le(buf: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([buf[off], buf[off + 1]])
}

fn read_u32_le(buf: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
}

fn read_u64_le(buf: &[u8], off: usize) -> u64 {
    u64::from_le_bytes([
        buf[off],
        buf[off + 1],
        buf[off + 2],
        buf[off + 3],
        buf[off + 4],
        buf[off + 5],
        buf[off + 6],
        buf[off + 7],
    ])
}

/// Parse tightly packed `na_perf_sample_header_v1_t` records from a `ProfileSession.read_batch` buffer.
pub fn parse_perf_batch(bytes: &[u8]) -> Vec<ParsedPerfSample> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos + PERF_SAMPLE_HEADER_V1_SIZE <= bytes.len() {
        let hdr = &bytes[pos..pos + PERF_SAMPLE_HEADER_V1_SIZE];
        let record_size = read_u32_le(hdr, 0) as usize;
        let version = read_u16_le(hdr, 4);
        let flags = read_u16_le(hdr, 6);
        if version != PERF_SAMPLE_VERSION || record_size < PERF_SAMPLE_HEADER_V1_SIZE {
            break;
        }
        if pos + record_size > bytes.len() {
            break;
        }
        let time_ns = read_u64_le(hdr, 8);
        let tid = read_u64_le(hdr, 16);
        let cpu = read_u32_le(hdr, 24);
        let kernel_frames = read_u16_le(hdr, 28) as usize;
        let user_rip = read_u64_le(hdr, 48);

        let kpc_off = pos + PERF_SAMPLE_HEADER_V1_SIZE;
        let kpc_bytes = kernel_frames.saturating_mul(8);
        let mut kernel_pcs = Vec::new();
        if kpc_off + kpc_bytes <= pos + record_size {
            kernel_pcs.reserve(kernel_frames);
            for i in 0..kernel_frames {
                kernel_pcs.push(read_u64_le(bytes, kpc_off + i * 8));
            }
        }
        out.push(ParsedPerfSample {
            time_ns,
            tid,
            cpu,
            flags,
            user_rip,
            kernel_pcs,
        });
        pos += record_size;
    }
    out
}

/// Aggregate sample PCs into sorted top hotspot entries.
pub fn aggregate_hotspots<F>(
    samples: &[ParsedPerfSample],
    mut resolve_pc: F,
    max_entries: usize,
) -> Vec<HotspotSample>
where
    F: FnMut(u64, bool) -> (String, String),
{
    let mut counts: HashMap<(u64, bool), u64> = HashMap::new();
    let mut total = 0u64;
    for sample in samples {
        let is_kernel = (sample.flags & PERF_FLAG_KERNEL_MODE) != 0;
        let pc = if is_kernel {
            sample.kernel_pcs.first().copied().unwrap_or(sample.user_rip)
        } else {
            sample.user_rip
        };
        if pc == 0 {
            continue;
        }
        *counts.entry((pc, is_kernel)).or_insert(0) += 1;
        total += 1;
    }
    if total == 0 {
        return Vec::new();
    }
    let mut items: Vec<((u64, bool), u64)> = counts.into_iter().collect();
    items.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.0.cmp(&b.0.0)));
    items.truncate(max_entries);
    items
        .into_iter()
        .map(|((pc, is_kernel), count)| {
            let (symbol, module) = resolve_pc(pc, is_kernel);
            HotspotSample {
                symbol,
                module,
                pc,
                samples: count,
                pct: (count as f64 / total as f64) * 100.0,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_perf_sample_batch_and_aggregates_hotspots() {
        let mut buf = vec![0u8; PERF_SAMPLE_HEADER_V1_SIZE + 8];
        buf[0..4].copy_from_slice(&((PERF_SAMPLE_HEADER_V1_SIZE + 8) as u32).to_le_bytes());
        buf[4..6].copy_from_slice(&PERF_SAMPLE_VERSION.to_le_bytes());
        buf[6..8].copy_from_slice(&PERF_FLAG_HAS_USER_REGS.to_le_bytes());
        buf[8..16].copy_from_slice(&12345u64.to_le_bytes());
        buf[16..24].copy_from_slice(&7u64.to_le_bytes());
        buf[24..28].copy_from_slice(&1u32.to_le_bytes());
        buf[28..30].copy_from_slice(&1u16.to_le_bytes());
        buf[48..56].copy_from_slice(&0x401234u64.to_le_bytes());
        buf[120..128].copy_from_slice(&0xffff_8000_0001_0000u64.to_le_bytes());

        let parsed = parse_perf_batch(&buf);
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].tid, 7);
        assert_eq!(parsed[0].user_rip, 0x401234);
        assert_eq!(parsed[0].kernel_pcs, vec![0xffff_8000_0001_0000]);

        let hotspots = aggregate_hotspots(
            &parsed,
            |pc, is_k| (format!("fn_{pc:#x}"), if is_k { "[kernel]".into() } else { "app".into() }),
            10,
        );
        assert_eq!(hotspots.len(), 1);
        assert_eq!(hotspots[0].symbol, "fn_0x401234");
        assert!((hotspots[0].pct - 100.0).abs() < 1e-6);
    }
}
