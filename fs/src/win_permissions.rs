use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::{ffi, fmt, fs, io, mem, ptr};
use tracing::{debug, info, trace, warn};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_NOT_ALL_ASSIGNED, GetLastError, HANDLE, HLOCAL, LUID, LocalFree,
};
use windows::Win32::Security::Authorization::{
    EXPLICIT_ACCESS_W, GetNamedSecurityInfoW, GetSecurityInfo, SE_FILE_OBJECT, SET_ACCESS,
    SetEntriesInAclW, SetNamedSecurityInfoW, TRUSTEE_IS_SID, TRUSTEE_W,
};
use windows::Win32::Security::{
    ACCESS_ALLOWED_ACE, ACL, ACL_SIZE_INFORMATION, AclSizeInformation, AdjustTokenPrivileges,
    CONTAINER_INHERIT_ACE, CreateWellKnownSid, DACL_SECURITY_INFORMATION, EqualSid, GetAce,
    GetAclInformation, LUID_AND_ATTRIBUTES, LookupPrivilegeValueW, OBJECT_INHERIT_ACE,
    OWNER_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID,
    SE_BACKUP_NAME, SE_PRIVILEGE_ENABLED, SE_RESTORE_NAME, SE_TAKE_OWNERSHIP_NAME,
    SECURITY_MAX_SID_SIZE, TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES, TOKEN_QUERY,
    WELL_KNOWN_SID_TYPE, WinBuiltinAdministratorsSid, WinLocalSystemSid,
};
use windows::Win32::Storage::FileSystem::{
    DELETE, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_DELETE_ON_CLOSE,
    FILE_FLAG_OPEN_REPARSE_POINT, FILE_GENERIC_EXECUTE, FILE_GENERIC_READ, FILE_GENERIC_WRITE,
    READ_CONTROL,
};
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows::core::{PCWSTR, PWSTR};

fn get_well_known_sid(kind: WELL_KNOWN_SID_TYPE) -> io::Result<Vec<u8>> {
    let mut sid_size = SECURITY_MAX_SID_SIZE;
    let mut sid: Vec<u8> = vec![0; sid_size as usize];

    unsafe {
        // We define the buffer with the right size to be retrieved avoiding an error 122 (ERROR_INSUFICIENT_BUFFER)
        CreateWellKnownSid(
            kind,
            None,
            Some(PSID(sid.as_mut_ptr() as *mut ffi::c_void)),
            &mut sid_size,
        )
        .map_err(|e| io::Error::other(format!("failed to create well-known SID: {e}")))?;
    }

    Ok(sid)
}

fn get_administrator_sid() -> io::Result<Vec<u8>> {
    get_well_known_sid(WinBuiltinAdministratorsSid)
        .map_err(|e| io::Error::other(format!("failed to create administrator SID: {e}")))
}

fn get_system_sid() -> io::Result<Vec<u8>> {
    get_well_known_sid(WinLocalSystemSid)
        .map_err(|e| io::Error::other(format!("failed to create SYSTEM SID: {e}")))
}

fn enable_privilege(name: PCWSTR) -> io::Result<()> {
    unsafe {
        let mut token = HANDLE::default();
        OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY,
            &mut token,
        )
        .map_err(|e| io::Error::other(format!("failed to open the process token: {e}")))?;

        let result = (|| {
            let mut luid = LUID::default();
            LookupPrivilegeValueW(PCWSTR::null(), name, &mut luid)
                .map_err(|e| io::Error::other(format!("failed to look up privilege: {e}")))?;
            let privileges = TOKEN_PRIVILEGES {
                PrivilegeCount: 1,
                Privileges: [LUID_AND_ATTRIBUTES {
                    Luid: luid,
                    Attributes: SE_PRIVILEGE_ENABLED,
                }],
            };
            AdjustTokenPrivileges(token, false, Some(&privileges), 0, None, None)
                .map_err(|e| io::Error::other(format!("failed to adjust privileges: {e}")))?;
            // AdjustTokenPrivileges succeeds even if the token does not hold the privilege.
            if GetLastError() == ERROR_NOT_ALL_ASSIGNED {
                return Err(io::Error::other(
                    "the process token does not hold the privilege",
                ));
            }
            Ok(())
        })();
        let _ = CloseHandle(token);
        result
    }
}

/// Enables, once per process, the privileges needed to take ownership of a directory somebody
/// else owns and whose DACL grants Administrators nothing: `SeTakeOwnershipPrivilege` (grants
/// `WRITE_OWNER`), `SeRestorePrivilege` and `SeBackupPrivilege`. They are held, but disabled, by elevated Administrators
/// and by SYSTEM. Best-effort: if the token lacks them, setting the owner fails later with a clear
/// error.
fn enable_ownership_privileges() {
    static ENABLED: OnceLock<()> = OnceLock::new();
    ENABLED.get_or_init(|| {
        for (name, label) in [
            (SE_TAKE_OWNERSHIP_NAME, "SeTakeOwnershipPrivilege"),
            (SE_RESTORE_NAME, "SeRestorePrivilege"),
            // Lets us read the owner of, and delete, entries whose DACL denies Administrators.
            (SE_BACKUP_NAME, "SeBackupPrivilege"),
        ] {
            if let Err(err) = enable_privilege(name) {
                debug!(privilege = label, %err, "Could not enable privilege");
            }
        }
    });
}

