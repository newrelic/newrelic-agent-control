//! The main process of a Unix group, which is kept by its pid alone. A child that exits stays a
//! zombie until it is reaped with `waitpid`, which keeps its pid from being given to another
//! process in the meantime.

use super::{POLL_INTERVAL, ProcessState, TrackedProcess};
use crate::sub_agent::on_host::process_group_tracker::unix::UnixProcessGroup;
use crate::sub_agent::on_host::process_group_tracker::{
    ProcessExit, ProcessGroupTrackerError, ProcessId, TrackedProcessGroup,
};
use nix::errno::Errno;
use nix::sys::signal::{Signal, kill};
use nix::sys::wait::{WaitPidFlag, WaitStatus, waitpid};
use nix::unistd::Pid;
use std::os::unix::process::ExitStatusExt;
use std::process::ExitStatus;
use std::thread;
use std::time::{Duration, Instant};
use tracing::{debug, warn};

#[derive(Debug)]
pub struct UnixTrackedProcess<G = UnixProcessGroup> {
    pub(in super::super) group: G,
    pid: ProcessId,
}

impl<G: TrackedProcessGroup> UnixTrackedProcess<G> {
    /// Nothing is opened for the process `pid`: the zombie of a child keeps its pid until it is
    /// reaped, and an adopted process has nothing that could keep it.
    pub fn new(group: G, pid: ProcessId) -> Self {
        Self { group, pid }
    }
}

impl<G: TrackedProcessGroup> TrackedProcess for UnixTrackedProcess<G> {
    type Group = G;

    /// Adopts the process the group reports as its main one, which it vouches for. A group that
    /// reports none, or cannot tell, is killed and removed, so nothing it left runs unsupervised.
    fn adopt(group: G) -> Result<Option<Self>, ProcessGroupTrackerError> {
        let _span = group.prefix().span().entered();
        let main_pid = group
            .running_main_pid()
            .inspect_err(|err| {
                warn!("Failed to adopt a running executable, starting a new one: {err}")
            })
            .unwrap_or_default();
        let Some(pid) = main_pid else {
            group.kill_and_remove()?;
            return Ok(None);
        };
        Ok(Some(Self::new(group, pid)))
    }

    /// The exit is checked once: `waitpid` tells it only once, as it reaps the process, and frees
    /// the pid for another process. So the process is consumed when it has ended, and its group is
    /// killed right after the reap, as a zombie still counts as a member.
    fn try_wait(self) -> ProcessState<Self> {
        let Some(exit) = self.exited() else {
            return ProcessState::Running(self);
        };
        let _span = self.group.prefix().span().entered();
        self.kill_group();
        ProcessState::Exited(exit)
    }

    /// Ends the process if it still runs, then kills what is left in its group. The group goes
    /// after reaping the process, since a zombie still counts as a member.
    ///
    /// The process is asked to exit with SIGTERM and checked every [`POLL_INTERVAL`] until `grace`
    /// runs out, then it is killed. A zero `grace` kills it right away. One that has already
    /// ended is not signaled, as its pid may be another process's by now.
    fn stop(self, grace: Duration) -> Result<ProcessExit, ProcessGroupTrackerError> {
        let _span = self.group.prefix().span().entered();
        let mut exit = self.exited();

        if exit.is_none() && !grace.is_zero() {
            // The sub-agent leads its own process group (pgid = pid), so signaling the group
            // reaches every process it has spawned, not just the root one. ESRCH is the group
            // being already gone.
            match self.signal_group(Signal::SIGTERM) {
                Ok(()) | Err(Errno::ESRCH) => {
                    let deadline = Instant::now() + grace;
                    while exit.is_none() && Instant::now() < deadline {
                        thread::sleep(POLL_INTERVAL);
                        exit = self.exited();
                    }
                    if exit.is_none() {
                        warn!(pid = %self.pid, "Graceful shutdown timeout exceeded, stopping forcefully");
                    }
                }
                Err(err) => {
                    warn!(pid = %self.pid, "Graceful shutdown failed, stopping forcefully: {err}");
                }
            }
        }

        let exit = match exit {
            Some(exit) => Ok(exit),
            None => {
                // The group is signaled so everything the process spawned goes with it, also when
                // the tracker's group holds nothing. If the process does not lead one, only it is
                // signaled. A process already gone is not an error. An adopted process is not our
                // child, so the wait returns right away and the group kill is what waits for it.
                let killed = match self.signal_group(Signal::SIGKILL) {
                    Err(Errno::ESRCH) => kill(self.pid.into(), Signal::SIGKILL),
                    other => other,
                };
                match killed {
                    Ok(()) | Err(Errno::ESRCH) => self.wait(),
                    Err(err) => Err(ProcessGroupTrackerError::new(err)),
                }
            }
        };
        self.kill_group();
        exit
    }
}

