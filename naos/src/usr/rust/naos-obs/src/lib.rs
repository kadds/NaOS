//! NaOS system observability library: telemetry models, delta diff engine,
//! profile sample parser, and platform-specific collectors.

pub mod delta;
pub mod model;
pub mod profile;
pub mod source;

#[cfg(target_os = "naos")]
pub mod naos_live;

pub use delta::{
    BlockRateRow, ComputedFrame, CpuRates, DeltaEngine, MountRateRow, NetRateRow, ProcessRow,
    SortKey, ThreadRow, VmRates,
};
pub use model::{
    BlockDeviceSample, BuddyOrderStats, CpuSample, HotspotSample, MemorySummary, MountSample,
    NetDeviceSample, ProcessSample, ProcessState, ServiceEntry, SlabCacheSample, SystemSample,
    TelemetrySnapshot, ThreadSample, WaitReason,
};
pub use source::{MockTelemetrySource, ObsError, ProcessControl, TelemetrySource};
