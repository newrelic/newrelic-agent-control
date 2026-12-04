//! Security descriptor of the permanent jobs: the account running this process owns them, and only
//! it and `SYSTEM` get access. It also holds the SID and memory helpers shared with
//! [super::trust], which checks that an existing job is secured this way.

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

/// The standard `READ_CONTROL` right, needed to read the owner and the DACL of a JobObject. Like
/// `DELETE`, the `windows` crate only exposes it as a file access right.
pub(super) const READ_CONTROL: u32 = 0x0002_0000;

/// Security descriptor of permanent jobs, allocated by Windows: the owner is the account running
/// this process, and only it and `SYSTEM` get access. `P` blocks inherited ACEs.
pub(super) fn permanent_job_descriptor() -> windows::core::Result<LocalMemory> {
    descriptor_from_sddl(&permanent_job_sddl(&current_user_sid()?))
}

/// SDDL of permanent jobs: the owner is `user_sid`, and only it and `SYSTEM` get access.
/// `P` blocks inherited ACEs.
pub(super) fn permanent_job_sddl(user_sid: &str) -> String {
    format!("O:{user_sid}D:P(A;;GA;;;SY)(A;;GA;;;{user_sid})")
}

/// Parses `sddl` into a security descriptor allocated by Windows.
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
    let mut string_sid = PWSTR::null();
    unsafe { ConvertSidToStringSidW(PSID(sid.as_ptr() as *mut _), &mut string_sid) }?;
    // Safety: the string was just allocated for the caller, and it is a NUL-terminated wide string.
    let string_sid = unsafe { LocalMemory::take(string_sid.0.cast()) };
    Ok(unsafe { string_sid.copy_wide_string() })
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
    Ok(unsafe { std::slice::from_raw_parts(sid.0.cast::<u8>(), sid_len) }.to_vec())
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

    #[test]
    fn test_current_user_descriptor_parses() {
        let sid = current_user_sid().unwrap();
        assert!(sid.starts_with("S-1-"), "unexpected SID {sid}");
        permanent_job_descriptor().unwrap();
    }
}
