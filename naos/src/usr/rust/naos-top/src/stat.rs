//! Batch-mode `top -b` and standalone stat applets (`mpstat`, `vmstat`, `slabtop`, `svcls`/`svctop`, `iostat`, `iotop`).

use std::io::{self, Write};
use std::thread;
use std::time::Duration;

use naos_obs::{ComputedFrame, DeltaEngine, SortKey, TelemetrySource, delta};

use crate::format::{fmt_affinity, fmt_bytes, fmt_mac, fmt_rate_bps, fmt_time_us, fmt_uptime_ns};

pub struct StatOptions {
    pub interval: Duration,
    pub count: Option<u64>,
    pub json: bool,
    pub pid_filter: Option<u64>,
    pub thread_mode: bool,
    pub sort_key: SortKey,
}

fn sleep_if_more(iter: u64, count: Option<u64>, interval: Duration) -> bool {
    if let Some(max) = count {
        if iter >= max {
            return false;
        }
    }
    thread::sleep(interval);
    true
}

pub fn run_top_batch<S: TelemetrySource>(
    source: &mut S,
    opts: &StatOptions,
) -> Result<(), String> {
    let mut engine = DeltaEngine::new();
    let mut out = io::stdout();
    let mut iter = 0u64;
    loop {
        iter += 1;
        let snap = source
            .sample(opts.thread_mode)
            .map_err(|e| format!("sample failed: {e}"))?;
        let mut frame = engine.push(snap);
        delta::sort_processes(&mut frame.processes, opts.sort_key);
        write_top_batch_frame(&mut out, &frame, opts).map_err(|e| e.to_string())?;
        let _ = out.flush();
        if !sleep_if_more(iter, opts.count, opts.interval) {
            break;
        }
    }
    Ok(())
}

pub fn write_top_batch_frame<W: Write>(
    out: &mut W,
    frame: &ComputedFrame,
    opts: &StatOptions,
) -> io::Result<()> {
    writeln!(
        out,
        "top - up {}  load average: {:.2}, {:.2}, {:.2}",
        fmt_uptime_ns(frame.uptime_ns),
        frame.load_avg[0],
        frame.load_avg[1],
        frame.load_avg[2]
    )?;
    writeln!(
        out,
        "Tasks: {} total, {} running, {} sleeping, {} zombie ({} threads)",
        frame.tasks_total,
        frame.tasks_running,
        frame.tasks_sleeping,
        frame.tasks_zombie,
        frame.threads_total
    )?;
    let c = &frame.cpu_aggregate;
    writeln!(
        out,
        "%Cpu(s): {:5.1} us, {:5.1} sy, {:5.1} ir, {:5.1} sc, {:5.1} id",
        c.us_pct, c.sy_pct, c.ir_pct, c.sc_pct, c.id_pct
    )?;
    let m = &frame.memory;
    writeln!(
        out,
        "Mem: {} total, {} used, {} free, {} avail, {} shr, {} kern, {} dma",
        fmt_bytes(m.total_bytes),
        fmt_bytes(m.used_bytes),
        fmt_bytes(m.free_bytes),
        fmt_bytes(m.available_bytes),
        fmt_bytes(m.shared_bytes),
        fmt_bytes(m.kernel_bytes),
        fmt_bytes(m.dma_pinned_bytes)
    )?;

    if opts.thread_mode {
        writeln!(
            out,
            "{:>6} {:>6} {:>2} {:>3} {:>3} {:>6} {:>6} {:>8} {:>9} {:<10} {}",
            "PID", "TID", "S", "CPU", "NI", "AFF", "%CPU", "IPC/s", "TIME+", "WAIT", "NAME"
        )?;
        for t in &frame.threads {
            if let Some(pf) = opts.pid_filter {
                if t.pid != pf {
                    continue;
                }
            }
            writeln!(
                out,
                "{:>6} {:>6} {:>2} {:>3} {:>3} {:>6} {:>6.1} {:>8.1} {:>9} {:<10} {}",
                t.pid,
                t.tid,
                t.state.as_char(),
                t.cpu_id,
                t.ni,
                fmt_affinity(t.affinity_mask),
                t.cpu_pct,
                t.ipc_per_sec,
                fmt_time_us(t.total_time_us),
                t.wait_reason.as_str(),
                t.name
            )?;
        }
    } else {
        writeln!(
            out,
            "{:>6} {:>6} {:>2} {:>3} {:>3} {:>6} {:>6} {:>5} {:>7} {:>7} {:>8} {:>8} {:<10} {}",
            "PID",
            "PPID",
            "S",
            "CPU",
            "NI",
            "AFF",
            "%CPU",
            "%MEM",
            "VIRT",
            "RSS",
            "IPC/s",
            "IO/s",
            "WAIT",
            "COMMAND"
        )?;
        for p in delta::filter_processes(&frame.processes, opts.pid_filter, "") {
            writeln!(
                out,
                "{:>6} {:>6} {:>2} {:>3} {:>3} {:>6} {:>6.1} {:>5.1} {:>7} {:>7} {:>8.1} {:>8} {:<10} {}",
                p.pid,
                p.ppid,
                p.state.as_char(),
                p.cpu_id,
                p.ni,
                fmt_affinity(p.affinity_mask),
                p.cpu_pct,
                p.mem_pct,
                fmt_bytes(p.virt_bytes),
                fmt_bytes(p.rss_bytes),
                p.ipc_per_sec,
                fmt_rate_bps(p.io_read_bps + p.io_write_bps),
                p.wait_reason.as_str(),
                p.cmdline
            )?;
        }
    }
    writeln!(out)
}

