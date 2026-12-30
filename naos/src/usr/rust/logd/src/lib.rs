//! NaOS userspace unified logging daemon (`logd`).

#![allow(unexpected_cfgs)]

pub mod disk;
pub mod parser;
pub mod ratelimit;
pub mod ring;

#[cfg(target_os = "naos")]
pub mod service;
