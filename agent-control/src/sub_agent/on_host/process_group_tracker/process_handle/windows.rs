//! The handle a Windows group keeps of its main process: an open handle to the process object.
//! Windows keeps no zombies: once the last handle to an exited process is closed, its exit code is
//! gone and its pid can be given to another process. Holding a handle open keeps both.

use super::ProcessHandle;
use crate::sub_agent::on_host::process_group_tracker::{
    POLL_INTERVAL, ProcessExit, ProcessGroupTrackerError, ProcessId, TrackedProcessGroup,
};
use std::io;
use std::os::windows::process::ExitStatusExt;
use std::process::ExitStatus;
use std::thread;
use std::time::{Duration, Instant};
use tracing::warn;
use windows::Win32::Foundation::{CloseHandle, HANDLE, STILL_ACTIVE};
use windows::Win32::System::Threading::{
    GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
};

/// How long a forced stop waits for the exit code once the process group was killed.
const EXIT_TIMEOUT: Duration = Duration::from_secs(10);

/// Owns a Windows process HANDLE and closes it on drop, keeping the process object alive long
/// enough to reliably retrieve the exit code even for very short-lived processes.
pub struct WindowsProcessHandle {
    pid: ProcessId,
    handle: HANDLE,
}

impl ProcessHandle for WindowsProcessHandle {
    /// While the handle is open, the pid is not given to another process.
    fn open(pid: ProcessId) -> io::Result<Self> {
        let handle =
            unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, u32::from(pid)) }
                .map_err(io::Error::from)?;
        Ok(Self { pid, handle })
    }

    fn pid(&self) -> ProcessId {
        self.pid
    }

    /// The exit code is read through the handle, so the exit of every process is observed,
    /// adopted ones included, and the group is not needed.
    fn try_wait<G: TrackedProcessGroup>(
        &self,
        _group: &G,
    ) -> Result<Option<ProcessExit>, ProcessGroupTrackerError> {
        let exit = self
            .exit_code()
            .map(|code| ProcessExit::Status(ExitStatus::from_raw(code)));
        Ok(exit)
    }

    /// Kills the process right away, whatever the `grace`. On Windows there is no direct
    /// equivalent to sending SIGTERM. Applications that run as services handle stop signals via
    /// Service Control Manager (SCM), and console applications can handle Ctrl-C or Ctrl-Break
    /// events via attached consoles.
    /// The current implementation uses Job Objects to manage process groups, and there is no
    /// graceful shutdown signal sent to the processes.
    fn stop_with_group<G: TrackedProcessGroup>(
        self,
        group: G,
        grace: Duration,
    ) -> Result<ProcessExit, ProcessGroupTrackerError> {
        if !grace.is_zero() {
            warn!(pid = %self.pid, "No graceful shutdown on Windows, stopping forcefully");
        }
        self.kill_with_group(group)
    }
}

impl WindowsProcessHandle {
    /// Forcefully terminates the entire process tree via the group and waits for exit.
    fn kill_with_group<G: TrackedProcessGroup>(
        self,
        group: G,
    ) -> Result<ProcessExit, ProcessGroupTrackerError> {
        group.kill_and_remove()?;
        let deadline = Instant::now() + EXIT_TIMEOUT;
        loop {
            match self.exit_code() {
                Some(code) => break Ok(ProcessExit::Status(ExitStatus::from_raw(code))),
                None if Instant::now() >= deadline => {
                    break Err(ProcessGroupTrackerError::new(format!(
                        "process {} still running after {EXIT_TIMEOUT:?}",
                        self.pid
                    )));
                }
                None => thread::sleep(POLL_INTERVAL),
            }
        }
    }

    /// Returns the exit code once the process has exited, or `None` if it is still running.
    ///
    /// Returns `Some(1)` if the handle is no longer accessible — this should not happen since
    /// the handle keeps the kernel object alive until dropped, but is safer than panicking.
    fn exit_code(&self) -> Option<u32> {
        let mut code = 0u32;
        match unsafe { GetExitCodeProcess(self.handle, &mut code) } {
            Ok(_) if code == STILL_ACTIVE.0 as u32 => None,
            Ok(_) => Some(code),
            Err(e) => {
                // ERROR_INVALID_HANDLE: the retained handle became invalid unexpectedly.
                warn!(error = %e, "GetExitCodeProcess failed on retained handle; reporting exit code 1");
                Some(1)
            }
        }
    }
}

impl Drop for WindowsProcessHandle {
    fn drop(&mut self) {
        // Closing the handle releases our reference to the kernel process object. Once all
        // handles to the object are closed (including the OS-managed one held by the process
        // itself after exit), Windows frees the object and its exit code becomes unavailable.
        // This is safe to call after the process exits because the object persists as long as
        // at least one handle remains open.
        unsafe {
            let _ = CloseHandle(self.handle);
        }
    }
}
