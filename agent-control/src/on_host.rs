//! On-host-specific implementations of Agent Control's platform abstractions.

pub mod file_store;
#[cfg(target_os = "linux")]
pub mod systemd_unit;
