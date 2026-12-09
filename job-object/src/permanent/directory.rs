//! The object directory holding every job, `\BaseNamedObjects\_nr-ac`. See [crate::JobName] for
//! the layout.
//!
//! The directory is permanent and secured like the permanent jobs, so only the account running
//! this process and `SYSTEM` can create objects in it or list it. It is never removed: an empty
//! directory costs nothing and goes away on reboot along with the jobs, while removing one that
//! still holds permanent jobs would leave them running but unreachable by name.
//!
//! Any account with `SeCreateGlobalPrivilege` could create the directory first, so an existing one
//! is used only if it is a directory at its own name, not a symbolic link to another one, and is
//! secured as this process would have created it.
//!
//! Windows looks up object directories ignoring case, whatever the flags of the call, so
//! `\BaseNamedObjects\_NR-AC` names this same directory. Jobs are looked up by exact case, so job
//! names differing only in case are different jobs.

use super::job_name::{JOB_DIRECTORY, NAMESPACE};
use super::nt::{read_unicode_string, with_create_permanent_attributes, with_open_attributes};
use super::security::{LocalMemory, READ_CONTROL, permanent_object_descriptor};
use super::trust::{Trust, check_trust};
use windows::Wdk::Foundation::{NtQueryObject, OBJECT_INFORMATION_CLASS, OBJECT_NAME_INFORMATION};
use windows::Wdk::Storage::FileSystem::{NtCreateDirectoryObject, NtOpenDirectoryObject};
use windows::Wdk::System::SystemServices::DIRECTORY_QUERY;
use windows::Win32::Foundation::{
    HANDLE, STATUS_OBJECT_NAME_COLLISION, STATUS_OBJECT_NAME_NOT_FOUND, STATUS_OBJECT_TYPE_MISMATCH,
};
use windows::core::Owned;

/// Rights of the directory handles: listing it, and checking its security.
const ACCESS: u32 = DIRECTORY_QUERY | READ_CONTROL;

/// Information class of `NtQueryObject` that returns the full name of an object
/// (`ObjectNameInformation`), which the `windows` crate does not expose.
const OBJECT_NAME_INFORMATION_CLASS: OBJECT_INFORMATION_CLASS = OBJECT_INFORMATION_CLASS(1);

/// Full path of the job directory.
pub(super) fn directory_path() -> String {
    format!(r"{NAMESPACE}\{JOB_DIRECTORY}")
}

/// Opens the directory at `path`, creating it permanent if it does not exist. The handle is closed
/// on return, as a permanent directory keeps its name without it.
///
/// It fails if:
/// - An existing object at `path` is not a directory, is a symbolic link, or is not secured as
///   this process would have created it.
/// - `SeCreatePermanentPrivilege` is not enabled.
pub(super) fn open_or_create(path: &str) -> Result<(), String> {
    let directory = open_or_create_unchecked(path)?;
    check(*directory, path)
}

/// Opens the existing directory at `path`, returning `None` if it does not exist. It fails if the
/// object at `path` is not a directory, is a symbolic link, or is not secured as this process
/// would have created it.
pub(super) fn open_directory_at(path: &str) -> Result<Option<Owned<HANDLE>>, String> {
    let Some(directory) = open_unchecked(path)? else {
        return Ok(None);
    };
    check(*directory, path)?;
    Ok(Some(directory))
}

/// Opens the directory at `path`, or creates it if nothing has that name.
///
/// Another process or thread can create the directory between the open and the create, and a
/// temporary one can go away in between, so the open and the create are both retried once.
fn open_or_create_unchecked(path: &str) -> Result<Owned<HANDLE>, String> {
    let descriptor =
        permanent_object_descriptor().map_err(|e| format!("building security descriptor: {e}"))?;
    for _ in 0..2 {
        if let Some(directory) = open_unchecked(path)? {
            return Ok(directory);
        }
        if let Some(directory) = create_with(path, &descriptor)? {
            return Ok(directory);
        }
    }
    Err(format!(
        "'{path}' collides on create but is not found on open"
    ))
}

/// Opens the directory at `path`, or returns `None` if nothing has that name.
fn open_unchecked(path: &str) -> Result<Option<Owned<HANDLE>>, String> {
    let mut directory = Owned::<HANDLE>::default();
    let status = with_open_attributes(path, |attributes| unsafe {
        NtOpenDirectoryObject(&mut *directory, ACCESS, attributes)
    });
    match status {
        STATUS_OBJECT_NAME_NOT_FOUND => Ok(None),
        STATUS_OBJECT_TYPE_MISMATCH => {
            Err("the name is taken by another kind of object".to_string())
        }
        status => status
            .ok()
            .map(|()| Some(directory))
            .map_err(|e| format!("opening it: {e}")),
    }
}

