//! A short-lived process Agent Control waits for, as opposed to the executables it supervises.

use crate::sub_agent::on_host::process_group_tracker::{
    GroupPrefix, ProcessExit, ProcessGroupTracker, ProcessGroupTrackerError, ProcessState,
    SpawnedProcess, TrackedProcess,
};
use std::process::{ChildStderr, ChildStdout, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

/// The piped output streams of a [`ShortLivedProcess`].
pub struct PipedOutput {
    pub stdout: Option<ChildStdout>,
    pub stderr: Option<ChildStderr>,
}

/// A command Agent Control runs for itself and waits for, such as a hook, with its output piped.
/// It can be waited for with a timeout, after which it is killed together with everything it
/// spawned, and has no graceful shutdown, log files or adoption: that is what the executables the
/// sub-agent supervisor starts are for.
pub struct ShortLivedProcess<T: ProcessGroupTracker> {
    process: T::Process,
}

impl<T: ProcessGroupTracker> ShortLivedProcess<T> {
    /// Starts `command` in a new group of the tracker, returning its piped output streams.
    pub fn spawn(
        process_group_tracker: &T,
        group_prefix: &GroupPrefix,
        mut command: Command,
    ) -> Result<(Self, PipedOutput), ProcessGroupTrackerError> {
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
        // The tracker removes the new group itself when the spawn fails.
        let SpawnedProcess { process, mut child } =
            process_group_tracker.spawn_in_new_group(group_prefix, command)?;
        let output = PipedOutput {
            stdout: child.stdout.take(),
            stderr: child.stderr.take(),
        };
        Ok((Self { process }, output))
    }

    /// Waits for the process to exit for at most `timeout`, checking it every `poll_interval`:
    /// `Some` with how it ended, or `None` if the time ran out, in which case the process and
    /// everything it spawned were killed. Once it exited, what it left in its group is killed.
    pub fn wait_timeout(
        self,
        timeout: Duration,
        poll_interval: Duration,
    ) -> Result<Option<ProcessExit>, ProcessGroupTrackerError> {
        let deadline = Instant::now() + timeout;
        let mut process = self.process;
        loop {
            process = match process.try_wait() {
                ProcessState::Exited(exit) => break Ok(Some(exit)),
                ProcessState::Running(running) if Instant::now() >= deadline => {
                    break running.stop(Duration::ZERO).map(|_| None);
                }
                ProcessState::Running(running) => {
                    thread::sleep(poll_interval);
                    running
                }
            };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_control::agent_id::AgentID;
    use crate::agent_type::runtime_config::on_host::executable::tests::exec_id;
    use crate::sub_agent::on_host::process_group_tracker::tests::CountingProcessGroupTracker;

    const TIMEOUT: Duration = Duration::from_secs(10);
    const POLL_INTERVAL: Duration = Duration::from_millis(50);

    /// Spawns a command that exits right away with success.
    fn spawn_exiting(
        tracker: &CountingProcessGroupTracker,
    ) -> ShortLivedProcess<CountingProcessGroupTracker> {
        let (bin, args): (&str, &[&str]) = cfg_select! {
            target_family = "unix" => ("true", &[]),
            target_family = "windows" => ("cmd", &["/C", "exit", "0"]),
        };
        let mut command = Command::new(bin);
        command.args(args);
        let prefix = GroupPrefix::new(&AgentID::AgentControl, &exec_id("test"));
        let (process, _output) = ShortLivedProcess::spawn(tracker, &prefix, command).unwrap();
        process
    }

    #[test]
    fn natural_exit_kills_the_group_once() {
        let tracker = CountingProcessGroupTracker::default();
        let process = spawn_exiting(&tracker);

        let exit = process.wait_timeout(TIMEOUT, POLL_INTERVAL).unwrap();

        assert!(exit.unwrap().success());
        assert_eq!(tracker.kills(), 1);
    }

    #[test]
    fn a_failing_group_kill_does_not_change_the_exit_status() {
        let tracker = CountingProcessGroupTracker::default();
        let process = spawn_exiting(&tracker);
        tracker.fail_kills();

        let exit = process.wait_timeout(TIMEOUT, POLL_INTERVAL).unwrap();

        assert!(exit.unwrap().success());
        assert_eq!(tracker.kills(), 1);
    }

    // The groups of the tracker count their kills but kill nothing, and only the Job Object kills a
    // process on Windows.
    #[cfg(target_family = "unix")]
    #[test]
    fn the_process_is_killed_when_the_time_runs_out() {
        let tracker = CountingProcessGroupTracker::default();
        let mut command = Command::new("sleep");
        command.arg("30");
        let prefix = GroupPrefix::new(&AgentID::AgentControl, &exec_id("test"));
        let (process, _output) = ShortLivedProcess::spawn(&tracker, &prefix, command).unwrap();

        let exit = process
            .wait_timeout(Duration::from_millis(100), POLL_INTERVAL)
            .unwrap();

        assert_eq!(exit, None);
        assert_eq!(tracker.kills(), 1);
    }
}
