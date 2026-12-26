//! Listing of the job directory, which finds the named Job Objects created by this crate.
//!
//! Every job lives in the job directory (see [JobName]), so listing it finds every job, including
//! the permanent ones left by a previous run of the process.

use super::directory;
use super::job_name::JobName;
use super::nt::read_unicode_string;
use crate::job_handle::JobObjectError;
use std::num::NonZeroUsize;
use tracing::debug;
use windows::Wdk::Storage::FileSystem::NtQueryDirectoryObject;
use windows::Win32::Foundation::{
    STATUS_BUFFER_TOO_SMALL, STATUS_MORE_ENTRIES, STATUS_NO_MORE_ENTRIES, UNICODE_STRING,
};

/// Object type name of a Job Object.
const JOB_TYPE: &str = "Job";

/// Size of the first buffer given to the directory query, doubled until the whole list fits.
/// Fits a few dozen jobs with the longest names, so a single query is usually enough.
const INITIAL_BUFFER_BYTES: NonZeroUsize = NonZeroUsize::new(16 * 1024).unwrap();

/// Layout of an entry returned by `NtQueryDirectoryObject` (`OBJECT_DIRECTORY_INFORMATION`), which
/// the `windows` crate does not expose. The list ends with a zeroed entry.
///
/// `repr(C)` is needed because the kernel writes these entries, so the fields must keep the
/// declared order and the C layout. The default Rust layout does not guarantee either.
#[repr(C)]
struct DirectoryEntry {
    name: UNICODE_STRING,
    type_name: UNICODE_STRING,
}

/// Returns the name of every Job Object in the job directory, permanent or not. Use
/// [crate::PermanentJobObject::open] to get a handle to each one.
///
/// Listing the directory needs no privilege, but only the account running this process and
/// `SYSTEM` have access to it. If it does not exist yet, neither does any job, so the list is
/// empty. Like [crate::PermanentJobObject::new], it fails if the directory was not created by the
/// account running this process. Entries that are not jobs, or whose name is not a valid
/// [JobName], `<prefix>_<pid>`, are skipped.
pub fn list_job_names() -> Result<Vec<JobName>, JobObjectError> {
    list_job_names_at(&directory::directory_path(), INITIAL_BUFFER_BYTES)
}

/// Lists the directory at `path`. Entries are listed by position, so a list read across queries
/// can skip or repeat the ones created or deleted in between. It is read in a single query
/// instead, starting with a buffer of `initial_buffer_bytes` and doubling it until the whole list
/// fits.
fn list_job_names_at(
    path: &str,
    initial_buffer_bytes: NonZeroUsize,
) -> Result<Vec<JobName>, JobObjectError> {
    let directory = directory::open_directory_at(path).map_err(|e| {
        JobObjectError(format!("listing JobObjects: opening directory {path}: {e}"))
    })?;
    let Some(directory) = directory else {
        return Ok(Vec::new());
    };

    // `u64` elements keep the buffer aligned for `DirectoryEntry`. A non-zero size guarantees at
    // least one element, so doubling always grows the buffer.
    let mut buffer = vec![0u64; initial_buffer_bytes.get().div_ceil(size_of::<u64>())];
    // Unused, as every query restarts from the first entry.
    let mut context = 0u32;
    loop {
        let status = unsafe {
            NtQueryDirectoryObject(
                *directory,
                Some(buffer.as_mut_ptr().cast()),
                size_of_val(buffer.as_slice()) as u32,
                false.into(),
                true.into(),
                &mut context,
                None,
            )
        };
        match status {
            // Not even one entry fits, or some entries were left out. Scan again from the start
            // with a bigger buffer, so the whole list is read in a single query.
            STATUS_BUFFER_TOO_SMALL | STATUS_MORE_ENTRIES => buffer.resize(buffer.len() * 2, 0),
            // The directory exists but holds no entries at all.
            STATUS_NO_MORE_ENTRIES => return Ok(Vec::new()),
            status => {
                status.ok().map_err(|e| {
                    JobObjectError(format!("listing JobObjects: listing directory {path}: {e}"))
                })?;
                return Ok(job_names_in(&buffer));
            }
        }
    }
}

