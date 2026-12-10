//! Reads who owns a file or directory and who can access it, without modifying anything.
use std::{
    ffi::OsStr,
    io,
    os::windows::{ffi::OsStrExt, fs::MetadataExt},
    path::Path,
    ptr::NonNull,
};
use windows::{
    Win32::{
        Foundation::HLOCAL,
        Security::{
            ACCESS_ALLOWED_ACE, ACE_HEADER, ACL,
            Authorization::{ConvertStringSidToSidW, GetNamedSecurityInfoW, SE_FILE_OBJECT},
            DACL_SECURITY_INFORMATION, GetAce, INHERIT_ONLY_ACE, INHERITED_ACE, LookupAccountSidW,
            OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, SID_NAME_USE,
        },
        Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT,
        System::SystemServices::{ACCESS_ALLOWED_ACE_TYPE, ACCESS_ALLOWED_CALLBACK_ACE_TYPE},
    },
    core::{Owned, PCWSTR, PWSTR},
};
use windows_sid::sid_to_string;

/// An access-allowed rule of a discretionary access control list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AllowRule {
    /// String form of the SID the rule grants access to, e.g. `S-1-5-18`.
    pub sid: String,
    /// Access mask granted.
    pub rights: u32,
    /// Rule inherited from the parent directory, not set on the object itself.
    pub inherited: bool,
    /// Rule that only applies to children, not to the object itself.
    pub inherit_only: bool,
}

/// The discretionary access control list of an object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Acl {
    /// The object has no DACL, which grants everyone full access.
    Missing,
    /// The rules of its DACL that allow access.
    Rules(Vec<AllowRule>),
}

/// Owner and permissions of a file or directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Security {
    /// String form of the owner's SID.
    pub owner: String,
    /// Who can access it.
    pub acl: Acl,
}

/// What exists at a path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Entry {
    /// A symbolic link, junction or any other reparse point. Never followed, so what it points to
    /// is not read: it does not matter who owns it.
    Link,
    /// A regular file.
    File(Security),
    /// A directory.
    Directory(Security),
}

/// Reads owners and access control lists.
pub trait PermissionInspector {
    /// Owner and permissions of `path`, without following links. Fails with
    /// [`io::ErrorKind::NotFound`] if it does not exist.
    fn entry(&self, path: &Path) -> io::Result<Entry>;

    /// Human-readable name of a principal, e.g. `CORP\jsmith`. Falls back to the SID.
    fn principal_name(&self, sid: &str) -> String;
}

/// [`PermissionInspector`] backed by the Windows security API.
pub struct PermissionInspectorFs;

impl PermissionInspector for PermissionInspectorFs {
    fn entry(&self, path: &Path) -> io::Result<Entry> {
        let metadata = std::fs::symlink_metadata(path)?;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
            // Never follow links: report them without reading what they point to.
            return Ok(Entry::Link);
        }
        let security = read_security(path)?;
        Ok(if metadata.is_dir() {
            Entry::Directory(security)
        } else {
            Entry::File(security)
        })
    }

    fn principal_name(&self, sid: &str) -> String {
        lookup_account_name(sid).unwrap_or_else(|| sid.to_string())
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
    // The owner and the DACL point into the descriptor, which lives until the end of the function.
    // Take ownership before checking the status: if the call failed and left the pointer null,
    // dropping it does nothing, so every return path releases whatever was allocated.
    // SAFETY: the descriptor was allocated by the call above, to be freed with `LocalFree`.
    let _descriptor = unsafe { Owned::new(HLOCAL(descriptor.0)) };
    if status.0 != 0 {
        return Err(io::Error::from_raw_os_error(status.0 as i32));
    }

    if owner.is_invalid() {
        return Err(io::Error::other("it has no owner"));
    }
    // SAFETY: `owner` points into the descriptor, which is alive until the end of the function.
    let owner_text = unsafe { sid_to_string(owner) }.map_err(io::Error::other)?;

    if dacl.is_null() {
        return Ok(Security {
            owner: owner_text,
            acl: Acl::Missing,
        });
    }
    // SAFETY: `dacl` points into the descriptor, which is alive until the end of the function.
    let allow_rules = unsafe { read_allow_rules(dacl) }?;
    Ok(Security {
        owner: owner_text,
        acl: Acl::Rules(allow_rules),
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
        // `GetAce` reports success with a pointer into the ACL; fail closed if it did not.
        let ace = NonNull::new(ace)
            .ok_or_else(|| io::Error::other("an access control entry could not be read"))?;
        // SAFETY: `ace` points to an entry of the ACL, which starts with its header.
        let header = unsafe { ace.cast::<ACE_HEADER>().read() };
        // Deny, audit and the like grant nothing. The callback variant has the same layout.
        let ace_type = u32::from(header.AceType);
        if ace_type != ACCESS_ALLOWED_ACE_TYPE && ace_type != ACCESS_ALLOWED_CALLBACK_ACE_TYPE {
            continue;
        }
        let ace_flags = u32::from(header.AceFlags);
        let ace = ace.cast::<ACCESS_ALLOWED_ACE>().as_ptr();
        // SAFETY: `ace` is not null and, being an allowed ACE, has the layout of
        // `ACCESS_ALLOWED_ACE`, whose SID starts at `SidStart`.
        let psid = PSID(unsafe { std::ptr::addr_of!((*ace).SidStart) } as *mut _);
        // SAFETY: as above.
        let sid = unsafe { sid_to_string(psid) }.map_err(io::Error::other)?;
        rules.push(AllowRule {
            sid,
            // SAFETY: as above.
            rights: unsafe { (*ace).Mask },
            inherited: ace_flags & INHERITED_ACE.0 != 0,
            inherit_only: ace_flags & INHERIT_ONLY_ACE.0 != 0,
        });
    }
    Ok(rules)
}

fn lookup_account_name(sid: &str) -> Option<String> {
    let wide_sid = to_wide(OsStr::new(sid));
    let mut psid = PSID::default();
    // SAFETY: `wide_sid` is NUL-terminated.
    let converted = unsafe { ConvertStringSidToSidW(PCWSTR(wide_sid.as_ptr()), &mut psid) };
    // SAFETY: `psid` was allocated by the call above, to be freed with `LocalFree`.
    let _psid = unsafe { Owned::new(HLOCAL(psid.0)) };
    converted.ok()?;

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_junction_is_a_link_and_is_not_followed() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target");
        let junction = dir.path().join("junction");
        std::fs::create_dir(&target).unwrap();
        let created = std::process::Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .arg(&junction)
            .arg(&target)
            .output()
            .unwrap();
        assert!(created.status.success(), "could not create the junction");
        assert_eq!(PermissionInspectorFs.entry(&junction).unwrap(), Entry::Link);
        assert!(matches!(
            PermissionInspectorFs.entry(&target).unwrap(),
            Entry::Directory(_)
        ));
    }

    #[test]
    fn the_owner_of_a_new_directory_is_read() {
        let dir = tempfile::tempdir().unwrap();
        let entry = PermissionInspectorFs.entry(dir.path()).unwrap();
        let Entry::Directory(security) = entry else {
            panic!("expected a directory, got {entry:?}");
        };
        assert!(security.owner.starts_with("S-1-"));
    }
}
