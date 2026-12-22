//! TelemetrySource and ProcessControl traits + deterministic MockTelemetrySource for Linux tests.

use std::fmt;

use crate::model::{
    BlockDeviceSample, BuddyOrderStats, CpuSample, HotspotSample, MemorySummary, MountSample,
    NetDeviceSample, ProcessSample, ProcessState, ServiceEntry, SlabCacheSample, SystemSample,
    TelemetrySnapshot, ThreadSample, WaitReason, resolve_protocol_name,
};

#[derive(Clone, Debug)]
pub struct ObsError(pub String);

impl fmt::Display for ObsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ObsError {}

pub trait TelemetrySource {
    fn sample(&mut self, include_threads: bool) -> Result<TelemetrySnapshot, ObsError>;
}

pub trait ProcessControl {
    fn terminate_process(&mut self, pid: u64, force_kill: bool) -> Result<(), ObsError>;
    fn set_process_nice(&mut self, pid: u64, nice: i32) -> Result<i32, ObsError>;
    fn set_process_affinity(&mut self, pid: u64, cpu_mask: u64) -> Result<u64, ObsError>;
    fn start_profile(&mut self, pid: u64) -> Result<(), ObsError>;
    fn stop_profile(&mut self);
}

/// Deterministic mock telemetry generator for Linux unit tests and demo mode.
pub struct MockTelemetrySource {
    tick: u64,
    nice_overrides: std::collections::HashMap<u64, i64>,
    affinity_overrides: std::collections::HashMap<u64, u64>,
}

impl Default for MockTelemetrySource {
    fn default() -> Self {
        Self::new()
    }
}

impl MockTelemetrySource {
    pub fn new() -> Self {
        Self {
            tick: 0,
            nice_overrides: std::collections::HashMap::new(),
            affinity_overrides: std::collections::HashMap::new(),
        }
    }
}