/// Names of the jobs among the entries `NtQueryDirectoryObject` wrote in `buffer`.
fn job_names_in(buffer: &[u64]) -> Vec<JobName> {
    let entries = buffer.as_ptr().cast::<DirectoryEntry>();
    let capacity = size_of_val(buffer) / size_of::<DirectoryEntry>();
    let mut names = Vec::new();
    for i in 0..capacity {
        // Safety: `i` is within the buffer, which is aligned for the entries, and the kernel wrote
        // them up to a zeroed one.
        let entry = unsafe { &*entries.add(i) };
        if entry.name.Buffer.is_null() {
            break;
        }
        // Safety: the strings point inside `buffer`, which is alive and not modified here.
        let (name, type_name) = unsafe {
            (
                read_unicode_string(&entry.name),
                read_unicode_string(&entry.type_name),
            )
        };
        if type_name != JOB_TYPE {
            debug!(
                name,
                type_name, "Skipping directory entry that is not a job"
            );
            continue;
        }
        match JobName::try_from(name.as_str()) {
            Ok(job_name) => names.push(job_name),
            Err(e) => debug!(name, "Skipping job with an invalid name: {e}"),
        }
    }
    names
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::permanent::directory::tests::TestDirectory;
    use crate::permanent::job_name::tests::fake_pid;
    use crate::permanent::job_name::{JobNamePrefix, NAMESPACE};
    use crate::permanent::security::permanent_object_descriptor;
    use crate::permanent::tests::create_new_named_temporary_job_object;
    use rstest::rstest;
    use std::mem::offset_of;
    use windows::Win32::System::Threading::CreateEventW;
    use windows::core::{HSTRING, Owned};

    #[test]
    fn test_directory_entry_layout_matches_object_directory_information() {
        assert_eq!(offset_of!(DirectoryEntry, name), 0);
        assert_eq!(
            offset_of!(DirectoryEntry, type_name),
            size_of::<UNICODE_STRING>()
        );
        assert_eq!(size_of::<DirectoryEntry>(), 2 * size_of::<UNICODE_STRING>());
    }

    #[rstest]
    #[case::initial_buffer(INITIAL_BUFFER_BYTES)]
    // Smaller than one entry, so the buffer grows through both too-small statuses.
    #[case::growing_buffer(NonZeroUsize::new(size_of::<u64>()).unwrap())]
    #[ignore = "requires SeCreatePermanentPrivilege"]
    fn test_lists_the_named_jobs_in_the_job_directory_with_privilege(
        #[case] initial_buffer_bytes: NonZeroUsize,
    ) {
        let path = TestDirectory::new();
        let name = JobName::new(&JobNamePrefix::try_from("test-list").unwrap(), fake_pid());
        directory::open_or_create(&path).unwrap();
        assert_eq!(list_job_names_at(&path, initial_buffer_bytes).unwrap(), []);

        // A temporary named job lives as long as its handle, which is enough to be listed.
        let descriptor = permanent_object_descriptor().unwrap();
        let job = create_new_named_temporary_job_object(&format!(r"{}\{name}", *path), &descriptor)
            .unwrap();
        assert_eq!(
            list_job_names_at(&path, initial_buffer_bytes).unwrap(),
            [name]
        );

        drop(job);
        assert_eq!(list_job_names_at(&path, initial_buffer_bytes).unwrap(), []);
    }

    #[test]
    #[ignore = "requires SeCreatePermanentPrivilege"]
    fn test_skips_entries_that_are_not_jobs_or_have_an_invalid_name_with_privilege() {
        let path = TestDirectory::new();
        directory::open_or_create(&path).unwrap();
        let descriptor = permanent_object_descriptor().unwrap();
        let job_at = |leaf: &str| {
            create_new_named_temporary_job_object(&format!(r"{}\{leaf}", *path), &descriptor)
                .unwrap()
        };

        let valid = JobName::new(&JobNamePrefix::try_from("valid-job").unwrap(), fake_pid());
        let _valid_job = job_at(&valid.to_string());
        // Valid name, but not a job. There is no Win32 way to create an event by NT path, so it
        // uses the `Global\` alias of the namespace.
        let event_name = JobName::new(&JobNamePrefix::try_from("valid-event").unwrap(), fake_pid());
        let event_path = format!(r"{}\{event_name}", path.replacen(NAMESPACE, "Global", 1));
        // Safety: the handle is just created and owned here.
        let _event = unsafe {
            Owned::new(CreateEventW(None, true, false, &HSTRING::from(event_path)).unwrap())
        };
        // Jobs, but their names are not valid `JobName`s.
        let _invalid = job_at("invalid name.");
        let _without_pid = job_at("job-without-pid");

        let names = list_job_names_at(&path, INITIAL_BUFFER_BYTES).unwrap();
        assert_eq!(names, vec![valid]);
    }
}