/// Removes any other ACL from a file only granting
/// read, write, execute, and delete to Administrators. DELETE is needed so the same Administrator
/// that wrote the file can later remove it during filesystem reconciliation. Execute is needed so
/// executables placed under a managed directory (e.g. sub-agent assets) can be spawned and so
/// managed directories stay traversable.
///
/// The Administrators ACE is made inheritable (`OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE`) so
/// that files and subdirectories a sub-agent creates at runtime inside an AC-managed directory
/// (e.g. `newrelic-infra.log` under `NRIA_APP_DATA_DIR`) inherit this access. Without the inherit
/// flags, and with the DACL protected from parent inheritance below, such runtime-created files
/// would be created with an empty DACL and be inaccessible even to the Administrator/LocalSystem
/// process that created them ("Access is denied"). Inheritance keeps everything Administrators-only.
///
/// The owner is set to Administrators too: the owner of an object can always rewrite its DACL
/// (implicit `WRITE_DAC`), so a directory an ordinary user created before installation would stay
/// under that user's control even with an Administrators-only DACL (NR-656749).
pub(crate) fn set_file_permissions_for_administrator(path: &Path) -> io::Result<()> {
    // Conversion to UTF-16 format (native string representation in Windows OS)
    let path_wstr: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();

    let admin_sid = get_administrator_sid()
        .map_err(|e| io::Error::other(format!("failed to get administrator SID: {e}")))?;

    enable_ownership_privileges();
    // Owner first: once Administrators own the object, the DACL write below needs nothing else.
    // https://learn.microsoft.com/en-us/windows/win32/api/aclapi/nf-aclapi-setnamedsecurityinfow
    unsafe {
        SetNamedSecurityInfoW(
            PCWSTR(path_wstr.as_ptr()),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION,
            Some(PSID(admin_sid.as_ptr() as *mut ffi::c_void)),
            None,
            None,
            None,
        )
        .ok()
        .map_err(|e| io::Error::other(format!("failed to set owner to Administrators: {e}")))?;
    }

    // Define the trustee (windows ACL entity) with the current user SID
    let trustee = TRUSTEE_W {
        TrusteeForm: TRUSTEE_IS_SID,
        ptstrName: PWSTR(admin_sid.as_ptr() as *mut u16),
        ..Default::default()
    };

    // Define the access entry to allow read, write, and delete for the trustee.
    // The ACE is inheritable (`OBJECT_INHERIT_ACE` | `CONTAINER_INHERIT_ACE`) so child files and
    // subdirectories created later at runtime inherit Administrators access. On a leaf file these
    // inheritance flags are a no-op (Windows strips them); on a directory they are what lets a
    // sub-agent manipulate the assets it creates inside AC-managed directories.
    //
    // Rights are the already-mapped specific rights (`FILE_GENERIC_*`), not the `GENERIC_*` aliases.
    //
    // `FILE_GENERIC_EXECUTE` is included so that executables Agent Control places inside a managed
    // directory (notably the new binary the self-updater downloads and spawns for its dry-run verify)
    // inherit execute rights — and so the directory itself is traversable.
    //
    // Everything stays Administrators-only, so this is not a privilege widening.
    let access_entry = EXPLICIT_ACCESS_W {
        grfAccessPermissions: (FILE_GENERIC_READ
            | FILE_GENERIC_WRITE
            | FILE_GENERIC_EXECUTE
            | DELETE)
            .0,
        grfAccessMode: SET_ACCESS,
        grfInheritance: OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE,
        Trustee: trustee,
    };

    // Create a new ACL with the access entry
    let mut acl: *mut ACL = ptr::null_mut();
    unsafe {
        // https://learn.microsoft.com/en-us/windows/win32/api/aclapi/nf-aclapi-setentriesinaclw
        // creates a new ACL by merging new ACL into the AC provided in the 2nd parameter.
        // We pass None because we overwrite the old ACL
        SetEntriesInAclW(Some(&[access_entry]), None, &mut acl)
            .ok()
            .map_err(|e| io::Error::other(format!("failed to set entries in ACL: {e}")))?;

        // https://learn.microsoft.com/en-us/windows/win32/api/aclapi/nf-aclapi-setnamedsecurityinfow
        // Set the security descriptor with the new ACL.
        // PROTECTED_DACL_SECURITY_INFORMATION is removing inheritance so the ACL will only
        // apply to administrators.
        SetNamedSecurityInfoW(
            PCWSTR(path_wstr.as_ptr()),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            None,
            None,
            Some(acl as *const ACL),
            None,
        )
        .ok()
        .map_err(|e| io::Error::other(format!("failed to set security descriptor: {e}")))?;

        trace!(path = %path.display(), "Applied Administrators-only DACL");
        Ok(())
    }
}

/// Whether the owner of `path` is Administrators or SYSTEM, read through a handle opened with
/// backup semantics so that a DACL denying Administrators (an attacker can create one on what they
/// own) cannot hide the owner. Never follows a reparse point.
fn owner_is_trusted(path: &Path) -> io::Result<bool> {
    enable_ownership_privileges();
    let file = fs::OpenOptions::new()
        .access_mode(READ_CONTROL.0)
        .share_mode(0x7) // FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE
        .custom_flags((FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT).0)
        .open(path)?;
    let (admin_sid, system_sid) = (get_administrator_sid()?, get_system_sid()?);
    unsafe {
        let mut owner = PSID::default();
        let mut descriptor = PSECURITY_DESCRIPTOR::default();
        GetSecurityInfo(
            HANDLE(file.as_raw_handle()),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION,
            Some(&mut owner),
            None,
            None,
            None,
            Some(&mut descriptor),
        )
        .ok()
        .map_err(|e| io::Error::other(format!("failed to read the owner: {e}")))?;
        let trusted = !owner.0.is_null()
            && [&admin_sid, &system_sid]
                .iter()
                .any(|sid| EqualSid(owner, PSID(sid.as_ptr() as *mut ffi::c_void)).is_ok());
        let _ = LocalFree(Some(HLOCAL(descriptor.0)));
        Ok(trusted)
    }
}

/// Deletes the file, empty directory or reparse point (the link itself, never its target) at
/// `path`, whatever its DACL says: `SeRestorePrivilege` grants `DELETE` when opening with backup
/// semantics.
fn delete_ignoring_permissions(path: &Path) -> io::Result<()> {
    enable_ownership_privileges();
    fs::OpenOptions::new()
        .access_mode(DELETE.0)
        .share_mode(0x7)
        .custom_flags(
            (FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_DELETE_ON_CLOSE)
                .0,
        )
        .open(path)
        .map(drop)
}

/// Makes sure the existing object at `path` is owned by and exclusive to Administrators, stamping
/// it only if it is not already: a conforming object is left untouched, so calling this before
/// every write does not keep rewriting (and re-propagating to children) a healthy tree.
pub(crate) fn ensure_administrator_permissions(path: &Path) -> io::Result<()> {
    if permissions_need_repair(path) {
        set_file_permissions_for_administrator(path)?;
    }
    Ok(())
}

/// True iff `ace` is an `Allow` ACE for `admin_sid` granting the full managed rights
/// (`FILE_GENERIC_READ | WRITE | EXECUTE | DELETE`, i.e. Modify) and, when `require_inheritable`
/// (the entry is a directory), inheritable (`OI|CI`). This is the policy that
/// `permissions_need_repair` scans a DACL for; the only FFI it performs is the SID comparison.
fn grants_managed_admin_access(
    ace: &ACCESS_ALLOWED_ACE,
    admin_sid: &[u8],
    require_inheritable: bool,
) -> bool {
    let expected_mask = (FILE_GENERIC_READ | FILE_GENERIC_WRITE | FILE_GENERIC_EXECUTE | DELETE).0;
    let required_inherit = (OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE).0 as u8;

    // ACCESS_ALLOWED_ACE_TYPE == 0; only `Allow` ACEs grant access.
    let is_allow = ace.Header.AceType == 0;
    // EqualSid returns Ok only when the SIDs match; Err is the normal "different principal" signal,
    // so a non-Administrators ACE simply fails this conjunct rather than being an error.
    let is_admin = unsafe {
        EqualSid(
            PSID(&ace.SidStart as *const u32 as *mut ffi::c_void),
            PSID(admin_sid.as_ptr() as *mut ffi::c_void),
        )
    }
    .is_ok();
    let has_rights = ace.Mask & expected_mask == expected_mask;
    let inheritable =
        !require_inheritable || ace.Header.AceFlags & required_inherit == required_inherit;

    is_allow && is_admin && has_rights && inheritable
}

