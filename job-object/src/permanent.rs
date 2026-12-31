//! Permanent named Job Objects: they keep their name after their last handle is closed, so the
//! processes they track can be found again by name.

mod directory;
mod directory_listing;
mod job_name;
mod nt;
mod security;
mod trust;

use crate::job_handle::{JobHandle, JobObjectError, kill_unresumed, spawn_suspended};
use nt::{
    JOB_OBJECT_ALL_ACCESS, NtCreateJobObject, NtOpenJobObject, with_create_permanent_attributes,
    with_open_attributes,
};
use security::{LocalMemory, READ_CONTROL, permanent_object_descriptor};
use std::ops::Deref;
use std::process::{Child, Command};
use std::time::Duration;
use tracing::{debug, warn};
use trust::{Trust, check_trust};
use windows::Wdk::System::SystemServices::NtMakeTemporaryObject;
use windows::Win32::Foundation::{
    HANDLE, NTSTATUS, STATUS_OBJECT_NAME_COLLISION, STATUS_OBJECT_NAME_NOT_FOUND,
    STATUS_OBJECT_PATH_NOT_FOUND, STATUS_OBJECT_TYPE_MISMATCH,
};
use windows::core::Owned;

pub use directory_listing::list_jobs;
pub use job_name::{InvalidJobName, JobName};

/// The standard `DELETE` right, needed by `NtMakeTemporaryObject` and so in the `access` of
/// [PermanentJobObject::open] for [PermanentJobObject::terminate_processes_and_remove].
///
/// The `windows` crate defines it only as `Win32::Storage::FileSystem::DELETE`, a
/// `FILE_ACCESS_RIGHTS`. It is redefined here as a plain `u32` to avoid enabling that large
/// feature just for this value, and to match the `u32` access masks of the `Nt*` functions.
pub const DELETE: u32 = 0x0001_0000;

/// How long [PermanentJobObject::new_with_spawned_process] waits for a job its process could not
/// join to empty before removing it. The process is already killed and waited for, so it is empty right away.
const REMOVE_TIMEOUT: Duration = Duration::from_secs(10);

/// Opens the job directory (see [JobName]), creating it if it does not exist, and makes it
/// permanent, so it is kept until the host reboots.
///
/// [PermanentJobObject::new] does the same before creating a job, so calling this first only makes
/// a failure show up early, for example at startup.
///
/// It fails if an existing directory was not created by the account running this process, or if
/// `SeCreatePermanentPrivilege` is not enabled (see [enable_privilege](crate::enable_privilege)).
pub fn open_or_create_job_directory() -> Result<(), JobObjectError> {
    let path = directory::directory_path();
    directory::open_or_create(&path)
        .map_err(|e| JobObjectError(format!("preparing directory {path}: {e}")))
}

/// Permanent named Job Object, without the "kill on job close" configuration: dropping it only
/// closes the handle, so its processes keep running.
pub struct PermanentJobObject {
    job: JobHandle,
    /// `<name>_<pid>`, see [JobName].
    object_name: String,
    /// Pid of the process the job was created for, the one it is named after.
    pid: u32,
}

impl PermanentJobObject {
    /// Starts `command` and creates the JobObject it runs in, named after `name` and the pid of
    /// the process, see [JobName] and [PermanentJobObject::new]. Processes it creates join the job
    /// too.
    ///
    /// The process is created suspended, so its pid is known before the job is created. Then the
    /// process is assigned to the job, and once has joined it is resumed, see [spawn_suspended].
    /// If anything fails, the process is killed, and the job is removed.
    ///
    /// The pid of a running process is unique, so the name can only be taken by a job left by an
    /// earlier process that had the same pid. In that case it fails like [PermanentJobObject::new],
    /// so the processes left in that job are not mixed with the new one.
    ///
    /// If this process is killed before the assignment, the child stays suspended and untracked:
    /// it never runs, and nothing else is affected.
    ///
    /// This sets the creation flags of `command`, replacing any set before.
    pub fn new_with_spawned_process(
        name: &JobName,
        command: &mut Command,
    ) -> Result<(Self, Child), JobObjectError> {
        let mut child = spawn_suspended(command)?;
        let pid = child.id();
        let job = match Self::new(name, pid) {
            Ok(job) => job,
            Err(err) => {
                kill_unresumed(&mut child);
                return Err(err);
            }
        };
        if let Err(err) = job.join_and_resume(&child) {
            kill_unresumed(&mut child);
            // The process is gone, so the job only keeps the name taken.
            if let Err(remove_err) = job.terminate_processes_and_remove(REMOVE_TIMEOUT) {
                warn!(job_name = %name, pid, "Failed to remove a JobObject the process could not join: {remove_err}");
            }
            return Err(err);
        }
        Ok((job, child))
    }

