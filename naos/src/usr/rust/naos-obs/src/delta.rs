//! Delta diff engine, rate calculations, sorting, and filtering.

use std::collections::HashMap;

use crate::model::{
    BlockDeviceSample, BuddyOrderStats, CpuSample, HotspotSample, MemorySummary, MountSample,
    NetDeviceSample, ProcessSample, ProcessState, ServiceEntry, SlabCacheSample,
    TelemetrySnapshot, ThreadSample, WaitReason,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SortKey {
    Cpu,
    Mem,
    Ipc,
    DiskIo,
    Time,
    Pid,
}

impl SortKey {
    pub fn label(self) -> &'static str {
        match self {
            Self::Cpu => "%CPU",
            Self::Mem => "%MEM",
            Self::Ipc => "IPC/s",
            Self::DiskIo => "IO/s",
            Self::Time => "TIME+",
            Self::Pid => "PID",
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct CpuRates {
    pub cpu_id: u64,
    pub us_pct: f64,
    pub sy_pct: f64,
    pub ir_pct: f64,
    pub sc_pct: f64,
    pub id_pct: f64,
    pub ctx_per_sec: f64,
    pub irq_per_sec: f64,
    pub ipi_per_sec: f64,
    pub preempt_per_sec: f64,
    pub mig_in_per_sec: f64,
    pub mig_out_per_sec: f64,
    pub runqueue_length: u64,
    pub runqueue_wait_us: f64,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct VmRates {
    pub page_faults_per_sec: f64,
    pub cow_faults_per_sec: f64,
    pub tlb_shootdowns_per_sec: f64,
    pub allocs_per_sec: f64,
    pub failures_total: u64,
    pub ipc_calls_per_sec: f64,
    pub ipc_failures_per_sec: f64,
    pub ipc_timeouts_per_sec: f64,
}

#[derive(Clone, Debug)]
pub struct ProcessRow {
    pub pid: u64,
    pub ppid: u64,
    pub instance_id: u64,
    pub state: ProcessState,
    pub cpu_id: u64,
    pub pr: u64,
    pub ni: i64,
    pub affinity_mask: u64,
    pub cpu_pct: f64,
    pub mem_pct: f64,
    pub virt_bytes: u64,
    pub rss_bytes: u64,
    pub shr_bytes: u64,
    pub ipc_per_sec: f64,
    pub io_read_bps: f64,
    pub io_write_bps: f64,
    pub total_time_us: u64,
    pub threads: u64,
    pub wait_reason: WaitReason,
    pub name: String,
    pub cmdline: String,
}

#[derive(Clone, Debug)]
pub struct ThreadRow {
    pub pid: u64,
    pub tid: u64,
    pub state: ProcessState,
    pub cpu_id: u64,
    pub pr: u64,
    pub ni: i64,
    pub affinity_mask: u64,
    pub cpu_pct: f64,
    pub ipc_per_sec: f64,
    pub total_time_us: u64,
    pub wait_reason: WaitReason,
    pub name: String,
}

#[derive(Clone, Debug)]
pub struct MountRateRow {
    pub mount_id: u64,
    pub path: String,
    pub fs_type: String,
    pub read_ops_per_sec: f64,
    pub read_bps: f64,
    pub write_ops_per_sec: f64,
    pub write_bps: f64,
    pub cache_hit_pct: f64,
    pub errors: u64,
}

#[derive(Clone, Debug)]
pub struct BlockRateRow {
    pub name: String,
    pub read_iops: f64,
    pub write_iops: f64,
    pub read_bps: f64,
    pub write_bps: f64,
    pub avg_read_ms: f64,
    pub avg_write_ms: f64,
    pub queue_depth: u64,
    pub busy_pct: f64,
    pub errors: u64,
}

#[derive(Clone, Debug)]
pub struct NetRateRow {
    pub name: String,
    pub mac: [u8; 6],
    pub mtu: u32,
    pub link_up: bool,
    pub rx_pps: f64,
    pub rx_bps: f64,
    pub tx_pps: f64,
    pub tx_bps: f64,
    pub rx_drops: u64,
    pub tx_drops: u64,
    pub errors: u64,
    pub queue_depth: u64,
}

#[derive(Clone, Debug, Default)]
pub struct ComputedFrame {
    pub sample_time_ns: u64,
    pub uptime_ns: u64,
    pub dt_secs: f64,
    pub load_avg: [f64; 3],
    pub tasks_total: u64,
    pub tasks_running: u64,
    pub tasks_sleeping: u64,
    pub tasks_zombie: u64,
    pub threads_total: u64,
    pub cpu_aggregate: CpuRates,
    pub cpu_per_core: Vec<CpuRates>,
    pub memory: MemorySummary,
    pub vm_rates: VmRates,
    pub buddy: [BuddyOrderStats; 12],
    pub slab_caches: Vec<SlabCacheSample>,
    pub processes: Vec<ProcessRow>,
    pub threads: Vec<ThreadRow>,
    pub services: Vec<ServiceEntry>,
    pub mounts: Vec<MountRateRow>,
    pub block_devices: Vec<BlockRateRow>,
    pub net_devices: Vec<NetRateRow>,
    pub hotspots: Vec<HotspotSample>,
}

pub struct DeltaEngine {
    previous: Option<TelemetrySnapshot>,
    cmdline_cache: HashMap<(u64, u64), String>,
}

impl Default for DeltaEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl DeltaEngine {
    pub fn new() -> Self {
        Self {
            previous: None,
            cmdline_cache: HashMap::new(),
        }
    }

    pub fn cached_cmdline(&self, pid: u64, instance_id: u64) -> Option<&str> {
        self.cmdline_cache.get(&(pid, instance_id)).map(String::as_str)
    }

    pub fn cache_cmdline(&mut self, pid: u64, instance_id: u64, cmdline: String) {
        self.cmdline_cache.insert((pid, instance_id), cmdline);
    }

    pub fn push(&mut self, mut snapshot: TelemetrySnapshot) -> ComputedFrame {
        // Populate or update cmdline cache keyed by (pid, instance_id).
        for proc_item in &mut snapshot.processes {
            let key = (proc_item.pid, proc_item.instance_id);
            if proc_item.cmdline.is_empty() {
                if let Some(cached) = self.cmdline_cache.get(&key) {
                    proc_item.cmdline = cached.clone();
                } else {
                    proc_item.cmdline = proc_item.name.clone();
                }
            } else {
                self.cmdline_cache.insert(key, proc_item.cmdline.clone());
            }
        }

        let prev = self.previous.as_ref();
        let dt_ns = prev
            .map(|p| snapshot.system.sample_time_ns.saturating_sub(p.system.sample_time_ns))
            .unwrap_or(0);
        let dt_secs = if dt_ns > 0 {
            dt_ns as f64 / 1_000_000_000.0
        } else {
            0.0
        };

        let cpu_per_core = compute_cpu_rates(&snapshot.system.cpus, prev.map(|p| p.system.cpus.as_slice()), dt_secs);
        let cpu_aggregate = aggregate_cpu_rates(&cpu_per_core);

        let vm_rates = compute_vm_rates(&snapshot, prev, dt_secs);
        let total_mem = snapshot.system.memory.total_bytes.max(1) as f64;

        let prev_procs: HashMap<(u64, u64), &ProcessSample> = prev
            .map(|p| {
                p.processes
                    .iter()
                    .map(|pr| ((pr.pid, pr.instance_id), pr))
                    .collect()
            })
            .unwrap_or_default();

        let mut tasks_running = 0u64;
        let mut tasks_sleeping = 0u64;
        let mut tasks_zombie = 0u64;
        let mut processes = Vec::with_capacity(snapshot.processes.len());

        for proc_item in &snapshot.processes {
            match proc_item.state {
                ProcessState::Running => tasks_running += 1,
                ProcessState::Sleeping => tasks_sleeping += 1,
                ProcessState::Zombie => tasks_zombie += 1,
                ProcessState::Unknown => tasks_sleeping += 1,
            }
            let total_time_us = proc_item.user_time_us.saturating_add(proc_item.system_time_us);
            let (cpu_pct, ipc_per_sec, io_read_bps, io_write_bps) =
                if let Some(old) = prev_procs.get(&(proc_item.pid, proc_item.instance_id)) {
                    if dt_secs > 0.0 {
                        let old_time = old.user_time_us.saturating_add(old.system_time_us);
                        let delta_us = total_time_us.saturating_sub(old_time) as f64;
                        let cpu = (delta_us / (dt_secs * 1_000_000.0)) * 100.0;
                        let ipc = proc_item.ipc_calls.saturating_sub(old.ipc_calls) as f64 / dt_secs;
                        let io_r =
                            proc_item.io_read_bytes.saturating_sub(old.io_read_bytes) as f64 / dt_secs;
                        let io_w = proc_item
                            .io_write_bytes
                            .saturating_sub(old.io_write_bytes) as f64
                            / dt_secs;
                        (cpu, ipc, io_r, io_w)
                    } else {
                        (0.0, 0.0, 0.0, 0.0)
                    }
                } else {
                    (0.0, 0.0, 0.0, 0.0)
                };

            processes.push(ProcessRow {
                pid: proc_item.pid,
                ppid: proc_item.ppid,
                instance_id: proc_item.instance_id,
                state: proc_item.state,
                cpu_id: proc_item.cpu_id,
                pr: proc_item.static_priority,
                ni: proc_item.nice,
                affinity_mask: proc_item.cpu_affinity_mask,
                cpu_pct,
                mem_pct: (proc_item.rss_bytes as f64 / total_mem) * 100.0,
                virt_bytes: proc_item.virt_bytes,
                rss_bytes: proc_item.rss_bytes,
                shr_bytes: proc_item.shr_bytes,
                ipc_per_sec,
                io_read_bps,
                io_write_bps,
                total_time_us,
                threads: proc_item.live_thread_count.max(proc_item.thread_count),
                wait_reason: proc_item.wait_reason,
                name: proc_item.name.clone(),
                cmdline: proc_item.cmdline.clone(),
            });
        }

        // Join service owner CPU/RSS/name from computed processes.
        let proc_by_pid: HashMap<u64, &ProcessRow> =
            processes.iter().map(|p| (p.pid, p)).collect();
        let mut services = snapshot.services.clone();
        for svc in &mut services {
            if let Some(owner) = proc_by_pid.get(&svc.owner_pid) {
                if svc.owner_name.is_empty() {
                    svc.owner_name = owner.name.clone();
                }
                svc.owner_cpu_pct = owner.cpu_pct;
                svc.owner_rss_bytes = owner.rss_bytes;
            }
        }

        let threads = compute_thread_rows(
            &snapshot.threads,
            prev.map(|p| p.threads.as_slice()),
            dt_secs,
        );
        let mounts = compute_mount_rates(&snapshot.mounts, prev.map(|p| p.mounts.as_slice()), dt_secs);
        let block_devices = compute_block_rates(
            &snapshot.block_devices,
            prev.map(|p| p.block_devices.as_slice()),
            dt_secs,
        );
        let net_devices = compute_net_rates(
            &snapshot.net_devices,
            prev.map(|p| p.net_devices.as_slice()),
            dt_secs,
        );

        let frame = ComputedFrame {
            sample_time_ns: snapshot.system.sample_time_ns,
            uptime_ns: snapshot.system.uptime_ns,
            dt_secs,
            load_avg: snapshot.system.load_avg,
            tasks_total: processes.len() as u64,
            tasks_running,
            tasks_sleeping,
            tasks_zombie,
            threads_total: snapshot.system.thread_count,
            cpu_aggregate,
            cpu_per_core,
            memory: snapshot.system.memory,
            vm_rates,
            buddy: snapshot.system.buddy,
            slab_caches: snapshot.system.slab_caches.clone(),
            processes,
            threads,
            services,
            mounts,
            block_devices,
            net_devices,
            hotspots: snapshot.hotspots.clone(),
        };

        self.previous = Some(snapshot);
        frame
    }
}

pub fn sort_processes(rows: &mut [ProcessRow], key: SortKey) {
    rows.sort_by(|a, b| {
        let primary = match key {
            SortKey::Cpu => b.cpu_pct.total_cmp(&a.cpu_pct),
            SortKey::Mem => b.rss_bytes.cmp(&a.rss_bytes),
            SortKey::Ipc => b.ipc_per_sec.total_cmp(&a.ipc_per_sec),
            SortKey::DiskIo => (b.io_read_bps + b.io_write_bps)
                .total_cmp(&(a.io_read_bps + a.io_write_bps)),
            SortKey::Time => b.total_time_us.cmp(&a.total_time_us),
            SortKey::Pid => a.pid.cmp(&b.pid),
        };
        primary.then_with(|| a.pid.cmp(&b.pid))
    });
}

pub fn filter_processes<'a>(
    rows: &'a [ProcessRow],
    pid_filter: Option<u64>,
    keyword: &str,
) -> Vec<&'a ProcessRow> {
    let kw = keyword.trim().to_ascii_lowercase();
    rows.iter()
        .filter(|row| {
            if let Some(pid) = pid_filter {
                if row.pid != pid {
                    return false;
                }
            }
            if kw.is_empty() {
                return true;
            }
            row.name.to_ascii_lowercase().contains(&kw)
                || row.cmdline.to_ascii_lowercase().contains(&kw)
                || row.pid.to_string().contains(&kw)
                || row.wait_reason.as_str().contains(&kw)
        })
        .collect()
}

fn compute_cpu_rates(
    current: &[CpuSample],
    previous: Option<&[CpuSample]>,
    dt_secs: f64,
) -> Vec<CpuRates> {
    let prev_map: HashMap<u64, &CpuSample> = previous
        .map(|slice| slice.iter().map(|c| (c.cpu_id, c)).collect())
        .unwrap_or_default();

    current
        .iter()
        .map(|cur| {
            let mut rate = CpuRates {
                cpu_id: cur.cpu_id,
                runqueue_length: cur.runqueue_length,
                ..Default::default()
            };
            if let Some(old) = prev_map.get(&cur.cpu_id) {
                let du = cur.user_time_ns.saturating_sub(old.user_time_ns) as f64;
                let dk = cur.kernel_time_ns.saturating_sub(old.kernel_time_ns) as f64;
                let di = cur.irq_time_ns.saturating_sub(old.irq_time_ns) as f64;
                let ds = cur.scheduler_time_ns.saturating_sub(old.scheduler_time_ns) as f64;
                let didle = cur.idle_time_ns.saturating_sub(old.idle_time_ns) as f64;
                let total = du + dk + di + ds + didle;
                if total > 0.0 {
                    rate.us_pct = (du / total) * 100.0;
                    rate.sy_pct = (dk / total) * 100.0;
                    rate.ir_pct = (di / total) * 100.0;
                    rate.sc_pct = (ds / total) * 100.0;
                    rate.id_pct = (didle / total) * 100.0;
                } else {
                    rate.id_pct = 100.0;
                }
                if dt_secs > 0.0 {
                    rate.ctx_per_sec =
                        cur.context_switches.saturating_sub(old.context_switches) as f64 / dt_secs;
                    rate.irq_per_sec = cur.interrupts.saturating_sub(old.interrupts) as f64 / dt_secs;
                    rate.ipi_per_sec = cur.ipis.saturating_sub(old.ipis) as f64 / dt_secs;
                    rate.preempt_per_sec =
                        cur.preemptions.saturating_sub(old.preemptions) as f64 / dt_secs;
                    rate.mig_in_per_sec =
                        cur.migrations_in.saturating_sub(old.migrations_in) as f64 / dt_secs;
                    rate.mig_out_per_sec =
                        cur.migrations_out.saturating_sub(old.migrations_out) as f64 / dt_secs;
                    let rq_wait_ns = cur
                        .runqueue_wait_time_ns
                        .saturating_sub(old.runqueue_wait_time_ns);
                    rate.runqueue_wait_us = rq_wait_ns as f64 / 1000.0;
                }
            } else {
                rate.id_pct = 100.0;
            }
            rate
        })
        .collect()
}

fn aggregate_cpu_rates(cores: &[CpuRates]) -> CpuRates {
    if cores.is_empty() {
        return CpuRates {
            id_pct: 100.0,
            ..Default::default()
        };
    }
    let n = cores.len() as f64;
    let mut agg = CpuRates::default();
    for c in cores {
        agg.us_pct += c.us_pct;
        agg.sy_pct += c.sy_pct;
        agg.ir_pct += c.ir_pct;
        agg.sc_pct += c.sc_pct;
        agg.id_pct += c.id_pct;
        agg.ctx_per_sec += c.ctx_per_sec;
        agg.irq_per_sec += c.irq_per_sec;
        agg.ipi_per_sec += c.ipi_per_sec;
        agg.preempt_per_sec += c.preempt_per_sec;
        agg.mig_in_per_sec += c.mig_in_per_sec;
        agg.mig_out_per_sec += c.mig_out_per_sec;
        agg.runqueue_length += c.runqueue_length;
        agg.runqueue_wait_us += c.runqueue_wait_us;
    }
    agg.us_pct /= n;
    agg.sy_pct /= n;
    agg.ir_pct /= n;
    agg.sc_pct /= n;
    agg.id_pct /= n;
    agg
}

fn compute_vm_rates(
    cur: &TelemetrySnapshot,
    prev: Option<&TelemetrySnapshot>,
    dt_secs: f64,
) -> VmRates {
    let mut rates = VmRates {
        failures_total: cur.system.allocation_failures,
        ..Default::default()
    };
    if let (Some(old), true) = (prev, dt_secs > 0.0) {
        rates.page_faults_per_sec =
            cur.system.page_faults.saturating_sub(old.system.page_faults) as f64 / dt_secs;
        rates.cow_faults_per_sec =
            cur.system.cow_faults.saturating_sub(old.system.cow_faults) as f64 / dt_secs;
        rates.tlb_shootdowns_per_sec = cur
            .system
            .tlb_shootdowns
            .saturating_sub(old.system.tlb_shootdowns) as f64
            / dt_secs;
        rates.allocs_per_sec = cur
            .system
            .allocation_requests
            .saturating_sub(old.system.allocation_requests) as f64
            / dt_secs;
        rates.ipc_calls_per_sec =
            cur.system.ipc_calls.saturating_sub(old.system.ipc_calls) as f64 / dt_secs;
        rates.ipc_failures_per_sec = cur
            .system
            .ipc_failures
            .saturating_sub(old.system.ipc_failures) as f64
            / dt_secs;
        rates.ipc_timeouts_per_sec = cur
            .system
            .ipc_timeouts
            .saturating_sub(old.system.ipc_timeouts) as f64
            / dt_secs;
    }
    rates
}

fn compute_thread_rows(
    current: &[ThreadSample],
    previous: Option<&[ThreadSample]>,
    dt_secs: f64,
) -> Vec<ThreadRow> {
    let prev_map: HashMap<(u64, u64), &ThreadSample> = previous
        .map(|s| s.iter().map(|t| ((t.pid, t.tid), t)).collect())
        .unwrap_or_default();

    current
        .iter()
        .map(|t| {
            let total_time_us = t.user_time_us.saturating_add(t.system_time_us);
            let (cpu_pct, ipc_per_sec) = if let Some(old) = prev_map.get(&(t.pid, t.tid)) {
                if dt_secs > 0.0 {
                    let old_t = old.user_time_us.saturating_add(old.system_time_us);
                    let cpu = (total_time_us.saturating_sub(old_t) as f64 / (dt_secs * 1_000_000.0))
                        * 100.0;
                    let ipc = t.ipc_calls.saturating_sub(old.ipc_calls) as f64 / dt_secs;
                    (cpu, ipc)
                } else {
                    (0.0, 0.0)
                }
            } else {
                (0.0, 0.0)
            };
            ThreadRow {
                pid: t.pid,
                tid: t.tid,
                state: t.state,
                cpu_id: t.cpu_id,
                pr: t.static_priority,
                ni: t.nice,
                affinity_mask: t.cpu_affinity_mask,
                cpu_pct,
                ipc_per_sec,
                total_time_us,
                wait_reason: t.wait_reason,
                name: t.name.clone(),
            }
        })
        .collect()
}

fn compute_mount_rates(
    current: &[MountSample],
    previous: Option<&[MountSample]>,
    dt_secs: f64,
) -> Vec<MountRateRow> {
    let prev_map: HashMap<u64, &MountSample> = previous
        .map(|s| s.iter().map(|m| (m.mount_id, m)).collect())
        .unwrap_or_default();
    current
        .iter()
        .map(|m| {
            let (read_ops_per_sec, read_bps, write_ops_per_sec, write_bps) =
                if let (Some(old), true) = (prev_map.get(&m.mount_id), dt_secs > 0.0) {
                    (
                        m.read_ops.saturating_sub(old.read_ops) as f64 / dt_secs,
                        m.read_bytes.saturating_sub(old.read_bytes) as f64 / dt_secs,
                        m.write_ops.saturating_sub(old.write_ops) as f64 / dt_secs,
                        m.write_bytes.saturating_sub(old.write_bytes) as f64 / dt_secs,
                    )
                } else {
                    (0.0, 0.0, 0.0, 0.0)
                };
            let cache_total = m.cache_hits.saturating_add(m.cache_misses);
            let cache_hit_pct = if cache_total > 0 {
                (m.cache_hits as f64 / cache_total as f64) * 100.0
            } else {
                0.0
            };
            MountRateRow {
                mount_id: m.mount_id,
                path: m.path.clone(),
                fs_type: m.fs_type.clone(),
                read_ops_per_sec,
                read_bps,
                write_ops_per_sec,
                write_bps,
                cache_hit_pct,
                errors: m.errors,
            }
        })
        .collect()
}

fn compute_block_rates(
    current: &[BlockDeviceSample],
    previous: Option<&[BlockDeviceSample]>,
    dt_secs: f64,
) -> Vec<BlockRateRow> {
    let prev_map: HashMap<&str, &BlockDeviceSample> = previous
        .map(|s| s.iter().map(|b| (b.name.as_str(), b)).collect())
        .unwrap_or_default();
    current
        .iter()
        .map(|b| {
            let mut row = BlockRateRow {
                name: b.name.clone(),
                read_iops: 0.0,
                write_iops: 0.0,
                read_bps: 0.0,
                write_bps: 0.0,
                avg_read_ms: 0.0,
                avg_write_ms: 0.0,
                queue_depth: b.queue_depth,
                busy_pct: 0.0,
                errors: b.errors,
            };
            if let (Some(old), true) = (prev_map.get(b.name.as_str()), dt_secs > 0.0) {
                let d_ro = b.read_ops.saturating_sub(old.read_ops);
                let d_wo = b.write_ops.saturating_sub(old.write_ops);
                let d_rt = b.read_time_ns.saturating_sub(old.read_time_ns);
                let d_wt = b.write_time_ns.saturating_sub(old.write_time_ns);
                let d_busy = b.busy_time_ns.saturating_sub(old.busy_time_ns);
                row.read_iops = d_ro as f64 / dt_secs;
                row.write_iops = d_wo as f64 / dt_secs;
                row.read_bps = b.read_bytes.saturating_sub(old.read_bytes) as f64 / dt_secs;
                row.write_bps = b.write_bytes.saturating_sub(old.write_bytes) as f64 / dt_secs;
                if d_ro > 0 {
                    row.avg_read_ms = (d_rt as f64 / d_ro as f64) / 1_000_000.0;
                }
                if d_wo > 0 {
                    row.avg_write_ms = (d_wt as f64 / d_wo as f64) / 1_000_000.0;
                }
                row.busy_pct = ((d_busy as f64 / (dt_secs * 1_000_000_000.0)) * 100.0).min(100.0);
            }
            row
        })
        .collect()
}

fn compute_net_rates(
    current: &[NetDeviceSample],
    previous: Option<&[NetDeviceSample]>,
    dt_secs: f64,
) -> Vec<NetRateRow> {
    let prev_map: HashMap<&str, &NetDeviceSample> = previous
        .map(|s| s.iter().map(|n| (n.name.as_str(), n)).collect())
        .unwrap_or_default();
    current
        .iter()
        .map(|n| {
            let (rx_pps, rx_bps, tx_pps, tx_bps) =
                if let (Some(old), true) = (prev_map.get(n.name.as_str()), dt_secs > 0.0) {
                    (
                        n.rx_packets.saturating_sub(old.rx_packets) as f64 / dt_secs,
                        n.rx_bytes.saturating_sub(old.rx_bytes) as f64 / dt_secs,
                        n.tx_packets.saturating_sub(old.tx_packets) as f64 / dt_secs,
                        n.tx_bytes.saturating_sub(old.tx_bytes) as f64 / dt_secs,
                    )
                } else {
                    (0.0, 0.0, 0.0, 0.0)
                };
            NetRateRow {
                name: n.name.clone(),
                mac: n.mac,
                mtu: n.mtu,
                link_up: n.link_up,
                rx_pps,
                rx_bps,
                tx_pps,
                tx_bps,
                rx_drops: n.rx_drops,
                tx_drops: n.tx_drops,
                errors: n.rx_errors.saturating_add(n.tx_errors),
                queue_depth: n.queue_depth,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source::{MockTelemetrySource, TelemetrySource};

    #[test]
    fn delta_engine_computes_cpu_io_and_ipc_rates() {
        let mut mock = MockTelemetrySource::new();
        let mut engine = DeltaEngine::new();

        let snap1 = mock.sample(false).unwrap();
        let frame1 = engine.push(snap1);
        assert_eq!(frame1.dt_secs, 0.0);
        assert!(frame1.tasks_total >= 3);

        let snap2 = mock.sample(false).unwrap();
        let frame2 = engine.push(snap2);
        assert!((frame2.dt_secs - 1.0).abs() < 1e-6);
        assert!(frame2.cpu_aggregate.us_pct > 10.0);
        assert!(frame2.cpu_aggregate.id_pct < 90.0);

        let mut procs = frame2.processes.clone();
        sort_processes(&mut procs, SortKey::Cpu);
        assert!(procs[0].cpu_pct >= procs[1].cpu_pct);
        assert!(procs[0].ipc_per_sec > 0.0 || procs[1].ipc_per_sec > 0.0);

        let filtered = filter_processes(&procs, None, "vfs");
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].name, "vfsd");
    }

    #[test]
    fn protocol_registry_resolves_system_status_uuid() {
        let name = crate::model::resolve_protocol_name(&naos_idl::system_status::PROTOCOL_UUID);
        assert_eq!(name, "SystemStatus");
    }
}
