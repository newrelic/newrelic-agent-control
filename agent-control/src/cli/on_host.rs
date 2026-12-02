//! CLI commands for configuring Agent Control on host (non-Kubernetes) environments.
pub mod check_connectivity;
pub mod config_gen;
#[cfg(windows)]
pub mod data_dir_trust;
#[cfg(windows)]
pub mod repair_permissions;
