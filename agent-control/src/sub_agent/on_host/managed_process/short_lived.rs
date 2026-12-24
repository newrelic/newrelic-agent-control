//! A short-lived process Agent Control waits for, as opposed to the executables it supervises.

use super::spawned_process::error::CommandError;
use super::{ProcessExit, ProcessState, SupervisedProcess};
use crate::agent_control::agent_id::AgentID;
use crate::sub_agent::on_host::process_group_tracker::{
    GroupPrefix, ProcessGroupTracker, ProcessId, TrackedProcessGroup,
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
/// It can be polled and killed together with everything it spawned, and has no graceful shutdown,
/// log files or adoption: that is what [`SupervisedProcess`], the one the sub-agent supervisor
/// starts, is for.
pub struct ShortLivedProcess<G>(SupervisedProcess<G>);

impl<G: TrackedProcessGroup> ShortLivedProcess<G> {
    /// Starts `command` in a new group of the tracker, returning its piped output streams.
    pub fn spawn<T: ProcessGroupTracker<Group = G>>(
        process_group_tracker: &T,
        group_prefix: &GroupPrefix,
        agent_id: &AgentID,
        mut command: Command,
    ) -> Result<(Self, PipedOutput), CommandError> {
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
        // The tracker removes the new group itself when the spawn fails.
        let (group, mut child) = process_group_tracker
            .spawn_in_new_group(group_prefix, command)
            .map_err(CommandError::Tracker)?;
        let pid = ProcessId::try_from(child.id()).map_err(CommandError::InvalidProcessId)?;
        let process = SupervisedProcess::new(pid, agent_id, group)?;
        let output = PipedOutput {
            stdout: child.stdout.take(),
            stderr: child.stderr.take(),
        };
        Ok((Self(process), output))
    }

    /// Whether the process has exited, without blocking. A process that is still running is
    /// returned to keep waiting for it.
    pub fn try_wait(self) -> ProcessState<Self> {
        match self.0.try_wait() {
            ProcessState::Exited(exit) => ProcessState::Exited(exit),
            ProcessState::Running(process) => ProcessState::Running(Self(process)),
        }
    }

    /// Waits for the process to exit for at most `timeout`, checking it every `poll_interval`:
    /// `Some` with how it ended, or `None` if the time ran out, in which case the process and
    /// everything it spawned were killed.
    pub fn wait_timeout(
        self,
        timeout: Duration,
        poll_interval: Duration,
    ) -> Result<Option<ProcessExit>, CommandError> {
        let deadline = Instant::now() + timeout;
        let mut process = self;
        loop {
            match process.try_wait() {
                ProcessState::Exited(exit) => return Ok(Some(exit)),
                ProcessState::Running(running) => {
                    if Instant::now() >= deadline {
                        running.force_kill()?;
                        return Ok(None);
                    }
                    thread::sleep(poll_interval);
                    process = running;
                }
            }
        }
    }

    /// Kills the process and every process it spawned, and waits for it.
    pub fn force_kill(self) -> Result<ProcessExit, CommandError> {
        self.0.force_kill()
    }
}