    /// Creates the permanent JobObject of the process `pid`, named `<name>_<pid>`, which keeps its name until
    /// [PermanentJobObject::terminate_processes_and_remove] is called or the host reboots. Only the
    /// account running this process and `SYSTEM` can access it.
    ///
    /// The job directory (see [JobName]) is created first if it does not exist, and kept until
    /// the host reboots.
    ///
    /// It fails if the name is taken, so a pre-created object is never reused,
    /// if an existing directory was not created by the account running this process, or if
    /// `SeCreatePermanentPrivilege` is not enabled.
    pub fn new(name: &JobName, pid: u32) -> Result<Self, JobObjectError> {
        let object_name = name.object_name(pid);
        open_or_create_job_directory().map_err(|e| {
            JobObjectError(format!(
                "creating permanent JobObject {object_name}: directory failure: {e}"
            ))
        })?;

        let descriptor = permanent_object_descriptor().map_err(|e| {
            JobObjectError(format!(
                "creating permanent JobObject {object_name}: building security descriptor: {e}"
            ))
        })?;

        let handle =
            create_new_permanent_job_object(&name.nt_path(pid), &descriptor).map_err(|e| {
                JobObjectError(format!("creating permanent JobObject {object_name}: {e}"))
            })?;

        debug!(job_name = %object_name, "Permanent JobObject created");
        Ok(Self {
            job: JobHandle { handle },
            object_name,
            pid,
        })
    }

    /// Opens the existing JobObject of the process `pid`, named `<name>_<pid>`, with every access
    /// right, returning `None` if it does not exist. It is [PermanentJobObject::open] for a job that is used as if it had just been
    /// created, with the same trust checks.
    pub fn open_with_every_access(
        name: &JobName,
        pid: u32,
    ) -> Result<Option<Self>, JobObjectError> {
        Self::open(name, pid, JOB_OBJECT_ALL_ACCESS)
    }