pub fn run_mpstat<S: TelemetrySource>(source: &mut S, opts: &StatOptions) -> Result<(), String> {
    let mut engine = DeltaEngine::new();
    let mut out = io::stdout();
    let mut iter = 0u64;
    loop {
        iter += 1;
        let snap = source.sample(false).map_err(|e| e.to_string())?;
        let frame = engine.push(snap);
        if opts.json {
            let _ = writeln!(
                out,
                "{{\"cpus\":[{}]}}",
                frame
                    .cpu_per_core
                    .iter()
                    .map(|c| format!(
                        "{{\"cpu\":{},\"us\":{:.2},\"sy\":{:.2},\"ir\":{:.2},\"sc\":{:.2},\"id\":{:.2},\"ctx_s\":{:.1},\"irq_s\":{:.1},\"ipi_s\":{:.1},\"preempt_s\":{:.1},\"mig_in_s\":{:.1},\"mig_out_s\":{:.1},\"rq\":{}}}",
                        c.cpu_id, c.us_pct, c.sy_pct, c.ir_pct, c.sc_pct, c.id_pct,
                        c.ctx_per_sec, c.irq_per_sec, c.ipi_per_sec, c.preempt_per_sec,
                        c.mig_in_per_sec, c.mig_out_per_sec, c.runqueue_length
                    ))
                    .collect::<Vec<_>>()
                    .join(",")
            );
        } else {
            let _ = writeln!(
                out,
                "{:>4} {:>6} {:>6} {:>6} {:>6} {:>6} {:>8} {:>8} {:>7} {:>8} {:>6} {:>4}",
                "CPU", "%usr", "%sys", "%irq", "%sch", "%idl", "ctx/s", "irq/s", "ipi/s", "pre/s", "mig/s", "rq"
            );
            let a = &frame.cpu_aggregate;
            let _ = writeln!(
                out,
                "{:>4} {:>6.1} {:>6.1} {:>6.1} {:>6.1} {:>6.1} {:>8.1} {:>8.1} {:>7.1} {:>8.1} {:>6.1} {:>4}",
                "all", a.us_pct, a.sy_pct, a.ir_pct, a.sc_pct, a.id_pct,
                a.ctx_per_sec, a.irq_per_sec, a.ipi_per_sec, a.preempt_per_sec,
                a.mig_in_per_sec + a.mig_out_per_sec, a.runqueue_length
            );
            for c in &frame.cpu_per_core {
                let _ = writeln!(
                    out,
                    "{:>4} {:>6.1} {:>6.1} {:>6.1} {:>6.1} {:>6.1} {:>8.1} {:>8.1} {:>7.1} {:>8.1} {:>6.1} {:>4}",
                    c.cpu_id, c.us_pct, c.sy_pct, c.ir_pct, c.sc_pct, c.id_pct,
                    c.ctx_per_sec, c.irq_per_sec, c.ipi_per_sec, c.preempt_per_sec,
                    c.mig_in_per_sec + c.mig_out_per_sec, c.runqueue_length
                );
            }
        }
        let _ = out.flush();
        if !sleep_if_more(iter, opts.count, opts.interval) {
            break;
        }
    }
    Ok(())
}

