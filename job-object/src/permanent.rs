//! Permanent named Job Objects: they keep their name after their last handle is closed, so the
//! processes they track can be found again by name.

use crate::job_handle::{JobHandle, JobObjectError};
use crate::job_name::JobName;
use crate::trust::{Trust, check_trust};
use std::ops::Deref;
use tracing::{debug, warn};
use windows::Wdk::System::SystemServices::NtMakeTemporaryObject;
use windows::Win32::Foundation::{
    ERROR_ALREADY_EXISTS, ERROR_FILE_NOT_FOUND, ERROR_INVALID_HANDLE, ERROR_SUCCESS, GetLastError,
    HANDLE, HLOCAL, NTSTATUS, SetLastError,
};
use windows::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows::Win32::Security::{
    GetLengthSid, GetTokenInformation, PSECURITY_DESCRIPTOR, PSID, SECURITY_ATTRIBUTES,
    SECURITY_MAX_SID_SIZE, TOKEN_QUERY, TOKEN_USER, TokenUser,
};
use windows::Win32::System::JobObjects::{CreateJobObjectW, OpenJobObjectW};
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows::core::{HSTRING, Owned, PWSTR};

#[link(name = "ntdll", kind = "raw-dylib")]
unsafe extern "system" {
    /// Makes a named object permanent. The `windows` crate exposes only its counterpart,
    /// `NtMakeTemporaryObject`.
    fn NtMakePermanentObject(handle: HANDLE) -> NTSTATUS;
}

/// The standard `DELETE` right, needed by `NtMakeTemporaryObject` and so in the `access` of
/// [PermanentJobObject::open] for [PermanentJobObject::terminate_processes_and_remove]. The
/// `windows` crate only exposes it as a file access right.
pub const DELETE: u32 = 0x0001_0000;

/// The standard `READ_CONTROL` right, needed to read the owner and the DACL of a JobObject. Like
/// `DELETE`, the `windows` crate only exposes it as a file access right.
const READ_CONTROL: u32 = 0x0002_0000;

/// Permanent named Job Object, without the "kill on job close" configuration: dropping it only
/// closes the handle, so its processes keep running.
pub struct PermanentJobObject {
    job: JobHandle,
    name: JobName,
}

impl PermanentJobObject {
    /// Creates the permanent JobObject `name`, which keeps its name until
    /// [PermanentJobObject::terminate_processes_and_remove] is called or the host reboots. Only the
    /// account running this process and `SYSTEM` can access it.
    ///
    /// It fails if the name is taken, so a pre-created object is never reused, or if
    /// `SeCreatePermanentPrivilege` is not enabled.
    pub fn new(name: &JobName) -> Result<Self, JobObjectError> {
        let descriptor = permanent_job_descriptor().map_err(|e| {
            JobObjectError(format!(
                "creating permanent JobObject {name}: building security descriptor: {e}"
            ))
        })?;
        let handle = create_new_named_job_object(name, &descriptor)
            .map_err(|e| JobObjectError(format!("creating permanent JobObject {name}: {e}")))?;

        let status = unsafe { NtMakePermanentObject(*handle) };
        status.ok().map_err(|e| {
            JobObjectError(format!(
                "creating permanent JobObject {name}: making it permanent: {e}"
            ))
        })?;

        debug!(job_name = %name, "Permanent JobObject created");
        Ok(Self {
            job: JobHandle { handle },
            name: name.clone(),
        })
    }

