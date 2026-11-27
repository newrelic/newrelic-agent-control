//! Unnamed Job Objects, which terminate or leave running their processes, according to their
//! [OnClose], when this process stops using them.

use crate::job_handle::{JobHandle, JobObjectError};
use std::ops::Deref;
use tracing::error;
use windows::Win32::System::JobObjects::{
    CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
};
use windows::core::Owned;

/// What happens to the processes of a [TemporaryJobObject] when it is closed or dropped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnClose {
    /// The processes are terminated.
    Kill,
    /// The processes are left running.
    Detach,
}

/// Unnamed Job Object. With [OnClose::Kill] it has the "kill on job close" configuration: its
/// processes are terminated when it is killed or dropped, and by the kernel if this process exits
/// without dropping it. With [OnClose::Detach] they are only terminated when it is killed.
pub struct TemporaryJobObject {
    job: JobHandle,
    on_close: OnClose,
}

impl TemporaryJobObject {
    /// Creates a new unnamed JobObject whose processes are terminated or left running, according
    /// to `on_close`, when it is closed or dropped.
    pub fn new(on_close: OnClose) -> Result<Self, JobObjectError> {
        let handle = unsafe { CreateJobObjectW(None, None) }
            .map_err(|e| JobObjectError(format!("creating JobObject: {e}")))?;
        // Safety: the handle was just created and is owned here.
        let job = Self {
            job: JobHandle {
                handle: unsafe { Owned::new(handle) },
            },
            on_close,
        };
        if on_close == OnClose::Kill {
            let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            job.set_extended_limit_information(&limits)?;
        }
        Ok(job)
    }

    /// Terminates all processes in the JobObject, consuming it so it cannot be used afterwards.
    /// Dropping it then terminates the processes again, which is harmless since none are left.
    pub fn kill(self) -> Result<(), JobObjectError> {
        self.terminate()
    }
}

impl Deref for TemporaryJobObject {
    type Target = JobHandle;

    fn deref(&self) -> &JobHandle {
        &self.job
    }
}

/// Ensure the JobObject is killed when dropped, unless it was created with [OnClose::Detach].
impl Drop for TemporaryJobObject {
    fn drop(&mut self) {
        if self.on_close == OnClose::Detach {
            return;
        }
        let _ = self
            .terminate()
            .inspect_err(|err| error!(%err, "Fail to kill a JobObject"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::job_handle::tests::{EXIT_TIMEOUT, exits_within, long_running_process};

    #[test]
    fn test_kill_terminates_the_processes() {
        let job = TemporaryJobObject::new(OnClose::Kill).unwrap();
        let mut child = long_running_process();
        job.assign_process(&child).unwrap();

        job.kill().unwrap();

        assert!(
            exits_within(&mut child, EXIT_TIMEOUT),
            "process kept running"
        );
    }

    #[test]
    fn test_drop_terminates_the_processes() {
        let job = TemporaryJobObject::new(OnClose::Kill).unwrap();
        let mut child = long_running_process();
        job.assign_process(&child).unwrap();

        drop(job);

        assert!(
            exits_within(&mut child, EXIT_TIMEOUT),
            "process kept running"
        );
    }

    #[test]
    fn test_drop_leaves_the_processes_running_when_detaching() {
        let job = TemporaryJobObject::new(OnClose::Detach).unwrap();
        let mut child = long_running_process();
        job.assign_process(&child).unwrap();

        drop(job);

        let exited = exits_within(&mut child, EXIT_TIMEOUT);
        child.kill().unwrap();
        assert!(!exited, "process was killed");
    }
}