pub fn run_vmstat<S: TelemetrySource>(source: &mut S, opts: &StatOptions) -> Result<(), String> {
    let mut engine = DeltaEngine::new();
    let mut out = io::stdout();
    let mut iter = 0u64;
    if !opts.json {
        let _ = writeln!(
            out,
            "{:>4} {:>4} {:>8} {:>8} {:>8} {:>8} {:>8} {:>7} {:>7} {:>8} {:>6} {:>6}",
            "r", "s", "free", "used", "kern", "dma", "flt/s", "cow/s", "tlb/s", "ipc/s", "us%", "id%"
        );
    }
    loop {
        iter += 1;
        let snap = source.sample(false).map_err(|e| e.to_string())?;
        let frame = engine.push(snap);
        let m = &frame.memory;
        let v = &frame.vm_rates;
        let c = &frame.cpu_aggregate;
        if opts.json {
            let _ = writeln!(
                out,
                "{{\"r\":{},\"s\":{},\"free_bytes\":{},\"used_bytes\":{},\"kernel_bytes\":{},\"dma_bytes\":{},\"faults_s\":{:.1},\"cow_s\":{:.1},\"tlb_s\":{:.1},\"ipc_s\":{:.1},\"us\":{:.1},\"id\":{:.1}}}",
                frame.tasks_running, frame.tasks_sleeping, m.free_bytes, m.used_bytes,
                m.kernel_bytes, m.dma_pinned_bytes, v.page_faults_per_sec, v.cow_faults_per_sec,
                v.tlb_shootdowns_per_sec, v.ipc_calls_per_sec, c.us_pct, c.id_pct
            );
        } else {
            let _ = writeln!(
                out,
                "{:>4} {:>4} {:>8} {:>8} {:>8} {:>8} {:>8.1} {:>7.1} {:>7.1} {:>8.1} {:>6.1} {:>6.1}",
                frame.tasks_running,
                frame.tasks_sleeping,
                fmt_bytes(m.free_bytes),
                fmt_bytes(m.used_bytes),
                fmt_bytes(m.kernel_bytes),
                fmt_bytes(m.dma_pinned_bytes),
                v.page_faults_per_sec,
                v.cow_faults_per_sec,
                v.tlb_shootdowns_per_sec,
                v.ipc_calls_per_sec,
                c.us_pct,
                c.id_pct
            );
        }
        let _ = out.flush();
        if !sleep_if_more(iter, opts.count, opts.interval) {
            break;
        }
    }
    Ok(())
}

pub fn run_slabtop<S: TelemetrySource>(source: &mut S, opts: &StatOptions) -> Result<(), String> {
    let mut engine = DeltaEngine::new();
    let mut out = io::stdout();
    let mut iter = 0u64;
    loop {
        iter += 1;
        let snap = source.sample(false).map_err(|e| e.to_string())?;
        let mut frame = engine.push(snap);
        frame.slab_caches.sort_by(|a, b| {
            (b.active_objects * b.object_size).cmp(&(a.active_objects * a.object_size))
        });
        if opts.json {
            let _ = writeln!(
                out,
                "{{\"slabs\":[{}]}}",
                frame
                    .slab_caches
                    .iter()
                    .map(|s| format!(
                        "{{\"name\":\"{}\",\"obj_size\":{},\"active\":{},\"total\":{},\"allocs\":{},\"frees\":{},\"failures\":{}}}",
                        s.name, s.object_size, s.active_objects, s.total_objects, s.allocations, s.frees, s.allocation_failures
                    ))
                    .collect::<Vec<_>>()
                    .join(",")
            );
        } else {
            let _ = writeln!(
                out,
                "{:<24} {:>8} {:>8} {:>8} {:>10} {:>10} {:>10} {:>6}",
                "CACHE", "OBJSZ", "ACTIVE", "TOTAL", "SIZE", "ALLOCS", "FREES", "FAIL"
            );
            for s in &frame.slab_caches {
                let _ = writeln!(
                    out,
                    "{:<24} {:>8} {:>8} {:>8} {:>10} {:>10} {:>10} {:>6}",
                    s.name,
                    s.object_size,
                    s.active_objects,
                    s.total_objects,
                    fmt_bytes(s.active_objects.saturating_mul(s.object_size)),
                    s.allocations,
                    s.frees,
                    s.allocation_failures
                );
            }
        }
        let _ = out.flush();
        if !sleep_if_more(iter, opts.count, opts.interval) {
            break;
        }
    }
    Ok(())
}