/// Returns whether `path`'s DACL must be re-stamped by the recursive repair.
///
/// It needs repair unless it contains an `Allow` ACE for `BUILTIN\Administrators` whose mask includes
/// the full managed rights (`FILE_GENERIC_READ | WRITE | EXECUTE | DELETE`, i.e. Modify) and — for a
/// directory — is inheritable (`OI|CI`). This catches every state:
///   - an **empty** DACL (zero ACEs, denies everyone incl. SYSTEM);
///   - a **NULL** DACL (grants everyone) or an unreadable one;
///   - a **populated but insufficient** DACL, e.g. the old `Administrators:(R,W)` (mask `0x12019f`,
///     no `DELETE`) that leaves stored remote configs undeletable on decommission, or a
///     non-inheritable directory ACE (NR-601065).
///
/// A conforming entry returns `false`, so a healthy tree is not rewritten on every startup. Only the
/// entries that actually lack the managed access are repaired.
///
/// Caveat: this looks for *any* matching Administrators `Allow` ACE with a sufficient mask, without
/// regard to ACE order. It does not check whether an earlier `Deny` ACE in the same DACL would negate
/// that `Allow` at Windows' actual access-check time — so a DACL with e.g. `[Deny Administrators:
/// Delete][Allow Administrators: Modify]` would be reported as conforming even though delete is
/// effectively denied. Not currently reachable: every DACL this code writes fully replaces the
/// existing one (`SetEntriesInAclW` is called with no old ACL to merge), so
/// `set_file_permissions_for_administrator` can never itself leave behind a stray `Deny` ACE for this
/// function to misread. Noted here as a defense-in-depth gap in case a `Deny` ACE is ever introduced
/// by something other than this code path (e.g. third-party security tooling).
fn permissions_need_repair(path: &Path) -> bool {
    let (Ok(admin_sid), Ok(system_sid)) = (get_administrator_sid(), get_system_sid()) else {
        // Can't even build the SIDs to compare against; err on the side of repairing.
        return true;
    };

    let path_wstr: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();

    unsafe {
        let mut owner = PSID::default();
        let mut dacl: *mut ACL = ptr::null_mut();
        let mut security_descriptor = PSECURITY_DESCRIPTOR::default();
        if let Err(err) = GetNamedSecurityInfoW(
            PCWSTR(path_wstr.as_ptr()),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            Some(&mut owner),
            None,
            Some(&mut dacl),
            None,
            &mut security_descriptor,
        )
        .ok()
        {
            trace!(path = %path.display(), error = %err.message(), "Cannot read DACL, flagging permissions for repair");
            return true;
        }
        // The owner can rewrite the DACL at will, so anybody but Administrators or SYSTEM owning
        // the object defeats whatever the DACL says (NR-656749).
        let is_trusted = |sid: PSID| {
            [&admin_sid, &system_sid]
                .iter()
                .any(|trusted| EqualSid(sid, PSID(trusted.as_ptr() as *mut ffi::c_void)).is_ok())
        };
        if owner.0.is_null() || !is_trusted(owner) {
            trace!(path = %path.display(), "Owner is not Administrators or SYSTEM, flagging permissions for repair");
            return true;
        }
        if dacl.is_null() {
            // A NULL DACL grants everyone; re-stamp to lock it back down to Administrators-only.
            trace!(path = %path.display(), "NULL DACL (grants everyone), flagging permissions for repair");
            return true;
        }
        let mut acl_size_info: ACL_SIZE_INFORMATION = std::mem::zeroed();
        if let Err(err) = GetAclInformation(
            dacl,
            &mut acl_size_info as *mut _ as *mut _,
            mem::size_of::<ACL_SIZE_INFORMATION>() as u32,
            AclSizeInformation,
        ) {
            trace!(path = %path.display(), error = %err.message(), "Cannot read ACL info, flagging permissions for repair");
            return true;
        }

        // Conforming iff some `Allow` ACE already grants Administrators the full managed rights (and,
        // on a directory, is inheritable) — the policy lives in `grants_managed_admin_access`. If no
        // ACE qualifies (empty DACL, missing DELETE/execute, non-inheritable directory), repair.
        // The same scan also rejects any other principal being granted access (e.g. the `Users`
        // ACE a pre-seeded directory carries, inherited by everything planted inside it).
        let foreign_access = (0..acl_size_info.AceCount).any(|i| {
            let mut ace_ptr: *mut ffi::c_void = ptr::null_mut();
            if GetAce(dacl, i, &mut ace_ptr).is_err() {
                return true;
            }
            let Some(ace) = ptr::NonNull::new(ace_ptr as *mut ACCESS_ALLOWED_ACE) else {
                return true;
            };
            let ace = &*ace.as_ptr();
            match ace.Header.AceType {
                // ACCESS_ALLOWED_ACE_TYPE: grants access, so its principal must be trusted.
                0 => !is_trusted(PSID(&ace.SidStart as *const u32 as *mut ffi::c_void)),
                // ACCESS_DENIED_ACE_TYPE: only restricts, harmless.
                1 => false,
                // Anything else (object/callback/...) has a different layout: do not trust it.
                _ => true,
            }
        });
        if foreign_access {
            trace!(path = %path.display(), "DACL grants access to a principal other than Administrators or SYSTEM, flagging permissions for repair");
            return true;
        }

        let conforming = (0..acl_size_info.AceCount).any(|i| {
            let mut ace_ptr: *mut ffi::c_void = ptr::null_mut();
            if let Err(err) = GetAce(dacl, i, &mut ace_ptr) {
                trace!(path = %path.display(), index = i, error = %err.message(), "GetAce failed while scanning DACL, skipping this ACE");
                return false;
            }
            let Some(ace) = ptr::NonNull::new(ace_ptr as *mut ACCESS_ALLOWED_ACE) else {
                return false;
            };
            grants_managed_admin_access(&*ace.as_ptr(), &admin_sid, path.is_dir())
        });

        if !conforming {
            trace!(path = %path.display(), ace_count = acl_size_info.AceCount, "DACL lacks a conforming Administrators ACE (empty, or missing DELETE/execute/inheritance), flagging permissions for repair");
        }
        !conforming
    }
}

/// Outcome of a best-effort permissions repair walk: which entries it re-stamped and which it could
/// not fix.
///
/// The walk never aborts, so it always returns a report rather than a `Result`; `#[must_use]` keeps
/// the caller from silently dropping it. Call [`RepairReport::log`] to emit the outcome — that method
/// owns the "how to report" decision so callers don't hand-roll (and risk contradictory) log lines.
#[derive(Debug, Default)]
#[must_use]
pub struct RepairReport {
    repaired: Vec<PathBuf>,
    failed: Vec<(PathBuf, io::Error)>,
    /// Subset of `failed` that must stop Agent Control, see [`RepairReport::has_fatal_failures`].
    fatal: Vec<PathBuf>,
    /// Entries removed because their owner is not Administrators or SYSTEM.
    removed: Vec<PathBuf>,
}

impl RepairReport {
    /// Whether any entry could not be repaired. (Mainly for tests to assert a clean run.)
    pub fn has_failed(&self) -> bool {
        !self.failed.is_empty()
    }

    /// Whether something that must be trusted could not be made so: a directory that could not be
    /// taken over, or content owned by somebody else (or a link) that could not be removed. A
    /// directory that stays under somebody else's control lets them plant content that Agent
    /// Control's services later trust, so callers are expected to refuse to continue (NR-656749).
    /// A regular file that cannot be repaired is not as severe: a directory above it that is
    /// secured stops anybody else from reaching it.
    pub fn has_fatal_failures(&self) -> bool {
        !self.fatal.is_empty()
    }

    /// One `path: reason` entry per fatal failure, for error messages.
    pub fn fatal_failures(&self) -> String {
        self.failed
            .iter()
            .filter(|(path, _)| self.fatal.contains(path))
            .map(|(path, err)| format!("{}: {err}", path.display()))
            .collect::<Vec<_>>()
            .join("; ")
    }

    /// Entries that were removed because somebody other than Administrators or SYSTEM owned them.
    pub fn removed(&self) -> &[PathBuf] {
        &self.removed
    }