    /// Opens the existing JobObject of the process `pid`, named `<name>_<pid>`, with the `access`
    /// [rights](https://learn.microsoft.com/en-us/windows/win32/procthread/job-object-security-and-access-rights),
    /// returning `None` if it does not exist.
    ///
    /// The job is trusted only if its owner is the account running this process and its DACL
    /// grants access to no one but that account and `SYSTEM`, as set by
    /// [PermanentJobObject::new].
    ///
    /// Any other job under the name, such as one pre-created by another account, fails with an
    /// error. It is left untouched: none of its processes is adopted, and the name stays taken.
    ///
    /// The operations need:
    /// - `JOB_OBJECT_QUERY` for [JobHandle::accounting] and [JobHandle::process_ids].
    /// - `JOB_OBJECT_ASSIGN_PROCESS` for [JobHandle::assign_process].
    /// - `JOB_OBJECT_TERMINATE` for [JobHandle::terminate_processes].
    /// - `JOB_OBJECT_QUERY` and `JOB_OBJECT_SET_ATTRIBUTES` for [JobHandle::block_new_processes].
    /// - `JOB_OBJECT_QUERY`, `JOB_OBJECT_SET_ATTRIBUTES`, `JOB_OBJECT_TERMINATE` and the
    ///   [standard](https://learn.microsoft.com/en-us/windows/win32/secauthz/standard-access-rights)
    ///   `DELETE` right for [PermanentJobObject::terminate_processes_and_remove].
    ///
    /// `READ_CONTROL`, needed to verify the job, is always requested on top of `access`. If the
    /// DACL does not grant all the rights the open fails, which is an error and not a rejection.
    ///
    /// The handle also gets the standard `READ_CONTROL` right, to check that the job is secured as
    /// [PermanentJobObject::new] secures it. It fails otherwise, so a job created by another
    /// account is never adopted.
    pub fn open(name: &JobName, pid: u32, access: u32) -> Result<Option<Self>, JobObjectError> {
        let object_name = name.object_name(pid);
        let mut handle = Owned::<HANDLE>::default();
        let status = with_open_attributes(&name.nt_path(pid), |attributes| unsafe {
            NtOpenJobObject(&mut *handle, access | READ_CONTROL, attributes)
        });
        match status {
            // The job, or the whole job directory, does not exist.
            STATUS_OBJECT_NAME_NOT_FOUND | STATUS_OBJECT_PATH_NOT_FOUND => {
                debug!(job_name = %object_name, "No JobObject to open");
                return Ok(None);
            }
            status => status
                .ok()
                .map_err(|e| JobObjectError(format!("opening JobObject {object_name}: {e}")))?,
        }
        match check_trust(*handle)
            .map_err(|e| JobObjectError(format!("verifying JobObject {object_name}: {e}")))?
        {
            Trust::Trusted => {
                debug!(
                    job_name = %object_name,
                    access = %format_args!("{access:#x}"),
                    "Existing JobObject opened"
                );
                Ok(Some(Self {
                    job: JobHandle { handle },
                    object_name,
                    pid,
                }))
            }
            Trust::Untrusted(reason) => Err(JobObjectError(format!(
                "existing JobObject {object_name} is untrusted: {reason}"
            ))),
        }
    }

    /// Pid of the process the job was created for, the one it is named after. It may have exited.
    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// Blocks new processes, terminates the ones in the job, then makes it temporary, so its name
    /// goes away once no handle to it is left. It is made temporary last: if a step fails, the job
    /// keeps its name and can still be found and removed. See [PermanentJobObject::open] for the
    /// rights it needs.
    pub fn terminate_processes_and_remove(self, timeout: Duration) -> Result<(), JobObjectError> {
        debug!(
            job_name = %self.object_name,
            "Removing permanent JobObject: blocking new processes, terminating its processes and making it temporary"
        );
        self.block_new_processes().map_err(|e| {
            JobObjectError(format!("removing JobObject: blocking new processes: {e}"))
        })?;
        self.terminate_processes_and_wait(timeout).map_err(|e| {
            JobObjectError(format!(
                "removing JobObject: terminating its processes: {e}"
            ))
        })?;
        unsafe { NtMakeTemporaryObject(*self.handle) }
            .ok()
            .map_err(|e| JobObjectError(format!("removing JobObject: making it temporary: {e}")))
    }
}

impl Deref for PermanentJobObject {
    type Target = JobHandle;

    fn deref(&self) -> &JobHandle {
        &self.job
    }
}

/// Creates the permanent job at the NT `path` with the security `descriptor`, failing if the name
/// is taken. It needs `SeCreatePermanentPrivilege`. The descriptor is set at creation, so the job
/// is never reachable with the default DACL.
fn create_new_permanent_job_object(
    path: &str,
    descriptor: &LocalMemory,
) -> Result<Owned<HANDLE>, String> {
    let mut job = Owned::<HANDLE>::default();
    let status = with_create_permanent_attributes(path, descriptor, |attributes| unsafe {
        NtCreateJobObject(&mut *job, JOB_OBJECT_ALL_ACCESS, attributes)
    });
    check_job_status(status).map(|()| job)
}

