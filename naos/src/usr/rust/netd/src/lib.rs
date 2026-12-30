pub mod core;
pub mod device;
pub mod fib;
pub mod firewall;
pub mod hosts;
pub mod ipv6_ctrl;
pub mod router;
pub mod types;

#[cfg(target_os = "naos")]
pub mod service;

#[cfg(target_os = "naos")]
pub use service::run;
