//! A short-lived process Agent Control waits for, as opposed to the executables it supervises.

use super::spawned_process::error::CommandError;
use super::{ProcessExit, ProcessState, SupervisedProcess};
use crate::agent_control::agent_id::AgentID;
use crate::sub_agent::on_host::process_group_tracker::{
    GroupId, ProcessGroupTracker, TrackedProcessGroup,
};
use std::ops::ControlFlow;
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
pub struct ShortLivedProcess<G>(SupervisedProcess<G>);

impl<G: TrackedProcessGroup> ShortLivedProcess<G> {
    /// Starts `command` in a new group of the tracker, returning its piped output streams.
    pub fn spawn<T: ProcessGroupTracker<Group = G>>(
        process_group_tracker: &T,
        group_id: &GroupId,
        agent_id: &AgentID,
        mut command: Command,
    ) -> Result<(Self, PipedOutput), CommandError> {
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
        // The shutdown timeout is only used by the graceful shutdown, which this type lacks.
        let (process, mut child) = SupervisedProcess::spawn_command(
            process_group_tracker,
            group_id,
            agent_id,
            Duration::ZERO,
            command,
        )?;
        let output = PipedOutput {
            stdout: child.stdout.take(),
            stderr: child.stderr.take(),
        };
        Ok((Self(process), output))
    }

    /// Whether the process has exited, without blocking: [`ControlFlow::Break`] with how it ended,
    /// or [`ControlFlow::Continue`] with the process, which keeps running.
    pub fn try_wait(self) -> ControlFlow<ProcessExit, Self> {
        match self.0.try_wait() {
            ProcessState::Exited(exit) => ControlFlow::Break(exit),
            ProcessState::Running(process) => ControlFlow::Continue(Self(process)),
        }
    }

    /// Kills the process and every process it spawned, and waits for it.
    pub fn force_kill(self) -> Result<ProcessExit, CommandError> {
        self.0.force_kill()
    }
}
