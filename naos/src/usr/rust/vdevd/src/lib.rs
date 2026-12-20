//! vdevd: virtual device control plane and fallback data plane.

pub mod engine;
pub mod rng;
pub mod rtc;
#[cfg(target_os = "naos")]
mod service;

pub const DEV_NULL_URI: &str = "naos://system/dev/null";
pub const DEV_ZERO_URI: &str = "naos://system/dev/zero";
pub const DEV_FULL_URI: &str = "naos://system/dev/full";
pub const DEV_URANDOM_URI: &str = "naos://system/dev/urandom";
pub const DEV_RANDOM_URI: &str = "naos://system/dev/random";
pub const DEV_RTC_URI: &str = "naos://system/dev/rtc";
pub const DEV_RTC0_URI: &str = "naos://system/dev/rtc0";

#[cfg(target_os = "naos")]
pub async fn run(context: servicekit::Context) -> i64 {
    service::run(context).await
}