/// Creates the directory at `path` secured by `descriptor`, or returns `None` if the name is
/// taken. The descriptor is set at creation, so the directory is never reachable with the default
/// DACL. The directory is permanent from creation, which the kernel only allows with
/// `SeCreatePermanentPrivilege`.
fn create_with(path: &str, descriptor: &LocalMemory) -> Result<Option<Owned<HANDLE>>, String> {
    let mut directory = Owned::<HANDLE>::default();
    let status = with_create_permanent_attributes(path, descriptor, |attributes| unsafe {
        NtCreateDirectoryObject(&mut *directory, ACCESS, attributes)
    });
    match status {
        STATUS_OBJECT_NAME_COLLISION => Ok(None),
        status => status
            .ok()
            .map(|()| Some(directory))
            .map_err(|e| format!("creating it: {e}")),
    }
}

/// Checks that `directory`, opened at `path`, is a directory at that name secured like permanent
/// objects.
fn check(directory: HANDLE, path: &str) -> Result<(), String> {
    check_not_link(directory, path)?;
    match check_trust(directory).map_err(|e| e.to_string())? {
        Trust::Trusted => Ok(()),
        Trust::Untrusted(reason) => Err(reason),
    }
}

/// Checks that `directory`, opened at `path`, is not a symbolic link to another object.
fn check_not_link(directory: HANDLE, path: &str) -> Result<(), String> {
    // Opening a symbolic link at `path` opens the directory it points to, which has another name.
    let actual = object_path(directory).map_err(|e| format!("reading its path: {e}"))?;
    if actual.eq_ignore_ascii_case(path) {
        Ok(())
    } else {
        Err(format!("it is a link to {actual}"))
    }
}

