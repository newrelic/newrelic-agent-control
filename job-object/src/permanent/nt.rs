//! Raw access to the object manager through `ntdll`: the functions the `windows` crate does not
//! expose, and the helpers to name objects by NT path.
//!
//! The `windows` crate does expose `CreateJobObjectW` and `OpenJobObjectW`, but they take Win32
//! names, which reach the job directory through the `Global\` alias. The directory only has an NT
//! API, so jobs use `NtCreateJobObject` and `NtOpenJobObject` to be named by the same NT path
//! (see [crate::JobName]), with no translation between the two schemes.

use super::security::LocalMemory;
use windows::Wdk::Foundation::OBJECT_ATTRIBUTES;
use windows::Win32::Foundation::{
    HANDLE, NTSTATUS, OBJ_PERMANENT, OBJECT_ATTRIBUTE_FLAGS, UNICODE_STRING,
};
use windows::Win32::Storage::FileSystem::{STANDARD_RIGHTS_REQUIRED, SYNCHRONIZE};
use windows::Win32::System::SystemServices::{
    JOB_OBJECT_ASSIGN_PROCESS, JOB_OBJECT_IMPERSONATE, JOB_OBJECT_QUERY, JOB_OBJECT_SET_ATTRIBUTES,
    JOB_OBJECT_SET_SECURITY_ATTRIBUTES, JOB_OBJECT_TERMINATE,
};
use windows::core::PWSTR;

/// Empty `OBJECT_ATTRIBUTE_FLAGS`: no `OBJ_*` flag is set.
const NO_FLAGS: OBJECT_ATTRIBUTE_FLAGS = OBJECT_ATTRIBUTE_FLAGS(0);

#[link(name = "ntdll", kind = "raw-dylib")]
unsafe extern "system" {
    /// Creates the job named by `attributes` and stores a handle to it in `handle`, opened with
    /// the `access` rights (see [JOB_OBJECT_ALL_ACCESS]).
    ///
    /// The name, the permanent flag and the security descriptor of the job all come from
    /// `attributes` (see [with_create_permanent_attributes]). If an object with that name already
    /// exists, it fails with `STATUS_OBJECT_NAME_COLLISION` (or `STATUS_OBJECT_TYPE_MISMATCH` if
    /// it is not a job) and leaves it untouched. The caller owns the returned handle and must
    /// close it. The `windows` crate does not expose it.
    pub(super) fn NtCreateJobObject(
        handle: *mut HANDLE,
        access: u32,
        attributes: *const OBJECT_ATTRIBUTES,
    ) -> NTSTATUS;

    /// Opens the existing job named by `attributes` and stores a handle to it in `handle`, with
    /// the `access` rights requested.
    ///
    /// Only the name and the flags of `attributes` matter here. The security descriptor is ignored,
    /// because the job already has one and the access check runs against it. It fails with
    /// `STATUS_OBJECT_NAME_NOT_FOUND` if the job does not exist, and with
    /// `STATUS_ACCESS_DENIED` if the caller lacks the requested rights. The caller owns the
    /// returned handle and must close it. The `windows` crate does not expose it.
    pub(super) fn NtOpenJobObject(
        handle: *mut HANDLE,
        access: u32,
        attributes: *const OBJECT_ATTRIBUTES,
    ) -> NTSTATUS;
}

/// `JOB_OBJECT_ALL_ACCESS`, the rights of the handle returned on creation. The `windows` crate
/// does not define it, so it is built as the Windows SDK does: the standard rights plus the six
/// job-specific ones (`0x1F_003F`).
pub(super) const JOB_OBJECT_ALL_ACCESS: u32 = STANDARD_RIGHTS_REQUIRED.0
    | SYNCHRONIZE.0
    | JOB_OBJECT_ASSIGN_PROCESS
    | JOB_OBJECT_SET_ATTRIBUTES
    | JOB_OBJECT_QUERY
    | JOB_OBJECT_TERMINATE
    | JOB_OBJECT_SET_SECURITY_ATTRIBUTES
    | JOB_OBJECT_IMPERSONATE;

