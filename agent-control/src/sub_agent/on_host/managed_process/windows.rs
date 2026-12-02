pub(super) mod process_handle;

use super::spawned_process::error::CommandError;
use super::{POLL_INTERVAL, ProcessExit, ProcessState, SupervisedProcess};
use crate::sub_agent::on_host::process_group_tracker::TrackedProcessGroup;
use std::os::windows::process::ExitStatusExt;
use std::process::ExitStatus;
use std::thread;

impl<G: TrackedProcessGroup> SupervisedProcess<G> {
    pub fn try_wait(self) -> ProcessState<G> {
        match self.process_handle.exit_code() {
            None => ProcessState::Running(self),
            Some(code) => ProcessState::Exited(ProcessExit::Status(ExitStatus::from_raw(code))),
        }
    }

    /// Forcefully terminates the entire process tree via the group and waits for exit.
    pub(super) fn force_kill(self) -> Result<ProcessExit, CommandError> {
        self.group.kill().map_err(CommandError::Tracker)?;
        loop {
            match self.process_handle.exit_code() {
                None => thread::sleep(POLL_INTERVAL),
                Some(code) => break Ok(ProcessExit::Status(ExitStatus::from_raw(code))),
            }
        }
    }
}