    /// Opens the existing JobObject `name` with the `access`
    /// [rights](https://learn.microsoft.com/en-us/windows/win32/procthread/job-object-security-and-access-rights),
    /// returning `None` if it does not exist or if it is not trusted.
    ///
    /// The job is trusted only if its owner is the account running this process and its DACL
    /// grants access to no one but that account and `SYSTEM`, as set by
    /// [PermanentJobObject::new].
    ///
    /// Any other job under the name, such as one pre-created by another account, is rejected:
    /// none of its processes is adopted. The job is deleted on a best-effort basis: it is made
    /// temporary (`NtMakeTemporaryObject`), so it is destroyed, and the name released for
    /// [PermanentJobObject::new], once every handle to it is closed. Its processes are not
    /// terminated: they keep running, no longer tracked by any job. The name stays taken if
    /// another process holds a handle or the DACL denies us `DELETE`.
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
    pub fn open(name: &JobName, access: u32) -> Result<Option<Self>, JobObjectError> {
        let wide_name = HSTRING::from(name.as_ref());
        let handle = match unsafe { OpenJobObjectW(access | READ_CONTROL, false, &wide_name) } {
            // Safety: the handle was just returned and is owned here.
            Ok(handle) => unsafe { Owned::new(handle) },
            Err(e) if e.code() == ERROR_FILE_NOT_FOUND.to_hresult() => {
                debug!(job_name = %name, "No JobObject to open");
                return Ok(None);
            }
            Err(e) => return Err(JobObjectError(format!("opening JobObject {name}: {e}"))),
        };

        match check_trust(*handle)
            .map_err(|e| JobObjectError(format!("verifying JobObject {name}: {e}")))?
        {
            Trust::Trusted => {
                debug!(
                    job_name = %name,
                    access = %format_args!("{access:#x}"),
                    "Existing JobObject opened"
                );
                Ok(Some(Self {
                    job: JobHandle { handle },
                    name: name.clone(),
                }))
            }
            Trust::Untrusted(reason) => {
                warn!(job_name=%name, "Rejecting existing JobObject because it is untrusted: {reason}");
                // `handle` stays open until this returns, so the name cannot be released and
                // taken by another job while `make_rejected_temporary` reopens it by name.
                make_rejected_temporary(&wide_name);
                Ok(None)
            }
        }
    }