/// Calls `f` with the attributes to open the existing object at the NT `path`. See
/// [with_object_attributes].
pub(super) fn with_open_attributes(
    path: &str,
    f: impl FnOnce(&OBJECT_ATTRIBUTES) -> NTSTATUS,
) -> NTSTATUS {
    with_object_attributes(path, None, NO_FLAGS, f)
}

/// Calls `f` with the attributes to create the object at the NT `path`, secured by `descriptor`.
/// See [with_object_attributes].
///
/// The object is created permanent: it keeps its name after its last handle is closed. The kernel
/// requires `SeCreatePermanentPrivilege` for it, and creation fails without it, so there is no
/// moment where the object exists as temporary.
pub(super) fn with_create_permanent_attributes(
    path: &str,
    descriptor: &LocalMemory,
    f: impl FnOnce(&OBJECT_ATTRIBUTES) -> NTSTATUS,
) -> NTSTATUS {
    with_object_attributes(path, Some(descriptor), OBJ_PERMANENT, f)
}

/// Calls `f` with the attributes of the object at the NT `path`, with the given `flags`, and
/// secured by `descriptor` if it is created. They point to buffers that only live during the call.
///
/// It takes a closure because the attributes hold raw pointers to the UTF-16 name, which the
/// compiler does not track. Returning them would let that name be dropped while they still point
/// to it; calling `f` here keeps it alive for as long as the attributes are used.
fn with_object_attributes(
    path: &str,
    descriptor: Option<&LocalMemory>,
    flags: OBJECT_ATTRIBUTE_FLAGS,
    f: impl FnOnce(&OBJECT_ATTRIBUTES) -> NTSTATUS,
) -> NTSTATUS {
    let path: Vec<u16> = path.encode_utf16().collect();
    let name = unicode_string(&path);
    let attributes = OBJECT_ATTRIBUTES {
        Length: size_of::<OBJECT_ATTRIBUTES>() as u32,
        ObjectName: &name,
        Attributes: flags,
        SecurityDescriptor: descriptor.map_or(std::ptr::null(), |d| d.as_ptr().cast()),
        ..Default::default()
    };
    f(&attributes)
}

/// `UNICODE_STRING` pointing to `wide`, which must outlive it.
pub(super) fn unicode_string(wide: &[u16]) -> UNICODE_STRING {
    let byte_len = size_of_val(wide) as u16;
    UNICODE_STRING {
        Length: byte_len,
        MaximumLength: byte_len,
        Buffer: PWSTR(wide.as_ptr().cast_mut()),
    }
}

/// # Safety
///
/// `string` must point to `Length` bytes of valid UTF-16.
pub(super) unsafe fn read_unicode_string(string: &UNICODE_STRING) -> String {
    let units = unsafe {
        std::slice::from_raw_parts(string.Buffer.0, string.Length as usize / size_of::<u16>())
    };
    String::from_utf16_lossy(units)
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    #[link(name = "ntdll", kind = "raw-dylib")]
    unsafe extern "system" {
        /// Makes a named object permanent, so it keeps its name after its last handle is closed. It
        /// needs `SeCreatePermanentPrivilege`. The `windows` crate exposes only its counterpart,
        /// `NtMakeTemporaryObject`.
        pub fn NtMakePermanentObject(handle: HANDLE) -> NTSTATUS;
    }

    /// Calls `f` with the attributes to create the temporary object at the NT `path`, secured by
    /// `descriptor` if given, or by the default one otherwise. See [with_object_attributes].
    pub fn with_create_temporary_attributes(
        path: &str,
        descriptor: Option<&LocalMemory>,
        f: impl FnOnce(&OBJECT_ATTRIBUTES) -> NTSTATUS,
    ) -> NTSTATUS {
        with_object_attributes(path, descriptor, NO_FLAGS, f)
    }
}