/// Full path of the object of `handle`.
fn object_path(handle: HANDLE) -> windows::core::Result<String> {
    // An `OBJECT_NAME_INFORMATION` followed by the name. A name that does not fit is not the
    // expected one anyway, so the query failing on it is fine. `u64` elements keep the buffer
    // aligned for `OBJECT_NAME_INFORMATION`.
    let mut buffer = [0u64; 128];
    unsafe {
        NtQueryObject(
            Some(handle),
            OBJECT_NAME_INFORMATION_CLASS,
            Some(buffer.as_mut_ptr().cast()),
            size_of_val(&buffer) as u32,
            None,
        )
    }
    .ok()?;
    // Safety: on success the buffer starts with an `OBJECT_NAME_INFORMATION` whose name points
    // inside it.
    let info = unsafe { &*buffer.as_ptr().cast::<OBJECT_NAME_INFORMATION>() };
    Ok(unsafe { read_unicode_string(&info.Name) })
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::permanent::nt::tests::with_create_temporary_attributes;
    use crate::permanent::nt::unicode_string;
    use crate::permanent::security::descriptor_from_sddl;
    use crate::{DELETE, SE_CREATE_PERMANENT_PRIVILEGE, enable_privilege};
    use assert_matches::assert_matches;
    use rstest::rstest;
    use std::ops::Deref;
    use std::sync::atomic::{AtomicU32, Ordering};
    use windows::Wdk::Foundation::OBJECT_ATTRIBUTES;
    use windows::Wdk::System::SystemServices::{NtMakeTemporaryObject, SYMBOLIC_LINK_QUERY};
    use windows::Win32::Foundation::{NTSTATUS, UNICODE_STRING};
    use windows::Win32::System::Threading::CreateEventW;
    use windows::core::HSTRING;
    use windows_sid::current_user_sid;

    #[link(name = "ntdll", kind = "raw-dylib")]
    unsafe extern "system" {
        /// Creates a symbolic link to `target`. The `windows` crate does not expose it.
        fn NtCreateSymbolicLinkObject(
            handle: *mut HANDLE,
            access: u32,
            attributes: *const OBJECT_ATTRIBUTES,
            target: *const UNICODE_STRING,
        ) -> NTSTATUS;
    }

    #[test]
    fn test_path_is_the_job_directory_in_the_job_namespace() {
        assert_eq!(directory_path(), r"\BaseNamedObjects\_nr-ac");
    }

    #[test]
    fn test_opening_a_missing_directory_returns_none() {
        assert_matches!(open_directory_at(&test_path()), Ok(None));
    }

    #[test]
    #[ignore = "requires SeCreatePermanentPrivilege"]
    fn test_creates_a_permanent_directory_with_privilege() {
        let path = TestDirectory::new();

        open_or_create(&path).unwrap();

        // It keeps its name once its last handle is closed.
        assert_matches!(open_directory_at(&path), Ok(Some(_)));
    }

    #[test]
    #[ignore = "requires SeCreatePermanentPrivilege"]
    fn test_reuses_the_directory_it_created_with_privilege() {
        let path = TestDirectory::new();
        open_or_create(&path).unwrap();

        open_or_create(&path).unwrap();
    }

    // `{user}` stands for the SID of the current account.
    #[rstest]
    #[case::allowing_others("D:P(A;;GA;;;{user})(A;;GA;;;WD)", "ACE 1 targets an unexpected SID")]
    #[case::no_dacl("D:NO_ACCESS_CONTROL", "missing DACL")]
    #[ignore = "requires SeCreatePermanentPrivilege"]
    fn test_refuses_a_directory_secured_otherwise_with_privilege(
        #[case] dacl: &str,
        #[case] expected: &str,
    ) {
        let path = TestDirectory::new();
        let user = current_user_sid().unwrap();
        let sddl = format!("O:{user}{}", dacl.replace("{user}", &user));
        // As another account could create it first. The handle keeps the temporary directory.
        let _squatter = create_temporary(&path, &descriptor_from_sddl(&sddl).unwrap());

        assert_eq!(open_or_create(&path).unwrap_err(), expected);
        assert_eq!(open_directory_at(&path).unwrap_err(), expected);
    }

    /// A temporary directory at `path` secured by `descriptor`, kept while the handle is open.
    fn create_temporary(path: &str, descriptor: &LocalMemory) -> Owned<HANDLE> {
        let mut directory = Owned::<HANDLE>::default();
        with_create_temporary_attributes(path, Some(descriptor), |attributes| unsafe {
            NtCreateDirectoryObject(&mut *directory, ACCESS, attributes)
        })
        .ok()
        .unwrap();
        directory
    }

    #[test]
    #[ignore = "requires SeCreatePermanentPrivilege"]
    fn test_refuses_a_link_to_another_directory_with_privilege() {
        let target = TestDirectory::new();
        open_or_create(&target).unwrap();
        let path = TestDirectory::new();
        let _link = create_symbolic_link(&path, &target);

        let expected = format!("it is a link to {}", *target);
        assert_eq!(open_or_create(&path).unwrap_err(), expected);
        assert_eq!(open_directory_at(&path).unwrap_err(), expected);
    }

    #[test]
    #[ignore = "requires SeCreatePermanentPrivilege"]
    fn test_refuses_a_name_taken_by_another_kind_of_object_with_privilege() {
        let path = TestDirectory::new();
        let global_name = path.replacen(NAMESPACE, "Global", 1);
        let event = unsafe { CreateEventW(None, true, false, &HSTRING::from(global_name)) };
        // Safety: the handle was just created and is owned here.
        let _event = unsafe { Owned::new(event.unwrap()) };

        let expected = "the name is taken by another kind of object";
        assert_eq!(open_or_create(&path).unwrap_err(), expected);
        assert_eq!(open_directory_at(&path).unwrap_err(), expected);
    }

    /// A temporary symbolic link at `path` to `target`, kept while the handle is open.
    fn create_symbolic_link(path: &str, target: &str) -> Owned<HANDLE> {
        let target: Vec<u16> = target.encode_utf16().collect();
        let target = unicode_string(&target);
        let mut link = Owned::<HANDLE>::default();
        with_create_temporary_attributes(path, None, |attributes| unsafe {
            NtCreateSymbolicLinkObject(&mut *link, SYMBOLIC_LINK_QUERY, attributes, &target)
        })
        .ok()
        .unwrap();
        link
    }

    /// Path of a directory that no other call returns, in this test process or any other.
    pub fn test_path() -> String {
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        format!(
            r"{NAMESPACE}\_nr-ac-test-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        )
    }

    /// [test_path] of a test that creates directories, which enables `SeCreatePermanentPrivilege`
    /// first. On drop, the directory still holding the path is made temporary, so a test leaves no
    /// permanent directory behind. It panics if that fails, as a leaked directory could collide
    /// with a later run that reuses the process id.
    pub struct TestDirectory(String);

    impl TestDirectory {
        pub fn new() -> Self {
            enable_privilege(SE_CREATE_PERMANENT_PRIVILEGE).expect(
                "run the test as an account holding SeCreatePermanentPrivilege, e.g. SYSTEM",
            );
            Self(test_path())
        }
    }

    impl Deref for TestDirectory {
        type Target = String;

        fn deref(&self) -> &String {
            &self.0
        }
    }

    impl TestDirectory {
        /// Makes the directory holding the path temporary, if any.
        fn make_temporary(&self) -> windows::core::Result<()> {
            let mut directory = Owned::<HANDLE>::default();
            let status = with_open_attributes(&self.0, |attributes| unsafe {
                NtOpenDirectoryObject(&mut *directory, DELETE, attributes)
            });
            // The test may have let the name go already, as it does with a temporary directory.
            if status == STATUS_OBJECT_NAME_NOT_FOUND {
                return Ok(());
            }
            status
                .ok()
                .and_then(|()| unsafe { NtMakeTemporaryObject(*directory) }.ok())
        }
    }

    impl Drop for TestDirectory {
        fn drop(&mut self) {
            // Panicking while another panic unwinds would abort and hide the test failure.
            if let Err(e) = self.make_temporary()
                && !std::thread::panicking()
            {
                panic!("making the test directory {} temporary: {e}", self.0);
            }
        }
    }
}