    /// Emits a single tracing record summarizing the outcome, so the two states never print as
    /// separate, seemingly-contradictory lines:
    /// - **any failures** → one `warn` (with the repaired/failed counts and the per-entry failures),
    ///   since that's the actionable state (whether startup continues is up to the caller, see
    ///   [`RepairReport::has_fatal_failures`]);
    /// - **only repairs, no failures** → one `info` with the repaired count (a healed machine is
    ///   worth surfacing, but it's not a problem);
    /// - **nothing to repair** → silent (the per-entry `trace` "intact, skipping" lines already
    ///   cover a healthy tree).
    ///
    /// Per-entry detail (which path was repaired, or why one was flagged) is logged during the walk
    /// at `debug`/`trace`; this is only the summary.
    pub fn log(&self) {
        if !self.removed.is_empty() {
            warn!(
                removed = self.removed.len(),
                paths = %self.removed.iter().map(|p| p.display().to_string()).collect::<Vec<_>>().join("; "),
                "Removed content owned by a principal other than Administrators or SYSTEM"
            );
        }
        if !self.failed.is_empty() {
            warn!(
                repaired = self.repaired.len(),
                failed = self.failed.len(),
                failures = %FailedEntries(&self.failed),
                "Some managed permissions could not be repaired"
            );
        } else if !self.repaired.is_empty() {
            info!(
                repaired = self.repaired.len(),
                "Repaired managed permissions on startup"
            );
        }
    }

    /// Records a successfully re-stamped entry, logging it at `debug`.
    fn record_repaired(&mut self, path: &Path) {
        debug!(path = %path.display(), "Repaired managed permissions");
        self.repaired.push(path.to_path_buf());
    }

    /// Records an entry that could not be repaired (or listed), logging its specific error at
    /// `debug` so the cause is visible during the walk — even without the aggregate `warn`.
    /// Records an entry that could not be repaired, and whether that must stop Agent Control.
    fn record_failure(&mut self, path: &Path, error: io::Error, fatal: bool) {
        debug!(path = %path.display(), %error, "Could not repair managed entry");
        if fatal {
            self.fatal.push(path.to_path_buf());
        }
        self.failed.push((path.to_path_buf(), error));
    }

    fn record_removed(&mut self, path: &Path) {
        debug!(path = %path.display(), "Removed content not owned by Administrators or SYSTEM");
        self.removed.push(path.to_path_buf());
    }
}

/// `Display` adapter for the failed entries — a `path: reason` list, so [`RepairReport::log`] can
/// render them on one line without allocating or exposing the inner `Vec`. The count/framing lives
/// in the log message and fields, so this carries only the per-entry detail.
struct FailedEntries<'a>(&'a [(PathBuf, io::Error)]);

impl fmt::Display for FailedEntries<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.iter().enumerate().try_for_each(|(i, (path, e))| {
            if i > 0 {
                write!(f, "; ")?;
            }
            write!(f, "{}: {e}", path.display())
        })
    }
}

/// Best-effort recursive repair worker: walks `path` and everything beneath it, re-stamping the
/// broken entries and recording the outcome in `report` — the repaired path on success, `(path,
/// reason)` on failure — before continuing. It never short-circuits, which is what makes the walk
/// exhaustive and lets [`ensure_managed_permissions`] report *all* outcomes, not just the first
/// failure.
///
/// Ownership decides what is kept. Re-owning an entry makes it look as if Administrators created
/// it, so doing it to content the previous (untrusted) owner of a pre-seeded directory planted would
/// launder it into something SYSTEM services trust (NR-656749): a config file or an executable
/// dropped in a folder an agent loads from, or a package folder Agent Control then treats as
/// installed. So, below the root:
/// - a file or link whose owner is not Administrators or SYSTEM is deleted, never re-owned;
/// - a directory with such an owner is taken over, and removed too if nothing trusted is left in it
///   (Agent Control recreates what it needs);
/// - a link is never followed, and is removed: re-owning or re-ACLing is done as SYSTEM, so a link
///   planted by that owner would let them hand any file on the machine to Administrators or lock
///   it down.
///
/// The `root` itself cannot be removed: it is taken over.
fn repair_tree(path: &Path, report: &mut RepairReport, is_root: bool) {
    let meta = match fs::symlink_metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return,
        Err(e) => return report.record_failure(path, e, true),
        Ok(meta) => meta,
    };

    if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
        if is_root {
            return report.record_failure(
                path,
                io::Error::other("a managed root cannot be a reparse point"),
                true,
            );
        }
        match delete_ignoring_permissions(path) {
            Ok(()) => report.record_removed(path),
            // A link left in place is a way out of the managed tree: never carry on.
            Err(e) => report.record_failure(path, e, true),
        }
        return;
    }

    // `Err`: the owner could not be read at all. Treat as trusted, i.e. keep and re-stamp, which is
    // what happens to files Agent Control itself left with a broken DACL (NR-601065).
    let untrusted_owner = match owner_is_trusted(path) {
        Ok(trusted) => !trusted,
        Err(e) => {
            trace!(path = %path.display(), error = %e, "Cannot read the owner, keeping the entry");
            false
        }
    };

    if untrusted_owner && !is_root && !meta.is_dir() {
        match delete_ignoring_permissions(path) {
            Ok(()) => report.record_removed(path),
            Err(e) => report.record_failure(path, e, true),
        }
        return;
    }

    if permissions_need_repair(path) {
        match set_file_permissions_for_administrator(path) {
            Ok(()) => report.record_repaired(path),
            Err(e) => report.record_failure(path, e, meta.is_dir()),
        }
    } else {
        trace!(path = %path.display(), "Managed permissions intact, skipping");
    }

    if meta.is_dir() {
        match fs::read_dir(path) {
            Ok(entries) => {
                entries.for_each(|entry| match entry {
                    Ok(entry) => repair_tree(&entry.path(), report, false),
                    Err(e) => report.record_failure(
                        path,
                        io::Error::other(format!("failed to read a directory entry: {e}")),
                        true,
                    ),
                });
            }
            Err(e) => report.record_failure(
                path,
                io::Error::other(format!("failed to list directory: {e}")),
                true,
            ),
        }

        // Everything the untrusted owner put here is gone: do not leave their empty directory
        // around (e.g. an empty "package folder" would otherwise count as installed).
        let is_empty = fs::read_dir(path).is_ok_and(|mut entries| entries.next().is_none());
        if untrusted_owner && !is_root && is_empty {
            match delete_ignoring_permissions(path) {
                Ok(()) => report.record_removed(path),
                Err(e) => report.record_failure(path, e, false),
            }
        }
    }
}

/// Checks and repairs the managed Administrators-only permissions across each root in `roots` and
/// everything beneath it (e.g. a sub-agent's `filesystem/`, stored remote configs under
/// `fleet-data/`, local data), re-stamping only the entries that are actually broken.
///
/// For each entry it checks (via `permissions_need_repair`) whether the DACL already grants the
/// managed Administrators access, and re-stamps only entries whose ACE is empty/`NULL`, unreadable,
/// or populated-but-insufficient (e.g. the old `Administrators:(R,W)` with no `DELETE`, or a
/// non-inheritable directory ACE). Conforming entries are left untouched, so a healthy tree is not
/// rewritten on every startup. A broken directory is stamped *before* its contents are listed so it
/// becomes listable first. Agent Control owns these files, so the rewrite succeeds even on an empty
/// DACL.
///
/// Best-effort: the walk never short-circuits, so it always completes and returns a [`RepairReport`]
/// describing everything it repaired and everything (across every root) it could not — never a fatal
/// error. It is up to the caller how to react (the on-host runner logs and continues). A missing root
/// is not an error.
///
/// Caveats (not currently hit in practice, but worth knowing before extending this):
///
/// - This walks the *whole* tree on every call, i.e. on every Agent Control startup, not just once
///   after an upgrade. `permissions_need_repair` keeps each individual check cheap (no re-stamping
///   of conforming entries), but a fleet with very large `filesystem/`/`fleet-data` trees still pays
///   one ACL read per entry on every restart, indefinitely.
/// - `path.is_dir()` and `read_dir` follow reparse points/symlinks, so a symlink planted inside a
///   managed tree would be traversed and re-ACL'd rather than skipped. Low risk given the tree is
///   Administrators-only to begin with, but there is no explicit guard against it.
pub fn ensure_managed_permissions<'a>(roots: impl IntoIterator<Item = &'a Path>) -> RepairReport {
    let mut report = RepairReport::default();
    for root in roots {
        debug!(path = %root.display(), "Ensuring correct ACL for managed root");
        repair_tree(root, &mut report, true);
    }
    report
}