impl<G: TrackedProcessGroup> UnixTrackedProcess<G> {
    /// How the process ended, without blocking: `None` while it runs.
    ///
    /// Uses `WNOHANG` so `waitpid` returns immediately; any status that isn't a clean exit or
    /// signal termination is treated as still running, including ptrace stops. `ECHILD`
    /// (adopted/re-parented processes) is answered by the process group: a process that is not our
    /// child runs while its group still reports it as the main process.
    /// waitpid(2) with WNOHANG can return ECHILD, EINTR, or EINVAL; see
    /// <https://linux.die.net/man/2/waitpid>
    fn exited(&self) -> Option<ProcessExit> {
        match waitpid(self.pid, Some(WaitPidFlag::WNOHANG)) {
            Ok(WaitStatus::StillAlive)
            | Ok(WaitStatus::Stopped(..))
            | Ok(WaitStatus::Continued(..)) => None,
            #[cfg(target_os = "linux")]
            Ok(WaitStatus::PtraceEvent(..) | WaitStatus::PtraceSyscall(..)) => None,
            Ok(status @ (WaitStatus::Exited(..) | WaitStatus::Signaled(..))) => {
                Some(Self::process_exit(status))
            }
            Err(Errno::ECHILD) => match self.group.running_main_pid() {
                Ok(Some(_)) => None,
                Ok(None) => Some(ProcessExit::Unknown),
                Err(err) => {
                    let _span = self.group.prefix().span().entered();
                    debug!(pid = %self.pid, "Failed to check whether the process is running, treating it as running: {err}");
                    None
                }
            },
            Err(err) => {
                let _span = self.group.prefix().span().entered();
                warn!(pid = %self.pid, "Failed to check whether the executable exited, treating it as running: {err}");
                None
            }
        }
    }

