//! Verification that an existing permanent object, a job or the job directory, was created by the
//! account running this process, so that one pre-created by another account under the expected
//! name is never adopted. [super::security] builds the descriptor this module checks against.

use super::security::LocalMemory;
use crate::job_handle::JobObjectError;
use windows::Win32::Foundation::{ERROR_SUCCESS, HANDLE};
use windows::Win32::Security::Authorization::{GetSecurityInfo, SE_KERNEL_OBJECT};
use windows::Win32::Security::{
    ACCESS_ALLOWED_ACE, ACCESS_DENIED_ACE, ACE_HEADER, ACL, ACL_SIZE_INFORMATION,
    AclSizeInformation, CreateWellKnownSid, DACL_SECURITY_INFORMATION, EqualSid, GetAce,
    GetAclInformation, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID,
    SECURITY_MAX_SID_SIZE, WinLocalSystemSid,
};
use windows::Win32::System::SystemServices::{ACCESS_ALLOWED_ACE_TYPE, ACCESS_DENIED_ACE_TYPE};
use windows_sid::current_user_sid_bytes;

const ACE_ALLOWED: u8 = ACCESS_ALLOWED_ACE_TYPE as u8;
const ACE_DENIED: u8 = ACCESS_DENIED_ACE_TYPE as u8;

/// Outcome of [check_trust].
#[derive(Debug)]
pub(super) enum Trust {
    Trusted,
    /// The object must not be adopted, for the reason given.
    Untrusted(String),
}

/// Trusts the object only if its owner is this process's account and every ACE in its DACL
/// targets either that account or SYSTEM, matching the descriptor set at creation
/// (`O:<user-SID>D:P(A;;GA;;;SY)(A;;GA;;;<user-SID>)`). A missing DACL (full access for everyone)
/// and any ACE type other than plain allow/deny are rejected.
///
/// `handle` needs the `READ_CONTROL` right.
pub(super) fn check_trust(handle: HANDLE) -> Result<Trust, JobObjectError> {
    let accounts = TrustedAccounts::current()?;
    let security = OwnerAndDacl::read(handle)?;
    security.check(&accounts)
}

fn sys_err(what: &str, e: windows::core::Error) -> JobObjectError {
    JobObjectError(format!("{what}: {e}"))
}

/// The only two accounts allowed to own the job or appear in its DACL: the account this process
/// runs as and SYSTEM. SIDs are kept as raw bytes.
struct TrustedAccounts {
    current_user: Vec<u8>,
    system: Vec<u8>,
}

impl TrustedAccounts {
    fn current() -> Result<Self, JobObjectError> {
        Ok(Self {
            current_user: current_user_sid_bytes()
                .map_err(|e| sys_err("reading current user SID", e))?,
            system: system_sid().map_err(|e| sys_err("building SYSTEM SID", e))?,
        })
    }

    fn is_current_user(&self, sid: PSID) -> bool {
        same_sid(sid, &self.current_user)
    }

    fn is_trusted(&self, sid: PSID) -> bool {
        self.is_current_user(sid) || same_sid(sid, &self.system)
    }
}

/// Whether `sid` is the SID in `expected`. It reads the length from each SID itself, so only
/// pointers are needed.
fn same_sid(sid: PSID, expected: &[u8]) -> bool {
    unsafe { EqualSid(sid, PSID(expected.as_ptr() as *mut _)) }.is_ok()
}

/// Owner and DACL of a kernel object. They point into the descriptor that Windows allocated for
/// the caller, which is freed together with this value, so they must not outlive it.
struct OwnerAndDacl {
    owner: PSID,
    dacl: *mut ACL,
    _descriptor: LocalMemory,
}

impl OwnerAndDacl {
    /// Asks Windows for the owner and the DACL of `handle`. Failing to read them is an error, not
    /// a rejection: the job cannot be judged.
    fn read(handle: HANDLE) -> Result<Self, JobObjectError> {
        let mut owner = PSID::default();
        let mut dacl: *mut ACL = std::ptr::null_mut();
        let mut descriptor = PSECURITY_DESCRIPTOR::default();
        let status = unsafe {
            GetSecurityInfo(
                handle,
                SE_KERNEL_OBJECT,
                OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
                Some(&mut owner),
                None,
                Some(&mut dacl),
                None,
                Some(&mut descriptor),
            )
        };
        if status != ERROR_SUCCESS {
            return Err(JobObjectError(format!(
                "reading JobObject security info: {}",
                windows::core::Error::from(status.to_hresult())
            )));
        }
        // `GetSecurityInfo` allocates the descriptor for the caller, who has to free it with
        // `LocalFree`; without that it would leak on every call. `LocalMemory` does it on drop.
        //
        // Safety: the descriptor was just allocated for the caller, and nothing else frees it.
        let _descriptor = unsafe { LocalMemory::take(descriptor.0) };
        Ok(Self {
            owner,
            dacl,
            _descriptor,
        })
    }

    fn check(&self, accounts: &TrustedAccounts) -> Result<Trust, JobObjectError> {
        // Job must be owned by this process's account.
        if self.owner.0.is_null() || !accounts.is_current_user(self.owner) {
            return Ok(Trust::Untrusted(
                "owner is not the current user".to_string(),
            ));
        }
        // A null DACL means everyone has full access to the job.
        if self.dacl.is_null() {
            return Ok(Trust::Untrusted("missing DACL".to_string()));
        }
        self.check_entries(accounts)
    }