impl TelemetrySource for MockTelemetrySource {
    fn sample(&mut self, include_threads: bool) -> Result<TelemetrySnapshot, ObsError> {
        self.tick += 1;
        let t = self.tick;
        let now_ns = t * 1_000_000_000;

        let mut buddy = [BuddyOrderStats::default(); 12];
        for (i, slot) in buddy.iter_mut().enumerate() {
            slot.order = i as u32;
            slot.free_blocks = (64u64 >> (i.min(5))) + t % 3;
            slot.allocations = 1000 * t + (i as u64) * 10;
            slot.frees = 950 * t + (i as u64) * 10;
        }

        let slab_caches = vec![
            SlabCacheSample {
                name: "kmalloc-64".into(),
                object_size: 64,
                active_objects: 420 + t * 5,
                total_objects: 512,
                empty_slabs: 1,
                allocations: 5000 * t,
                frees: 4580 * t,
                allocation_failures: 0,
                per_cpu_cache_objects: 16,
            },
            SlabCacheSample {
                name: "ipc-invocation".into(),
                object_size: 256,
                active_objects: 128 + t * 2,
                total_objects: 256,
                empty_slabs: 2,
                allocations: 12_000 * t,
                frees: 11_872 * t,
                allocation_failures: 0,
                per_cpu_cache_objects: 8,
            },
        ];

        let cpus = (0..4u64)
            .map(|id| CpuSample {
                cpu_id: id,
                sample_time_ns: now_ns,
                user_time_ns: t * (220_000_000 + id * 30_000_000),
                kernel_time_ns: t * (80_000_000 + id * 10_000_000),
                irq_time_ns: t * 15_000_000,
                idle_time_ns: t * (670_000_000 - id * 40_000_000),
                scheduler_time_ns: t * 15_000_000,
                context_switches: t * (450 + id * 50),
                preemptions: t * (40 + id * 5),
                migrations_in: t * 4,
                migrations_out: t * 4,
                interrupts: t * (200 + id * 15),
                ipis: t * 25,
                syscalls: t * 3200,
                page_faults: t * 80,
                runqueue_length: if id == 0 { 2 } else { 1 },
                runqueue_wait_time_ns: t * 400_000,
                load_balance_count: t,
                ipc_calls: t * 1500,
                ipc_failures: 0,
                ipc_timeouts: 0,
            })
            .collect();

        let system = SystemSample {
            sample_time_ns: now_ns,
            uptime_ns: now_ns + 42_000_000_000,
            cpu_count: 4,
            process_count: 4,
            thread_count: 9,
            load_avg: [0.42, 0.35, 0.28],
            has_load_average: true,
            memory: MemorySummary {
                page_size: 4096,
                total_bytes: 512 * 1024 * 1024,
                used_bytes: 96 * 1024 * 1024,
                free_bytes: 416 * 1024 * 1024,
                available_bytes: 416 * 1024 * 1024,
                shared_bytes: 8 * 1024 * 1024,
                anonymous_bytes: 48 * 1024 * 1024,
                file_cache_bytes: 0,
                kernel_bytes: 32 * 1024 * 1024,
                kernel_heap_bytes: 18 * 1024 * 1024,
                kernel_stack_bytes: 2 * 1024 * 1024,
                page_table_bytes: 6 * 1024 * 1024,
                dma_pinned_bytes: 4 * 1024 * 1024,
            },
            page_faults: 1200 * t,
            cow_faults: 45 * t,
            tlb_shootdowns: 18 * t,
            allocation_requests: 8000 * t,
            allocation_failures: 0,
            ipc_calls: 6000 * t,
            ipc_replies: 6000 * t,
            ipc_failures: 0,
            ipc_timeouts: 0,
            ipc_bytes_copied: 1024 * 1024 * t,
            buddy,
            slab_caches,
            cpus,
        };

        let processes = vec![
            ProcessSample {
                pid: 1,
                instance_id: 1,
                ppid: 0,
                name: "initd".into(),
                cmdline: "/bin/sys/initd".into(),
                thread_count: 2,
                live_thread_count: 2,
                running_threads: 0,
                sleeping_threads: 2,
                zombie_threads: 0,
                cpu_id: 0,
                static_priority: 125,
                nice: *self.nice_overrides.get(&1).unwrap_or(&0),
                cpu_affinity_mask: *self.affinity_overrides.get(&1).unwrap_or(&0xf),
                user_time_us: t * 20_000,
                system_time_us: t * 10_000,
                virt_bytes: 24 * 1024 * 1024,
                rss_bytes: 6 * 1024 * 1024,
                shr_bytes: 1 * 1024 * 1024,
                page_faults: 300,
                context_switches: 500 * t,
                ipc_calls: 300 * t,
                io_read_bytes: 4096 * t,
                io_write_bytes: 1024 * t,
                wait_reason: WaitReason::WaitSet,
                state: ProcessState::Sleeping,
            },
            ProcessSample {
                pid: 2,
                instance_id: 2,
                ppid: 1,
                name: "vfsd".into(),
                cmdline: "/system/vfsd".into(),
                thread_count: 3,
                live_thread_count: 3,
                running_threads: 1,
                sleeping_threads: 2,
                zombie_threads: 0,
                cpu_id: 1,
                static_priority: 125,
                nice: *self.nice_overrides.get(&2).unwrap_or(&0),
                cpu_affinity_mask: *self.affinity_overrides.get(&2).unwrap_or(&0xf),
                user_time_us: t * 180_000,
                system_time_us: t * 70_000,
                virt_bytes: 48 * 1024 * 1024,
                rss_bytes: 14 * 1024 * 1024,
                shr_bytes: 2 * 1024 * 1024,
                page_faults: 900,
                context_switches: 2200 * t,
                ipc_calls: 4200 * t,
                io_read_bytes: 512 * 1024 * t,
                io_write_bytes: 128 * 1024 * t,
                wait_reason: WaitReason::IpcRecv,
                state: ProcessState::Running,
            },
            ProcessSample {
                pid: 3,
                instance_id: 3,
                ppid: 1,
                name: "pcied".into(),
                cmdline: "/system/pcied".into(),
                thread_count: 2,
                live_thread_count: 2,
                running_threads: 1,
                sleeping_threads: 1,
                zombie_threads: 0,
                cpu_id: 2,
                static_priority: 125,
                nice: *self.nice_overrides.get(&3).unwrap_or(&0),
                cpu_affinity_mask: *self.affinity_overrides.get(&3).unwrap_or(&0xf),
                user_time_us: t * 110_000,
                system_time_us: t * 40_000,
                virt_bytes: 32 * 1024 * 1024,
                rss_bytes: 9 * 1024 * 1024,
                shr_bytes: 1 * 1024 * 1024,
                page_faults: 450,
                context_switches: 1100 * t,
                ipc_calls: 1500 * t,
                io_read_bytes: 256 * 1024 * t,
                io_write_bytes: 64 * 1024 * t,
                wait_reason: WaitReason::Io,
                state: ProcessState::Running,
            },
            ProcessSample {
                pid: 4,
                instance_id: 4,
                ppid: 1,
                name: "sh".into(),
                cmdline: "/bin/sh -i".into(),
                thread_count: 1,
                live_thread_count: 1,
                running_threads: 0,
                sleeping_threads: 1,
                zombie_threads: 0,
                cpu_id: 3,
                static_priority: 125,
                nice: *self.nice_overrides.get(&4).unwrap_or(&0),
                cpu_affinity_mask: *self.affinity_overrides.get(&4).unwrap_or(&0xf),
                user_time_us: t * 5_000,
                system_time_us: t * 2_000,
                virt_bytes: 16 * 1024 * 1024,
                rss_bytes: 3 * 1024 * 1024,
                shr_bytes: 512 * 1024,
                page_faults: 120,
                context_switches: 100 * t,
                ipc_calls: 80 * t,
                io_read_bytes: 0,
                io_write_bytes: 0,
                wait_reason: WaitReason::IpcRecv,
                state: ProcessState::Sleeping,
            },
        ];

        let threads = if include_threads {
            processes
                .iter()
                .map(|p| ThreadSample {
                    pid: p.pid,
                    tid: p.pid * 10 + 1,
                    name: p.name.clone(),
                    state: p.state,
                    cpu_id: p.cpu_id,
                    static_priority: p.static_priority,
                    nice: p.nice,
                    cpu_affinity_mask: p.cpu_affinity_mask,
                    user_time_us: p.user_time_us,
                    system_time_us: p.system_time_us,
                    runnable_time_ns: p.user_time_us * 1000,
                    blocked_time_ns: now_ns.saturating_sub(p.user_time_us * 1000),
                    context_switches: p.context_switches,
                    preemptions: t * 5,
                    migrations_in: t,
                    migrations_out: t,
                    ipc_calls: p.ipc_calls,
                    wait_reason: p.wait_reason,
                })
                .collect()
        } else {
            Vec::new()
        };

        let services = vec![
            ServiceEntry {
                uri: "naos://service/system/status".into(),
                publication_id: 1,
                kind: 1,
                binding: 1,
                protocol_uuid: naos_idl::system_status::PROTOCOL_UUID,
                protocol_name: resolve_protocol_name(&naos_idl::system_status::PROTOCOL_UUID),
                revision: 1,
                features: 0,
                owner_pid: 0,
                owner_instance: 0,
                owner_name: "kernel".into(),
                owner_cpu_pct: 0.0,
                owner_rss_bytes: 0,
            },
            ServiceEntry {
                uri: "naos://service/fs/vfs/admin".into(),
                publication_id: 2,
                kind: 2,
                binding: 2,
                protocol_uuid: naos_idl::vfs::PROTOCOL_UUID,
                protocol_name: resolve_protocol_name(&naos_idl::vfs::PROTOCOL_UUID),
                revision: 1,
                features: 0,
                owner_pid: 2,
                owner_instance: 2,
                owner_name: "vfsd".into(),
                owner_cpu_pct: 0.0,
                owner_rss_bytes: 0,
            },
        ];

        let mounts = vec![MountSample {
            mount_id: 1,
            path: "/".into(),
            fs_type: "ramfs".into(),
            flags: 0,
            device_id: 1,
            backend_generation: 1,
            open_ops: 200 * t,
            read_ops: 1500 * t,
            read_bytes: 2 * 1024 * 1024 * t,
            write_ops: 300 * t,
            write_bytes: 512 * 1024 * t,
            stat_ops: 400 * t,
            getdents_ops: 50 * t,
            cache_hits: 1400 * t,
            cache_misses: 100 * t,
            backend_read_ops: 100 * t,
            backend_read_bytes: 512 * 1024 * t,
            backend_write_ops: 50 * t,
            backend_write_bytes: 128 * 1024 * t,
            errors: 0,
        }];

        let block_devices = vec![BlockDeviceSample {
            name: "virtio-blk0".into(),
            device_id: 1,
            medium_id: 1,
            media_generation: 1,
            logical_block_bytes: 512,
            total_blocks: 262_144,
            read_ops: 180 * t,
            read_bytes: 900 * 1024 * t,
            read_time_ns: 90_000_000 * t,
            write_ops: 40 * t,
            write_bytes: 200 * 1024 * t,
            write_time_ns: 30_000_000 * t,
            flush_ops: 5 * t,
            errors: 0,
            inflight_requests: 1,
            queue_depth: 1,
            busy_time_ns: 120_000_000 * t,
        }];

        let net_devices = vec![NetDeviceSample {
            name: "virtio-net0".into(),
            mac: [0x52, 0x54, 0x00, 0x12, 0x34, 0x56],
            mtu: 1500,
            link_up: true,
            rx_packets: 120 * t,
            rx_bytes: 96_000 * t,
            rx_drops: 0,
            rx_errors: 0,
            tx_packets: 85 * t,
            tx_bytes: 64_000 * t,
            tx_drops: 0,
            tx_errors: 0,
            queue_depth: 0,
        }];

        let hotspots = vec![
            HotspotSample {
                symbol: "vfsd::server::dispatch".into(),
                module: "vfsd".into(),
                pc: 0x40a100,
                samples: 42,
                pct: 52.5,
            },
            HotspotSample {
                symbol: "task::scheduler::schedule".into(),
                module: "[kernel]".into(),
                pc: 0xffff_8000_0010_2040,
                samples: 24,
                pct: 30.0,
            },
            HotspotSample {
                symbol: "naos_memory::map_read".into(),
                module: "vfsd".into(),
                pc: 0x412880,
                samples: 14,
                pct: 17.5,
            },
        ];

        Ok(TelemetrySnapshot {
            system,
            processes,
            threads,
            services,
            mounts,
            block_devices,
            net_devices,
            hotspots,
        })
    }
}

impl ProcessControl for MockTelemetrySource {
    fn terminate_process(&mut self, _pid: u64, _force_kill: bool) -> Result<(), ObsError> {
        Ok(())
    }

    fn set_process_nice(&mut self, pid: u64, nice: i32) -> Result<i32, ObsError> {
        if !(-20..=19).contains(&nice) {
            return Err(ObsError("nice must be in [-20, 19]".into()));
        }
        self.nice_overrides.insert(pid, nice as i64);
        Ok(nice)
    }

    fn set_process_affinity(&mut self, pid: u64, cpu_mask: u64) -> Result<u64, ObsError> {
        let masked = cpu_mask & 0xf;
        if masked == 0 {
            return Err(ObsError("affinity mask has no online CPUs".into()));
        }
        self.affinity_overrides.insert(pid, masked);
        Ok(masked)
    }

    fn start_profile(&mut self, _pid: u64) -> Result<(), ObsError> {
        Ok(())
    }

    fn stop_profile(&mut self) {}
}