/// Ok if the `status` of a job creation is a success, or the reason it failed.
fn check_job_status(status: NTSTATUS) -> Result<(), String> {
    match status {
        // Another job, or another kind of object, holds the name.
        STATUS_OBJECT_NAME_COLLISION | STATUS_OBJECT_TYPE_MISMATCH => {
            Err("name already exists".to_string())
        }
        status => status.ok().map_err(|e| e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{SE_CREATE_PERMANENT_PRIVILEGE, enable_privilege};
    use nt::tests::{NtMakePermanentObject, with_create_temporary_attributes};
    use rstest::rstest;
    use security::descriptor_from_sddl;
    use windows::Win32::Foundation::ERROR_SUCCESS;
    use windows::Win32::Security::Authorization::{
        ConvertSecurityDescriptorToStringSecurityDescriptorW, GetSecurityInfo, SDDL_REVISION_1,
        SE_KERNEL_OBJECT,
    };
    use windows::Win32::Security::{
        DACL_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR,
    };
    use windows::Win32::System::SystemServices::JOB_OBJECT_QUERY;
    use windows::core::PWSTR;
    use windows_sid::current_user_sid;

    impl LocalMemory {
        /// Copies the NUL-terminated wide string the memory holds.
        ///
        /// # Safety
        ///
        /// The memory must hold a NUL-terminated wide string.
        unsafe fn copy_wide_string(&self) -> String {
            let string = PWSTR(self.as_ptr().cast());
            String::from_utf16_lossy(unsafe { string.as_wide() })
        }
    }

    #[test]
    #[ignore = "requires SeCreatePermanentPrivilege"]
    fn test_new_permanent_sets_the_restrictive_security_descriptor_with_privilege() {
        let name = test_job_name();
        let pid = std::process::id();
        let _cleanup = PermanentJobCleanup::new(&name, pid);

        let job = PermanentJobObject::new(&name, pid).unwrap();

        let actual = owner_and_dacl_sddl(&job);
        let descriptor = permanent_object_descriptor().unwrap();
        let expected = descriptor_sddl(PSECURITY_DESCRIPTOR(descriptor.as_ptr()));
        // Windows maps the generic `GA` right to the rights of a job, so only the owner, the
        // protection and who gets access are compared.
        assert!(actual.contains("D:P("), "{actual}");
        assert_eq!(owner_and_trustees(&actual), owner_and_trustees(&expected));
    }

    /// A job owned by this account whose DACL only names this account and/or SYSTEM is adopted.
    #[rstest]
    // Exactly what `PermanentJobObject::new` creates: owner me, full access for SYSTEM and me.
    #[case::expected_descriptor(expected_sddl())]
    // Only me, no SYSTEM ACE: SYSTEM is allowed but not required.
    #[case::only_own_sid(format!("O:{0}D:P(A;;GA;;;{0})", current_user_sid().unwrap()))]
    #[ignore = "requires SeCreatePermanentPrivilege"]
    fn test_open_adopts_trusted_descriptors_with_privilege(#[case] sddl: String) {
        let name = test_job_name();
        let pid = std::process::id();
        let _job = create_with_sddl(&name, pid, &sddl);

        assert!(
            PermanentJobObject::open(&name, pid, JOB_OBJECT_QUERY)
                .unwrap()
                .is_some()
        );
    }

    /// A job that is not exactly this account's own is rejected: `open` fails with an error.
    #[rstest]
    // The expected descriptor plus read access for Everyone: any other trustee is rejected, even
    // with read-only rights.
    #[case::extra_allow_ace(format!("{}(A;;GR;;;WD)", expected_sddl()))]
    // The expected ACEs plus a deny ACE for Guests: a deny for an unknown SID is rejected too.
    #[case::extra_deny_ace(format!(
        "O:{0}D:P(D;;GA;;;BG)(A;;GA;;;SY)(A;;GA;;;{0})",
        current_user_sid().unwrap()
    ))]
    // Null DACL: everyone has full access.
    #[case::null_dacl(format!("O:{}D:NO_ACCESS_CONTROL", current_user_sid().unwrap()))]
    // Job created by another account: the owner is not this account. A real second account is
    // hard to set up in a test, so it is simulated with the Administrators group as owner. An
    // elevated token carries that group with the owner flag, so no extra privilege is needed.
    // The DACL is the expected one (this account and SYSTEM), so it passes the DACL checks and
    // the job can only be rejected because of its owner.
    #[case::owner_is_not_the_current_user(format!(
        "O:BAD:P(A;;GA;;;SY)(A;;GA;;;{})",
        current_user_sid().unwrap()
    ))]
    #[ignore = "requires SeCreatePermanentPrivilege"]
    fn test_open_rejects_untrusted_descriptors_with_privilege(#[case] sddl: String) {
        let name = test_job_name();
        let pid = std::process::id();
        let _job = create_with_sddl(&name, pid, &sddl);

        let err = PermanentJobObject::open(&name, pid, JOB_OBJECT_QUERY)
            .err()
            .expect("an untrusted job should be rejected");

        assert!(err.to_string().contains("is untrusted"), "{err}");
    }

    /// A rejected job is left as it was: the name stays taken, so `PermanentJobObject::new` fails
    /// instead of replacing it.
    #[test]
    #[ignore = "requires SeCreatePermanentPrivilege"]
    fn test_rejected_job_is_left_untouched_with_privilege() {
        let name = test_job_name();
        let pid = std::process::id();
        let _cleanup = PermanentJobCleanup::new(&name, pid);
        open_or_create_job_directory().unwrap();
        let squatter = create_with_sddl(&name, pid, &format!("{}(A;;GR;;;WD)", expected_sddl()));
        unsafe { NtMakePermanentObject(*squatter) }.ok().unwrap();
        drop(squatter);

        assert!(PermanentJobObject::open(&name, pid, JOB_OBJECT_QUERY).is_err());

        // Still there, still permanent: nothing made it temporary.
        assert!(PermanentJobObject::open(&name, pid, JOB_OBJECT_QUERY).is_err());
        assert!(PermanentJobObject::new(&name, pid).is_err());
    }

    /// When the DACL does not grant this account the requested rights the open itself fails, so
    /// the job is reported as an error and not rejected.
    #[rstest]
    // This account is explicitly denied everything; only SYSTEM is allowed.
    #[case::denied_to_the_current_user(format!(
        "O:{0}D:P(D;;GA;;;{0})(A;;GA;;;SY)",
        current_user_sid().unwrap()
    ))]
    // Empty (not null) DACL: nobody is granted any access.
    #[case::empty_dacl(format!("O:{}D:P", current_user_sid().unwrap()))]
    #[ignore = "requires SeCreatePermanentPrivilege"]
    fn test_open_errors_when_the_dacl_denies_access_with_privilege(#[case] sddl: String) {
        let name = test_job_name();
        let pid = std::process::id();
        let _job = create_with_sddl(&name, pid, &sddl);

        assert!(PermanentJobObject::open(&name, pid, JOB_OBJECT_QUERY).is_err());
    }

    /// Like [create_new_permanent_job_object], but the job is temporary: it goes away with its last
    /// handle, and no privilege is needed.
    pub fn create_new_named_temporary_job_object(
        path: &str,
        descriptor: &LocalMemory,
    ) -> Result<Owned<HANDLE>, String> {
        let mut job = Owned::<HANDLE>::default();
        let status =
            with_create_temporary_attributes(path, Some(descriptor), |attributes| unsafe {
                NtCreateJobObject(&mut *job, JOB_OBJECT_ALL_ACCESS, attributes)
            });
        check_job_status(status).map(|()| job)
    }

    /// Creates a non-permanent JobObject `name`, in the job directory, with the security
    /// descriptor `sddl`. It is removed together with its last handle.
    fn create_with_sddl(name: &JobName, pid: u32, sddl: &str) -> Owned<HANDLE> {
        open_or_create_job_directory().unwrap();
        let descriptor = descriptor_from_sddl(sddl).expect("parse SDDL");
        create_new_named_temporary_job_object(&name.nt_path(pid), &descriptor)
            .expect("create job with SDDL")
    }

    /// The descriptor of permanent jobs: owned by this account, accessible only to it and `SYSTEM`.
    fn expected_sddl() -> String {
        let user = current_user_sid().unwrap();
        format!("O:{user}D:P(A;;GA;;;SY)(A;;GA;;;{user})")
    }

    /// Enables `SeCreatePermanentPrivilege` and removes the permanent job `name` when dropped,
    /// even if the test fails, so that the name does not outlive the test.
    struct PermanentJobCleanup<'a>(&'a JobName, u32);

    impl<'a> PermanentJobCleanup<'a> {
        fn new(name: &'a JobName, pid: u32) -> Self {
            enable_privilege(SE_CREATE_PERMANENT_PRIVILEGE).expect(
                "run the test as an account holding SeCreatePermanentPrivilege, e.g. SYSTEM",
            );
            Self(name, pid)
        }
    }

    impl PermanentJobCleanup<'_> {
        /// Makes the job holding the name temporary, if any.
        ///
        /// `PermanentJobObject::open` is not used: it rejects the untrusted jobs some tests
        /// leave behind, so they would never be removed and keep their name until reboot,
        /// failing a later run that reuses the process id.
        fn make_temporary(&self) -> windows::core::Result<()> {
            let mut job = Owned::<HANDLE>::default();
            let status = with_open_attributes(&self.0.nt_path(self.1), |attributes| unsafe {
                NtOpenJobObject(&mut *job, DELETE, attributes)
            });
            match status {
                // The test already let the name go.
                STATUS_OBJECT_NAME_NOT_FOUND | STATUS_OBJECT_PATH_NOT_FOUND => Ok(()),
                status => status
                    .ok()
                    .and_then(|()| unsafe { NtMakeTemporaryObject(*job) }.ok()),
            }
        }
    }

    impl Drop for PermanentJobCleanup<'_> {
        fn drop(&mut self) {
            // Panicking while another panic unwinds would abort and hide the test failure.
            if let Err(e) = self.make_temporary()
                && !std::thread::panicking()
            {
                panic!(
                    "making the test job {} temporary: {e}",
                    self.0.object_name(self.1)
                );
            }
        }
    }

    /// Job name unique to the running test, or the case of a parametrized test. It is built from
    /// the name of the test thread, which libtest sets to the test path. Tests pair it with the pid
    /// of the test process, so processes running the same test do not share the object name.
    fn test_job_name() -> JobName {
        let thread = std::thread::current();
        let test = thread
            .name()
            .expect("job names are built from the thread of the running test")
            .replace("::", "-")
            .replace(
                |c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_'),
                "_",
            );
        JobName::try_from(format!("test-{test}")).unwrap()
    }

    /// Owner and DACL of the job, as SDDL.
    fn owner_and_dacl_sddl(job: &JobHandle) -> String {
        let mut descriptor = PSECURITY_DESCRIPTOR::default();
        let status = unsafe {
            GetSecurityInfo(
                *job.handle,
                SE_KERNEL_OBJECT,
                OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
                None,
                None,
                None,
                None,
                Some(&mut descriptor),
            )
        };
        assert_eq!(status, ERROR_SUCCESS);
        // Safety: the descriptor was just allocated for the caller.
        let descriptor = unsafe { LocalMemory::take(descriptor.0) };
        descriptor_sddl(PSECURITY_DESCRIPTOR(descriptor.as_ptr()))
    }

    /// Owner and DACL of `descriptor`, as SDDL, with the aliases Windows uses (e.g. `SY`).
    fn descriptor_sddl(descriptor: PSECURITY_DESCRIPTOR) -> String {
        let mut sddl = PWSTR::null();
        unsafe {
            ConvertSecurityDescriptorToStringSecurityDescriptorW(
                descriptor,
                SDDL_REVISION_1,
                OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
                &mut sddl,
                None,
            )
        }
        .unwrap();
        // Safety: the string was just allocated for the caller, and it is a NUL-terminated wide
        // string.
        let sddl = unsafe { LocalMemory::take(sddl.0.cast()) };
        unsafe { sddl.copy_wide_string() }
    }

    /// Owner and the account of each ACE of `sddl`, e.g. `("SY", ["SY", "SY"])`.
    fn owner_and_trustees(sddl: &str) -> (String, Vec<String>) {
        let (owner, dacl) = sddl.trim_start_matches("O:").split_once("D:").unwrap();
        let trustees = dacl
            .split(['(', ')'])
            .filter_map(|ace| ace.rsplit_once(';').map(|(_, trustee)| trustee.to_string()))
            .collect();
        (owner.to_string(), trustees)
    }
}
