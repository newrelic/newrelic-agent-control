//! Handle to a Windows Job Object and the operations shared by the temporary and the permanent
//! ones: assigning processes, querying them and blocking new ones.

use std::os::windows::io::AsRawHandle;
use std::os::windows::process::{ChildExt, CommandExt};
use std::process::{Child, Command};
use std::time::{Duration, Instant};
use tracing::warn;
use windows::Win32::Foundation::{ERROR_MORE_DATA, HANDLE};
use windows::Win32::System::JobObjects::{
    AssignProcessToJobObject, JOB_OBJECT_LIMIT_ACTIVE_PROCESS,
    JOBOBJECT_BASIC_ACCOUNTING_INFORMATION, JOBOBJECT_BASIC_PROCESS_ID_LIST,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectBasicAccountingInformation,
    JobObjectBasicProcessIdList, JobObjectExtendedLimitInformation, QueryInformationJobObject,
    SetInformationJobObject, TerminateJobObject,
};
use windows::Win32::System::Threading::{CREATE_SUSPENDED, ResumeThread};
use windows::core::Owned;

/// Error produced by a Windows Job Object operation.
#[derive(thiserror::Error, Debug)]
#[error("{0}")]
pub struct JobObjectError(pub(crate) String);

/// Handle to a Windows Job Object, with the operations shared by every kind of job. Dropping it
/// only closes the handle; [crate::TemporaryJobObject] and [crate::PermanentJobObject] decide what
/// happens to the processes.
pub struct JobHandle {
    pub(crate) handle: Owned<HANDLE>,
}

/// Process counters of a Job Object.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JobAccounting {
    /// Processes currently in the job.
    pub active_processes: u32,
    /// Processes ever associated with the job, including the ones that already exited.
    pub total_processes: u32,
}

impl JobHandle {
    /// Assigns `child`, created by [spawn_suspended], to this JobObject and resumes it, so it runs
    /// nothing before being in the job: it cannot start a process that escapes the job. If the
    /// assignment or the resume fails, the process is left suspended, see [kill_unresumed].
    pub(crate) fn join_and_resume(&self, child: &Child) -> Result<(), JobObjectError> {
        self.assign_process(child)?;
        resume_main_thread(child)
    }

    /// Assigns the given process to this JobObject. Processes it creates join the job too, but
    /// only the ones created after the assignment.
    ///
    /// A process that is already running may have created processes, or may create them before
    /// this call returns, and those stay outside the job. Create the process suspended with
    /// [spawn_suspended] and resume it with [resume_main_thread] once it is in the job, as
    /// [crate::TemporaryJobObject::new_with_spawned_process] and
    /// [crate::PermanentJobObject::new_with_spawned_process] do. A suspended process is not
    /// resumed here: the caller must resume it, or it never runs.
    pub fn assign_process(&self, process: &Child) -> Result<(), JobObjectError> {
        unsafe {
            let process_handle = HANDLE(process.as_raw_handle());
            AssignProcessToJobObject(*self.handle, process_handle)
        }
        .map_err(|e| JobObjectError(format!("assigning process to JobObject: {e}")))
    }

    /// Terminates all processes in the JobObject. It returns before they are gone: once
    /// [JobHandle::accounting] reports no active process, none is left in the job, though each may
    /// still be finishing its exit. The job stays usable afterwards, e.g. to be terminated again. An
    /// opened job needs the `JOB_OBJECT_TERMINATE` right.
    pub fn terminate_processes(&self) -> Result<(), JobObjectError> {
        unsafe { TerminateJobObject(*self.handle, 0) }
            .map_err(|e| JobObjectError(format!("terminating JobObject: {e}")))
    }

    /// Blocks new processes, terminates every process in the JobObject and waits until none is
    /// active, up to `timeout`. If new processes cannot be blocked it terminates anyway. It fails if
    /// processes are still active after `timeout`.
    pub fn terminate_processes_and_wait(&self, timeout: Duration) -> Result<(), JobObjectError> {
        if let Err(err) = self.block_new_processes() {
            warn!(%err, "Could not block new processes in the JobObject before terminating it");
        }
        self.terminate_processes()?;

        let deadline = Instant::now() + timeout;
        loop {
            let active = self.accounting()?.active_processes;
            if active == 0 {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(JobObjectError(format!(
                    "{active} processes still active in the JobObject {timeout:?} after terminating it"
                )));
            }
            std::thread::sleep(EMPTY_POLL_INTERVAL);
        }
    }