pub fn run_svcls<S: TelemetrySource>(source: &mut S, opts: &StatOptions) -> Result<(), String> {
    let mut engine = DeltaEngine::new();
    let mut out = io::stdout();
    let mut iter = 0u64;
    loop {
        iter += 1;
        let snap = source.sample(false).map_err(|e| e.to_string())?;
        let frame = engine.push(snap);
        if opts.json {
            let _ = writeln!(
                out,
                "{{\"services\":[{}]}}",
                frame
                    .services
                    .iter()
                    .map(|s| format!(
                        "{{\"uri\":\"{}\",\"protocol\":\"{}\",\"rev\":{},\"pub_id\":{},\"owner_pid\":{},\"owner\":\"{}\"}}",
                        s.uri, s.protocol_name, s.revision, s.publication_id, s.owner_pid, s.owner_name
                    ))
                    .collect::<Vec<_>>()
                    .join(",")
            );
        } else {
            let _ = writeln!(
                out,
                "{:<36} {:<22} {:>3} {:>6} {:>6} {:<12} {:>6} {:>8}",
                "URI", "PROTOCOL", "REV", "PUBID", "PID", "OWNER", "%CPU", "RSS"
            );
            for s in &frame.services {
                let _ = writeln!(
                    out,
                    "{:<36} {:<22} {:>3} {:>6} {:>6} {:<12} {:>6.1} {:>8}",
                    s.uri,
                    s.protocol_name,
                    s.revision,
                    s.publication_id,
                    s.owner_pid,
                    s.owner_name,
                    s.owner_cpu_pct,
                    fmt_bytes(s.owner_rss_bytes)
                );
            }
        }
        let _ = out.flush();
        if !sleep_if_more(iter, opts.count, opts.interval) {
            break;
        }
    }
    Ok(())
}

