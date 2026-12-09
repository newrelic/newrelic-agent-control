//! Security descriptor of the permanent objects, the jobs and their directory: the account running
//! this process owns them, and only it and `SYSTEM` get access. It also holds the SID and memory
//! helpers shared with [super::trust], which checks that an existing object is secured this way.

use windows::Win32::Foundation::HLOCAL;
use windows::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows::Win32::Security::PSECURITY_DESCRIPTOR;
use windows::core::{HSTRING, Owned};
use windows_sid::current_user_sid;

/// Standard right to read the owner and DACL of an object, which [super::trust::check_trust]
/// needs.
///
/// The `windows` crate defines it only as `Win32::Storage::FileSystem::READ_CONTROL`, a
/// `FILE_ACCESS_RIGHTS`. It is redefined here as a plain `u32` to avoid enabling that large
/// feature just for this value, and to match the `u32` access masks of the `Nt*` functions.
pub(super) const READ_CONTROL: u32 = 0x0002_0000;

/// Security descriptor of permanent objects, allocated by Windows: the owner is the account running
/// this process, and only it and `SYSTEM` get access. `P` blocks inherited ACEs.
pub(super) fn permanent_object_descriptor() -> windows::core::Result<LocalMemory> {
    let user_sid = current_user_sid()?;
    descriptor_from_sddl(&format!("O:{user_sid}D:P(A;;GA;;;SY)(A;;GA;;;{user_sid})"))
}

/// Security descriptor described by `sddl`, allocated by Windows.
pub(super) fn descriptor_from_sddl(sddl: &str) -> windows::core::Result<LocalMemory> {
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

/// Memory a Windows function allocated for the caller, released with `LocalFree` when dropped so
/// that it does not leak.
///
/// Wrap the pointer with [LocalMemory::take] right after the allocating call, so the memory is
/// released even if the function returns early, and read it only through this value.
pub(super) struct LocalMemory(Owned<HLOCAL>);

impl LocalMemory {
    /// # Safety
    ///
    /// `pointer` must come from a Windows function that allocates its result for the caller
    /// (e.g. `ConvertSidToStringSidW`), and nothing else may free it.
    pub(super) unsafe fn take(pointer: *mut core::ffi::c_void) -> Self {
        Self(unsafe { Owned::new(HLOCAL(pointer)) })
    }

    pub(super) fn as_ptr(&self) -> *mut core::ffi::c_void {
        let memory: &HLOCAL = &self.0;
        memory.0
    }

    /// Copies the NUL-terminated wide string the memory holds.
    ///
    /// # Safety
    ///
    /// The memory must hold a NUL-terminated wide string.
    #[cfg(test)]
    pub(super) unsafe fn copy_wide_string(&self) -> String {
        let string = windows::core::PWSTR(self.as_ptr().cast());
        String::from_utf16_lossy(unsafe { string.as_wide() })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::permanent::trust::{Trust, check_trust};
    use assert_matches::assert_matches;
    use rstest::rstest;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Security::SECURITY_ATTRIBUTES;
    use windows::Win32::System::JobObjects::CreateJobObjectW;

    #[test]
    fn test_current_user_descriptor_parses() {
        let sid = current_user_sid().unwrap();
        assert!(sid.starts_with("S-1-"), "unexpected SID {sid}");
        permanent_object_descriptor().unwrap();
    }

    #[test]
    fn test_trusts_the_permanent_object_descriptor() {
        let descriptor = permanent_object_descriptor().unwrap();
        let job = unnamed_job_with(&descriptor);

        assert_matches!(check_trust(*job), Ok(Trust::Trusted));
    }

    // `{user}` stands for the SID of the current account.
    #[rstest]
    #[case::denying_others("D:P(D;;GA;;;WD)(A;;GA;;;{user})", false)]
    #[case::allowing_others("D:P(A;;GA;;;{user})(A;;GA;;;WD)", false)]
    #[case::no_dacl("D:NO_ACCESS_CONTROL", false)]
    #[case::only_the_user("D:P(A;;GA;;;{user})", true)]
    fn test_checks_the_dacl(#[case] dacl: &str, #[case] trusted: bool) {
        let user = current_user_sid().unwrap();
        let sddl = format!("O:{user}{}", dacl.replace("{user}", &user));
        let job = unnamed_job_with(&descriptor_from_sddl(&sddl).unwrap());

        let result = check_trust(*job).unwrap();

        assert_eq!(matches!(result, Trust::Trusted), trusted);
    }

    /// An unnamed job, which needs no privilege, secured by `descriptor`. Its creator gets full
    /// access whatever the DACL says.
    fn unnamed_job_with(descriptor: &LocalMemory) -> Owned<HANDLE> {
        let attributes = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor.as_ptr(),
            bInheritHandle: false.into(),
        };
        let job = unsafe { CreateJobObjectW(Some(&attributes), None) }.unwrap();
        // Safety: the handle was just created and is owned here.
        unsafe { Owned::new(job) }
    }
}
