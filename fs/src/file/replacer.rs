//! Replacing files on disk without writing them in place.
//!
//! Overwriting a file in place fails when it is a running executable (`ETXTBSY` on Unix, a
//! sharing violation on Windows). Instead, the new content is staged in a temporary file in the
//! same directory (so the final rename is atomic) and renamed over the target.

use std::fs::{self, Permissions};
use std::io;
use std::path::{Path, PathBuf};
use tempfile::TempPath;
use tracing::debug;
#[cfg(windows)]
use tracing::error;

/// File extension appended to a file's name when it is moved out of the way (e.g. `tool.exe.bak`).
pub const BACKUP_SUFFIX: &str = "bak";

/// Marks the temporary files created while staging a copy.
const TEMP_MARKER: &str = "__temp__";

/// Marks the files a locked target is moved to while it is replaced on Windows.
#[cfg(windows)]
const VACATED_MARKER: &str = "__vacated__";

/// Returns the path a file at `path` is moved to when it is backed up or vacated.
pub fn backup_path(path: &Path) -> PathBuf {
    let file_name = path
        .file_name()
        .map(|f| format!("{}.{BACKUP_SUFFIX}", f.to_string_lossy()))
        .unwrap_or_else(|| format!("replaced_file.{BACKUP_SUFFIX}"));
    path.with_file_name(file_name)
}

/// Prefix of the files a locked target is vacated to. Each vacated file gets a unique name, so one
/// that a running process still locks never blocks the next replacement.
#[cfg(windows)]
fn vacated_prefix(target: &Path) -> String {
    let name = target.file_name().unwrap_or_default().to_string_lossy();
    format!(".{name}.{VACATED_MARKER}")
}

/// Removes the files left by earlier replacements whose old file was still locked. Best-effort:
/// one is still locked if its process is still running.
#[cfg(windows)]
fn remove_stale_vacated(target: &Path) {
    let Some(parent) = target.parent() else {
        return;
    };
    let Ok(entries) = fs::read_dir(parent) else {
        return;
    };
    let prefix = vacated_prefix(target);
    for entry in entries.flatten() {
        if entry.file_name().to_string_lossy().starts_with(&prefix) {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// Moves `target` out of the way to a new unique path next to it, and returns that path.
#[cfg(windows)]
fn vacate(target: &Path) -> io::Result<PathBuf> {
    let parent = target.parent().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "path has no parent directory")
    })?;
    // Reserves a unique name; the empty placeholder is replaced by the rename.
    let vacated = tempfile::Builder::new()
        .prefix(&vacated_prefix(target))
        .tempfile_in(parent)?
        .into_temp_path()
        .keep()
        .map_err(|e| e.error)?;
    if let Err(err) = fs::rename(target, &vacated) {
        let _ = fs::remove_file(&vacated);
        return Err(err);
    }
    Ok(vacated)
}

/// Copies `source` into a new temporary file in the directory of `target` and gives it
/// `permissions`. The data is fsynced. The temporary file is removed when the returned
/// [`TempPath`] is dropped, unless it has been renamed away.
///
/// The temporary file is in the same directory as `target` so that renaming it over `target` stays
/// on one filesystem and is therefore atomic. `source` is only ever read.
pub fn stage_copy(target: &Path, source: &Path, permissions: &Permissions) -> io::Result<TempPath> {
    let parent = target.parent().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "path has no parent directory")
    })?;
    let prefix = match target.file_stem() {
        Some(stem) => format!(".{}.{TEMP_MARKER}", stem.to_string_lossy()),
        None => format!(".{TEMP_MARKER}"),
    };

    let staged = tempfile::Builder::new()
        .prefix(&prefix)
        .tempfile_in(parent)?
        .into_temp_path();
    debug!(source = %source.display(), staged = %staged.display(), "Staging copy");

    fs::copy(source, &staged)?;
    // `fs::copy` on Unix also copies the source's permission bits, which would override these.
    fs::set_permissions(&staged, permissions.clone())?;
    // `sync_all` on Windows needs GENERIC_WRITE, hence the write access.
    #[cfg(windows)]
    let staged_file = fs::OpenOptions::new().write(true).open(&staged)?;
    #[cfg(not(windows))]
    let staged_file = fs::File::open(&staged)?;
    staged_file.sync_all()?;
    Ok(staged)
}

