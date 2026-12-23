use super::spawned_process::error::CommandError;
use super::{ProcessExit, ProcessState, SupervisedProcess};
use crate::sub_agent::on_host::process_group_tracker::{ProcessId, TrackedProcessGroup};
use nix::errno::Errno;
use nix::sys::signal::{Signal, kill};
use nix::sys::wait::{WaitPidFlag, WaitStatus, waitpid};
use nix::unistd::Pid;
use std::io;
use std::os::unix::process::ExitStatusExt;
use std::process::ExitStatus;
use tracing::{debug, warn};

impl<G: TrackedProcessGroup> SupervisedProcess<G> {
    /// Non-blocking check of whether the process has exited. Uses `WNOHANG` so `waitpid` returns
    /// immediately; any status that isn't a clean exit or signal termination is treated as still
    /// running, including ptrace stops. `ECHILD` (adopted/re-parented processes) is answered by
    /// the process group.
    pub fn try_wait(self) -> ProcessState<Self> {
        let pid = Pid::from(self.pid);
        // waitpid(2) with WNOHANG can return ECHILD, EINTR, or EINVAL; see
        // <https://linux.die.net/man/2/waitpid>
        match waitpid(pid, Some(WaitPidFlag::WNOHANG)) {
            Ok(WaitStatus::StillAlive)
            | Ok(WaitStatus::Stopped(..))
            | Ok(WaitStatus::Continued(..)) => ProcessState::Running(self),
            #[cfg(target_os = "linux")]
            Ok(WaitStatus::PtraceEvent(..) | WaitStatus::PtraceSyscall(..)) => {
                ProcessState::Running(self)
            }
            Ok(status @ (WaitStatus::Exited(..) | WaitStatus::Signaled(..))) => {
                // The process is reaped, so nothing it left behind is a zombie of the group.
                if let Err(err) = self.group.kill_and_remove() {
                    warn!(agent_id = %self.agent_id, "Failed to kill the process group after the executable exited: {err}");
                }
                ProcessState::Exited(Self::process_exit(status))
            }
            Err(Errno::ECHILD) => self.try_wait_not_child(),
            // Remaining errors evaluate to considering the process to be still running,
            // a safer outcome than risking having orphan processes around treated as
            // stopped, incurring in re-spawn, double-handling, resource leaks and other
            // problems that are hard to troubleshoot.
            Err(Errno::EINTR) => {
                warn!(pid = %self.pid, agent_id = %self.agent_id, "EINTR: WNOHANG is not set when it should and an unblocked signal or a SIGCHLD was caught");
                ProcessState::Running(self)
            }
            Err(Errno::EINVAL) => {
                warn!(pid = %self.pid, agent_id = %self.agent_id, "EINVAL: The options argument was invalid");
                ProcessState::Running(self)
            }
            // other `Errno`s that are not expected to occur according to `waitpid`'s spec
            Err(e) => {
                warn!(pid = %self.pid, agent_id = %self.agent_id, "Unexpected error on call to waitpid: {e}; treating process as running");
                ProcessState::Running(self)
            }
        }
    }

    /// Liveness of a process that is not our child, whose exit `waitpid` cannot observe: it runs
    /// while its group still reports it as the main process. A failed lookup keeps it running,
    /// the safer outcome, as for the `waitpid` errors above.
    fn try_wait_not_child(self) -> ProcessState<Self> {
        match self.group.running_main_pid() {
            Ok(Some(_)) => ProcessState::Running(self),
            Err(err) => {
                debug!(pid = %self.pid, agent_id = %self.agent_id, "Failed to check whether the process is running, treating it as running: {err}");
                ProcessState::Running(self)
            }
            Ok(None) => {
                if let Err(err) = self.group.kill_and_remove() {
                    warn!(agent_id = %self.agent_id, "Failed to kill the process group after the executable exited: {err}");
                }
                ProcessState::Exited(ProcessExit::Unknown)
            }
        }
    }

