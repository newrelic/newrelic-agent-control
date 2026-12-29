//! On-host sub-agent: builder and supervisor that run agent executables and packages locally.

pub mod builder;
pub mod executable;
pub mod process_group_tracker;
pub mod short_lived_process;
pub mod supervisor;