    /// Blocks new processes, terminates the ones in the job, then makes it temporary, so its name
    /// goes away once no handle to it is left. It is made temporary last: if a step fails, the job
    /// keeps its name and can still be found and removed. See [PermanentJobObject::open] for the
    /// rights it needs.
    pub fn terminate_processes_and_remove(self) -> Result<(), JobObjectError> {
        debug!(
            job_name = %self.name,
            "Removing permanent JobObject: blocking new processes, terminating its processes and making it temporary"
        );
        self.block_new_processes().map_err(|e| {
            JobObjectError(format!("removing JobObject: blocking new processes: {e}"))
        })?;
        self.terminate_processes().map_err(|e| {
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

/// Makes the rejected JobObject `name` temporary, so that its name is released once the last
/// handle to it closes, letting a fresh job be created under that name.
///
/// The object is reopened by name with `DELETE` access, which `NtMakeTemporaryObject` requires.
/// This does not terminate the job's processes or destroy the object while other handles remain
/// open. Best effort: on failure a warning is logged and the name stays taken.
fn make_rejected_temporary(name: &HSTRING) {
    let handle = match unsafe { OpenJobObjectW(DELETE, false, name) } {
        // Safety: the handle was just returned and is owned here.
        Ok(handle) => unsafe { Owned::new(handle) },
        Err(err) => {
            warn!(%err, "Cannot open rejected JobObject with DELETE access");
            return;
        }
    };
    let status = unsafe { NtMakeTemporaryObject(*handle) };
    if status.is_err() {
        warn!(
            status = status.0,
            "NtMakeTemporaryObject failed on rejected JobObject"
        );
    }
}

/// Creates the job `name` with the security descriptor of permanent jobs, failing if an object
/// with that name already exists.
///
/// The descriptor is set atomically at creation: setting it afterwards would leave a window in
/// which another process could open the job with the default, permissive, DACL.
fn create_new_named_job_object(
    name: &JobName,
    descriptor: &LocalMemory,
) -> Result<Owned<HANDLE>, String> {
    const NAME_TAKEN: &str = "name already exists";
    let attributes = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor.as_ptr(),
        bInheritHandle: false.into(),
    };
    let wide_name = HSTRING::from(name.as_ref());
    // `CreateJobObjectW` opens the job instead if the name exists, and only reports it through the
    // last error. It is cleared first, so a value left by an earlier call is not mistaken for it,
    // and right before the call, so nothing in between, e.g. allocating the name, can set it.
    unsafe { SetLastError(ERROR_SUCCESS) };
    let created = unsafe { CreateJobObjectW(Some(&attributes), &wide_name) };
    let existed = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;

    // Safety: the handle was just returned and is owned here.
    let handle = created
        .map(|handle| unsafe { Owned::new(handle) })
        .map_err(|e| {
            // An object of another type holds the name.
            if e.code() == ERROR_INVALID_HANDLE.to_hresult() {
                NAME_TAKEN.to_string()
            } else {
                e.to_string()
            }
        })?;
    if existed {
        // Dropping `handle` only closes it, so the processes of the existing job are unaffected.
        return Err(NAME_TAKEN.to_string());
    }
    Ok(handle)
}

/// Security descriptor of permanent jobs, allocated by Windows: the owner is the account running
/// this process, and only it and `SYSTEM` get access. `P` blocks inherited ACEs.
fn permanent_job_descriptor() -> windows::core::Result<LocalMemory> {
    descriptor_from_sddl(&permanent_job_sddl(&current_user_sid()?))
}

/// SDDL of permanent jobs: the owner is `user_sid`, and only it and `SYSTEM` get access.
/// `P` blocks inherited ACEs.
fn permanent_job_sddl(user_sid: &str) -> String {
    format!("O:{user_sid}D:P(A;;GA;;;SY)(A;;GA;;;{user_sid})")
}

/// Parses `sddl` into a security descriptor allocated by Windows.
fn descriptor_from_sddl(sddl: &str) -> windows::core::Result<LocalMemory> {
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            &HSTRING::from(sddl),
            SDDL_REVISION_1,
            &mut descriptor,
            None,
        )
    }?;
    // Safety: the descriptor was just allocated for the caller.
    Ok(unsafe { LocalMemory::take(descriptor.0) })
}

/// Returns the SID, in string form, of the account the current process runs as.
fn current_user_sid() -> windows::core::Result<String> {
    let sid = current_user_sid_bytes()?;
    let mut string_sid = PWSTR::null();
    unsafe { ConvertSidToStringSidW(PSID(sid.as_ptr() as *mut _), &mut string_sid) }?;
    // Safety: the string was just allocated for the caller, and it is a NUL-terminated wide string.
    let string_sid = unsafe { LocalMemory::take(string_sid.0.cast()) };
    Ok(unsafe { string_sid.copy_wide_string() })
}

/// Returns the SID, in binary form, of the account the current process runs as.
pub(crate) fn current_user_sid_bytes() -> windows::core::Result<Vec<u8>> {
    let mut token = Owned::<HANDLE>::default();
    unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut *token) }?;

    // A `TOKEN_USER` followed by its SID, which is never longer than `SECURITY_MAX_SID_SIZE`.
    // `u64` elements keep the buffer aligned for `TOKEN_USER`.
    const BUFFER_SIZE: usize = size_of::<TOKEN_USER>() + SECURITY_MAX_SID_SIZE as usize;
    let mut buffer = [0u64; BUFFER_SIZE.div_ceil(8)];
    let mut len = 0;
    unsafe {
        GetTokenInformation(
            *token,
            TokenUser,
            Some(buffer.as_mut_ptr().cast()),
            size_of_val(&buffer) as u32,
            &mut len,
        )
    }?;
    // Safety: on success the buffer starts with a `TOKEN_USER` whose SID points inside it.
    let sid = unsafe { &*buffer.as_ptr().cast::<TOKEN_USER>() }.User.Sid;
    let sid_len = unsafe { GetLengthSid(sid) } as usize;
    Ok(unsafe { std::slice::from_raw_parts(sid.0.cast::<u8>(), sid_len) }.to_vec())
}