    /// Returns the process counters of the JobObject.
    pub fn accounting(&self) -> Result<JobAccounting, JobObjectError> {
        let mut info = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
        unsafe {
            QueryInformationJobObject(
                Some(*self.handle),
                JobObjectBasicAccountingInformation,
                (&raw mut info).cast(),
                size_of_val(&info) as u32,
                None,
            )
        }
        .map_err(|e| JobObjectError(format!("querying JobObject accounting: {e}")))?;
        Ok(JobAccounting {
            active_processes: info.ActiveProcesses,
            total_processes: info.TotalProcesses,
        })
    }

    /// Returns the ids of the processes currently in the JobObject.
    pub fn process_ids(&self) -> Result<Vec<u32>, JobObjectError> {
        // The list is two `u32` counters followed by `usize` ids, so a `usize` buffer keeps it
        // aligned and the ids start at index `HEADER`.
        const HEADER: usize = std::mem::offset_of!(JOBOBJECT_BASIC_PROCESS_ID_LIST, ProcessIdList)
            / size_of::<usize>();

        let mut process_id_capacity = INITIAL_PROCESS_ID_CAPACITY;
        loop {
            let mut buffer = vec![0usize; HEADER + process_id_capacity];
            let result = unsafe {
                QueryInformationJobObject(
                    Some(*self.handle),
                    JobObjectBasicProcessIdList,
                    buffer.as_mut_ptr().cast(),
                    size_of_val(buffer.as_slice()) as u32,
                    None,
                )
            };
            match result {
                Ok(()) => {
                    // Safety: the buffer is aligned and large enough for the counters.
                    let count = unsafe {
                        (*buffer.as_ptr().cast::<JOBOBJECT_BASIC_PROCESS_ID_LIST>())
                            .NumberOfProcessIdsInList
                    } as usize;
                    let ids = &buffer[HEADER..HEADER + count];
                    return Ok(ids.iter().map(|&id| id as u32).collect());
                }
                // Processes may join between queries, so it retries until the list fits.
                Err(e) if e.code() == ERROR_MORE_DATA.to_hresult() => {
                    process_id_capacity *= 2;
                }
                Err(e) => {
                    return Err(JobObjectError(format!(
                        "querying JobObject process ids: {e}"
                    )));
                }
            }
        }
    }

    /// Prevents any new process from joining the JobObject, whether assigned to it or started by a
    /// process already in it, e.g. one that is being terminated. Processes already in the job keep
    /// running, and the other limits of the job are kept. The block lasts for the life of the job.
    pub fn block_new_processes(&self) -> Result<(), JobObjectError> {
        let mut limits = self.extended_limit_information()?;
        // Added to the existing flags, so that e.g. "kill on job close" is kept.
        limits.BasicLimitInformation.LimitFlags |= JOB_OBJECT_LIMIT_ACTIVE_PROCESS;
        limits.BasicLimitInformation.ActiveProcessLimit = 0;
        self.set_extended_limit_information(&limits)
    }

    /// Replaces the extended limit information of the JobObject, which holds all its limits:
    /// `LimitFlags` says which ones are enabled, so setting one limit without the others disables
    /// them.
    pub(crate) fn set_extended_limit_information(
        &self,
        limits: &JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    ) -> Result<(), JobObjectError> {
        unsafe {
            SetInformationJobObject(
                *self.handle,
                JobObjectExtendedLimitInformation,
                (limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                size_of_val(limits) as u32,
            )
        }
        .map_err(|e| JobObjectError(format!("setting JobObject limits: {e}")))
    }

    /// Returns the extended limit information of the JobObject, which holds all its limits.
    fn extended_limit_information(
        &self,
    ) -> Result<JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectError> {
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        unsafe {
            QueryInformationJobObject(
                Some(*self.handle),
                JobObjectExtendedLimitInformation,
                (&raw mut limits).cast(),
                size_of_val(&limits) as u32,
                None,
            )
        }
        .map_err(|e| JobObjectError(format!("querying JobObject limits: {e}")))?;
        Ok(limits)
    }
}

/// Starts `command` with `CREATE_SUSPENDED`: the process exists, so its pid is known, but it runs
/// nothing until [resume_main_thread] is called. Useful to assign it to a job, e.g. one named
/// after its pid, before it runs. [crate::TemporaryJobObject::new_with_spawned_process] and
/// [crate::PermanentJobObject::new_with_spawned_process] do the whole sequence.
///
/// Dropping the returned [Child] does not kill the process: a suspended process nobody resumes
/// stays suspended, so kill it if it will not be resumed.
///
/// This sets the creation flags of `command`, replacing any set before.
pub fn spawn_suspended(command: &mut Command) -> Result<Child, JobObjectError> {
    command
        .creation_flags(CREATE_SUSPENDED.0)
        .spawn()
        .map_err(|e| JobObjectError(format!("failed to spawn process: {e}")))
}

/// Resumes the main thread of `child`, a process created by [spawn_suspended].
pub fn resume_main_thread(child: &Child) -> Result<(), JobObjectError> {
    let thread = HANDLE(child.main_thread_handle().as_raw_handle());
    // It returns the previous suspend count, or `u32::MAX` on failure.
    if unsafe { ResumeThread(thread) } == u32::MAX {
        return Err(JobObjectError(format!(
            "resuming process: {}",
            windows::core::Error::from_thread()
        )));
    }
    Ok(())
}

/// Kills `child`, created by [spawn_suspended], when it will not be resumed: it would otherwise
/// stay suspended forever.
pub(crate) fn kill_unresumed(child: &mut Child) {
    if let Err(kill_err) = child.kill() {
        warn!(
            pid = child.id(),
            "Failed to kill a suspended process that will not be resumed: {kill_err}"
        );
    }
    if let Err(wait_err) = child.wait() {
        warn!(
            pid = child.id(),
            "Failed to wait for a suspended process that will not be resumed: {wait_err}"
        );
    }
}

/// How often the active process count is checked while waiting for a JobObject to empty.
const EMPTY_POLL_INTERVAL: Duration = Duration::from_millis(500);

/// Process ids [JobHandle::process_ids] makes room for in its first query. Any value is correct,
/// since a larger list is retried with twice the room. 16 fits a sub-agent and a few of its
/// children in a single query.
const INITIAL_PROCESS_ID_CAPACITY: usize = 16;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::TemporaryJobObject;
    use rstest::rstest;
    use std::process::{Command, Stdio};
    use std::time::Duration;
    use windows::Win32::System::JobObjects::JOB_OBJECT_LIMIT;
    use windows::Win32::System::JobObjects::JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    use windows::Win32::System::Threading::SuspendThread;

