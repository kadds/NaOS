//! shmd: POSIX named shared memory control plane.
//!
//! The daemon never carries payload bytes. It creates and stores a
//! resizable kernel MemoryObject capability and hands attenuated duplicates
//! to clients; kernel mappings provide the zero-copy data plane.

pub mod core;

#[cfg(target_os = "naos")]
mod service;

pub const SHM_URI: &str = "naos://system/shm";

#[cfg(target_os = "naos")]
pub async fn run(context: servicekit::Context) -> i64 {
    service::run(context).await
}
