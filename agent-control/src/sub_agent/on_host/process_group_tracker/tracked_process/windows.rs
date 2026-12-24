//! The main process of a Windows group, which is kept by an open handle to the process object.
//! Windows keeps no zombies: once the last handle to an exited process is closed, its exit code is
//! gone and its pid can be given to another process. Holding a handle open keeps both.

use super::{POLL_INTERVAL, ProcessState, TrackedProcess};
use crate::sub_agent::on_host::process_group_tracker::windows::JobObjectProcessGroup;
use crate::sub_agent::on_host::process_group_tracker::{
    ProcessExit, ProcessGroupTrackerError, ProcessId, TrackedProcessGroup,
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

/// The main process of an executable and its group.
pub struct WindowsTrackedProcess<G = JobObjectProcessGroup> {
    pub(in super::super) group: G,
    process: WindowsProcessHandle,
}

impl<G: TrackedProcessGroup> WindowsTrackedProcess<G> {
    pub fn new(group: G, process: WindowsProcessHandle) -> Self {
        Self { group, process }
    }

    /// Opens the process the group reports as its main one. The open handle keeps the pid from
    /// going to another process, so if the group still reports it as the main process afterwards,
    /// it is the process that was opened. `None` if it is not.
    fn open_main_process(
        group: &G,
    ) -> Result<Option<WindowsProcessHandle>, ProcessGroupTrackerError> {
        let Some(pid) = group.running_main_pid()? else {
            return Ok(None);
        };
        let process = WindowsProcessHandle::open(pid).map_err(ProcessGroupTrackerError::new)?;
        let is_still_main_process = group.running_main_pid()? == Some(pid);
        Ok(is_still_main_process.then_some(process))
    }
}

impl<G: TrackedProcessGroup> TrackedProcess for WindowsTrackedProcess<G> {
    type Group = G;

    /// Adopts the process the group reports as its main one. A group that reports none, or whose
    /// process cannot be taken over, is killed and removed, so nothing it left runs unsupervised.
    fn adopt(group: G) -> Result<Option<Self>, ProcessGroupTrackerError> {
        let _span = group.prefix().span().entered();
        let process = Self::open_main_process(&group)
            .inspect_err(|err| {
                warn!("Failed to adopt a running executable, starting a new one: {err}")
            })
            .unwrap_or_default();
        let Some(process) = process else {
            group.kill_and_remove()?;
            return Ok(None);
        };
        Ok(Some(Self::new(group, process)))
    }

    /// The exit code is read through the handle, which keeps it for as long as it is open, so
    /// the exit of every process is observed, adopted ones included, and the group is not needed.
    /// The handle is closed after the group is killed, so the pid cannot be given to a process
    /// left in the group meanwhile.
    fn try_wait(self) -> ProcessState<Self> {
        let Some(code) = self.process.exit_code() else {
            return ProcessState::Running(self);
        };
        let _span = self.group.prefix().span().entered();
        if let Err(err) = self.group.kill_and_remove() {
            warn!(pid = %self.process.pid, "Failed to kill the process group after the executable ended: {err}");
        }
        ProcessState::Exited(ProcessExit::Status(ExitStatus::from_raw(code)))
    }

    /// Kills the entire process tree through the group right away, whatever the `grace`, and waits
    /// for the exit code. On Windows there is no direct equivalent to sending SIGTERM. Applications
    /// that run as services handle stop signals via Service Control Manager (SCM), and console
    /// applications can handle Ctrl-C or Ctrl-Break events via attached consoles.
    /// The current implementation uses Job Objects to manage process groups, and there is no
    /// graceful shutdown signal sent to the processes.
    fn stop(self, grace: Duration) -> Result<ProcessExit, ProcessGroupTrackerError> {
        let _span = self.group.prefix().span().entered();
        if !grace.is_zero() {
            warn!(pid = %self.process.pid, "No graceful shutdown on Windows, stopping forcefully");
        }
        self.group.kill_and_remove()?;

        let deadline = Instant::now() + EXIT_TIMEOUT;
        loop {
            match self.process.exit_code() {
                Some(code) => break Ok(ProcessExit::Status(ExitStatus::from_raw(code))),
                None if Instant::now() >= deadline => {
                    break Err(ProcessGroupTrackerError::new(format!(
                        "process {} still running after {EXIT_TIMEOUT:?}",
                        self.process.pid
                    )));
                }
                None => thread::sleep(POLL_INTERVAL),
            }
        }
    }
}

/// Owns a Windows process HANDLE and closes it on drop, keeping the process object alive long
/// enough to reliably retrieve the exit code even for very short-lived processes.
pub struct WindowsProcessHandle {
    pid: ProcessId,
    handle: HANDLE,
}

impl WindowsProcessHandle {
    /// While the handle is open, the pid is not given to another process. Callers guarantee the
    /// pid cannot have been recycled before this returns: a spawned process holds its `Child`
    /// until then, an adopted one is vouched for by its group.
    pub fn open(pid: ProcessId) -> io::Result<Self> {
        let handle =
            unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, u32::from(pid)) }
                .map_err(io::Error::from)?;
        Ok(Self { pid, handle })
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_control::agent_id::AgentID;
    use crate::agent_type::runtime_config::on_host::executable::tests::exec_id;
    use crate::sub_agent::on_host::process_group_tracker::ProcessGroupTracker;
    use crate::sub_agent::on_host::process_group_tracker::tests::{
        CountingProcessGroupTracker, TestMainProcess, wait_for_exit,
    };
    use std::process::Command;

    impl<G: TrackedProcessGroup> WindowsTrackedProcess<G> {
        pub fn pid(&self) -> ProcessId {
            self.process.pid
        }
    }

    #[test]
    fn an_adopted_process_reports_its_exit_status() {
        let mut left_running = Command::new("ping")
            .args(["-n", "30", "127.0.0.1"])
            .spawn()
            .unwrap();
        let tracker = CountingProcessGroupTracker::adopting(
            vec![(AgentID::AgentControl, exec_id("test"))],
            TestMainProcess::Runs(left_running.id()),
        );
        let group = tracker.filter_tracked_groups(|_| true).unwrap().remove(0);
        let process = WindowsTrackedProcess::adopt(group).unwrap().unwrap();
        assert_eq!(u32::from(process.pid()), left_running.id());

        // Terminated with exit code 1.
        left_running.kill().unwrap();
        let exit = wait_for_exit(process);
        let _ = left_running.wait();

        assert_eq!(exit.code(), Some(1));
    }
}