    /// Sends SIGTERM to the entire process group. ESRCH (already gone) is treated as success.
    ///
    /// The sub-agent is spawned as its own process group leader (pgid = pid), so negating the
    /// pid targets every process it has spawned, not just the root process.
    pub(super) fn graceful_signal(&self) -> Result<(), CommandError> {
        match signal_group(self.pid, Signal::SIGTERM) {
            Ok(()) | Err(Errno::ESRCH) => Ok(()),
            Err(e) => Err(CommandError::IOError(io::Error::from(e))),
        }
    }

    /// Sends SIGKILL to the process group, waits for the process if it is our child, then kills
    /// what is left in its group.
    /// An adopted process is not our child, so the wait returns right away and the group kill is
    /// what waits for it to go. The group goes after reaping the process, since a zombie still
    /// counts as a member.
    pub(super) fn force_kill(self) -> Result<ProcessExit, CommandError> {
        match self.sigkill() {
            Ok(()) => {
                let exit_status = self.wait();
                if let Err(err) = self.group.kill_and_remove() {
                    warn!(agent_id = %self.agent_id, "Failed to kill the process group after force killing the executable: {err}");
                }
                exit_status
            }
            Err(e) => {
                if let Err(err) = self.group.kill_and_remove() {
                    warn!(agent_id = %self.agent_id, "Failed to kill the process group after failing to force kill the executable: {err}");
                }
                Err(e)
            }
        }
    }

    /// Sends SIGKILL to the process and everything it has spawned. The tracker starts the process
    /// leading its own process group (pgid = pid, see
    /// [`crate::sub_agent::on_host::process_group_tracker::ProcessGroupTracker::spawn_in_new_group`]),
    /// and adoption only picks such a process, so signaling the group reaches all of them, also when the
    /// group of the tracker holds nothing. If it does not lead one (the group does not exist),
    /// only the process itself is signaled. A process that is already gone is not an error.
    fn sigkill(&self) -> Result<(), CommandError> {
        let result = match signal_group(self.pid, Signal::SIGKILL) {
            Err(Errno::ESRCH) => match kill(Pid::from(self.pid), Signal::SIGKILL) {
                Err(Errno::ESRCH) => Ok(()),
                other => other,
            },
            other => other,
        };
        result.map_err(|e| CommandError::IOError(io::Error::from(e)))
    }