/// Replaces (or creates) `target` with a copy of `source`, which takes the source's permissions.
///
/// `target` is never written in place, so it may be a running executable. No backup is left
/// behind: on Windows `target` is renamed to a unique `.<name>.__vacated__*` file and removed right
/// away, or by the next call if it is still locked.
pub fn replace_file(target: &Path, source: &Path) -> io::Result<()> {
    #[cfg(windows)]
    remove_stale_vacated(target);

    let permissions = source.metadata()?.permissions();
    let staged = stage_copy(target, source, &permissions)?;

    // A running `.exe` on Windows cannot be replaced by a rename (`MoveFileEx` needs delete
    // access to the destination), but it can itself be renamed out of the way: the image loader
    // opens it with `FILE_SHARE_DELETE`. On Unix renaming over it is enough.
    #[cfg(windows)]
    let vacated = if target.exists() {
        Some(vacate(target)?)
    } else {
        None
    };

    let renamed = fs::rename(&staged, target);

    #[cfg(windows)]
    if let Some(vacated) = vacated {
        match &renamed {
            Err(_) => {
                if let Err(restore_err) = fs::rename(&vacated, target) {
                    error!(%restore_err, "Failed to restore the replaced file");
                }
            }
            Ok(()) => {
                if let Err(err) = fs::remove_file(&vacated) {
                    debug!(%err, "Replaced file is still locked, it will be removed by the next replacement");
                }
            }
        }
    }
    renamed
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    /// Names of all entries in `dir`, sorted.
    fn dir_entries(dir: &Path) -> Vec<String> {
        let mut entries: Vec<_> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        entries.sort();
        entries
    }

    #[test]
    fn test_backup_path_appends_to_the_full_file_name() {
        assert_eq!(
            backup_path(Path::new("/some/path/binary")),
            PathBuf::from("/some/path/binary.bak")
        );
        assert_eq!(
            backup_path(Path::new("/some/path/binary.exe")),
            PathBuf::from("/some/path/binary.exe.bak"),
            "the suffix is appended, the extension is not replaced"
        );
    }

    #[test]
    fn test_replace_creates_missing_target() {
        let dir = TempDir::new().unwrap();
        let target = dir.path().join("program");
        let source = dir.path().join("program-new");
        fs::write(&source, b"new binary").unwrap();

        replace_file(&target, &source).unwrap();

        assert_eq!(fs::read(&target).unwrap(), b"new binary");
        assert_eq!(
            dir_entries(dir.path()),
            ["program", "program-new"],
            "no temp or backup files should be left behind"
        );
    }

    #[test]
    fn test_replace_existing_target_leaves_no_backup() {
        let dir = TempDir::new().unwrap();
        let target = dir.path().join("program");
        let source = dir.path().join("program-new");
        fs::write(&target, b"old binary").unwrap();
        fs::write(&source, b"new binary").unwrap();

        replace_file(&target, &source).unwrap();

        assert_eq!(fs::read(&target).unwrap(), b"new binary");
        assert_eq!(dir_entries(dir.path()), ["program", "program-new"]);
        assert!(source.exists(), "the source must only be read");
    }

    #[cfg(windows)]
    #[test]
    fn test_replace_removes_stale_backup_from_a_previous_replacement() {
        let dir = TempDir::new().unwrap();
        let target = dir.path().join("program");
        let source = dir.path().join("program-new");
        fs::write(&target, b"old binary").unwrap();
        fs::write(&source, b"new binary").unwrap();
        fs::write(
            dir.path().join(".program.__vacated__stale"),
            b"left by a locked replacement",
        )
        .unwrap();

        replace_file(&target, &source).unwrap();

        assert_eq!(dir_entries(dir.path()), ["program", "program-new"]);
    }

    #[test]
    fn test_replace_with_missing_source_keeps_target() {
        let dir = TempDir::new().unwrap();
        let target = dir.path().join("program");
        fs::write(&target, b"old binary").unwrap();

        let err = replace_file(&target, &dir.path().join("missing")).unwrap_err();

        assert_eq!(err.kind(), io::ErrorKind::NotFound);
        assert_eq!(fs::read(&target).unwrap(), b"old binary");
        assert_eq!(dir_entries(dir.path()), ["program"]);
    }

    #[test]
    fn test_replace_does_not_write_the_old_file_in_place() {
        use std::io::Read;

        let dir = TempDir::new().unwrap();
        let target = dir.path().join("program");
        let source = dir.path().join("program-new");
        fs::write(&target, b"old").unwrap();
        fs::write(&source, b"new").unwrap();
        // A handle on the previous file, as a running executable's mapping is.
        let mut old_handle = fs::File::open(&target).unwrap();

        replace_file(&target, &source).unwrap();

        let mut seen = String::new();
        old_handle.read_to_string(&mut seen).unwrap();
        assert_eq!(seen, "old");
        assert_eq!(fs::read(&target).unwrap(), b"new");
    }

    /// The target takes the source's mode (like `fs::copy`), not the old target's: a new
    /// executable must stay executable even if the file it replaces was not.
    #[cfg(unix)]
    #[test]
    fn test_replace_uses_source_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let dir = TempDir::new().unwrap();
        let target = dir.path().join("program");
        let source = dir.path().join("program-new");
        fs::write(&target, b"old binary").unwrap();
        fs::write(&source, b"new binary").unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o600)).unwrap();
        fs::set_permissions(&source, fs::Permissions::from_mode(0o755)).unwrap();

        replace_file(&target, &source).unwrap();

        let mode = fs::metadata(&target).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o755);
    }

    #[test]
    fn test_stage_copy_creates_distinct_prefixed_files_next_to_the_target() {
        let dir = TempDir::new().unwrap();
        let target = dir.path().join("current_binary");
        let source = dir.path().join("new_binary");
        fs::write(&source, b"new").unwrap();
        let permissions = fs::metadata(&source).unwrap().permissions();

        let first = stage_copy(&target, &source, &permissions).unwrap();
        let second = stage_copy(&target, &source, &permissions).unwrap();

        assert_ne!(first.as_ref() as &Path, second.as_ref() as &Path);
        for staged in [&first, &second] {
            assert_eq!(fs::read(staged).unwrap(), b"new");
            assert_eq!(staged.parent(), target.parent());
            let name = staged.file_name().unwrap().to_str().unwrap();
            assert!(name.starts_with(".current_binary.__temp__"), "{name}");
        }
    }

    #[test]
    fn test_stage_copy_applies_the_given_permissions_not_the_sources() {
        let dir = TempDir::new().unwrap();
        let target = dir.path().join("current_binary");
        let source = dir.path().join("new_binary");
        fs::write(&source, b"new binary").unwrap();
        let mut read_only = fs::metadata(&source).unwrap().permissions();
        read_only.set_readonly(true);
        fs::set_permissions(&source, read_only).unwrap();
        let writable_reference = dir.path().join("writable_reference");
        fs::write(&writable_reference, b"").unwrap();
        let writable = fs::metadata(&writable_reference).unwrap().permissions();

        let staged = stage_copy(&target, &source, &writable).unwrap();

        assert!(!fs::metadata(&staged).unwrap().permissions().readonly());
    }

    /// Reproduces the original bug: writing in place over a running executable fails with
    /// `ETXTBSY`; replacing it must succeed and leave the running process untouched.
    #[cfg(target_os = "linux")]
    #[test]
    fn test_replace_a_running_executable() {
        use std::process::Command;

        let dir = TempDir::new().unwrap();
        // Named like the original: multicall `sleep` implementations (e.g. uutils coreutils)
        // pick their behavior from the executable's name.
        let target = dir.path().join("sleep");
        let source = dir.path().join("sleep-new");
        fs::copy("/bin/sleep", &target).unwrap();
        fs::write(&source, b"new binary").unwrap();
        let mut running = Command::new(&target).arg("30").spawn().unwrap();
        fs::write(&target, b"in place").expect_err("in-place writes to a running binary fail");

        let result = replace_file(&target, &source);
        let still_running = running.try_wait().unwrap().is_none();
        running.kill().unwrap();
        running.wait().unwrap();

        result.unwrap();
        assert!(
            still_running,
            "replacing must not disturb the running process"
        );
        assert_eq!(fs::read(&target).unwrap(), b"new binary");
        assert_eq!(dir_entries(dir.path()), ["sleep", "sleep-new"]);
    }

    /// Opens `path` as the Windows image loader does (`FILE_SHARE_READ | FILE_SHARE_DELETE`, no
    /// write sharing): the file can be renamed but not deleted or overwritten while it is held.
    #[cfg(windows)]
    fn lock_for_execution(path: &Path) -> windows::Win32::Foundation::HANDLE {
        use std::os::windows::ffi::OsStrExt;
        use windows::Win32::Foundation::GENERIC_READ;
        use windows::Win32::Storage::FileSystem::{
            CreateFileW, FILE_SHARE_DELETE, FILE_SHARE_MODE, FILE_SHARE_READ, OPEN_EXISTING,
        };

        let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        unsafe {
            CreateFileW(
                windows::core::PCWSTR(wide.as_ptr()),
                GENERIC_READ.0,
                FILE_SHARE_MODE(FILE_SHARE_READ.0 | FILE_SHARE_DELETE.0),
                None,
                OPEN_EXISTING,
                Default::default(),
                None,
            )
        }
        .unwrap()
    }

    /// A target mapped by the Windows image loader is replaced by renaming it away. The vacated
    /// file cannot be deleted while the lock is held, so it is removed by the next replacement.
    #[cfg(windows)]
    #[test]
    fn test_replace_an_executable_locked_for_execution_then_clean_up() {
        use windows::Win32::Foundation::CloseHandle;

        let dir = TempDir::new().unwrap();
        let target = dir.path().join("program.exe");
        let source = dir.path().join("program-new.exe");
        fs::write(&target, b"old binary").unwrap();
        fs::write(&source, b"new binary").unwrap();
        let lock = lock_for_execution(&target);

        let locked_result = replace_file(&target, &source);
        unsafe { CloseHandle(lock).unwrap() };
        locked_result.unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"new binary");

        fs::write(&source, b"newer binary").unwrap();
        replace_file(&target, &source).unwrap();

        assert_eq!(fs::read(&target).unwrap(), b"newer binary");
        assert_eq!(dir_entries(dir.path()), ["program-new.exe", "program.exe"]);
    }

    /// A vacated file that is still locked when the next replacement happens must not make it
    /// fail: each replacement vacates to its own unique name.
    #[cfg(windows)]
    #[test]
    fn test_replace_while_a_previously_vacated_file_is_still_locked() {
        use windows::Win32::Foundation::CloseHandle;

        let dir = TempDir::new().unwrap();
        let target = dir.path().join("program.exe");
        let source = dir.path().join("program-new.exe");
        fs::write(&target, b"v1").unwrap();
        fs::write(&source, b"v2").unwrap();
        let lock = lock_for_execution(&target);
        replace_file(&target, &source).unwrap();

        fs::write(&source, b"v3").unwrap();
        let second = replace_file(&target, &source);
        unsafe { CloseHandle(lock).unwrap() };

        second.unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"v3");

        fs::write(&source, b"v4").unwrap();
        replace_file(&target, &source).unwrap();
        assert_eq!(dir_entries(dir.path()), ["program-new.exe", "program.exe"]);
    }
}
