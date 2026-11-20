pub(super) mod console;
pub(super) mod process_handle;

use super::spawned_process::error::CommandError;
use super::spawned_process::os_process::OsProcess;
use super::{POLL_INTERVAL, ProcessState, SupervisedProcess};
use crate::sub_agent::on_host::process_group_tracker::TrackedProcessGroup;
use console::Console;
use process_handle::ProcessHandle;
use std::os::windows::process::ExitStatusExt;
use std::process::ExitStatus;
use std::thread;

impl<G: TrackedProcessGroup> SupervisedProcess<G> {
    /// Supervises a process just spawned by this run. The `Child` handle is dropped on return,
    /// the process keeps running and is managed by its pid alone.
    pub(super) fn from_started(os_process: OsProcess<G>) -> Result<Self, CommandError> {
        // `from_os_process` opens a secondary handle while the `Child` is still alive, pinning the
        // process object so the exit code stays retrievable after it is dropped.
        let process_handle = ProcessHandle::from_os_process(&os_process)?;
        Ok(Self {
            pid: os_process.get_pid(),
            agent_id: os_process.agent_id().clone(),
            shutdown_timeout: os_process.shutdown_timeout(),
            group: os_process.into_group(),
            process_handle,
        })
    }

    pub fn try_wait(self) -> ProcessState<G> {
        match self.process_handle.exit_code() {
            None => ProcessState::Running(self),
            Some(code) => ProcessState::Exited(ExitStatus::from_raw(code)),
        }
    }

    /// Sends `CTRL_BREAK_EVENT` to the process's console group. Requires the process to have
    /// been spawned with `CREATE_NEW_PROCESS_GROUP` so it is its own group leader.
    pub(super) fn graceful_signal(&self) -> Result<(), CommandError> {
        Console::ensure()
            .send_ctrl_break(self.pid)
            .map_err(CommandError::from)
    }

    /// Forcefully terminates the entire process tree via the group and waits for exit.
    pub(super) fn force_kill(self) -> Result<ExitStatus, CommandError> {
        self.group.kill().map_err(CommandError::Tracker)?;
        loop {
            match self.process_handle.exit_code() {
                None => thread::sleep(POLL_INTERVAL),
                Some(code) => break Ok(ExitStatus::from_raw(code)),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_control::agent_id::AgentID;
    use crate::sub_agent::on_host::managed_process::spawned_process::executable_data::ExecutableData;
    use crate::sub_agent::on_host::process_group_tracker::tests::test_process_config;
    use std::time::Duration;

    #[test]
    fn graceful_signal_succeeds_when_process_has_exited() {
        let process = SupervisedProcess::spawn(test_process_config(
            AgentID::AgentControl,
            &ExecutableData {
                id: "test".to_string(),
                bin: "cmd".to_string(),
                args: vec!["/C".to_string(), "exit".to_string(), "0".to_string()],
                env: Default::default(),
                restart_policy: Default::default(),
                shutdown_timeout: Default::default(),
            },
            None,
        ))
        .unwrap();

        // Wait until the process is gone without consuming it.
        while process.process_handle.exit_code().is_none() {
            thread::sleep(Duration::from_millis(50));
        }

        assert!(process.graceful_signal().is_ok());
    }
}