    /// Kills what the process left in its group, which is removed. Failing to do it is only
    /// logged, as the exit of the process is known either way. The caller enters the span.
    fn kill_group(self) {
        if let Err(err) = self.group.kill_and_remove() {
            warn!(pid = %self.pid, "Failed to kill the process group after the executable ended: {err}");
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
    use crate::agent_control::agent_id::AgentID;
    use crate::agent_type::runtime_config::on_host::executable::tests::exec_id;
    use crate::sub_agent::on_host::process_group_tracker::tests::{
        CountingProcessGroup, CountingProcessGroupTracker, TestMainProcess, assert_running,
        start_process_that_is_not_our_child, wait_for_exit, wait_until_gone,
    };
    use crate::sub_agent::on_host::process_group_tracker::{
        GroupPrefix, ProcessGroupTracker, SpawnedProcess,
    };
    use crate::utils::retry::retry;
    use nix::unistd::getpgid;
    use std::os::unix::process::CommandExt;
    use std::process::Command;
    use std::time::Duration;

    impl<G: TrackedProcessGroup> UnixTrackedProcess<G> {
        pub fn pid(&self) -> ProcessId {
            self.pid
        }
    }

    fn running_at(pid: u32) -> UnixTrackedProcess<CountingProcessGroup> {
        let group = CountingProcessGroupTracker::tracking(vec![AgentID::AgentControl])
            .filter_tracked_groups(|_| true)
            .unwrap()
            .remove(0);
        UnixTrackedProcess::new(group, ProcessId::try_from(pid).unwrap())
    }

    /// The program started as the tracker does. The groups of the tracker count their kills but
    /// kill nothing, so only the signals of the process kill it.
    fn spawn(
        tracker: &CountingProcessGroupTracker,
        bin: &str,
        args: &[&str],
    ) -> UnixTrackedProcess<CountingProcessGroup> {
        let mut command = Command::new(bin);
        command.args(args);
        let prefix = GroupPrefix::new(&AgentID::AgentControl, &exec_id("test"));

        let SpawnedProcess { process, .. } = tracker.spawn_in_new_group(&prefix, command).unwrap();
        process
    }

    /// Adopts the process the group reports as `main_process`, which must run.
    fn adopt(
        main_process: TestMainProcess,
    ) -> (
        CountingProcessGroupTracker,
        UnixTrackedProcess<CountingProcessGroup>,
    ) {
        let tracker = CountingProcessGroupTracker::adopting(
            vec![(AgentID::AgentControl, exec_id("test"))],
            main_process,
        );
        let group = tracker.filter_tracked_groups(|_| true).unwrap().remove(0);
        let process = UnixTrackedProcess::adopt(group).unwrap().unwrap();
        (tracker, process)
    }

    /// The signal that ended the process.
    fn ending_signal(exit: ProcessExit) -> Option<i32> {
        match exit {
            ProcessExit::Status(status) => status.signal(),
            ProcessExit::Unknown => None,
        }
    }

    #[test]
    fn a_process_that_ended_tells_its_exit_and_its_group_is_killed_once() {
        let tracker = CountingProcessGroupTracker::default();
        let process = spawn(&tracker, "sh", &["-c", "exit 3"]);

        let exit = wait_for_exit(process);

        assert_eq!(exit.code(), Some(3));
        assert_eq!(tracker.kills(), 1);
    }

    #[test]
    fn a_running_process_does_not_kill_the_group() {
        let tracker = CountingProcessGroupTracker::default();
        let process = spawn(&tracker, "sleep", &["30"]);

        let process = assert_running(process);

        assert_eq!(tracker.kills(), 0);
        process.stop(Duration::ZERO).unwrap();
    }

    #[test]
    fn stopping_with_grace_ends_a_process_that_exits_when_asked() {
        let tracker = CountingProcessGroupTracker::default();
        let process = spawn(&tracker, "sleep", &["30"]);

        let exit = process.stop(Duration::from_secs(10)).unwrap();

        assert_eq!(ending_signal(exit), Some(Signal::SIGTERM as i32));
        assert_eq!(tracker.kills(), 1);
    }

    #[test]
    fn stopping_kills_a_process_that_ignores_the_request_once_the_grace_runs_out() {
        let dir = tempfile::tempdir().unwrap();
        let ready = dir.path().join("ready");
        let script = format!(
            "trap '' TERM; echo > {}; while true; do sleep 1; done",
            ready.display()
        );
        let tracker = CountingProcessGroupTracker::default();
        let process = spawn(&tracker, "sh", &["-c", &script]);
        // The request must find the signal ignored already.
        retry(50, Duration::from_millis(100), || {
            ready.exists().then_some(()).ok_or("the trap is not set")
        })
        .unwrap();

        let exit = process.stop(Duration::from_millis(300)).unwrap();

        assert_eq!(ending_signal(exit), Some(Signal::SIGKILL as i32));
        assert_eq!(tracker.kills(), 1);
    }

    #[test]
    fn stopping_without_grace_kills_the_process_and_the_group_once() {
        let tracker = CountingProcessGroupTracker::default();
        let process = spawn(&tracker, "sleep", &["30"]);

        let exit = process.stop(Duration::ZERO).unwrap();

        assert_eq!(ending_signal(exit), Some(Signal::SIGKILL as i32));
        assert_eq!(tracker.kills(), 1);
    }

    #[test]
    fn stopping_without_grace_kills_the_descendants_of_the_process() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("descendant.pid");
        let script = format!("sleep 30 & echo $! > {}; wait", pid_file.display());
        let process = spawn(
            &CountingProcessGroupTracker::default(),
            "sh",
            &["-c", &script],
        );
        let descendant: u32 = retry(50, Duration::from_millis(100), || {
            std::fs::read_to_string(&pid_file)
                .ok()
                .and_then(|pid| pid.trim().parse().ok())
                .ok_or("the descendant did not start")
        })
        .unwrap();

        process.stop(Duration::ZERO).unwrap();

        wait_until_gone(descendant);
    }

    #[test]
    fn stopping_without_grace_signals_the_process_when_it_does_not_lead_a_process_group() {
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

        process.stop(Duration::ZERO).unwrap();

        wait_until_gone(pid);
    }

    #[test]
    fn an_adopted_process_stays_running_while_the_group_reports_it_as_the_main_process() {
        let pid = start_process_that_is_not_our_child();
        let (tracker, process) = adopt(TestMainProcess::Runs(pid));

        assert_running(process);

        assert_eq!(tracker.kills(), 0);
        kill(Pid::from_raw(pid as i32), Signal::SIGKILL).unwrap();
    }

    #[test]
    fn an_adopted_process_stays_running_when_the_main_process_lookup_fails() {
        let pid = start_process_that_is_not_our_child();
        let (tracker, process) = adopt(TestMainProcess::Runs(pid));
        tracker.set_main_process(TestMainProcess::Fails);

        assert_running(process);

        assert_eq!(tracker.kills(), 0);
        kill(Pid::from_raw(pid as i32), Signal::SIGKILL).unwrap();
    }

    #[test]
    fn an_adopted_process_exits_with_unknown_status_when_the_main_process_is_gone() {
        let pid = start_process_that_is_not_our_child();
        let (tracker, process) = adopt(TestMainProcess::Runs(pid));
        tracker.set_main_process(TestMainProcess::Gone);

        assert_eq!(wait_for_exit(process), ProcessExit::Unknown);

        assert_eq!(tracker.kills(), 1);
        kill(Pid::from_raw(pid as i32), Signal::SIGKILL).unwrap();
    }

    #[test]
    fn stopping_an_adopted_process_terminates_it_and_removes_the_group() {
        let pid = start_process_that_is_not_our_child();
        let (tracker, process) = adopt(TestMainProcess::RunsWhileExists(pid));

        let exit = process.stop(Duration::from_millis(200)).unwrap();

        assert_eq!(exit, ProcessExit::Unknown);
        wait_until_gone(pid);
        assert_eq!(tracker.kills(), 1);
    }

    #[test]
    fn stopping_a_process_that_ended_does_not_signal_its_pid() {
        // The pid of a process that ended may be another process's, which the fixture stands for.
        let pid = start_process_that_is_not_our_child();
        let (tracker, process) = adopt(TestMainProcess::Runs(pid));
        tracker.set_main_process(TestMainProcess::Gone);

        let exit = process.stop(Duration::from_millis(200)).unwrap();

        assert_eq!(exit, ProcessExit::Unknown);
        assert_eq!(tracker.kills(), 1);
        assert!(kill(Pid::from_raw(pid as i32), None).is_ok());
        kill(Pid::from_raw(pid as i32), Signal::SIGKILL).unwrap();
    }

    #[test]
    fn signaling_a_group_that_is_gone_reports_it_missing() {
        let mut child = Command::new("true").process_group(0).spawn().unwrap();
        let running = running_at(child.id());
        // Reap the child so its process group no longer exists.
        child.wait().unwrap();

        assert_eq!(running.signal_group(Signal::SIGTERM), Err(Errno::ESRCH));
    }

    #[test]
    fn signaling_the_group_of_pid_one_is_rejected() {
        let init = running_at(1);

        assert_eq!(init.signal_group(Signal::SIGKILL), Err(Errno::EINVAL));
    }

    #[test]
    fn signaling_a_group_reaches_its_leader() {
        let mut leader = Command::new("sleep")
            .arg("30")
            .process_group(0)
            .spawn()
            .unwrap();
        let running = running_at(leader.id());

        running.signal_group(Signal::SIGKILL).unwrap();

        assert_eq!(
            leader.wait().unwrap().signal(),
            Some(Signal::SIGKILL as i32)
        );
    }

    #[test]
    fn waiting_a_process_that_is_not_our_child_returns_unknown() {
        let pid = start_process_that_is_not_our_child();
        let running = running_at(pid);

        let exit = running.wait().unwrap();

        assert_eq!(exit, ProcessExit::Unknown);
        kill(Pid::from_raw(pid as i32), Signal::SIGKILL).unwrap();
    }
}
