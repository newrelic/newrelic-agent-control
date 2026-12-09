//! Security identifiers (SIDs) of Windows accounts: the one the current process runs as, and their
//! string form, e.g. `S-1-5-18`.
//!
//! The crate is empty on non-windows targets.

#![cfg(windows)]
#![deny(missing_docs)]

use windows::Win32::Foundation::{HANDLE, HLOCAL};
use windows::Win32::Security::Authorization::ConvertSidToStringSidW;
use windows::Win32::Security::{
    GetLengthSid, GetTokenInformation, PSID, SECURITY_MAX_SID_SIZE, TOKEN_QUERY, TOKEN_USER,
    TokenUser,
};
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows::core::{Owned, PWSTR};

/// Returns the SID, in string form, of the account the current process runs as.
pub fn current_user_sid() -> windows::core::Result<String> {
    let sid = current_user_sid_bytes()?;
    // Safety: the bytes are a valid SID, which lives until the end of the function.
    unsafe { sid_to_string(PSID(sid.as_ptr() as *mut _)) }
}

/// Returns the SID, in binary form, of the account the current process runs as.
pub fn current_user_sid_bytes() -> windows::core::Result<Vec<u8>> {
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
///
/// # Safety
///
/// `sid` must point to a valid SID.
pub unsafe fn sid_to_string(sid: PSID) -> windows::core::Result<String> {
    let mut string_sid = PWSTR::null();
    // Safety: guaranteed by the caller.
    unsafe { ConvertSidToStringSidW(sid, &mut string_sid) }?;
    // Safety: the string was just allocated for the caller, to be freed with `LocalFree`.
    let _allocation = unsafe { Owned::new(HLOCAL(string_sid.0.cast())) };
    // Safety: the call succeeded, so the string is a NUL-terminated wide string.
    Ok(String::from_utf16_lossy(unsafe { string_sid.as_wide() }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Security::{CreateWellKnownSid, WinLocalSystemSid};

    #[test]
    fn the_current_user_is_a_sid() {
        let sid = current_user_sid().unwrap();
        assert!(sid.starts_with("S-1-"), "unexpected SID {sid}");
    }

    #[test]
    fn the_string_form_matches_the_binary_form() {
        let bytes = current_user_sid_bytes().unwrap();
        // Safety: the bytes are a valid SID.
        let from_bytes = unsafe { sid_to_string(PSID(bytes.as_ptr() as *mut _)) }.unwrap();
        assert_eq!(from_bytes, current_user_sid().unwrap());
    }

    #[test]
    fn a_well_known_sid_is_converted_to_its_known_string() {
        let mut buffer = [0u8; SECURITY_MAX_SID_SIZE as usize];
        let mut len = buffer.len() as u32;
        unsafe {
            CreateWellKnownSid(
                WinLocalSystemSid,
                None,
                Some(PSID(buffer.as_mut_ptr().cast())),
                &mut len,
            )
        }
        .unwrap();
        // Safety: the buffer holds the SID that was just created.
        let sid = unsafe { sid_to_string(PSID(buffer.as_mut_ptr().cast())) }.unwrap();
        assert_eq!(sid, "S-1-5-18");
    }
}
