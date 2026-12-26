//! The handle a group keeps of its main process, through which it waits for and stops it. Each
//! platform has its own.

use super::{ProcessExit, ProcessGroupTrackerError, ProcessId, TrackedProcessGroup};
use std::io;
use std::time::Duration;

#[cfg(target_family = "unix")]
pub mod unix;
#[cfg(target_family = "windows")]
pub mod windows;

/// What the handle of every platform offers to the groups. A handle keeps telling the main process
/// apart from any other process given the same pid later.
pub trait ProcessHandle: Sized {
    /// Opens a handle to the process `pid`. Callers guarantee the pid cannot have been recycled:
    /// a spawned process holds its `Child` until this returns, an adopted one is vouched for by its
    /// group.
    fn open(pid: ProcessId) -> io::Result<Self>;

    fn pid(&self) -> ProcessId;

    /// How the process ended, without blocking: `None` while it runs. Where the operating system
    /// does not report its exit, `group`, the group it runs in, tells whether it still runs.
    fn try_wait<G: TrackedProcessGroup>(
        &self,
        group: &G,
    ) -> Result<Option<ProcessExit>, ProcessGroupTrackerError>;

    /// Stops the process and its `group`, and waits for the process to exit. Where the platform
    /// can, the process is first asked to exit and given `grace` to do it. Whatever still runs
    /// after that is killed together with the group, in the order the platform needs, right away
    /// when `grace` is zero or the process cannot be asked to exit.
    fn stop_with_group<G: TrackedProcessGroup>(
        self,
        group: G,
        grace: Duration,
    ) -> Result<ProcessExit, ProcessGroupTrackerError>;
}
