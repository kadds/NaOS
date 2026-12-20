//! tmpfsd: pure in-memory POSIX filesystem worker.

pub mod core;

#[cfg(target_os = "naos")]
mod service;

pub const TMPFS_URI: &str = "naos://service/fs/tmpfs";
pub const TMPFS_MOUNT_POINT: &str = "/tmp";

#[cfg(target_os = "naos")]
pub async fn run(context: servicekit::Context) -> i64 {
    service::run(context).await
}
