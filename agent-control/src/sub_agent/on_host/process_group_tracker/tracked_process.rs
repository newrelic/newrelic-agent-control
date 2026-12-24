//! The main process of an executable together with the group it runs in, which Agent Control waits
//! for and stops. Each platform has its own, as each keeps its main process in its own way.

use super::{ProcessExit, ProcessGroupTrackerError, TrackedProcessGroup};
use std::time::Duration;

#[cfg(target_family = "unix")]
mod unix;
#[cfg(target_family = "windows")]
mod windows;

#[cfg(target_family = "unix")]
pub use unix::UnixTrackedProcess;
#[cfg(target_family = "windows")]
pub use windows::{WindowsProcessHandle, WindowsTrackedProcess};

/// How often a process being stopped is checked for its exit.
const POLL_INTERVAL: Duration = Duration::from_millis(100);

/// Whether a process still runs or has ended.
pub enum ProcessState<P> {
    /// The process still runs, and is given back.
    Running(P),
    /// The process ended.
    Exited(ProcessExit),
}

/// The main process of an executable, the one its group was created for, together with that group.
/// The process is waited for and stopped through it, and the group is killed along with the
/// process. Each platform keeps telling the main process apart from any other process given its pid
/// later.
pub trait TrackedProcess: Sized {
    type Group: TrackedProcessGroup;

    /// Takes over the main process the group was left with by a previous run, to supervise it.
    /// `None` if it no longer runs or cannot be taken over, and then the group is killed and
    /// removed, so only a failure to do that is an error.
    fn adopt(group: Self::Group) -> Result<Option<Self>, ProcessGroupTrackerError>;

    /// How the process ended, without blocking: the process is given back while it runs. Once it
    /// has ended, what it left in its group is killed and the group is removed, so only the exit
    /// remains. Failing to kill the group is logged, as the exit is known either way. Where
    /// the operating system does not report its exit, the group tells whether it still runs.
    ///
    /// A check that fails evaluates to considering the process to be still running, a safer
    /// outcome than risking having orphan processes around treated as stopped, incurring in
    /// re-spawn, double-handling, resource leaks and other problems that are hard to troubleshoot.
    fn try_wait(self) -> ProcessState<Self>;

    /// Ends the process and kills its group, which is removed. Where the platform can, the process
    /// is first asked to exit and given `grace` to do it. Whatever still runs after that is killed
    /// together with the group, in the order the platform needs, right away when `grace` is zero
    /// or the process cannot be asked to exit.
    ///
    /// A process that has already ended is not signaled, as its pid may be another process's by
    /// now: only what it left in the group is killed, and its exit is returned. On Windows the
    /// process is also held until the group is killed, so its pid cannot be given to a process
    /// left in the group; on Unix the pid is free once the process is reaped.
    fn stop(self, grace: Duration) -> Result<ProcessExit, ProcessGroupTrackerError>;
}
