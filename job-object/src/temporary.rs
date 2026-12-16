//! Unnamed Job Objects, which terminate their processes when this process stops using them.

use crate::job_handle::{JobHandle, JobObjectError, kill_unresumed, spawn_suspended};
use std::ops::Deref;
use std::process::{Child, Command};
use tracing::{error, warn};
use windows::Win32::System::JobObjects::{
    CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
};
use windows::core::Owned;

/// Unnamed Job Object with the "kill on job close" configuration: its processes are terminated
/// when [JobHandle::terminate_processes] is called or it is dropped, and by the kernel if this
/// process exits without dropping it.
pub struct TemporaryJobObject {
    job: JobHandle,
}

impl TemporaryJobObject {
    /// Starts `command` and creates the JobObject it runs in. Processes it creates join the job
    /// too.
    ///
    /// The process is created suspended, the job is created, the process is assigned to the job,
    /// and once has joined it is resumed, see [spawn_suspended].
    /// If anything fails, the process is killed.
    ///
    /// If this process is killed before the assignment, the child stays suspended and untracked:
    /// it never runs, and nothing else is affected.
    ///
    /// This sets the creation flags of `command`, replacing any set before.
    pub fn new_with_spawned_process(
        command: &mut Command,
    ) -> Result<(Self, Child), JobObjectError> {
        let mut child = spawn_suspended(command)?;
        let job = match Self::new() {
            Ok(job) => job,
            Err(err) => {
                kill_unresumed(&mut child);
                return Err(err);
            }
        };
        if let Err(err) = job.join_and_resume(&child) {
            kill_unresumed(&mut child);
            return Err(err);
        }
        Ok((job, child))
    }

    /// Creates a new unnamed JobObject whose processes are terminated when it is dropped, or when
    /// this process exits without dropping it.
    pub fn new() -> Result<Self, JobObjectError> {
        let handle = unsafe { CreateJobObjectW(None, None) }
            .map_err(|e| JobObjectError(format!("creating JobObject: {e}")))?;
        // Safety: the handle was just created and is owned here.
        let job = Self {
            job: JobHandle {
                handle: unsafe { Owned::new(handle) },
            },
        };
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        job.set_extended_limit_information(&limits)?;
        Ok(job)
    }
}

impl Deref for TemporaryJobObject {
    type Target = JobHandle;

    fn deref(&self) -> &JobHandle {
        &self.job
    }
}

/// Ensure the processes of the JobObject are terminated when it is dropped. New processes are
/// blocked first, so that one started by a process being terminated cannot join the job afterwards
/// and outlive it.
impl Drop for TemporaryJobObject {
    fn drop(&mut self) {
        let _ = self
            .block_new_processes()
            .inspect_err(|err| warn!("Failed to block new processes in a JobObject: {err}"));
        let _ = self
            .terminate_processes()
            .inspect_err(|err| error!("Failed to terminate the processes of a JobObject: {err}"));
    }
}
