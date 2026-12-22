//! Platform-neutral telemetry snapshot data structures.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProcessState {
    Running,
    Sleeping,
    Zombie,
    Unknown,
}

impl ProcessState {
    pub fn as_char(self) -> char {
        match self {
            Self::Running => 'R',
            Self::Sleeping => 'S',
            Self::Zombie => 'Z',
            Self::Unknown => '?',
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WaitReason {
    None,
    IpcSend,
    IpcRecv,
    IpcReply,
    WaitSet,
    Notify,
    Mutex,
    Futex,
    Sleep,
    PageFault,
    Io,
    Other,
}

impl WaitReason {
    pub fn from_raw(raw: u64) -> Self {
        match raw {
            0 => Self::None,
            1 => Self::IpcSend,
            2 => Self::IpcRecv,
            3 => Self::IpcReply,
            4 => Self::WaitSet,
            5 => Self::Notify,
            6 => Self::Mutex,
            7 => Self::Futex,
            8 => Self::Sleep,
            9 => Self::PageFault,
            10 => Self::Io,
            _ => Self::Other,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "-",
            Self::IpcSend => "ipc-send",
            Self::IpcRecv => "ipc-recv",
            Self::IpcReply => "ipc-reply",
            Self::WaitSet => "wait-set",
            Self::Notify => "notify",
            Self::Mutex => "mutex",
            Self::Futex => "futex",
            Self::Sleep => "sleep",
            Self::PageFault => "pgfault",
            Self::Io => "io",
            Self::Other => "other",
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct BuddyOrderStats {
    pub order: u32,
    pub free_blocks: u64,
    pub allocations: u64,
    pub frees: u64,
    pub failures: u64,
}

#[derive(Clone, Debug, Default)]
pub struct SlabCacheSample {
    pub name: String,
    pub object_size: u64,
    pub active_objects: u64,
    pub total_objects: u64,
    pub empty_slabs: u64,
    pub allocations: u64,
    pub frees: u64,
    pub allocation_failures: u64,
    pub per_cpu_cache_objects: u64,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct MemorySummary {
    pub page_size: u64,
    pub total_bytes: u64,
    pub used_bytes: u64,
    pub free_bytes: u64,
    pub available_bytes: u64,
    pub shared_bytes: u64,
    pub anonymous_bytes: u64,
    pub file_cache_bytes: u64,
    pub kernel_bytes: u64,
    pub kernel_heap_bytes: u64,
    pub kernel_stack_bytes: u64,
    pub page_table_bytes: u64,
    pub dma_pinned_bytes: u64,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct CpuSample {
    pub cpu_id: u64,
    pub sample_time_ns: u64,
    pub user_time_ns: u64,
    pub kernel_time_ns: u64,
    pub irq_time_ns: u64,
    pub idle_time_ns: u64,
    pub scheduler_time_ns: u64,
    pub context_switches: u64,
    pub preemptions: u64,
    pub migrations_in: u64,
    pub migrations_out: u64,
    pub interrupts: u64,
    pub ipis: u64,
    pub syscalls: u64,
    pub page_faults: u64,
    pub runqueue_length: u64,
    pub runqueue_wait_time_ns: u64,
    pub load_balance_count: u64,
    pub ipc_calls: u64,
    pub ipc_failures: u64,
    pub ipc_timeouts: u64,
}

#[derive(Clone, Debug, Default)]
pub struct SystemSample {
    pub sample_time_ns: u64,
    pub uptime_ns: u64,
    pub cpu_count: u64,
    pub process_count: u64,
    pub thread_count: u64,
    pub load_avg: [f64; 3],
    pub has_load_average: bool,
    pub memory: MemorySummary,
    pub page_faults: u64,
    pub cow_faults: u64,
    pub tlb_shootdowns: u64,
    pub allocation_requests: u64,
    pub allocation_failures: u64,
    pub ipc_calls: u64,
    pub ipc_replies: u64,
    pub ipc_failures: u64,
    pub ipc_timeouts: u64,
    pub ipc_bytes_copied: u64,
    pub buddy: [BuddyOrderStats; 12],
    pub slab_caches: Vec<SlabCacheSample>,
    pub cpus: Vec<CpuSample>,
}

#[derive(Clone, Debug)]
pub struct ProcessSample {
    pub pid: u64,
    pub instance_id: u64,
    pub ppid: u64,
    pub name: String,
    pub cmdline: String,
    pub thread_count: u64,
    pub live_thread_count: u64,
    pub running_threads: u64,
    pub sleeping_threads: u64,
    pub zombie_threads: u64,
    pub cpu_id: u64,
    pub static_priority: u64,
    pub nice: i64,
    pub cpu_affinity_mask: u64,
    pub user_time_us: u64,
    pub system_time_us: u64,
    pub virt_bytes: u64,
    pub rss_bytes: u64,
    pub shr_bytes: u64,
    pub page_faults: u64,
    pub context_switches: u64,
    pub ipc_calls: u64,
    pub io_read_bytes: u64,
    pub io_write_bytes: u64,
    pub wait_reason: WaitReason,
    pub state: ProcessState,
}

#[derive(Clone, Debug)]
pub struct ThreadSample {
    pub pid: u64,
    pub tid: u64,
    pub name: String,
    pub state: ProcessState,
    pub cpu_id: u64,
    pub static_priority: u64,
    pub nice: i64,
    pub cpu_affinity_mask: u64,
    pub user_time_us: u64,
    pub system_time_us: u64,
    pub runnable_time_ns: u64,
    pub blocked_time_ns: u64,
    pub context_switches: u64,
    pub preemptions: u64,
    pub migrations_in: u64,
    pub migrations_out: u64,
    pub ipc_calls: u64,
    pub wait_reason: WaitReason,
}

#[derive(Clone, Debug)]
pub struct ServiceEntry {
    pub uri: String,
    pub publication_id: u64,
    pub kind: u8,
    pub binding: u8,
    pub protocol_uuid: [u8; 16],
    pub protocol_name: String,
    pub revision: u64,
    pub features: u64,
    pub owner_pid: u64,
    pub owner_instance: u64,
    pub owner_name: String,
    pub owner_cpu_pct: f64,
    pub owner_rss_bytes: u64,
}

#[derive(Clone, Debug, Default)]
pub struct MountSample {
    pub mount_id: u64,
    pub path: String,
    pub fs_type: String,
    pub flags: u64,
    pub device_id: u64,
    pub backend_generation: u64,
    pub open_ops: u64,
    pub read_ops: u64,
    pub read_bytes: u64,
    pub write_ops: u64,
    pub write_bytes: u64,
    pub stat_ops: u64,
    pub getdents_ops: u64,
    pub cache_hits: u64,
    pub cache_misses: u64,
    pub backend_read_ops: u64,
    pub backend_read_bytes: u64,
    pub backend_write_ops: u64,
    pub backend_write_bytes: u64,
    pub errors: u64,
}

#[derive(Clone, Debug, Default)]
pub struct BlockDeviceSample {
    pub name: String,
    pub device_id: u64,
    pub medium_id: u64,
    pub media_generation: u64,
    pub logical_block_bytes: u64,
    pub total_blocks: u64,
    pub read_ops: u64,
    pub read_bytes: u64,
    pub read_time_ns: u64,
    pub write_ops: u64,
    pub write_bytes: u64,
    pub write_time_ns: u64,
    pub flush_ops: u64,
    pub errors: u64,
    pub inflight_requests: u64,
    pub queue_depth: u64,
    pub busy_time_ns: u64,
}

#[derive(Clone, Debug, Default)]
pub struct NetDeviceSample {
    pub name: String,
    pub mac: [u8; 6],
    pub mtu: u32,
    pub link_up: bool,
    pub rx_packets: u64,
    pub rx_bytes: u64,
    pub rx_drops: u64,
    pub rx_errors: u64,
    pub tx_packets: u64,
    pub tx_bytes: u64,
    pub tx_drops: u64,
    pub tx_errors: u64,
    pub queue_depth: u64,
}

#[derive(Clone, Debug, Default)]
pub struct HotspotSample {
    pub symbol: String,
    pub module: String,
    pub pc: u64,
    pub samples: u64,
    pub pct: f64,
}

#[derive(Clone, Debug, Default)]
pub struct TelemetrySnapshot {
    pub system: SystemSample,
    pub processes: Vec<ProcessSample>,
    pub threads: Vec<ThreadSample>,
    pub services: Vec<ServiceEntry>,
    pub mounts: Vec<MountSample>,
    pub block_devices: Vec<BlockDeviceSample>,
    pub net_devices: Vec<NetDeviceSample>,
    pub hotspots: Vec<HotspotSample>,
}

pub fn format_uuid(uuid: &[u8; 16]) -> String {
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        uuid[0],
        uuid[1],
        uuid[2],
        uuid[3],
        uuid[4],
        uuid[5],
        uuid[6],
        uuid[7],
        uuid[8],
        uuid[9],
        uuid[10],
        uuid[11],
        uuid[12],
        uuid[13],
        uuid[14],
        uuid[15],
    )
}

pub fn resolve_protocol_name(uuid: &[u8; 16]) -> String {
    if let Some(name) = naos_idl::protocol_name_by_uuid(uuid) {
        name.to_string()
    } else {
        format_uuid(uuid)
    }
}