pub fn run_iostat<S: TelemetrySource>(source: &mut S, opts: &StatOptions) -> Result<(), String> {
    let mut engine = DeltaEngine::new();
    let mut out = io::stdout();
    let mut iter = 0u64;
    loop {
        iter += 1;
        let snap = source.sample(false).map_err(|e| e.to_string())?;
        let frame = engine.push(snap);
        if opts.json {
            let _ = writeln!(
                out,
                "{{\"mounts\":[{}],\"blocks\":[{}],\"nets\":[{}]}}",
                frame
                    .mounts
                    .iter()
                    .map(|m| format!(
                        "{{\"path\":\"{}\",\"fs\":\"{}\",\"r_bps\":{:.1},\"w_bps\":{:.1},\"hit_pct\":{:.1}}}",
                        m.path, m.fs_type, m.read_bps, m.write_bps, m.cache_hit_pct
                    ))
                    .collect::<Vec<_>>()
                    .join(","),
                frame
                    .block_devices
                    .iter()
                    .map(|b| format!(
                        "{{\"dev\":\"{}\",\"r_iops\":{:.1},\"w_iops\":{:.1},\"r_bps\":{:.1},\"w_bps\":{:.1},\"qdepth\":{},\"busy_pct\":{:.1}}}",
                        b.name, b.read_iops, b.write_iops, b.read_bps, b.write_bps, b.queue_depth, b.busy_pct
                    ))
                    .collect::<Vec<_>>()
                    .join(","),
                frame
                    .net_devices
                    .iter()
                    .map(|n| format!(
                        "{{\"dev\":\"{}\",\"mac\":\"{}\",\"rx_bps\":{:.1},\"tx_bps\":{:.1},\"link\":{}}}",
                        n.name, fmt_mac(&n.mac), n.rx_bps, n.tx_bps, n.link_up
                    ))
                    .collect::<Vec<_>>()
                    .join(",")
            );
        } else {
            let _ = writeln!(
                out,
                "VFS Mounts:\n{:<16} {:<10} {:>8} {:>9} {:>8} {:>9} {:>6} {:>5}",
                "PATH", "FS", "r_ops/s", "r_B/s", "w_ops/s", "w_B/s", "hit%", "err"
            );
            for m in &frame.mounts {
                let _ = writeln!(
                    out,
                    "{:<16} {:<10} {:>8.1} {:>9} {:>8.1} {:>9} {:>5.1}% {:>5}",
                    m.path,
                    m.fs_type,
                    m.read_ops_per_sec,
                    fmt_rate_bps(m.read_bps),
                    m.write_ops_per_sec,
                    fmt_rate_bps(m.write_bps),
                    m.cache_hit_pct,
                    m.errors
                );
            }
            let _ = writeln!(
                out,
                "Block Devices:\n{:<14} {:>7} {:>7} {:>9} {:>9} {:>7} {:>7} {:>4} {:>6}",
                "DEVICE", "r/s", "w/s", "rB/s", "wB/s", "r_ms", "w_ms", "qd", "busy%"
            );
            for b in &frame.block_devices {
                let _ = writeln!(
                    out,
                    "{:<14} {:>7.1} {:>7.1} {:>9} {:>9} {:>7.2} {:>7.2} {:>4} {:>5.1}%",
                    b.name,
                    b.read_iops,
                    b.write_iops,
                    fmt_rate_bps(b.read_bps),
                    fmt_rate_bps(b.write_bps),
                    b.avg_read_ms,
                    b.avg_write_ms,
                    b.queue_depth,
                    b.busy_pct
                );
            }
            if !frame.net_devices.is_empty() {
                let _ = writeln!(
                    out,
                    "Network Devices:\n{:<10} {:<17} {:>4} {:>8} {:>9} {:>8} {:>9}",
                    "DEV", "MAC", "LINK", "rx_p/s", "rx_B/s", "tx_p/s", "tx_B/s"
                );
                for n in &frame.net_devices {
                    let _ = writeln!(
                        out,
                        "{:<10} {:<17} {:>4} {:>8.1} {:>9} {:>8.1} {:>9}",
                        n.name,
                        fmt_mac(&n.mac),
                        if n.link_up { "UP" } else { "DOWN" },
                        n.rx_pps,
                        fmt_rate_bps(n.rx_bps),
                        n.tx_pps,
                        fmt_rate_bps(n.tx_bps)
                    );
                }
            }
        }
        let _ = out.flush();
        if !sleep_if_more(iter, opts.count, opts.interval) {
            break;
        }
    }
    Ok(())
}

pub fn run_iotop<S: TelemetrySource>(source: &mut S, opts: &StatOptions) -> Result<(), String> {
    let mut engine = DeltaEngine::new();
    let mut out = io::stdout();
    let mut iter = 0u64;
    loop {
        iter += 1;
        let snap = source.sample(false).map_err(|e| e.to_string())?;
        let mut frame = engine.push(snap);
        delta::sort_processes(&mut frame.processes, SortKey::DiskIo);
        if opts.json {
            let _ = writeln!(
                out,
                "{{\"processes\":[{}]}}",
                frame
                    .processes
                    .iter()
                    .map(|p| format!(
                        "{{\"pid\":{},\"name\":\"{}\",\"read_bps\":{:.1},\"write_bps\":{:.1}}}",
                        p.pid, p.name, p.io_read_bps, p.io_write_bps
                    ))
                    .collect::<Vec<_>>()
                    .join(",")
            );
        } else {
            let _ = writeln!(
                out,
                "{:>6} {:>10} {:>10} {:>10} {}",
                "PID", "DISK READ", "DISK WRITE", "TOTAL IO", "COMMAND"
            );
            for p in delta::filter_processes(&frame.processes, opts.pid_filter, "") {
                let _ = writeln!(
                    out,
                    "{:>6} {:>10} {:>10} {:>10} {}",
                    p.pid,
                    fmt_rate_bps(p.io_read_bps),
                    fmt_rate_bps(p.io_write_bps),
                    fmt_rate_bps(p.io_read_bps + p.io_write_bps),
                    p.cmdline
                );
            }
        }
        let _ = out.flush();
        if !sleep_if_more(iter, opts.count, opts.interval) {
            break;
        }
    }
    Ok(())
}