    #[rstest]
    #[case::empty(0)]
    #[case::one_process(1)]
    #[case::beyond_initial_capacity(INITIAL_PROCESS_ID_CAPACITY + 1)]
    fn test_accounting_and_process_ids(#[case] processes: usize) {
        let job = TemporaryJobObject::new().unwrap();
        let children: Vec<Child> = (0..processes)
            .map(|_| {
                let child = long_running_process();
                job.assign_process(&child).unwrap();
                child
            })
            .collect();

        let expected = JobAccounting {
            active_processes: processes as u32,
            total_processes: processes as u32,
        };
        assert_eq!(job.accounting().unwrap(), expected);
        assert_eq!(sorted(job.process_ids().unwrap()), sorted(ids(&children)));

        terminate_and_wait(&job, children);
    }

    #[test]
    fn test_block_new_processes_keeps_the_processes_and_the_other_limits() {
        let job = TemporaryJobObject::new().unwrap();
        let first = long_running_process();
        job.assign_process(&first).unwrap();

        job.block_new_processes().unwrap();
        let mut second = long_running_process();

        assert!(job.assign_process(&second).is_err());
        assert_eq!(job.accounting().unwrap().active_processes, 1);
        assert!(has_flag(&job, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE));
        let _ = second.kill();
        terminate_and_wait(&job, vec![first, second]);
    }

    #[test]
    fn test_terminate_processes_and_wait_empties_the_job_and_blocks_new_processes() {
        let job = TemporaryJobObject::new().unwrap();
        let mut child = long_running_process();
        job.assign_process(&child).unwrap();

        job.terminate_processes_and_wait(Duration::from_secs(10))
            .unwrap();

        assert_eq!(job.accounting().unwrap().active_processes, 0);
        child.wait().unwrap();
        let mut late = long_running_process();
        assert!(job.assign_process(&late).is_err());
        let _ = late.kill();
        let _ = late.wait();
    }

    #[test]
    fn test_spawn_suspended_runs_nothing_until_resumed() {
        let mut child = spawn_suspended(&mut exit_with_7()).unwrap();

        assert_eq!(suspend_count(&child), 1);
        assert!(child.try_wait().unwrap().is_none());

        resume_main_thread(&child).unwrap();
        assert_eq!(child.wait().unwrap().code(), Some(7));
    }

    #[test]
    fn test_spawn_suspended_replaces_the_creation_flags_of_the_command() {
        use windows::Win32::System::Threading::CREATE_NO_WINDOW;
        let mut command = exit_with_7();
        command.creation_flags(CREATE_NO_WINDOW.0);

        let mut child = spawn_suspended(&mut command).unwrap();

        assert_eq!(suspend_count(&child), 1);
        resume_main_thread(&child).unwrap();
        assert_eq!(child.wait().unwrap().code(), Some(7));
    }

    #[test]
    fn test_spawn_suspended_fails_if_the_program_does_not_exist() {
        let err = spawn_suspended(&mut Command::new("this-program-does-not-exist")).unwrap_err();

        assert!(
            err.to_string().starts_with("failed to spawn process"),
            "{err}"
        );
    }