    /// Every entry (ACE), allow or deny, must name a trusted account. The rights it grants are not
    /// compared: any entry for another account is a squatting indicator. The DACL must not be null.
    fn check_entries(&self, accounts: &TrustedAccounts) -> Result<Trust, JobObjectError> {
        let mut info = ACL_SIZE_INFORMATION::default();
        unsafe {
            GetAclInformation(
                self.dacl,
                (&raw mut info).cast(),
                size_of_val(&info) as u32,
                AclSizeInformation,
            )
        }
        .map_err(|e| sys_err("reading DACL information", e))?;

        for index in 0..info.AceCount {
            // Pointer to the entry inside the DACL's memory.
            let mut ace: *mut core::ffi::c_void = std::ptr::null_mut();
            unsafe { GetAce(self.dacl, index, &mut ace) }.map_err(|e| sys_err("reading ACE", e))?;
            // The account this entry applies to; `None` for entry types that are not parsed.
            let Some(trustee) = (unsafe { trustee_sid(ace) }) else {
                return Ok(Trust::Untrusted(format!(
                    "ACE {index} is neither an allow nor a deny ACE"
                )));
            };
            if !accounts.is_trusted(trustee) {
                return Ok(Trust::Untrusted(format!(
                    "ACE {index} targets an unexpected SID"
                )));
            }
        }
        Ok(Trust::Trusted)
    }
}

/// Returns the SID of the account an ACE applies to, or `None` if it is not a plain allow or
/// deny ACE (the only layouts handled here).
///
/// The SID is obtained with a pointer to its start inside the ACE:
/// ```text
///    byte 0                          byte 4         byte 8
///    ┌───────────────────────────────┬──────────────┬────────────────────────────┐
///    │ header (type, flags, size)    │ access mask  │ SID ... (variable length)  │
///    └───────────────────────────────┴──────────────┴────────────────────────────┘
///                                                    ▲
///                                                    └── SidStart
/// ```
///
/// # Safety
/// `ace` must be null or a pointer returned by `GetAce` for an ACL that is still alive.
unsafe fn trustee_sid(ace: *mut core::ffi::c_void) -> Option<PSID> {
    if ace.is_null() {
        return None;
    }
    // Every ACE starts with a header that says what kind of ACE it is.
    let ace_type = unsafe { (*(ace as *const ACE_HEADER)).AceType };
    let sid_start = match ace_type {
        ACE_ALLOWED => unsafe { &raw mut (*(ace as *mut ACCESS_ALLOWED_ACE)).SidStart },
        ACE_DENIED => unsafe { &raw mut (*(ace as *mut ACCESS_DENIED_ACE)).SidStart },
        _ => return None,
    };
    Some(PSID(sid_start.cast()))
}

/// Returns the binary SID of the `SYSTEM` account. Windows writes it into a buffer of the maximum
/// SID size, which is then cut to the length the SID actually has.
fn system_sid() -> windows::core::Result<Vec<u8>> {
    let mut buf = vec![0u8; SECURITY_MAX_SID_SIZE as usize];
    let mut size = buf.len() as u32;
    unsafe {
        CreateWellKnownSid(
            WinLocalSystemSid,
            None,
            Some(PSID(buf.as_mut_ptr().cast())),
            &mut size,
        )?
    };
    buf.truncate(size as usize);
    Ok(buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Lays out an ACE the way `GetAce` returns it: header (type, flags, size), access mask, SID.
    /// The buffer is `u64`s to keep it aligned.
    fn build_ace(ace_type: u8, sid: &[u8]) -> Vec<u64> {
        let size = 8 + sid.len();
        let mut bytes = vec![0u8; size];
        bytes[0] = ace_type;
        // this size is not required for the tests but added for fidelity
        bytes[2..4].copy_from_slice(&(size as u16).to_le_bytes());
        bytes[8..].copy_from_slice(sid);
        // A `Vec<u8>` is only 1-byte aligned, but `trustee_sid` reads the ACE through structs that
        // need 4-byte alignment, as the ACEs of a real ACL have. A `Vec<u64>` is 8-byte aligned;
        // it gets enough words to hold `size` bytes, rounded up.
        let mut buf = vec![0u64; size.div_ceil(8)];
        unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), buf.as_mut_ptr() as *mut u8, size);
        }
        buf
    }

    #[test]
    fn test_trustee_sid_returns_sid_for_allow_and_deny_aces() {
        let sid = system_sid().unwrap();
        for ace_type in [ACE_ALLOWED, ACE_DENIED] {
            let mut ace = build_ace(ace_type, &sid);
            let found = unsafe { trustee_sid(ace.as_mut_ptr().cast()) }
                .unwrap_or_else(|| panic!("ACE type {ace_type} should be supported"));
            assert!(unsafe { EqualSid(found, PSID(sid.as_ptr() as *mut _)) }.is_ok());
        }
    }

    #[test]
    fn test_trustee_sid_rejects_null_pointer() {
        assert!(unsafe { trustee_sid(std::ptr::null_mut()) }.is_none());
    }

    #[test]
    fn test_trustee_sid_rejects_other_ace_types() {
        let sid = system_sid().unwrap();
        // 2: system audit, 5: access allowed object, 9: access allowed callback.
        for ace_type in [2u8, 5, 9] {
            let mut ace = build_ace(ace_type, &sid);
            assert!(unsafe { trustee_sid(ace.as_mut_ptr().cast()) }.is_none());
        }
    }
}