    /// Blocks until the process exits. `EINTR` (signal interrupted the syscall) restarts the wait
    /// rather than surfacing an error, matching the POSIX idiom for restartable waits. A process
    /// that is not our child (`ECHILD`) cannot be waited for: its exit is unknown.
    pub(super) fn wait(&self) -> Result<ProcessExit, CommandError> {
        let pid = Pid::from(self.pid);
        loop {
            match waitpid(pid, None) {
                Ok(status) => break Ok(Self::process_exit(status)),
                Err(Errno::ECHILD) => break Ok(ProcessExit::Unknown),
                Err(Errno::EINTR) => continue,
                Err(e) => break Err(CommandError::IOError(io::Error::from(e))),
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

/// Sends the signal to every process of the group the process leads (pgid = pid).
///
/// Pid 1 is rejected with `EINVAL`: `kill(-1, ..)` signals every process the caller can.
fn signal_group(leader: ProcessId, signal: Signal) -> nix::Result<()> {
    let pid = Pid::from(leader);
    if pid.as_raw() == 1 {
        return Err(Errno::EINVAL);
    }
    kill(Pid::from_raw(-pid.as_raw()), signal)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_control::agent_id::AgentID;
    use crate::agent_type::runtime_config::on_host::executable::tests::exec_id;
    use crate::sub_agent::on_host::managed_process::spawned_process::executable_data::ExecutableData;
    use crate::sub_agent::on_host::process_group_tracker::tests::{
        CountingProcessGroup, CountingProcessGroupTracker, TestMainProcess,
    };
    use crate::sub_agent::on_host::process_group_tracker::{
        PlatformProcessGroupTracker, ProcessGroupTracker,
    };
    use crate::utils::retry::retry;
    use nix::unistd::getpgid;
    use std::os::unix::process::CommandExt;
    use std::process::Command;
    use std::time::Duration;

    fn spawn(
        bin: &str,
        args: &[&str],
    ) -> SupervisedProcess<<PlatformProcessGroupTracker as ProcessGroupTracker>::Group> {
        let executable = ExecutableData::new(exec_id("test"), bin.to_string())
            .with_args(args.iter().map(|arg| arg.to_string()).collect());
        SupervisedProcess::start(
            &PlatformProcessGroupTracker::default(),
            &AgentID::AgentControl,
            &executable,
            None,
        )
        .unwrap()
    }

    #[test]
    fn signaling_the_group_of_pid_one_is_rejected() {
        let init = ProcessId::try_from(1).unwrap();

        assert_eq!(signal_group(init, Signal::SIGKILL), Err(Errno::EINVAL));
    }

    #[test]
    fn signaling_a_group_reaches_its_leader() {
        let mut leader = Command::new("sleep")
            .arg("30")
            .process_group(0)
            .spawn()
            .unwrap();
        let pid = ProcessId::try_from(leader.id()).unwrap();

        signal_group(pid, Signal::SIGKILL).unwrap();

        assert_eq!(
            leader.wait().unwrap().signal(),
            Some(Signal::SIGKILL as i32)
        );
    }

    #[test]
    fn spawned_process_leads_its_own_process_group() {
        let process = spawn("sleep", &["5"]);
        let pid = Pid::from(process.pid);

        // `graceful_signal` targets `-pid`, which is only the child's group (and not Agent
        // Control's own) if the child is a group leader distinct from this process.
        assert_eq!(getpgid(Some(pid)).unwrap(), pid);
        assert_ne!(getpgid(Some(pid)).unwrap(), getpgid(None).unwrap());

        process.force_kill().unwrap();
    }

    #[test]
    fn force_kill_kills_the_descendants_of_the_process() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("descendant.pid");
        let script = format!("sleep 30 & echo $! > {}; wait", pid_file.display());
        let process = spawn("sh", &["-c", &script]);
        let descendant: u32 = retry(50, Duration::from_millis(100), || {
            std::fs::read_to_string(&pid_file)
                .ok()
                .and_then(|pid| pid.trim().parse().ok())
                .ok_or("the descendant did not start")
        })
        .unwrap();

        process.force_kill().unwrap();

        wait_until_gone(descendant);
    }

    #[test]
    fn graceful_signal_succeeds_when_process_group_is_gone() {
        let process = spawn("true", &[]);
        // Reap the child so its process group no longer exists.
        waitpid(Pid::from(process.pid), None).unwrap();

        assert!(process.graceful_signal().is_ok());
    }

    /// A running process that is not a child of this test: its parent already exited. It leads a
    /// process group of its own, as the processes Agent Control starts and adopts do.
    fn start_process_that_is_not_our_child() -> u32 {
        // The `&` backgrounds the process, so the shell prints its pid and exits right away,
        // leaving it orphaned instead of being the shell's child. `setsid` makes it the leader of a
        // new session and process group, and `exec` keeps its pid for `sleep`. Perl is used because
        // the `setsid` command is not available everywhere and job control (`set -m`) is not
        // honored by every `sh`.
        let output = Command::new("sh")
            .args([
                "-c",
                r#"perl -MPOSIX -e 'POSIX::setsid(); exec "sleep", "30"' >/dev/null 2>&1 & echo $!"#,
            ])
            .output()
            .unwrap();
        let pid: u32 = String::from_utf8(output.stdout)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        // `force_kill` signals the process group, so the fixture must lead its own.
        retry(50, Duration::from_millis(100), || {
            match getpgid(Some(Pid::from_raw(pid as i32))) {
                Ok(group) if group == Pid::from_raw(pid as i32) => Ok(()),
                other => Err(format!("process {pid} does not lead its group: {other:?}")),
            }
        })
        .unwrap();
        pid
    }

    /// Waits for the process to be gone, which includes being reaped by its new parent.
    fn wait_until_gone(pid: u32) {
        retry(50, Duration::from_millis(100), || {
            match kill(Pid::from_raw(pid as i32), None) {
                Err(Errno::ESRCH) => Ok(()),
                _ => Err(format!("process {pid} still exists")),
            }
        })
        .unwrap();
    }

    /// Supervises the process the group reports as `main_process`, which must run.
    fn adopt(
        main_process: TestMainProcess,
    ) -> (
        CountingProcessGroupTracker,
        SupervisedProcess<CountingProcessGroup>,
    ) {
        let tracker = CountingProcessGroupTracker::adopting(
            vec![(AgentID::AgentControl, exec_id("test"))],
            main_process,
        );
        let process = SupervisedProcess::start(
            &tracker,
            &AgentID::AgentControl,
            &ExecutableData::new(exec_id("test"), "sleep".to_string()),
            None,
        )
        .unwrap();
        (tracker, process)
    }

    #[test]
    fn force_kill_signals_the_process_when_it_does_not_lead_a_process_group() {
        // Without job control the background `sleep` stays in the process group of its parent
        // shell, so no group has its pid and only a signal to the pid can reach it.
        let output = Command::new("sh")
            .args(["-c", "sleep 30 >/dev/null 2>&1 & echo $!"])
            .output()
            .unwrap();
        let pid: u32 = String::from_utf8(output.stdout)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let pid_t = Pid::from_raw(pid as i32);
        assert_ne!(getpgid(Some(pid_t)).unwrap(), pid_t);
        let (_tracker, process) = adopt(TestMainProcess::Runs(pid));

        process.force_kill().unwrap();

        wait_until_gone(pid);
    }

    #[test]
    fn adopted_process_stays_running_while_the_group_reports_it_as_the_main_process() {
        let pid = start_process_that_is_not_our_child();
        let (tracker, process) = adopt(TestMainProcess::Runs(pid));

        let state = process.try_wait();

        assert!(matches!(state, ProcessState::Running(_)));
        assert_eq!(tracker.kills(), 0);
        kill(Pid::from_raw(pid as i32), Signal::SIGKILL).unwrap();
    }

    #[test]
    fn adopted_process_stays_running_when_the_main_process_lookup_fails() {
        let pid = start_process_that_is_not_our_child();
        let (tracker, process) = adopt(TestMainProcess::Runs(pid));
        tracker.set_main_process(TestMainProcess::Fails);

        let state = process.try_wait();

        assert!(matches!(state, ProcessState::Running(_)));
        assert_eq!(tracker.kills(), 0);
        kill(Pid::from_raw(pid as i32), Signal::SIGKILL).unwrap();
    }

    #[test]
    fn adopted_process_exits_with_unknown_status_when_the_main_process_is_gone() {
        let pid = start_process_that_is_not_our_child();
        let (tracker, process) = adopt(TestMainProcess::Runs(pid));
        tracker.set_main_process(TestMainProcess::Gone);

        let state = process.try_wait();

        assert!(matches!(state, ProcessState::Exited(ProcessExit::Unknown)));
        assert_eq!(tracker.kills(), 1);
        kill(Pid::from_raw(pid as i32), Signal::SIGKILL).unwrap();
    }

    #[test]
    fn waiting_a_process_that_is_not_our_child_returns_unknown() {
        let pid = start_process_that_is_not_our_child();
        let (_tracker, process) = adopt(TestMainProcess::Runs(pid));

        let exit = process.wait().unwrap();

        assert_eq!(exit, ProcessExit::Unknown);
        kill(Pid::from_raw(pid as i32), Signal::SIGKILL).unwrap();
    }

    #[test]
    fn shutting_down_an_adopted_process_terminates_it_and_removes_the_group() {
        let pid = start_process_that_is_not_our_child();
        let (tracker, process) = adopt(TestMainProcess::RunsWhileExists(pid));

        let exit = process.shutdown(Duration::from_millis(200)).unwrap();

        assert_eq!(exit, ProcessExit::Unknown);
        wait_until_gone(pid);
        assert_eq!(tracker.kills(), 1);
    }
}
