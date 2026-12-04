//! Reads owners and access control lists from a real Windows file system.
use super::{AllowRule, Entry, EntryKind, FileSystem};
use std::{
    ffi::OsStr,
    io,
    os::windows::{ffi::OsStrExt, fs::MetadataExt},
    path::{Path, PathBuf},
};
use windows::{
    Win32::{
        Foundation::{HLOCAL, LocalFree},
        Security::{
            ACCESS_ALLOWED_ACE, ACE_HEADER, ACL,
            Authorization::{ConvertSidToStringSidW, GetNamedSecurityInfoW, SE_FILE_OBJECT},
            DACL_SECURITY_INFORMATION, GetAce, LookupAccountSidW, OWNER_SECURITY_INFORMATION,
            PSECURITY_DESCRIPTOR, PSID, SID_NAME_USE,
        },
    },
    core::{PCWSTR, PWSTR},
};

const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
const ACCESS_ALLOWED_ACE_TYPE: u8 = 0;
const ACCESS_ALLOWED_CALLBACK_ACE_TYPE: u8 = 9;
const INHERIT_ONLY_ACE: u8 = 0x08;
const INHERITED_ACE: u8 = 0x10;

pub struct WindowsFileSystem;

impl FileSystem for WindowsFileSystem {
    fn exists(&self, path: &Path) -> bool {
        // Does not follow links, so that a dangling one is still found and rejected.
        std::fs::symlink_metadata(path).is_ok()
    }

    fn entry(&self, path: &Path) -> io::Result<Entry> {
        let metadata = std::fs::symlink_metadata(path)?;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            // Never follow links: report them without reading what they point to.
            return Ok(Entry {
                kind: EntryKind::Link,
                owner: String::new(),
                allow_rules: Vec::new(),
                everyone_allowed: false,
            });
        }
        let kind = if metadata.is_dir() {
            EntryKind::Directory
        } else {
            EntryKind::File
        };
        let security = read_security(path)?;
        Ok(Entry {
            kind,
            owner: security.owner,
            allow_rules: security.allow_rules,
            everyone_allowed: security.everyone_allowed,
        })
    }

    fn children(&self, path: &Path) -> io::Result<Vec<PathBuf>> {
        std::fs::read_dir(path)?
            .map(|child| child.map(|child| child.path()))
            .collect()
    }

    fn principal_name(&self, sid: &str) -> String {
        lookup_account_name(sid).unwrap_or_else(|| sid.to_string())
    }
}

struct Security {
    owner: String,
    allow_rules: Vec<AllowRule>,
    everyone_allowed: bool,
}

/// Frees the security descriptor `GetNamedSecurityInfoW` allocates, which the owner and the DACL
/// point into.
struct Descriptor(PSECURITY_DESCRIPTOR);

impl Drop for Descriptor {
    fn drop(&mut self) {
        // SAFETY: the descriptor was allocated by `GetNamedSecurityInfoW`, to be freed with
        // `LocalFree`, and nothing refers to it after the owner and rules have been copied out.
        unsafe {
            LocalFree(Some(HLOCAL(self.0.0)));
        }
    }
}

fn read_security(path: &Path) -> io::Result<Security> {
    let wide_path = to_wide(path.as_os_str());
    let mut owner = PSID::default();
    let mut dacl: *mut ACL = std::ptr::null_mut();
    let mut descriptor = PSECURITY_DESCRIPTOR::default();

    // SAFETY: `wide_path` is NUL-terminated and the out pointers are valid for writes.
    let status = unsafe {
        GetNamedSecurityInfoW(
            PCWSTR(wide_path.as_ptr()),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            Some(&mut owner),
            None,
            Some(&mut dacl),
            None,
            &mut descriptor,
        )
    };
    if status.0 != 0 {
        return Err(io::Error::from_raw_os_error(status.0 as i32));
    }
    let _descriptor = Descriptor(descriptor);

    if owner.0.is_null() {
        return Err(io::Error::other("it has no owner"));
    }
    // SAFETY: `owner` points into the descriptor, which is alive until the end of the function.
    let owner = unsafe { sid_to_string(owner) }?;

    if dacl.is_null() {
        return Ok(Security {
            owner,
            allow_rules: Vec::new(),
            everyone_allowed: true,
        });
    }
    // SAFETY: `dacl` points into the descriptor, which is alive until the end of the function.
    let allow_rules = unsafe { read_allow_rules(dacl) }?;
    Ok(Security {
        owner,
        allow_rules,
        everyone_allowed: false,
    })
}

