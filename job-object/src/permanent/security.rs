//! Security descriptor of the permanent objects, the jobs and their directory: the account running
//! this process owns them, and only it and `SYSTEM` get access. It also holds the SID and memory
//! helpers shared with [super::trust], which checks that an existing object is secured this way.

use windows::Win32::Foundation::{HANDLE, HLOCAL};
use windows::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows::Win32::Security::{
    GetLengthSid, GetTokenInformation, PSECURITY_DESCRIPTOR, PSID, SECURITY_MAX_SID_SIZE,
    TOKEN_QUERY, TOKEN_USER, TokenUser,
};
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows::core::{HSTRING, Owned, PWSTR};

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

/// Returns the SID, in string form, of the account the current process runs as.
pub(super) fn current_user_sid() -> windows::core::Result<String> {
    let sid = current_user_sid_bytes()?;
    sid_string(PSID(sid.as_ptr() as *mut _))
}

/// Returns the SID, in binary form, of the account the current process runs as.
pub(super) fn current_user_sid_bytes() -> windows::core::Result<Vec<u8>> {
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
    // Safety: the SID is `sid_len` bytes long and lives in `buffer`.
    Ok(unsafe { std::slice::from_raw_parts(sid.0.cast::<u8>(), sid_len) }.to_vec())
}

/// Returns `sid` in string form, e.g. `S-1-5-18`.
fn sid_string(sid: PSID) -> windows::core::Result<String> {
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
    pub(super) unsafe fn copy_wide_string(&self) -> String {
        let string = PWSTR(self.as_ptr().cast());
        String::from_utf16_lossy(unsafe { string.as_wide() })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::permanent::trust::{Trust, check_trust};
    use assert_matches::assert_matches;
    use rstest::rstest;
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
