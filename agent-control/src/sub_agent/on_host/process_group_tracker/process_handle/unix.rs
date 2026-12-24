//! The handle a Unix group keeps of its main process: the pid alone. A child that exits stays a
//! zombie until it is reaped with `waitpid`, which keeps its pid from being given to another
//! process in the meantime.

use super::ProcessHandle;
use crate::sub_agent::on_host::process_group_tracker::{
    POLL_INTERVAL, ProcessExit, ProcessGroupTrackerError, ProcessId, TrackedProcessGroup,
};
use nix::errno::Errno;
use nix::sys::signal::{Signal, kill};
use nix::sys::wait::{WaitPidFlag, WaitStatus, waitpid};
use nix::unistd::Pid;
use std::io;
use std::os::unix::process::ExitStatusExt;
use std::process::ExitStatus;
use std::thread;
use std::time::{Duration, Instant};
use tracing::{debug, warn};

#[derive(Debug)]
pub struct UnixProcessHandle {
    pid: ProcessId,
}

impl ProcessHandle for UnixProcessHandle {
    /// Nothing is opened: the zombie of a child keeps its pid until it is reaped, and an adopted
    /// process has nothing that could keep it.
    fn open(pid: ProcessId) -> io::Result<Self> {
        Ok(Self { pid })
    }

    fn pid(&self) -> ProcessId {
        self.pid
    }

    /// Uses `WNOHANG` so `waitpid` returns immediately; any status that isn't a clean exit or
    /// signal termination is treated as still running, including ptrace stops. `ECHILD`
    /// (adopted/re-parented processes) is answered by the process group.
    fn try_wait<G: TrackedProcessGroup>(
        &self,
        group: &G,
    ) -> Result<Option<ProcessExit>, ProcessGroupTrackerError> {
        // waitpid(2) with WNOHANG can return ECHILD, EINTR, or EINVAL; see
        // <https://linux.die.net/man/2/waitpid>
        match waitpid(self.pid, Some(WaitPidFlag::WNOHANG)) {
            Ok(WaitStatus::StillAlive)
            | Ok(WaitStatus::Stopped(..))
            | Ok(WaitStatus::Continued(..)) => Ok(None),
            #[cfg(target_os = "linux")]
            Ok(WaitStatus::PtraceEvent(..) | WaitStatus::PtraceSyscall(..)) => Ok(None),
            Ok(status @ (WaitStatus::Exited(..) | WaitStatus::Signaled(..))) => {
                Ok(Some(Self::process_exit(status)))
            }
            Err(Errno::ECHILD) => Ok(self.try_wait_not_child(group)),
            Err(err) => Err(ProcessGroupTrackerError::new(err)),
        }
    }

    /// Sends SIGTERM to the process group and checks the process every [`POLL_INTERVAL`] until it
    /// exits, then kills what is left in its group. With a zero `grace`, or if it cannot be asked
    /// to exit, or is still running after `grace`, it is killed as [`Self::kill_with_group`] does.
    fn stop_with_group<G: TrackedProcessGroup>(
        self,
        group: G,
        grace: Duration,
    ) -> Result<ProcessExit, ProcessGroupTrackerError> {
        if grace.is_zero() {
            return self.kill_with_group(group);
        }

        if let Err(err) = self.request_stop() {
            warn!(pid = %self.pid, %err, "Graceful shutdown failed, stopping forcefully");
            return self.kill_with_group(group);
        }

        let deadline = Instant::now() + grace;
        loop {
            match self.try_wait(&group) {
                Ok(Some(exit)) => {
                    if let Err(err) = group.kill_and_remove() {
                        warn!(pid = %self.pid, "Failed to kill the process group after the executable exited: {err}");
                    }
                    return Ok(exit);
                }
                Ok(None) => {}
                // A failed check is treated as the process still running, the safer outcome.
                Err(err) => {
                    warn!(pid = %self.pid, "Failed to check whether the executable exited, treating it as running: {err}");
                }
            }
            if Instant::now() >= deadline {
                warn!(pid = %self.pid, "Graceful shutdown timeout exceeded, stopping forcefully");
                return self.kill_with_group(group);
            }
            thread::sleep(POLL_INTERVAL);
        }
    }
}

impl UnixProcessHandle {
    /// Sends SIGKILL to the process group, waits for the process if it is our child, then kills
    /// what is left in its group.
    /// An adopted process is not our child, so the wait returns right away and the group kill is
    /// what waits for it to go. The group goes after reaping the process, since a zombie still
    /// counts as a member.
    fn kill_with_group<G: TrackedProcessGroup>(
        self,
        group: G,
    ) -> Result<ProcessExit, ProcessGroupTrackerError> {
        match self.sigkill() {
            Ok(()) => {
                let exit_status = self.wait();
                if let Err(err) = group.kill_and_remove() {
                    warn!(pid = %self.pid, "Failed to kill the process group after force killing the executable: {err}");
                }
                exit_status
            }
            Err(e) => {
                if let Err(err) = group.kill_and_remove() {
                    warn!(pid = %self.pid, "Failed to kill the process group after failing to force kill the executable: {err}");
                }
                Err(e)
            }
        }
    }

    /// Sends SIGTERM to the entire process group. ESRCH (already gone) is treated as success.
    ///
    /// The sub-agent is spawned as its own process group leader (pgid = pid), so negating the
    /// pid targets every process it has spawned, not just the root process.
    fn request_stop(&self) -> io::Result<()> {
        match self.signal_group(Signal::SIGTERM) {
            Ok(()) | Err(Errno::ESRCH) => Ok(()),
            Err(err) => Err(io::Error::from(err)),
        }
    }

