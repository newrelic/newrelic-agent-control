use super::super::utils::validate_path;
use super::LocalFile;
use super::replacer::replace_file;
use std::io;
use std::path::Path;
use tracing::instrument;

/// Copies a file on disk, keeping the destination's permissions consistent with the source.
pub trait FileCopier {
    /// Copies the file at `from` to the file at `to`, creating `to` or replacing it.
    ///
    /// `to` is replaced rather than written in place, so it can be a running executable.
    ///
    /// The copy is byte-for-byte, so non-UTF-8 binaries are preserved exactly, and the destination
    /// keeps the permissions a plain copy yields: on Unix the source's mode bits are carried over
    /// (e.g. the executable bit); on Windows the destination takes the default ACL for its location.
    ///
    /// The destination's parent directory must already exist.
    fn copy(&self, from: &Path, to: &Path) -> io::Result<()>;
}

impl FileCopier for LocalFile {
    /// Copies `from` to `to` byte-for-byte, leaving the destination with the permissions a plain
    /// copy yields (the source's mode on Unix; the default ACL on Windows), fsynced so the data is
    /// durable before the caller proceeds.
    ///
    /// The copy is staged next to `to` and renamed over it instead of overwriting `to` in place,
    /// which fails if `to` is a running executable (`ETXTBSY` on Unix, a sharing violation on
    /// Windows).
    #[instrument(skip_all, fields(from = %from.display(), to = %to.display()))]
    fn copy(&self, from: &Path, to: &Path) -> io::Result<()> {
        validate_path(to)?;

        replace_file(to, from)
    }
}

#[cfg(test)]
#[allow(missing_docs)] // test-support code
pub mod tests {
    use super::*;
    use std::fs;

    /// A byte-for-byte copy preserves non-UTF-8 content and the source file's mode (whatever it is,
    /// executable or not) rather than forcing a fixed mode.
    #[cfg(unix)]
    #[test]
    fn test_copy_preserves_non_utf8_bytes_and_source_mode() {
        use std::os::unix::fs::PermissionsExt;

        let bytes = [0xFFu8, 0xFE, 0x00, 0x01, b'h', b'i'];

        // The low 9 bits of a Unix mode (rwxrwxrwx); the rest of `st_mode` holds the file-type and
        // setuid/setgid/sticky bits, which we don't compare here.
        const PERMISSION_BITS: u32 = 0o777;

        // Both an executable and a non-executable source mode must be reproduced on the copy.
        let source_modes: [u32; 2] = [0o644, 0o755];
        for mode in source_modes {
            let dir = tempfile::tempdir().unwrap();
            let src = dir.path().join("bin");
            let dst = dir.path().join("copied-bin");

            fs::write(&src, bytes).unwrap();
            fs::set_permissions(&src, fs::Permissions::from_mode(mode)).unwrap();

            LocalFile.copy(&src, &dst).unwrap();

            let dst_mode = fs::metadata(&dst).unwrap().permissions().mode() & PERMISSION_BITS;
            assert_eq!(fs::read(&dst).unwrap(), bytes, "content must be preserved");
            assert_eq!(
                dst_mode, mode,
                "destination must preserve the source's mode {mode:#o}"
            );
        }
    }

    #[test]
    fn test_copy_overwrites_existing_destination() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        let dst = dir.path().join("dst");
        fs::write(&src, "new").unwrap();
        fs::write(&dst, "older content with greater len").unwrap();

        LocalFile.copy(&src, &dst).unwrap();

        assert_eq!(fs::read_to_string(&dst).unwrap(), "new");
    }

    /// A missing source surfaces an error (and never creates the destination).
    #[test]
    fn test_copy_missing_source_errors() {
        let dir = tempfile::tempdir().unwrap();
        let dst = dir.path().join("dst");

        let result = LocalFile.copy(&dir.path().join("does-not-exist"), &dst);

        assert!(result.is_err());
        assert!(!dst.exists());
    }

    /// The destination path is validated before any I/O: `..` components are rejected.
    #[test]
    fn test_copy_rejects_parent_dir_in_destination() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        fs::write(&src, "data").unwrap();

        let result = LocalFile.copy(&src, Path::new("some/path/../../etc/passwd"));

        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("dots disallowed in path")
        );
    }

    /// The destination is replaced, never written in place: a handle opened on the previous file
    /// (as a running executable's mapping is) keeps seeing the old content. Writing in place is
    /// what fails with `ETXTBSY` on Unix and a sharing violation on Windows.
    #[cfg(unix)]
    #[test]
    fn test_copy_replaces_destination_instead_of_writing_in_place() {
        use std::io::Read;

        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        let dst = dir.path().join("dst");
        fs::write(&src, "new").unwrap();
        fs::write(&dst, "old").unwrap();
        let mut old_handle = fs::File::open(&dst).unwrap();

        LocalFile.copy(&src, &dst).unwrap();

        let mut seen_through_old_handle = String::new();
        old_handle
            .read_to_string(&mut seen_through_old_handle)
            .unwrap();
        assert_eq!(seen_through_old_handle, "old");
        assert_eq!(fs::read_to_string(&dst).unwrap(), "new");
    }

    #[test]
    fn test_copy_leaves_no_extra_files_next_to_the_destination() {
        let dir = tempfile::tempdir().unwrap();
        let src_dir = tempfile::tempdir().unwrap();
        let src = src_dir.path().join("src");
        let dst = dir.path().join("dst");
        fs::write(&src, "new").unwrap();
        fs::write(&dst, "old").unwrap();

        LocalFile.copy(&src, &dst).unwrap();
        LocalFile.copy(&src, &dir.path().join("created")).unwrap();

        let mut entries: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        entries.sort();
        assert_eq!(entries, ["created", "dst"]);
    }

    /// A copied executable must stay runnable: copy the running test binary and launch the copy.
    /// The earlier implementation dropped `FILE_EXECUTE`, which this would have caught.
    #[cfg(windows)]
    #[test]
    fn test_copied_executable_is_still_executable() {
        use std::process::{Command, Stdio};

        let source = std::env::current_exe().expect("path to the running test executable");
        let dir = tempfile::tempdir().unwrap();
        let dst = dir.path().join("copied-test-bin.exe");

        LocalFile.copy(&source, &dst).unwrap();

        // `--list` makes the test harness exit 0 without running any test; a successful launch
        // proves the copy is executable (a missing `FILE_EXECUTE` would fail the spawn instead).
        let status = Command::new(&dst)
            .arg("--list")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .expect("the copied executable should be launchable");

        assert!(
            status.success(),
            "copied executable failed to run: {status:?}"
        );
    }
}
