pub(super) mod process_handle;

use super::spawned_process::error::CommandError;
use super::{POLL_INTERVAL, ProcessExit, ProcessState, SupervisedProcess};
use crate::sub_agent::on_host::process_group_tracker::TrackedProcessGroup;
use std::io;
use std::os::windows::process::ExitStatusExt;
use std::process::ExitStatus;
use std::thread;
use std::time::{Duration, Instant};
use tracing::warn;

/// How long a forced stop waits for the exit code once the process group was killed.
const EXIT_TIMEOUT: Duration = Duration::from_secs(10);

impl<G: TrackedProcessGroup> SupervisedProcess<G> {
    /// Non-blocking check of whether the process has exited. Once it has, the group is killed
    /// with whatever the process left in it.
    pub fn try_wait(self) -> ProcessState<Self> {
        match self.process_handle.exit_code() {
            None => ProcessState::Running(self),
            Some(code) => {
                // Killed while the process handle is still open, which keeps the pid from being
                // reused: a process left in the group that got it would be adopted as the main one.
                if let Err(err) = self.group.kill_and_remove() {
                    warn!(agent_id = %self.agent_id, "Failed to kill the process group after the executable exited: {err}");
                }
                ProcessState::Exited(ProcessExit::Status(ExitStatus::from_raw(code)))
            }
        }
    }

    /// Forcefully terminates the entire process tree via the group and waits for exit.
    pub(super) fn force_kill(self) -> Result<ProcessExit, CommandError> {
        self.group
            .kill_and_remove()
            .map_err(CommandError::Tracker)?;
        let deadline = Instant::now() + EXIT_TIMEOUT;
        loop {
            match self.process_handle.exit_code() {
                Some(code) => break Ok(ProcessExit::Status(ExitStatus::from_raw(code))),
                None if Instant::now() >= deadline => {
                    break Err(CommandError::IOError(io::Error::new(
                        io::ErrorKind::TimedOut,
                        format!("process {} still running after {EXIT_TIMEOUT:?}", self.pid),
                    )));
                }
                None => thread::sleep(POLL_INTERVAL),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_control::agent_id::AgentID;
    use crate::agent_type::runtime_config::on_host::executable::tests::exec_id;
    use crate::sub_agent::config_hash::ConfigHash;
    use crate::sub_agent::on_host::managed_process::spawned_process::executable_data::ExecutableData;
    use crate::sub_agent::on_host::managed_process::tests::{
        start_executable, wait_for_exit_in_tests,
    };
    use crate::sub_agent::on_host::process_group_tracker::GroupPrefix;
    use crate::sub_agent::on_host::process_group_tracker::tests::{
        CountingProcessGroupTracker, TestMainProcess,
    };
    use std::process::Command;
    use tracing_test::traced_test;

    /// The group a previous run left for the `test` executable, with the default configuration.
    fn previous_group() -> GroupPrefix {
        GroupPrefix::new(
            &AgentID::AgentControl,
            &exec_id("test"),
            &ConfigHash::test_default(),
        )
    }

    #[test]
    #[traced_test]
    fn adopted_process_reports_its_exit_status() {
        let mut left_running = Command::new("ping")
            .args(["-n", "30", "127.0.0.1"])
            .spawn()
            .unwrap();
        let tracker = CountingProcessGroupTracker::adopting(
            vec![previous_group()],
            TestMainProcess::Runs(left_running.id()),
        );
        let executable = ExecutableData::new(exec_id("test"), "ping".to_string());
        let process = start_executable(&tracker, &executable).unwrap();
        assert_eq!(u32::from(process.pid), left_running.id());
        assert!(logs_contain("Adopted running executable"));

        // Terminated with exit code 1.
        left_running.kill().unwrap();
        let exit = wait_for_exit_in_tests(process);
        let _ = left_running.wait();

        assert_eq!(exit.code(), Some(1));
        assert_eq!(tracker.kills(), 1);
    }

    /// A tracker whose group a previous run left for a process that is gone by the time it is
    /// opened. The pid of an exited process can be given to a new one right away, so a pid far
    /// beyond the ones Windows hands out, which no process can have, stands for it.
    fn adopting_a_gone_process() -> CountingProcessGroupTracker {
        CountingProcessGroupTracker::adopting(
            vec![previous_group()],
            TestMainProcess::Runs(u32::MAX - 3),
        )
    }

    #[test]
    fn start_kills_the_group_when_the_adopted_process_is_gone() {
        let tracker = adopting_a_gone_process();
        let executable = ExecutableData::new(exec_id("test"), "ping".to_string());

        let result = start_executable(&tracker, &executable);

        assert!(matches!(result, Err(CommandError::IOError(_))));
        assert_eq!(tracker.kills(), 1);
    }

    #[test]
    #[traced_test]
    fn a_gone_process_is_not_logged_as_adopted() {
        let tracker = adopting_a_gone_process();
        let executable = ExecutableData::new(exec_id("test"), "ping".to_string());

        let _ = start_executable(&tracker, &executable);

        assert!(!logs_contain("Adopted running executable"));
    }
}
