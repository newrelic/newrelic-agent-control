//! Permanent named Job Objects: they keep their name after their last handle is closed, so the
//! processes they track can be found again by name.

use crate::job_handle::{JobHandle, JobObjectError};
use crate::job_name::JobName;
use std::ops::Deref;
use tracing::debug;
use windows::Wdk::System::SystemServices::NtMakeTemporaryObject;
use windows::Win32::Foundation::{
    ERROR_ALREADY_EXISTS, ERROR_FILE_NOT_FOUND, ERROR_INVALID_HANDLE, ERROR_SUCCESS, GetLastError,
    HANDLE, HLOCAL, NTSTATUS, SetLastError,
};
use windows::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows::Win32::Security::{
    GetTokenInformation, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, SECURITY_MAX_SID_SIZE,
    TOKEN_QUERY, TOKEN_USER, TokenUser,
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
        let handle = create_new_named_job_object(name)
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
    /// returning `None` if it does not exist. The operations need:
    /// - `JOB_OBJECT_QUERY` for [JobHandle::accounting] and [JobHandle::process_ids].
    /// - `JOB_OBJECT_ASSIGN_PROCESS` for [JobHandle::assign_process].
    /// - `JOB_OBJECT_TERMINATE` for [JobHandle::terminate_processes].
    /// - `JOB_OBJECT_QUERY` and `JOB_OBJECT_SET_ATTRIBUTES` for [JobHandle::block_new_processes].
    /// - `JOB_OBJECT_QUERY`, `JOB_OBJECT_SET_ATTRIBUTES`, `JOB_OBJECT_TERMINATE` and the
    ///   [standard](https://learn.microsoft.com/en-us/windows/win32/secauthz/standard-access-rights)
    ///   `DELETE` right for [PermanentJobObject::terminate_processes_and_remove].
    pub fn open(name: &JobName, access: u32) -> Result<Option<Self>, JobObjectError> {
        match unsafe { OpenJobObjectW(access, false, &HSTRING::from(name.as_ref())) } {
            Ok(handle) => {
                debug!(
                    job_name = %name,
                    access = %format_args!("{access:#x}"),
                    "Existing JobObject opened"
                );
                // Safety: the handle was just returned and is owned here.
                Ok(Some(Self {
                    job: JobHandle {
                        handle: unsafe { Owned::new(handle) },
                    },
                    name: name.clone(),
                }))
            }
            Err(e) if e.code() == ERROR_FILE_NOT_FOUND.to_hresult() => {
                debug!(job_name = %name, "No JobObject to open");
                Ok(None)
            }
            Err(e) => Err(JobObjectError(format!("opening JobObject {name}: {e}"))),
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

/// Creates the job `name` with the security descriptor of permanent jobs, failing if the name is
/// taken. The descriptor is set at creation, so the job is never reachable with the default DACL.
fn create_new_named_job_object(name: &JobName) -> Result<Owned<HANDLE>, String> {
    const NAME_TAKEN: &str = "name already exists";
    let descriptor =
        permanent_job_descriptor().map_err(|e| format!("building security descriptor: {e}"))?;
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
    let user_sid = current_user_sid()?;
    let sddl = format!("O:{user_sid}D:P(A;;GA;;;SY)(A;;GA;;;{user_sid})");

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

    let mut string_sid = PWSTR::null();
    unsafe { ConvertSidToStringSidW(sid, &mut string_sid) }?;
    // Safety: the string was just allocated for the caller, and it is a NUL-terminated wide string.
    let string_sid = unsafe { LocalMemory::take(string_sid.0.cast()) };
    Ok(unsafe { string_sid.copy_wide_string() })
}

/// Memory a Windows function allocated for the caller, released with `LocalFree` when dropped so
/// that it does not leak.
///
/// Wrap the pointer with [LocalMemory::take] right after the allocating call, so the memory is
/// released even if the function returns early, and read it only through this value.
struct LocalMemory(Owned<HLOCAL>);

impl LocalMemory {
    /// # Safety
    ///
    /// `pointer` must come from a Windows function that allocates its result for the caller
    /// (e.g. `ConvertSidToStringSidW`), and nothing else may free it.
    unsafe fn take(pointer: *mut core::ffi::c_void) -> Self {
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
        let name = test_job_name("stale-last-error");
        // As an unrelated earlier call on this thread could leave it.
        unsafe { SetLastError(ERROR_ALREADY_EXISTS) };

        let created = create_new_named_job_object(&name);

        assert!(created.is_ok(), "{:?}", created.err());
    }

    #[test]
    #[ignore = "requires SeCreatePermanentPrivilege"]
    fn test_new_permanent_sets_the_restrictive_security_descriptor_with_privilege() {
        let name = test_job_name("descriptor");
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

    /// Job name unique to the test `tag` and this test process.
    fn test_job_name(tag: &str) -> JobName {
        JobName::try_from(format!("test-{tag}-{}", std::process::id())).unwrap()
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
