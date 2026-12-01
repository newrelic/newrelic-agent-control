//! Unnamed Job Objects, which terminate or leave running their processes, according to their
//! [OnClose], when this process stops using them.

use crate::job_handle::{JobHandle, JobObjectError};
use std::ops::Deref;
use tracing::{error, warn};
use windows::Win32::System::JobObjects::{
    CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
};
use windows::core::Owned;

/// What happens to the processes of a [TemporaryJobObject] when it is dropped, or when this process
/// exits without dropping it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnClose {
    /// The processes are terminated.
    Kill,
    /// The processes are left running.
    Detach,
}

/// Unnamed Job Object. With [OnClose::Kill] it has the "kill on job close" configuration: its
/// processes are terminated when [JobHandle::terminate_processes] is called or it is dropped, and
/// by the kernel if this process exits without dropping it. With [OnClose::Detach] they are only
/// terminated by [JobHandle::terminate_processes].
pub struct TemporaryJobObject {
    job: JobHandle,
    on_close: OnClose,
}

impl TemporaryJobObject {
    /// Creates a new unnamed JobObject whose processes are terminated or left running, according
    /// to `on_close`, when it is dropped, or when this process exits without dropping it.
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
}

impl Deref for TemporaryJobObject {
    type Target = JobHandle;

    fn deref(&self) -> &JobHandle {
        &self.job
    }
}

/// Ensure the processes of the JobObject are terminated when it is dropped, unless it was created
/// with [OnClose::Detach]. New processes are blocked first, so that one started by a process being
/// terminated cannot join the job afterwards and outlive it.
impl Drop for TemporaryJobObject {
    fn drop(&mut self) {
        if self.on_close == OnClose::Detach {
            return;
        }
        let _ = self
            .block_new_processes()
            .inspect_err(|err| warn!("Failed to block new processes in a JobObject: {err}"));
        let _ = self
            .terminate_processes()
            .inspect_err(|err| error!("Failed to terminate the processes of a JobObject: {err}"));
    }
}
