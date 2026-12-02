//! Test support for the "directory pre-seeded by an unprivileged user" scenario (NR-656749).
//!
//! Any local user can create `C:\ProgramData\New Relic\...` before Agent Control is installed and
//! then owns it, with the right to rewrite its DACL at any time. Everything under that tree is
//! later trusted by SYSTEM services, so each directory Agent Control manages must end up owned by
//! Administrators with a DACL that grants nobody else access, no matter who created it first.
//!
//! These helpers need an elevated process (CI runners are; locally use an Administrator shell).
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::process::Command;
use std::{ffi, mem, ptr};
use windows::Win32::Security::Authorization::{GetNamedSecurityInfoW, SE_FILE_OBJECT};
use windows::Win32::Security::{
    ACCESS_ALLOWED_ACE, ACL, ACL_SIZE_INFORMATION, AclSizeInformation, CreateWellKnownSid,
    DACL_SECURITY_INFORMATION, EqualSid, GetAce, GetAclInformation, OWNER_SECURITY_INFORMATION,
    PSECURITY_DESCRIPTOR, PSID, SECURITY_MAX_SID_SIZE, WinBuiltinAdministratorsSid,
};
use windows::core::PCWSTR;

/// SID of `BUILTIN\Users`, standing in for the unprivileged attacker (`icacls` accepts `*SID`).
const USERS_SID: &str = "*S-1-5-32-545";

fn icacls(path: &Path, args: &[&str]) {
    let output = Command::new("icacls")
        .arg(path)
        .args(args)
        .output()
        .expect("icacls should be runnable");
    assert!(
        output.status.success(),
        "icacls {} {args:?} failed: {}{}",
        path.display(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}

/// Creates `path` (and parents) the way an ordinary user would have before the installation: owned
/// by `BUILTIN\Users` with Full Control for them, plus Administrators so a later install proceeds
/// normally (the attacker's PoC does the same). Inheritable, so children created inside are
/// attacker-controlled as well.
pub fn preseed_as_unprivileged_user(path: &Path) {
    std::fs::create_dir_all(path).expect("pre-seeding the directory should succeed");
    icacls(path, &["/setowner", USERS_SID]);
    icacls(path, &["/grant", &format!("{USERS_SID}:(OI)(CI)F")]);
    icacls(path, &["/grant", "*S-1-5-32-544:(OI)(CI)F"]);
}

/// Creates a file with `content` that the unprivileged user owns, as one it planted itself.
pub fn plant_file_as_unprivileged_user(path: &Path, content: &str) {
    std::fs::write(path, content).expect("planting the file should succeed");
    icacls(path, &["/setowner", USERS_SID]);
    icacls(path, &["/grant", &format!("{USERS_SID}:F")]);
}

/// Makes the unprivileged user own `path` (a file or a directory) again.
pub fn hand_to_unprivileged_user(path: &Path) {
    icacls(path, &["/setowner", USERS_SID]);
    icacls(path, &["/grant", &format!("{USERS_SID}:(OI)(CI)F")]);
}

/// Output of `icacls <path>`: owner-independent view of who has which access.
pub fn icacls_listing(path: &Path) -> String {
    let output = Command::new("icacls")
        .arg(path)
        .output()
        .expect("icacls should be runnable");
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// Asserts `path` is owned by `BUILTIN\Administrators` and that every ACE in its DACL belongs to
/// Administrators: nobody else can read, write or re-grant themselves access.
#[track_caller]
pub fn assert_owned_by_and_exclusive_to_administrators(path: &Path) {
    let mut admin_sid_size = SECURITY_MAX_SID_SIZE;
    let mut admin_sid: Vec<u8> = vec![0; admin_sid_size as usize];
    let path_wstr: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();

    unsafe {
        CreateWellKnownSid(
            WinBuiltinAdministratorsSid,
            None,
            Some(PSID(admin_sid.as_mut_ptr() as *mut ffi::c_void)),
            &mut admin_sid_size,
        )
        .expect("failed to create administrator SID");
        let admin = PSID(admin_sid.as_mut_ptr() as *mut ffi::c_void);

        let mut owner = PSID::default();
        let mut dacl: *mut ACL = ptr::null_mut();
        let mut descriptor = PSECURITY_DESCRIPTOR::default();
        GetNamedSecurityInfoW(
            PCWSTR(path_wstr.as_ptr()),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            Some(&mut owner),
            None,
            Some(&mut dacl),
            None,
            &mut descriptor,
        )
        .ok()
        .expect("failed to read owner and DACL");

        assert!(
            EqualSid(owner, admin).is_ok(),
            "{} must be owned by BUILTIN\\Administrators, otherwise its owner can rewrite the DACL at will",
            path.display()
        );
        assert!(
            !dacl.is_null(),
            "{} has a NULL DACL (grants everyone)",
            path.display()
        );

        let mut info: ACL_SIZE_INFORMATION = mem::zeroed();
        GetAclInformation(
            dacl,
            &mut info as *mut _ as *mut _,
            mem::size_of::<ACL_SIZE_INFORMATION>() as u32,
            AclSizeInformation,
        )
        .expect("failed to read ACL information");
        assert!(info.AceCount > 0, "{} has an empty DACL", path.display());

        for i in 0..info.AceCount {
            let mut ace_ptr: *mut ffi::c_void = ptr::null_mut();
            GetAce(dacl, i, &mut ace_ptr).expect("failed to get ACE");
            let ace = ptr::NonNull::new(ace_ptr as *mut ACCESS_ALLOWED_ACE)
                .expect("ACE pointer should not be null");
            let ace = &*ace.as_ptr();
            let sid = PSID(&ace.SidStart as *const u32 as *mut ffi::c_void);
            assert!(
                EqualSid(sid, admin).is_ok(),
                "{} grants access (ACE #{i}, type {}, mask {:#x}) to a principal other than Administrators",
                path.display(),
                ace.Header.AceType,
                ace.Mask
            );
        }
    }
}