/// # Safety
/// `dacl` must point to a valid ACL.
unsafe fn read_allow_rules(dacl: *const ACL) -> io::Result<Vec<AllowRule>> {
    // SAFETY: guaranteed by the caller.
    let count = u32::from(unsafe { (*dacl).AceCount });
    let mut rules = Vec::new();
    for index in 0..count {
        let mut ace: *mut core::ffi::c_void = std::ptr::null_mut();
        // SAFETY: `index` is lower than the number of entries of the ACL.
        unsafe { GetAce(dacl, index, &mut ace) }.map_err(io::Error::other)?;
        // SAFETY: every ACE starts with its header.
        let header = unsafe { *(ace as *const ACE_HEADER) };
        // Deny, audit and the like grant nothing. The callback variant has the same layout.
        if header.AceType != ACCESS_ALLOWED_ACE_TYPE
            && header.AceType != ACCESS_ALLOWED_CALLBACK_ACE_TYPE
        {
            continue;
        }
        let ace = ace as *const ACCESS_ALLOWED_ACE;
        // SAFETY: the SID of an allowed ACE starts at `SidStart`.
        let sid = unsafe { sid_to_string(PSID(std::ptr::addr_of!((*ace).SidStart) as *mut _)) }?;
        rules.push(AllowRule {
            sid,
            // SAFETY: as above.
            rights: unsafe { (*ace).Mask },
            inherited: header.AceFlags & INHERITED_ACE != 0,
            inherit_only: header.AceFlags & INHERIT_ONLY_ACE != 0,
        });
    }
    Ok(rules)
}

/// # Safety
/// `sid` must point to a valid SID.
unsafe fn sid_to_string(sid: PSID) -> io::Result<String> {
    let mut text = PWSTR::null();
    // SAFETY: guaranteed by the caller.
    unsafe { ConvertSidToStringSidW(sid, &mut text) }.map_err(io::Error::other)?;
    // SAFETY: `text` was allocated by the call above, to be freed with `LocalFree`.
    let converted = unsafe { text.to_string() };
    unsafe { LocalFree(Some(HLOCAL(text.0 as *mut _))) };
    converted.map_err(io::Error::other)
}

fn lookup_account_name(sid: &str) -> Option<String> {
    let wide_sid = to_wide(OsStr::new(sid));
    let mut psid = PSID::default();
    // SAFETY: `wide_sid` is NUL-terminated.
    unsafe {
        windows::Win32::Security::Authorization::ConvertStringSidToSidW(
            PCWSTR(wide_sid.as_ptr()),
            &mut psid,
        )
    }
    .ok()?;

    let mut name = vec![0u16; 256];
    let mut domain = vec![0u16; 256];
    let mut name_len = name.len() as u32;
    let mut domain_len = domain.len() as u32;
    let mut sid_use = SID_NAME_USE::default();
    // SAFETY: the buffers are valid for the lengths given, `psid` was just converted.
    let looked_up = unsafe {
        LookupAccountSidW(
            PCWSTR::null(),
            psid,
            Some(PWSTR(name.as_mut_ptr())),
            &mut name_len,
            Some(PWSTR(domain.as_mut_ptr())),
            &mut domain_len,
            &mut sid_use,
        )
    };
    // SAFETY: `psid` was allocated by `ConvertStringSidToSidW`.
    unsafe { LocalFree(Some(HLOCAL(psid.0))) };
    looked_up.ok()?;

    let name = String::from_utf16_lossy(&name[..name_len as usize]);
    let domain = String::from_utf16_lossy(&domain[..domain_len as usize]);
    Some(if domain.is_empty() {
        name
    } else {
        format!("{domain}\\{name}")
    })
}

fn to_wide(value: &OsStr) -> Vec<u16> {
    value.encode_wide().chain(std::iter::once(0)).collect()
}