#[cfg(test)]
#[allow(missing_docs)] // test-support code
pub mod tests {
    use std::fs;
    use std::process::Command;

    use windows::Win32::{
        Foundation::ERROR_SUCCESS,
        Security::{
            ACCESS_ALLOWED_ACE, ACL_SIZE_INFORMATION, AclSizeInformation,
            Authorization::GetNamedSecurityInfoW, CONTAINER_INHERIT_ACE, EqualSid, GetAce,
            GetAclInformation, INHERITED_ACE, NO_INHERITANCE, OBJECT_INHERIT_ACE,
        },
        Storage::FileSystem::{
            DELETE, FILE_GENERIC_EXECUTE, FILE_GENERIC_READ, FILE_GENERIC_WRITE,
        },
    };

    use super::*;

    /// Asserts directory permissions are set to only allow Administrators read and write access on Windows.
    ///
    /// This is a helper function that checks the following:
    /// 1. The DACL of the file contains exactly one ACE.
    /// 2. The ACE is for the Administrators SID.
    /// 3. The ACE grants FILE_GENERIC_READ and FILE_GENERIC_WRITE permissions.
    pub fn assert_windows_permissions(path: &Path) {
        let mut admin_sid_size = SECURITY_MAX_SID_SIZE;
        let mut admin_sid: Vec<u8> = vec![0; admin_sid_size as usize];

        unsafe {
            // Get Administrator SID
            CreateWellKnownSid(
                WinBuiltinAdministratorsSid,
                None,
                Some(PSID(admin_sid.as_mut_ptr() as *mut ffi::c_void)),
                &mut admin_sid_size,
            )
            .expect("failed to create administrator SID");

            // Get file's DACL
            let path_wstr: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
            let mut dacl: *mut ACL = ptr::null_mut();
            let mut security_descriptor = PSECURITY_DESCRIPTOR::default();

            let result = GetNamedSecurityInfoW(
                PCWSTR(path_wstr.as_ptr()),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                None,
                None,
                Some(&mut dacl),
                None,
                &mut security_descriptor,
            );

            assert_eq!(result, ERROR_SUCCESS, "failed to get security info");
            assert!(!dacl.is_null(), "DACL should not be null");

            // Verify exactly 1 ACE
            let mut acl_size_info: ACL_SIZE_INFORMATION = std::mem::zeroed();
            GetAclInformation(
                dacl,
                &mut acl_size_info as *mut _ as *mut _,
                mem::size_of::<ACL_SIZE_INFORMATION>() as u32,
                AclSizeInformation,
            )
            .expect("failed to get ACL information");
            assert_eq!(
                acl_size_info.AceCount, 1,
                "should have exactly 1 ACE (Administrators only)"
            );

            // Verify ACE is for Administrators with Read/Write permissions
            let mut ace_ptr: *mut ffi::c_void = ptr::null_mut();
            GetAce(dacl, 0, &mut ace_ptr).expect("failed to get ACE");

            let ace_ptr = ptr::NonNull::new(ace_ptr as *mut ACCESS_ALLOWED_ACE)
                .expect("ACE pointer should not be null");
            let ace = &*ace_ptr.as_ptr();
            let sid_in_ace = PSID(&ace.SidStart as *const u32 as *mut ffi::c_void);
            assert!(
                EqualSid(sid_in_ace, PSID(admin_sid.as_mut_ptr() as *mut ffi::c_void)).is_ok(),
                "ACE SID should match Administrators SID"
            );

            // The ACE grants the specific file rights read/write/execute plus DELETE. Execute is
            // required so executables inheriting this ACE (e.g. the self-update binary) can be spawned.
            let expected_mask =
                (FILE_GENERIC_READ | FILE_GENERIC_WRITE | FILE_GENERIC_EXECUTE | DELETE).0;
            assert_eq!(
                ace.Mask, expected_mask,
                "ACE should have FILE_GENERIC_READ, FILE_GENERIC_WRITE, FILE_GENERIC_EXECUTE, and DELETE permissions"
            );

            // Inheritance flags only make sense on containers: for a directory the ACE must be
            // inheritable so e.g. files and subdirectories a sub-agent creates at runtime inside it
            // (e.g. newrelic-infra.log) inherit Administrators access instead of getting an empty
            // DACL that denies everyone. Windows strips OI|CI from ACEs on leaf files, so this is
            // asserted for directories only.
            if path.is_dir() {
                let expected_flags = (OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE).0 as u8;
                assert_eq!(
                    ace.Header.AceFlags & expected_flags,
                    expected_flags,
                    "directory ACE should be inheritable by child objects and containers (OI|CI)"
                );
            }
        }
    }

    /// Asserts the object at `path` has at least one ACE that was **inherited** from its parent and
    /// grants Administrators. e.g. a file a sub-agent creates
    /// at runtime inside a managed directory inherits Administrators access.
    fn assert_inherited_admin_ace(path: &Path) {
        let mut admin_sid_size = SECURITY_MAX_SID_SIZE;
        let mut admin_sid: Vec<u8> = vec![0; admin_sid_size as usize];

        unsafe {
            CreateWellKnownSid(
                WinBuiltinAdministratorsSid,
                None,
                Some(PSID(admin_sid.as_mut_ptr() as *mut ffi::c_void)),
                &mut admin_sid_size,
            )
            .expect("failed to create administrator SID");

            let path_wstr: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
            let mut dacl: *mut ACL = ptr::null_mut();
            let mut security_descriptor = PSECURITY_DESCRIPTOR::default();
            let result = GetNamedSecurityInfoW(
                PCWSTR(path_wstr.as_ptr()),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                None,
                None,
                Some(&mut dacl),
                None,
                &mut security_descriptor,
            );
            assert_eq!(result, ERROR_SUCCESS, "failed to get child security info");
            assert!(!dacl.is_null(), "child DACL should not be null");

            let mut acl_size_info: ACL_SIZE_INFORMATION = mem::zeroed();
            GetAclInformation(
                dacl,
                &mut acl_size_info as *mut _ as *mut _,
                mem::size_of::<ACL_SIZE_INFORMATION>() as u32,
                AclSizeInformation,
            )
            .expect("failed to get child ACL information");

            let mut inherited_admin = false;
            for i in 0..acl_size_info.AceCount {
                let mut ace_ptr: *mut ffi::c_void = ptr::null_mut();
                if GetAce(dacl, i, &mut ace_ptr).is_err() {
                    continue;
                }
                // Guard the raw pointer with NonNull before dereferencing (mirrors
                // assert_windows_permissions and satisfies CodeQL's invalid-pointer check).
                let Some(ace_ptr) = ptr::NonNull::new(ace_ptr as *mut ACCESS_ALLOWED_ACE) else {
                    continue;
                };
                let ace = &*ace_ptr.as_ptr();
                let is_inherited = (ace.Header.AceFlags & (INHERITED_ACE.0 as u8)) != 0;
                let sid_in_ace = PSID(&ace.SidStart as *const u32 as *mut ffi::c_void);
                let is_admin =
                    EqualSid(sid_in_ace, PSID(admin_sid.as_mut_ptr() as *mut ffi::c_void)).is_ok();
                if is_inherited && is_admin {
                    inherited_admin = true;
                    break;
                }
            }
            assert!(
                inherited_admin,
                "child must have an INHERITED Administrators ACE — proof it inherited the managed \
                 directory's access. Pre-fix (non-inheritable) code inherits nothing, so this fails."
            );
        }
    }

