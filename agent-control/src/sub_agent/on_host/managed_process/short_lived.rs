//! A short-lived process Agent Control waits for, as opposed to the executables it supervises.

use super::error::CommandError;
use super::{ProcessExit, ProcessState, SupervisedProcess};
use crate::agent_control::agent_id::AgentID;
use crate::sub_agent::on_host::process_group_tracker::{
    GroupPrefix, ProcessGroupTracker, SpawnedGroup,
};
use std::process::{ChildStderr, ChildStdout, Command, Stdio};
use std::time::Duration;

/// The piped output streams of a [`ShortLivedProcess`].
pub struct PipedOutput {
    pub stdout: Option<ChildStdout>,
    pub stderr: Option<ChildStderr>,
}

/// A command Agent Control runs for itself and waits for, such as a hook, with its output piped.
/// It can be polled and killed together with everything it spawned, and has no graceful shutdown,
/// log files or adoption: that is what [`SupervisedProcess`], the one the sub-agent supervisor
/// starts, is for.
pub struct ShortLivedProcess<T: ProcessGroupTracker>(SupervisedProcess<T>);

impl<T: ProcessGroupTracker> ShortLivedProcess<T> {
    /// Starts `command` in a new group of the tracker, returning its piped output streams.
    pub fn spawn(
        process_group_tracker: &T,
        group_prefix: &GroupPrefix,
        agent_id: &AgentID,
        mut command: Command,
    ) -> Result<(Self, PipedOutput), CommandError> {
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
        // The tracker removes the new group itself when the spawn fails.
        let SpawnedGroup {
            group,
            main_process,
            mut child,
        } = process_group_tracker
            .spawn_in_new_group(group_prefix, command)
            .map_err(CommandError::Tracker)?;
        let process = SupervisedProcess::new(agent_id, group, main_process);
        let output = PipedOutput {
            stdout: child.stdout.take(),
            stderr: child.stderr.take(),
        };
        Ok((Self(process), output))
    }

    /// Waits for the process to exit for at most `timeout`, checking it every `poll_interval`:
    /// `Some` with how it ended, or `None` if the time ran out, in which case the process and
    /// everything it spawned were killed.
    pub fn wait_timeout(
        self,
        timeout: Duration,
        poll_interval: Duration,
    ) -> Result<Option<ProcessExit>, CommandError> {
        match self.0.wait_for_exit(timeout, poll_interval) {
            ProcessState::Exited(exit) => Ok(Some(exit)),
            ProcessState::Running(running) => {
                running.shutdown(Duration::ZERO)?;
                Ok(None)
            }
        }
    }

    /// Kills the process and every process it spawned, and waits for it.
    pub fn force_kill(self) -> Result<ProcessExit, CommandError> {
        self.0.shutdown(Duration::ZERO)
    }
}
