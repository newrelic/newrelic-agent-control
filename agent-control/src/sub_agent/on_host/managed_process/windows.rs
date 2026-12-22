pub(super) mod process_handle;

use super::spawned_process::error::CommandError;
use super::{POLL_INTERVAL, ProcessExit, ProcessState, SupervisedProcess};
use crate::sub_agent::on_host::process_group_tracker::TrackedProcessGroup;
use std::io;
use std::os::windows::process::ExitStatusExt;
use std::process::ExitStatus;
use std::thread;
use std::time::{Duration, Instant};

/// How long a forced stop waits for the exit code once the process group was killed.
const EXIT_TIMEOUT: Duration = Duration::from_secs(10);

impl<G: TrackedProcessGroup> SupervisedProcess<G> {
    pub fn try_wait(self) -> ProcessState<Self> {
        match self.process_handle.exit_code() {
            None => ProcessState::Running(self),
            Some(code) => ProcessState::Exited(ProcessExit::Status(ExitStatus::from_raw(code))),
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
