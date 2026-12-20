//! fifod: POSIX named FIFO pairing service.

pub mod core;

#[cfg(target_os = "naos")]
mod service;

pub const FIFO_URI: &str = "naos://system/fifo";

#[cfg(target_os = "naos")]
pub async fn run(context: servicekit::Context) -> i64 {
    service::run(context).await
}