    /// Asserts the object at `path` has a present-but-**empty** DACL (zero ACEs) — the state that
    /// denies every principal, including the LocalSystem process that created the file. This is the
    /// exact broken state older versions left runtime-created children in (measured on the canary as
    /// SDDL `O:BAG:SYD:AI`). A *null* DACL is explicitly rejected: that grants everyone and would be a
    /// different (non-reproducing) state, so we fail loudly rather than pass on it.
    fn assert_dacl_is_empty(path: &Path) {
        unsafe {
            let path_wstr: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
            let mut dacl: *mut ACL = ptr::null_mut();
            let mut security_descriptor = PSECURITY_DESCRIPTOR::default();
            GetNamedSecurityInfoW(
                PCWSTR(path_wstr.as_ptr()),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                None,
                None,
                Some(&mut dacl),
                None,
                &mut security_descriptor,
            )
            .ok()
            .expect("failed to get child security info");
            assert!(
                !dacl.is_null(),
                "expected a present (empty) DACL; a null DACL would grant everyone — the repro is wrong"
            );

            let mut acl_size_info: ACL_SIZE_INFORMATION = mem::zeroed();
            GetAclInformation(
                dacl,
                &mut acl_size_info as *mut _ as *mut _,
                mem::size_of::<ACL_SIZE_INFORMATION>() as u32,
                AclSizeInformation,
            )
            .expect("failed to get child ACL information");
            assert_eq!(
                acl_size_info.AceCount, 0,
                "expected an EMPTY DACL (0 ACEs) reproducing the pre-fix propagation wipe; found {} ACE(s)",
                acl_size_info.AceCount
            );
        }
    }

    /// Reproduces the hardening an **older (pre-fix) Agent Control** applied: a PROTECTED,
    /// Administrators-only DACL whose ACE is **non-inheritable** (`NO_INHERITANCE`). Kept in the test
    /// module only, to recreate on disk the exact state older versions left behind so we can prove the
    /// current (inheritable) fix heals it. The specific rights granted are irrelevant to the bug —
    /// `PROTECTED` + `NO_INHERITANCE` is the invariant that makes an existing inherited-only child
    /// collapse to an empty DACL under `SetNamedSecurityInfoW` propagation.
    fn legacy_harden_non_inheritable(path: &Path) {
        let path_wstr: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        let admin_sid = get_administrator_sid().expect("failed to get administrator SID");
        let trustee = TRUSTEE_W {
            TrusteeForm: TRUSTEE_IS_SID,
            ptstrName: PWSTR(admin_sid.as_ptr() as *mut u16),
            ..Default::default()
        };
        let access_entry = EXPLICIT_ACCESS_W {
            grfAccessPermissions: (FILE_GENERIC_READ | FILE_GENERIC_WRITE | DELETE).0,
            grfAccessMode: SET_ACCESS,
            grfInheritance: NO_INHERITANCE,
            Trustee: trustee,
        };
        unsafe {
            let mut acl: *mut ACL = ptr::null_mut();
            SetEntriesInAclW(Some(&[access_entry]), None, &mut acl)
                .ok()
                .expect("legacy SetEntriesInAclW failed");
            SetNamedSecurityInfoW(
                PCWSTR(path_wstr.as_ptr()),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                None,
                None,
                Some(acl as *const ACL),
                None,
            )
            .ok()
            .expect("legacy SetNamedSecurityInfoW failed");
        }
    }

    /// Reproduces the permissions an *even older* agent-control applied to stored configs: a PROTECTED
    /// Administrators-only ACE granting only read+write (mask `0x12019f`) with **no DELETE** and no
    /// execute. This is the state that leaves a stored remote config undeletable on decommission
    /// (NR-601065). Non-inheritable, matching what was observed in the field.
    fn legacy_harden_read_write_only(path: &Path) {
        let path_wstr: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        let admin_sid = get_administrator_sid().expect("failed to get administrator SID");
        let trustee = TRUSTEE_W {
            TrusteeForm: TRUSTEE_IS_SID,
            ptstrName: PWSTR(admin_sid.as_ptr() as *mut u16),
            ..Default::default()
        };
        let access_entry = EXPLICIT_ACCESS_W {
            grfAccessPermissions: (FILE_GENERIC_READ | FILE_GENERIC_WRITE).0, // no DELETE, no EXECUTE
            grfAccessMode: SET_ACCESS,
            grfInheritance: NO_INHERITANCE,
            Trustee: trustee,
        };
        unsafe {
            let mut acl: *mut ACL = ptr::null_mut();
            SetEntriesInAclW(Some(&[access_entry]), None, &mut acl)
                .ok()
                .expect("legacy SetEntriesInAclW failed");
            SetNamedSecurityInfoW(
                PCWSTR(path_wstr.as_ptr()),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                None,
                None,
                Some(acl as *const ACL),
                None,
            )
            .ok()
            .expect("legacy SetNamedSecurityInfoW failed");
        }
    }

    /// Agent Control hardens a directory, then at runtime a sub-agent creates files inside it (e.g.
    /// `newrelic-infra.log`) with no permissions of their own — they must *inherit* access from the
    /// directory. Before the ACE was made inheritable, such a child inherited nothing, which on the
    /// real system left the sub-agent unable to open its log ("Access is denied").
    ///
    /// The other tests only assert the ACL of objects `set_file_permissions_for_administrator` was
    /// called on directly, so inheritance to a runtime-created child was never exercised — which is
    /// why this went uncaught. Note we assert the child *inherited* the Administrators ACE rather
    /// than a functional read/write: in the CI admin context an un-inherited child still gets a
    /// permissive token-default DACL, so functional access alone cannot distinguish the bug.
    #[test]
    fn child_created_in_managed_directory_inherits_admin_access() {
        let tempdir = tempfile::tempdir().unwrap();
        let managed_dir = tempdir.path().join("nr-infra");
        fs::create_dir(&managed_dir).unwrap();

        // Harden the directory the way Agent Control does for its managed filesystem.
        set_file_permissions_for_administrator(&managed_dir)
            .expect("hardening the directory should succeed");

        // A sub-agent creates its log inside the managed directory (no permissions of its own).
        let child = managed_dir.join("newrelic-infra.log");
        fs::write(&child, b"heartbeat").expect("creating the child file should succeed");

        // It must have inherited the Administrators ACE from the directory. Pre-fix this fails
        // because the directory's ACE was not inheritable.
        assert_inherited_admin_ace(&child);
    }

    // ---- Helpers for NR-656749: directories pre-created by an unprivileged user ----
    //
    // Any local user can create `C:\ProgramData\New Relic\...` before Agent Control is installed and
    // then owns it, with the right to rewrite its DACL at any time. Everything under that tree is
    // later trusted by SYSTEM services, so each directory Agent Control manages must end up owned by
    // Administrators with a DACL that grants nobody else access, no matter who created it first.
    // They need an elevated process (CI runners are; locally use an Administrator shell).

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

