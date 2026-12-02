//! Process tracking with Job Objects.

use super::{ProcessGroupTracker, ProcessGroupTrackerError, TrackedProcessGroup};
use crate::agent_control::agent_id::AgentID;
use job_object::{OnClose, TemporaryJobObject};
use std::process::{Child, Command};

/// Keeps the processes of every executable in a Job Object of its own.
#[derive(Debug, Clone)]
pub struct JobObjectProcessGroupTracker {
    on_close: OnClose,
}

impl JobObjectProcessGroupTracker {
    /// Creates a tracker whose Job Objects terminate or leave running their processes, according
    /// to `on_close`, when they are dropped, or when Agent Control exits without dropping them.
    pub fn new(on_close: OnClose) -> Self {
        Self { on_close }
    }
}

impl ProcessGroupTracker for JobObjectProcessGroupTracker {
    type Group = JobObjectProcessGroup;

    fn group(
        &self,
        _agent_id: &AgentID,
        _exec_id: &str,
    ) -> Result<JobObjectProcessGroup, ProcessGroupTrackerError> {
        TemporaryJobObject::new(self.on_close)
            .map(JobObjectProcessGroup)
            .map_err(|err| ProcessGroupTrackerError(err.to_string()))
    }
}

/// The Job Object of an executable. Its processes are killed when the group is dropped, unless it
/// was created with [`OnClose::Detach`].
pub struct JobObjectProcessGroup(TemporaryJobObject);

impl TrackedProcessGroup for JobObjectProcessGroup {
    fn spawn(&self, mut command: Command) -> Result<Child, ProcessGroupTrackerError> {
        let mut child = command
            .spawn()
            .map_err(|err| ProcessGroupTrackerError(err.to_string()))?;
        if let Err(err) = self.0.assign_process(&child) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(ProcessGroupTrackerError(err.to_string()));
        }
        Ok(child)
    }

    fn kill(self) -> Result<(), ProcessGroupTrackerError> {
        self.0
            .terminate_processes()
            .map_err(|err| ProcessGroupTrackerError(err.to_string()))
    }

    fn try_adopt(&self) -> Result<Option<u32>, ProcessGroupTrackerError> {
        Ok(None)
    }

    fn is_leader(&self, _pid: u32) -> Result<bool, ProcessGroupTrackerError> {
        Err(ProcessGroupTrackerError(
            "leader is not supported by Job Objects".to_string(),
        ))
    }
}
