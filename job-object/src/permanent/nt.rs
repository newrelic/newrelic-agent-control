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
    HANDLE, NTSTATUS, OBJ_CASE_INSENSITIVE, OBJ_PERMANENT, OBJECT_ATTRIBUTE_FLAGS, UNICODE_STRING,
};
use windows::core::PWSTR;

#[link(name = "ntdll", kind = "raw-dylib")]
unsafe extern "system" {
    /// Makes a named object permanent, so it keeps its name after its last handle is closed. It
    /// needs `SeCreatePermanentPrivilege`. The `windows` crate exposes only its counterpart,
    /// `NtMakeTemporaryObject`.
    pub(super) fn NtMakePermanentObject(handle: HANDLE) -> NTSTATUS;

    /// Creates the job named by `attributes`. The `windows` crate does not expose it.
    pub(super) fn NtCreateJobObject(
        handle: *mut HANDLE,
        access: u32,
        attributes: *const OBJECT_ATTRIBUTES,
    ) -> NTSTATUS;

    /// Opens the job named by `attributes`. The `windows` crate does not expose it.
    pub(super) fn NtOpenJobObject(
        handle: *mut HANDLE,
        access: u32,
        attributes: *const OBJECT_ATTRIBUTES,
    ) -> NTSTATUS;
}

/// `JOB_OBJECT_ALL_ACCESS`, the rights of the handle returned on creation.
pub(super) const JOB_OBJECT_ALL_ACCESS: u32 = 0x1F_001F;

/// Calls `f` with the attributes of the object at the NT `path`, secured by `descriptor` if it is
/// created. They point to buffers that only live during the call.
///
/// It takes a closure because the attributes hold raw pointers to the UTF-16 name, which the
/// compiler does not track. Returning them would let that name be dropped while they still point
/// to it; calling `f` here keeps it alive for as long as the attributes are used.
pub(super) fn with_attributes<T>(
    path: &str,
    descriptor: Option<&LocalMemory>,
    f: impl FnOnce(&OBJECT_ATTRIBUTES) -> T,
) -> T {
    with_flags(path, descriptor, OBJ_CASE_INSENSITIVE, f)
}

/// Like [with_attributes], but the object is created permanent: it keeps its name after its last
/// handle is closed. The kernel requires `SeCreatePermanentPrivilege` for it, and creation fails
/// without it, so there is no moment where the object exists as temporary.
pub(super) fn with_permanent_attributes<T>(
    path: &str,
    descriptor: Option<&LocalMemory>,
    f: impl FnOnce(&OBJECT_ATTRIBUTES) -> T,
) -> T {
    with_flags(
        path,
        descriptor,
        OBJECT_ATTRIBUTE_FLAGS(OBJ_CASE_INSENSITIVE.0 | OBJ_PERMANENT.0),
        f,
    )
}

fn with_flags<T>(
    path: &str,
    descriptor: Option<&LocalMemory>,
    flags: OBJECT_ATTRIBUTE_FLAGS,
    f: impl FnOnce(&OBJECT_ATTRIBUTES) -> T,
) -> T {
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