/// Memory a Windows function allocated for the caller, released with `LocalFree` when dropped so
/// that it does not leak.
///
/// Wrap the pointer with [LocalMemory::take] right after the allocating call, so the memory is
/// released even if the function returns early, and read it only through this value.
pub(crate) struct LocalMemory(Owned<HLOCAL>);

impl LocalMemory {
    /// # Safety
    ///
    /// `pointer` must come from a Windows function that allocates its result for the caller
    /// (e.g. `ConvertSidToStringSidW`), and nothing else may free it.
    pub(crate) unsafe fn take(pointer: *mut core::ffi::c_void) -> Self {
        Self(unsafe { Owned::new(HLOCAL(pointer)) })
    }

    fn as_ptr(&self) -> *mut core::ffi::c_void {
        let memory: &HLOCAL = &self.0;
        memory.0
    }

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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{SE_CREATE_PERMANENT_PRIVILEGE, enable_privilege};
    use rstest::rstest;
    use windows::Win32::Security::Authorization::{
        ConvertSecurityDescriptorToStringSecurityDescriptorW, GetSecurityInfo, SE_KERNEL_OBJECT,
    };
    use windows::Win32::Security::{DACL_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION};
    use windows::Win32::System::SystemServices::{
        JOB_OBJECT_QUERY, JOB_OBJECT_SET_ATTRIBUTES, JOB_OBJECT_TERMINATE,
    };

    /// The rights [PermanentJobObject::terminate_processes_and_remove] needs. `0x0001_0000` is the
    /// standard `DELETE` right.
    const REMOVE_ACCESS: u32 =
        JOB_OBJECT_QUERY | JOB_OBJECT_SET_ATTRIBUTES | JOB_OBJECT_TERMINATE | 0x0001_0000;

    #[test]
    fn test_current_user_descriptor_parses() {
        let sid = current_user_sid().unwrap();
        assert!(sid.starts_with("S-1-"), "unexpected SID {sid}");
        permanent_job_descriptor().unwrap();
    }

    #[test]
    #[ignore = "requires SeCreateGlobalPrivilege"]
    fn test_creating_a_job_ignores_an_already_exists_error_left_by_an_earlier_call_with_privilege()
    {
        let name = test_job_name();
        // As an unrelated earlier call on this thread could leave it.
        unsafe { SetLastError(ERROR_ALREADY_EXISTS) };

        let descriptor = permanent_job_descriptor().unwrap();
        let created = create_new_named_job_object(&name, &descriptor);

        assert!(created.is_ok(), "{:?}", created.err());
    }