    #[test]
    fn test_resume_main_thread_is_a_no_op_on_a_running_process() {
        let mut child = long_running_process();

        resume_main_thread(&child).unwrap();

        assert!(child.try_wait().unwrap().is_none());
        child.kill().unwrap();
        child.wait().unwrap();
    }

    #[test]
    fn test_resume_main_thread_twice_runs_the_process_once() {
        let mut child = spawn_suspended(&mut exit_with_7()).unwrap();

        resume_main_thread(&child).unwrap();
        resume_main_thread(&child).unwrap();

        assert_eq!(child.wait().unwrap().code(), Some(7));
    }

    #[test]
    fn test_resume_main_thread_on_an_exited_process() {
        let mut child = spawn_suspended(&mut exit_with_7()).unwrap();
        resume_main_thread(&child).unwrap();
        child.wait().unwrap();

        // Windows keeps the thread object while the `Child` holds its handle, and resuming it is
        // harmless.
        resume_main_thread(&child).unwrap();
    }

    #[test]
    fn test_join_and_resume_runs_the_process_in_the_job() {
        let job = TemporaryJobObject::new().unwrap();
        let mut child = spawn_suspended(&mut exit_with_7()).unwrap();

        job.join_and_resume(&child).unwrap();

        // It only exits if it was resumed.
        assert_eq!(child.wait().unwrap().code(), Some(7));
        assert_eq!(job.accounting().unwrap().total_processes, 1);
    }

    #[test]
    fn test_join_and_resume_leaves_a_process_that_cannot_join_suspended() {
        let job = TemporaryJobObject::new().unwrap();
        job.block_new_processes().unwrap();
        let mut child = spawn_suspended(&mut exit_with_7()).unwrap();

        let err = job.join_and_resume(&child).unwrap_err();

        assert!(err.to_string().contains("assigning process"), "{err}");
        assert_eq!(suspend_count(&child), 1);
        assert!(child.try_wait().unwrap().is_none());
        assert_eq!(job.accounting().unwrap().total_processes, 0);
        kill_unresumed(&mut child);
    }

    #[test]
    fn test_kill_unresumed_ends_a_suspended_process_without_running_it() {
        let mut child = spawn_suspended(&mut exit_with_7()).unwrap();

        kill_unresumed(&mut child);

        // Killed and waited for, so it is gone and did not exit with its own code.
        assert_ne!(child.try_wait().unwrap().unwrap().code(), Some(7));
    }

    /// Suspend count of the main thread of `child`: 0 if it can run. It suspends the thread to read
    /// the previous count, then resumes it, so the count is left as it was.
    fn suspend_count(child: &Child) -> u32 {
        let thread = HANDLE(child.main_thread_handle().as_raw_handle());
        let count = unsafe { SuspendThread(thread) };
        assert_ne!(count, u32::MAX, "suspending the thread");
        assert_ne!(
            unsafe { ResumeThread(thread) },
            u32::MAX,
            "resuming the thread"
        );
        count
    }

    fn exit_with_7() -> Command {
        let mut command = Command::new("cmd");
        command.raw_arg("/C exit 7");
        command
    }

    /// `ping` runs for ~15s without a console, unlike `timeout` which exits right away without one.
    fn long_running_process() -> Child {
        Command::new("ping")
            .args(["-n", "16", "127.0.0.1"])
            .stdout(Stdio::null())
            .spawn()
            .expect("Failed to spawn process")
    }

    /// How long a terminated process gets to exit.
    const EXIT_TIMEOUT: Duration = Duration::from_secs(2);

    fn exits_within(child: &mut Child, timeout: Duration) -> bool {
        let step = Duration::from_millis(50);
        (0..timeout.as_millis() / step.as_millis()).any(|_| {
            if child.try_wait().is_ok_and(|status| status.is_some()) {
                return true;
            }
            std::thread::sleep(step);
            false
        })
    }

    fn terminate_and_wait(job: &JobHandle, mut children: Vec<Child>) {
        job.terminate_processes().unwrap();
        for child in &mut children {
            assert!(exits_within(child, EXIT_TIMEOUT), "process kept running");
        }
    }

    fn ids(children: &[Child]) -> Vec<u32> {
        children.iter().map(Child::id).collect()
    }

    fn sorted(mut ids: Vec<u32>) -> Vec<u32> {
        ids.sort();
        ids
    }

    fn has_flag(job: &JobHandle, flag: JOB_OBJECT_LIMIT) -> bool {
        let flags = job
            .extended_limit_information()
            .unwrap()
            .BasicLimitInformation
            .LimitFlags;
        flags.0 & flag.0 != 0
    }
}
