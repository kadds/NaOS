//! udsd: Unix-domain socket control plane and channel pairing.

pub mod core;

#[cfg(target_os = "naos")]
mod service;

pub const UDS_URI: &str = "naos://system/uds";

#[cfg(target_os = "naos")]
pub async fn run(context: servicekit::Context) -> i64 {
    service::run(context).await
}