    #[test]
    #[ignore = "requires SeCreatePermanentPrivilege"]
    fn test_new_permanent_sets_the_restrictive_security_descriptor_with_privilege() {
        let name = test_job_name();
        let _cleanup = PermanentJobCleanup::new(&name);

        let job = PermanentJobObject::new(&name).unwrap();

        let actual = owner_and_dacl_sddl(&job);
        let descriptor = permanent_job_descriptor().unwrap();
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
    #[ignore = "requires SeCreateGlobalPrivilege"]
    fn test_open_adopts_trusted_descriptors_with_privilege(#[case] sddl: String) {
        let name = test_job_name();
        let _job = create_with_sddl(&name, &sddl);

        assert!(
            PermanentJobObject::open(&name, JOB_OBJECT_QUERY)
                .unwrap()
                .is_some()
        );
    }

    /// A job that is not exactly this account's own is rejected: `open` returns `Ok(None)`.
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
    #[ignore = "requires SeCreateGlobalPrivilege"]
    fn test_open_rejects_untrusted_descriptors_with_privilege(#[case] sddl: String) {
        let name = test_job_name();
        let _job = create_with_sddl(&name, &sddl);

        assert!(
            PermanentJobObject::open(&name, JOB_OBJECT_QUERY)
                .unwrap()
                .is_none()
        );
    }

    /// Rejecting a job makes it temporary, but its name is only released once every handle is
    /// closed, so while the creator keeps its handle `PermanentJobObject::new` still fails.
    #[test]
    #[ignore = "requires SeCreatePermanentPrivilege"]
    fn test_rejected_job_keeps_its_name_while_the_creator_holds_a_handle_with_privilege() {
        let name = test_job_name();
        let _cleanup = PermanentJobCleanup::new(&name);
        let _creator = create_with_sddl(&name, &format!("{}(A;;GR;;;WD)", expected_sddl()));
        assert!(
            PermanentJobObject::open(&name, JOB_OBJECT_QUERY)
                .unwrap()
                .is_none()
        );

        // The creator still holds a handle, so a fresh job cannot take the name.
        assert!(PermanentJobObject::new(&name).is_err());
    }

    /// Rejecting a permanent job releases its name, so a fresh job can be created under it. This
    /// is the recovery path for a job pre-created under the expected name: `open` rejects it and
    /// makes it temporary, and once its last handle is closed `new` can take the name.
    #[test]
    #[ignore = "requires SeCreatePermanentPrivilege"]
    fn test_rejected_permanent_job_releases_its_name_with_privilege() {
        let name = test_job_name();
        let _cleanup = PermanentJobCleanup::new(&name);

        // A permanent job with an untrusted DACL (read access for Everyone) stands in for the
        // pre-created job. Being permanent, it keeps the name even with no handles left.
        let squatter = create_with_sddl(&name, &format!("{}(A;;GR;;;WD)", expected_sddl()));
        unsafe { NtMakePermanentObject(*squatter) }.ok().unwrap();
        // Permanent, so the job and its name outlive this handle. Closing it now leaves `open`
        // as the only holder, so the job can be destroyed once `open` is done.
        drop(squatter);

        // The job is rejected and made temporary, but it is not destroyed while a handle is open.
        assert!(
            PermanentJobObject::open(&name, JOB_OBJECT_QUERY)
                .unwrap()
                .is_none()
        );

        // `open` closed its handles, so the temporary job is gone and the name is free again.
        PermanentJobObject::new(&name).expect("the rejected job should have released its name");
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
    #[ignore = "requires SeCreateGlobalPrivilege"]
    fn test_open_errors_when_the_dacl_denies_access_with_privilege(#[case] sddl: String) {
        let name = test_job_name();
        let _job = create_with_sddl(&name, &sddl);

        assert!(PermanentJobObject::open(&name, JOB_OBJECT_QUERY).is_err());
    }

    /// Creates a non-permanent JobObject `name` with the security descriptor `sddl`. It is removed
    /// together with its last handle.
    fn create_with_sddl(name: &JobName, sddl: &str) -> Owned<HANDLE> {
        let descriptor = descriptor_from_sddl(sddl).expect("parse SDDL");
        create_new_named_job_object(name, &descriptor).expect("create job with SDDL")
    }

    /// The descriptor of permanent jobs: owned by this account, accessible only to it and `SYSTEM`.
    fn expected_sddl() -> String {
        permanent_job_sddl(&current_user_sid().unwrap())
    }

    /// Enables `SeCreatePermanentPrivilege` and removes the permanent job `name` when dropped,
    /// even if the test fails, so that the name does not outlive the test.
    struct PermanentJobCleanup<'a>(&'a JobName);

    impl<'a> PermanentJobCleanup<'a> {
        fn new(name: &'a JobName) -> Self {
            enable_privilege(SE_CREATE_PERMANENT_PRIVILEGE).expect(
                "run the test as an account holding SeCreatePermanentPrivilege, e.g. SYSTEM",
            );
            Self(name)
        }
    }

    impl Drop for PermanentJobCleanup<'_> {
        fn drop(&mut self) {
            if let Ok(Some(job)) = PermanentJobObject::open(self.0, REMOVE_ACCESS) {
                let _ = job.terminate_processes_and_remove();
            }
        }
    }

    /// Job name unique to the running test, or the case of a parametrized test, and to this test
    /// process. It is built from the name of the test thread, which libtest sets to the test path.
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
        JobName::try_from(format!("test-{test}-{}", std::process::id())).unwrap()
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