    /// How a process that is not our child ended, which `waitpid` cannot observe: it runs while
    /// its group still reports it as the main process. A failed lookup keeps it running, the safer
    /// outcome, as for the `waitpid` errors.
    fn try_wait_not_child<G: TrackedProcessGroup>(&self, group: &G) -> Option<ProcessExit> {
        match group.running_main_pid() {
            Ok(Some(_)) => None,
            Err(err) => {
                debug!(pid = %self.pid, "Failed to check whether the process is running, treating it as running: {err}");
                None
            }
            Ok(None) => Some(ProcessExit::Unknown),
        }
    }

    /// Sends the signal to every process of the group this process leads (pgid = pid).
    ///
    /// Pid 1 is rejected with `EINVAL`: `kill(-1, ..)` signals every process the caller can.
    fn signal_group(&self, signal: Signal) -> nix::Result<()> {
        let pid = Pid::from(self.pid);
        if pid.as_raw() == 1 {
            return Err(Errno::EINVAL);
        }
        kill(Pid::from_raw(-pid.as_raw()), signal)
    }

    /// Sends SIGKILL to the process and everything it has spawned. The tracker starts the process
    /// leading its own process group (pgid = pid, see
    /// [`crate::sub_agent::on_host::process_group_tracker::ProcessGroupTracker::spawn_in_new_group`]),
    /// and adoption only picks such a process, so signaling the group reaches all of them, also when the
    /// group of the tracker holds nothing. If it does not lead one (the group does not exist),
    /// only the process itself is signaled. A process that is already gone is not an error.
    fn sigkill(&self) -> Result<(), ProcessGroupTrackerError> {
        let result = match self.signal_group(Signal::SIGKILL) {
            Err(Errno::ESRCH) => match kill(self.pid.into(), Signal::SIGKILL) {
                Err(Errno::ESRCH) => Ok(()),
                other => other,
            },
            other => other,
        };
        result.map_err(ProcessGroupTrackerError::new)
    }

    /// Blocks until the process exits. `EINTR` (signal interrupted the syscall) restarts the wait
    /// rather than surfacing an error, matching the POSIX idiom for restartable waits. A process
    /// that is not our child (`ECHILD`) cannot be waited for: its exit is unknown.
    fn wait(&self) -> Result<ProcessExit, ProcessGroupTrackerError> {
        loop {
            match waitpid(self.pid, None) {
                Ok(status) => break Ok(Self::process_exit(status)),
                Err(Errno::ECHILD) => break Ok(ProcessExit::Unknown),
                Err(Errno::EINTR) => continue,
                Err(e) => break Err(ProcessGroupTrackerError::new(e)),
            }
        }
    }

    /// Converts a nix `WaitStatus` into a [`ProcessExit`] by reconstructing the raw waitpid status
    /// word that `ExitStatus::from_raw` expects.
    fn process_exit(status: WaitStatus) -> ProcessExit {
        let raw = match status {
            // Normal exit: exit code occupies bits 8–15.
            WaitStatus::Exited(_, code) => (code & 0xFF) << 8,
            // Signal termination: signal number in bits 0–6, core-dump flag in bit 7.
            WaitStatus::Signaled(_, signal, core_dumped) => {
                (signal as i32 & 0x7F) | (if core_dumped { 0x80 } else { 0 })
            }
            _ => 0,
        };
        ProcessExit::Status(ExitStatus::from_raw(raw))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sub_agent::on_host::process_group_tracker::tests::start_process_that_is_not_our_child;
    use std::os::unix::process::CommandExt;
    use std::process::Command;

    #[test]
    fn request_stop_succeeds_when_process_group_is_gone() {
        let mut child = Command::new("true").process_group(0).spawn().unwrap();
        let handle = UnixProcessHandle::open(ProcessId::try_from(child.id()).unwrap()).unwrap();
        // Reap the child so its process group no longer exists.
        child.wait().unwrap();

        assert!(handle.request_stop().is_ok());
    }

    #[test]
    fn signaling_the_group_of_pid_one_is_rejected() {
        let init = UnixProcessHandle::open(ProcessId::try_from(1).unwrap()).unwrap();

        assert_eq!(init.signal_group(Signal::SIGKILL), Err(Errno::EINVAL));
    }

    #[test]
    fn signaling_a_group_reaches_its_leader() {
        let mut leader = Command::new("sleep")
            .arg("30")
            .process_group(0)
            .spawn()
            .unwrap();
        let handle = UnixProcessHandle::open(ProcessId::try_from(leader.id()).unwrap()).unwrap();

        handle.signal_group(Signal::SIGKILL).unwrap();

        assert_eq!(
            leader.wait().unwrap().signal(),
            Some(Signal::SIGKILL as i32)
        );
    }

    #[test]
    fn waiting_a_process_that_is_not_our_child_returns_unknown() {
        let pid = start_process_that_is_not_our_child();
        let handle = UnixProcessHandle::open(ProcessId::try_from(pid).unwrap()).unwrap();

        let exit = handle.wait().unwrap();

        assert_eq!(exit, ProcessExit::Unknown);
        kill(Pid::from_raw(pid as i32), Signal::SIGKILL).unwrap();
    }
}