    // ---- NR-656749: directories pre-created by an unprivileged user ----
    //
    // Every entry point that establishes or re-checks a managed directory must leave it owned by
    // Administrators and exclusive to them, even if an ordinary user created it first. Each entry
    // point is a case, so new ones only need a new row. Requires an elevated process.

    use crate::directory_manager::{DirectoryManager, DirectoryManagerFs};
    use assert_owned_by_and_exclusive_to_administrators as assert_locked_down;
    use rstest::rstest;

    fn via_create(path: &Path) {
        DirectoryManagerFs
            .create(path)
            .expect("create should succeed");
    }
    fn via_stamp(path: &Path) {
        set_file_permissions_for_administrator(path).expect("stamping should succeed");
    }
    fn via_startup_repair(path: &Path) {
        let report = ensure_managed_permissions([path]);
        assert!(!report.has_failed(), "repair should succeed: {report:?}");
    }

    #[rstest]
    #[case::directory_manager_create(via_create)]
    #[case::stamp_permissions(via_stamp)]
    #[case::startup_repair(via_startup_repair)]
    fn preseeded_directory_is_taken_over(#[case] establish: fn(&Path)) {
        let tempdir = tempfile::tempdir().unwrap();
        let managed = tempdir
            .path()
            .join("shared-filesystem")
            .join("infra-agent-ohi-configs");
        preseed_as_unprivileged_user(&managed);

        establish(&managed);

        assert_locked_down(&managed);
    }

    /// Content inside a pre-seeded directory keeps the attacker's ACEs, and would be loaded by
    /// SYSTEM: what is kept must be taken over, not only the root, and an attacker-owned directory
    /// left empty is removed.
    #[test]
    fn startup_repair_takes_over_the_subtree_of_a_preseeded_directory() {
        let tempdir = tempfile::tempdir().unwrap();
        let managed = tempdir.path().join("infra-agent-ohi-configs");
        let nested = managed.join("nested");
        preseed_as_unprivileged_user(&nested);
        // Owned by the (administrator) test process, as content Agent Control created would be, but
        // inheriting the attacker's ACE from the directory.
        let kept = managed.join("config.yml");
        fs::write(&kept, b"integrations: []").unwrap();

        via_startup_repair(&managed);

        assert_locked_down(&managed);
        assert_locked_down(&kept);
        assert!(
            !nested.exists(),
            "an empty attacker-owned directory must be removed"
        );
    }

    /// Re-owning what the previous owner of a pre-seeded directory planted would turn it into
    /// content SYSTEM services trust: a config an agent loads, an executable it runs, a package
    /// folder treated as installed. Content they own must be deleted, not adopted; what Agent
    /// Control itself created in there is kept.
    #[test]
    fn startup_repair_deletes_content_owned_by_the_unprivileged_user_and_keeps_trusted_content() {
        let tempdir = tempfile::tempdir().unwrap();
        let managed = tempdir.path().join("infra-agent-ohi-binaries");
        preseed_as_unprivileged_user(&managed);
        let planted = managed.join("planted.exe");
        plant_file_as_unprivileged_user(&planted, "MZ");
        let package_dir = managed.join("package");
        preseed_as_unprivileged_user(&package_dir);
        let planted_package = package_dir.join("1.0.0");
        preseed_as_unprivileged_user(&planted_package);
        plant_file_as_unprivileged_user(&planted_package.join("agent.exe"), "MZ");
        // Created by the (administrator) test process, as Agent Control would have.
        let legit = managed.join("legit.exe");
        fs::write(&legit, b"MZ").unwrap();

        via_startup_repair(&managed);

        assert!(!planted.exists(), "attacker-owned file must be deleted");
        assert!(
            !managed.join("package").exists(),
            "attacker-owned directories left empty must be deleted"
        );
        assert!(legit.exists(), "content Agent Control created must be kept");
        assert_locked_down(&managed);
        assert_locked_down(&legit);
    }

    /// Following a link planted in a pre-seeded directory would hand whatever it points at to
    /// Administrators (re-owned, DACL replaced) as SYSTEM.
    #[test]
    fn startup_repair_removes_junctions_without_touching_their_target() {
        let tempdir = tempfile::tempdir().unwrap();
        let target = tempdir.path().join("somewhere-else");
        fs::create_dir(&target).unwrap();
        let target_file = target.join("secret.txt");
        fs::write(&target_file, b"secret").unwrap();
        let before = icacls_listing(&target_file);
        let managed = tempdir.path().join("managed");
        preseed_as_unprivileged_user(&managed);
        let junction = managed.join("link");
        let status = Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&junction)
            .arg(&target)
            .output()
            .expect("cmd should be runnable");
        assert!(status.status.success(), "creating the junction should work");

        let report = ensure_managed_permissions([managed.as_path()]);

        assert!(!report.has_fatal_failures(), "{}", report.fatal_failures());
        assert!(!junction.exists(), "the junction itself must be removed");
        assert!(target_file.exists(), "the target must be left alone");
        assert_eq!(
            before,
            icacls_listing(&target_file),
            "target ACL must not change"
        );
    }

    /// Regression test for the **repairing permissions** path:
    /// a runtime-created child left with an empty DACL by an
    /// older (pre-fix) Agent Control must regain Administrators access after the fix runs.
    ///
    /// This reproduces the true production state through the genuine pre-fix mechanism
    /// (`legacy_harden_non_inheritable`, which wipes the inherited-only child to an empty DACL), then
    /// proves the repair heals it. The repair is `ensure_managed_permissions`, which re-stamps the
    /// Administrators DACL directly onto every existing entry — it does NOT rely on inheritance
    /// propagation reaching an already-empty child. The `assert_dacl_is_empty` checkpoint guarantees we actually
    /// recreated the empty-DACL state and did not silently fall back to the token-default path.
    #[test]
    fn recursive_repair_heals_existing_empty_dacl_child_from_older_version() {
        let tempdir = tempfile::tempdir().unwrap();
        let managed_dir = tempdir.path().join("nr-infra");
        fs::create_dir(&managed_dir).unwrap();

        // Start from the fixed state so the child is created inheritance-accepting (D:AI,
        // inherited-only) — the precondition for the propagation wipe. Creating the child after a
        // *non*-inheritable harden would instead give it an explicit token-default DACL, which never
        // collapses to empty.
        set_file_permissions_for_administrator(&managed_dir)
            .expect("initial (fixed) hardening should succeed");
        let child = managed_dir.join("newrelic-infra.log");
        fs::write(&child, b"heartbeat").expect("creating the child file should succeed");
        assert_inherited_admin_ace(&child); // healthy start: inherited the directory's Administrators ACE

        // Reproduce what an older Agent Control version did: re-harden the directory with a
        // non-inheritable, protected ACE. `SetNamedSecurityInfoW` propagation recomputes the existing
        // inherited-only child from a parent that now has nothing inheritable, collapsing its DACL to
        // empty — denying everyone.
        legacy_harden_non_inheritable(&managed_dir);
        assert_dacl_is_empty(&child);
        assert!(
            fs::OpenOptions::new().write(true).open(&child).is_err(),
            "an empty-DACL child must be unopenable for write ('Access is denied')"
        );

        // The fix: recursively re-stamp the managed permissions. This rewrites the empty child's DACL
        // directly (Agent Control owns it, so this works even on an empty DACL) — no reliance on
        // inheritance propagation reaching the child.
        assert!(
            !ensure_managed_permissions([managed_dir.as_path()]).has_failed(),
            "recursive permission repair should succeed"
        );
        assert_windows_permissions(&child); // child now carries its own Administrators entry
        assert!(
            fs::OpenOptions::new().write(true).open(&child).is_ok(),
            "after the repair the child must grant Administrators access and be openable"
        );
    }

    /// `permissions_need_repair` is the gate that keeps the startup repair from re-stamping a healthy
    /// tree on every boot. It must treat healthy entries as fine and flag only broken (empty) ones.
    #[test]
    fn permissions_need_repair_flags_only_broken_entries() {
        let tempdir = tempfile::tempdir().unwrap();
        let dir = tempdir.path().join("nr-infra");
        fs::create_dir(&dir).unwrap();
        set_file_permissions_for_administrator(&dir).expect("hardening should succeed");

        // A freshly-hardened directory, and a child that inherits its ACE, are both healthy.
        assert!(
            !permissions_need_repair(&dir),
            "a freshly-hardened directory must not be flagged for repair"
        );
        let child = dir.join("newrelic-infra.log");
        fs::write(&child, b"heartbeat").expect("creating child should succeed");
        assert!(
            !permissions_need_repair(&child),
            "a child inheriting the Administrators ACE must not be flagged for repair"
        );

        // Reproduce the older-version wipe; the now-empty child must be flagged.
        legacy_harden_non_inheritable(&dir);
        assert_dacl_is_empty(&child);
        assert!(
            permissions_need_repair(&child),
            "an empty-DACL child must be flagged for repair"
        );
    }

    /// The production wipe hit *directories* (`data`, `user_data`) and files nested beneath the
    /// managed root, not just a direct child. This proves the recursive repair (a) re-stamps an
    /// empty-DACL directory and can then *list* it to descend, and (b) reaches a file nested below.
    #[test]
    fn recursive_repair_heals_nested_empty_dacl_directory_and_file() {
        let tempdir = tempfile::tempdir().unwrap();
        let managed_dir = tempdir.path().join("nr-infra");
        fs::create_dir(&managed_dir).unwrap();
        set_file_permissions_for_administrator(&managed_dir).expect("hardening should succeed");

        // A sub-agent creates a nested data directory with a file inside; both inherit (healthy).
        let subdir = managed_dir.join("newrelic-infra");
        fs::create_dir(&subdir).unwrap();
        let nested_file = subdir.join("newrelic-infra.log");
        fs::write(&nested_file, b"heartbeat").expect("creating nested file should succeed");

        // An older version re-hardens the managed dir non-inheritably; propagation wipes the whole
        // inherited-only subtree — the nested directory *and* the file within it — to empty DACLs.
        legacy_harden_non_inheritable(&managed_dir);
        assert_dacl_is_empty(&subdir);
        assert_dacl_is_empty(&nested_file);

        assert!(
            !ensure_managed_permissions([managed_dir.as_path()]).has_failed(),
            "recursive permission repair should succeed"
        );

        // The empty directory was repaired (hence listable, so recursion could descend into it), and
        // the file nested beneath it was healed too.
        assert_windows_permissions(&subdir);
        assert_windows_permissions(&nested_file);
        assert!(
            fs::OpenOptions::new()
                .write(true)
                .open(&nested_file)
                .is_ok(),
            "the nested file must be openable after the recursive repair"
        );
    }

    /// The decommission-cleanup fix relies on the repair restoring DELETE: an empty-DACL file grants
    /// delete to no one, so removing the managed tree fails ("Access is denied") until it is repaired.
    #[test]
    fn repair_restores_delete_so_managed_tree_is_removable() {
        let tempdir = tempfile::tempdir().unwrap();
        let managed_dir = tempdir.path().join("nr-infra");
        fs::create_dir(&managed_dir).unwrap();
        set_file_permissions_for_administrator(&managed_dir).expect("hardening should succeed");
        let child = managed_dir.join("newrelic-infra.log");
        fs::write(&child, b"heartbeat").expect("creating child should succeed");

        // Older-version wipe: the child's DACL is now empty (grants DELETE to no one).
        legacy_harden_non_inheritable(&managed_dir);
        assert_dacl_is_empty(&child);

        // The repair re-stamps DELETE (via the Administrators ACE) across the tree.
        assert!(
            !ensure_managed_permissions([managed_dir.as_path()]).has_failed(),
            "recursive permission repair should succeed"
        );

        // Cleanup now succeeds where a decommission previously failed with os error 5.
        fs::remove_dir_all(&managed_dir)
            .expect("managed tree must be removable after the permission repair");
        assert!(!managed_dir.exists());
    }

    /// Regression for the decommission-cleanup failure (NR-601065): a stored remote config left by an
    /// older version with `Administrators:(R,W)` and **no DELETE** cannot be removed (`os error 5`),
    /// even though its DACL is non-empty. The repair must detect it as insufficient (not just empty)
    /// and re-stamp the full managed rights, restoring DELETE.
    #[test]
    fn repair_reinstates_delete_on_read_write_only_file_from_older_version() {
        let tempdir = tempfile::tempdir().unwrap();
        let managed_dir = tempdir.path().join("fleet-data");
        fs::create_dir(&managed_dir).unwrap();
        set_file_permissions_for_administrator(&managed_dir).expect("hardening should succeed");
        let cfg = managed_dir.join("remote_config.yaml");
        fs::write(&cfg, b"config: value").expect("creating config should succeed");

        // An older agent-control stamped it read/write only (no DELETE) - the field state.
        legacy_harden_read_write_only(&cfg);
        // Populated but insufficient: the empty-only check missed this; it must now be flagged.
        assert!(
            permissions_need_repair(&cfg),
            "a read/write-only config lacking DELETE must be flagged for repair"
        );

        // The repair re-stamps the full managed rights (Modify, which includes DELETE).
        assert!(
            !ensure_managed_permissions([managed_dir.as_path()]).has_failed(),
            "recursive permission repair should succeed"
        );
        assert_windows_permissions(&cfg); // now Administrators Modify (read/write/execute/delete)

        // And the config is now deletable, so decommission cleanup succeeds.
        fs::remove_file(&cfg).expect("config must be deletable after the repair");
    }

    /// A managed *directory* an older version hardened non-inheritably (`Administrators:(R,W,D)`, no
    /// `OI|CI`, mask `0x13019f`) is not empty, so the empty-only check skipped it — yet it is exactly
    /// what leaves runtime children unable to inherit access. The broadened repair must flag it (a
    /// directory's managed ACE must grant the full rights *and* be inheritable) and re-stamp it, so
    /// future runtime children inherit administrator access.
    #[test]
    fn repair_makes_a_non_inheritable_managed_directory_inheritable() {
        let tempdir = tempfile::tempdir().unwrap();
        let dir = tempdir.path().join("newrelic-infra");
        fs::create_dir(&dir).unwrap();

        // Older version: protected Administrators (R,W,D) but NON-inheritable (no OI|CI).
        legacy_harden_non_inheritable(&dir);
        assert!(
            permissions_need_repair(&dir),
            "a non-inheritable managed directory must be flagged for repair"
        );

        assert!(
            !ensure_managed_permissions([dir.as_path()]).has_failed(),
            "recursive permission repair should succeed"
        );

        // assert_windows_permissions requires a directory's ACE to grant the full managed rights AND
        // be inheritable (OI|CI), so this proves the directory was normalized.
        assert_windows_permissions(&dir);
    }
}
