use crate::detect::detect_base;
use crate::naming::CGROUP_ROOT;
use crate::{CgroupName, CgroupOperation, CgroupTrackerError, CgroupVersion, PidCgroupPrefix};
use nix::errno::Errno;
use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;
use std::ffi::CString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, Write};
use std::os::fd::AsFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::time::Duration;
use tracing::debug;

const PROCS_FILE: &str = "cgroup.procs";
const KILL_FILE: &str = "cgroup.kill";
const MAX_KILL_ATTEMPTS: u32 = 50;
const KILL_RETRY_INTERVAL: Duration = Duration::from_millis(100);

/// Creates, attaches to, kills and removes the cgroups of sub-agent executables.
#[derive(Debug, Clone)]
pub struct CgroupTracker {
    base: PathBuf,
    version: CgroupVersion,
}

impl CgroupTracker {
    /// Detects the cgroup version and base cgroup from `/proc/self`.
    pub fn detect() -> Result<Self, CgroupTrackerError> {
        let open_file = |path: &str| {
            File::open(path)
                .map(BufReader::new)
                .map_err(CgroupTrackerError::io(
                    CgroupOperation::Open,
                    Path::new(path),
                ))
        };
        let (base, version) = detect_base(
            open_file("/proc/self/mountinfo")?,
            open_file("/proc/self/cgroup")?,
        )
        .map_err(CgroupTrackerError::Detect)?;
        Ok(Self::from_parts(base, version))
    }

    /// Uses an explicit base directory and cgroup version, skipping detection.
    ///
    /// Useful for non-standard cgroup mounts, resuming from a previously detected base, or
    /// tests using a temporary directory. The base is not validated.
    pub fn from_parts(base: impl Into<PathBuf>, version: CgroupVersion) -> Self {
        Self {
            base: base.into(),
            version,
        }
    }

    /// Base directory under which the tracker creates its cgroups.
    pub fn base(&self) -> &Path {
        &self.base
    }

    /// Cgroup version the tracker operates on.
    pub fn version(&self) -> CgroupVersion {
        self.version
    }

    /// Handle to the cgroup for `name`. The cgroup is not created until needed.
    pub fn cgroup<'a>(&'a self, name: &'a CgroupName) -> CgroupHandle<'a> {
        CgroupHandle {
            tracker: self,
            name,
        }
    }

    /// Names of the cgroups the tracker has created, in no particular order. Descendant cgroups
    /// are not listed, and entries that are not valid [CgroupName]s are skipped.
    /// Empty if no cgroup was ever created.
    pub fn list(&self) -> Result<Vec<CgroupName>, CgroupTrackerError> {
        let names = read_subdirs(&self.base.join(CGROUP_ROOT))?
            .iter()
            .filter_map(|path| {
                let entry = path.file_name()?.to_str()?;
                CgroupName::try_from(entry)
                    .inspect_err(|err| debug!(entry, "Skipping an invalid cgroup name: {err}"))
                    .ok()
            })
            .collect();
        Ok(names)
    }

    /// Spawns `command` in a new cgroup named after the pid of the child, `<prefix>_<pid>` (see
    /// [PidCgroupPrefix::with_pid]), and returns the child along with the name of its cgroup.
    ///
    /// The child creates the cgroup and joins it before `exec`, so, as with [CgroupHandle::spawn],
    /// it never runs outside of it. It also leads its own process group.
    ///
    /// It fails if the cgroup already exists, e.g. a leftover of an earlier process with the same
    /// pid, since it may still hold that process' descendants.
    ///
    /// Unlike [CgroupHandle::spawn], which keeps its cgroup when the spawn fails, the pid of a
    /// child that fails to spawn is unknown, so there is no name to keep or report. Instead, every
    /// empty `<prefix>_<pid>` cgroup of a pid that is no longer a process is removed. Populated
    /// ones are kept, and so are those of a live process, such as a concurrent spawn that has
    /// created its cgroup but not joined it yet. The `path` of the returned
    /// [CgroupTrackerError::Spawn] is the directory holding these cgroups.
    pub fn spawn_named_after_pid(
        &self,
        prefix: &PidCgroupPrefix,
        mut command: Command,
    ) -> Result<(Child, CgroupName), CgroupTrackerError> {
        let root = self.base.join(CGROUP_ROOT);
        fs::create_dir_all(&root)
            .map_err(CgroupTrackerError::io(CgroupOperation::Create, &root))?;
        // The child creates its cgroup relative to this directory. std opens it with
        // `O_CLOEXEC`, so the executable never inherits it.
        let root_dir =
            File::open(&root).map_err(CgroupTrackerError::io(CgroupOperation::Open, &root))?;
        // Formatted before the fork, so the child never formats a `CgroupName`.
        let name_prefix = format!("{prefix}_");
        command.process_group(0);
        // SAFETY: the closure only calls async-signal-safe syscalls (getpid, mkdirat, openat,
        // write, close) and formats a `&str` and a `u32` into a stack buffer, so it neither
        // allocates nor takes locks. See the rules in the `pre_exec` module.
        unsafe {
            command.pre_exec(move || {
                // Not cached by libc, a plain `getpid` syscall.
                pre_exec::create_and_attach(root_dir.as_fd(), &name_prefix, std::process::id())
            });
        }
        match command.spawn() {
            Ok(child) => {
                let name = prefix.with_pid(child.id());
                Ok((child, name))
            }
            Err(source) => {
                self.remove_empty_pid_cgroups(prefix);
                Err(CgroupTrackerError::Spawn {
                    program: command.get_program().to_string_lossy().into_owned(),
                    path: root,
                    source,
                })
            }
        }
    }

    /// Removes the empty `<prefix>_<pid>` cgroups of a pid that is no longer a process, such as
    /// the one of a child that failed to exec, which std has already reaped. Best effort: the
    /// kernel refuses to remove populated ones, so those are kept. A pid reused by an unrelated
    /// process keeps its stale cgroup until the next cleanup, which is harmless.
    fn remove_empty_pid_cgroups(&self, prefix: &PidCgroupPrefix) {
        let names = match self.list() {
            Ok(names) => names,
            Err(err) => {
                debug!("Failed to list cgroups to remove the empty ones: {err}");
                return;
            }
        };
        for name in names.iter().filter(|name| {
            name.split_pid()
                .is_some_and(|(p, pid)| p == prefix.as_ref() && !is_process_alive(pid))
        }) {
            let path = self.cgroup(name).path();
            if let Err(err) = fs::remove_dir(&path) {
                debug!(path = %path.display(), "Kept a cgroup after a failed spawn: {err}");
            }
        }
    }
}

/// Code that runs in the forked child, between `fork` and `exec`, as a `pre_exec` hook.
///
/// # Async-signal safety
///
/// After `fork` the child only has the calling thread, so anything that allocates or takes a
/// lock can deadlock if another thread of the parent held it at the time. Everything in here,
/// and anything it calls, must therefore:
/// - not allocate, so no `String`, `Vec`, `format!` or `to_string`;
/// - not take locks, so no `tracing` events (the subscriber may do both), `println!` or `Mutex`;
/// - not panic, since the child can't unwind safely;
/// - only use async-signal-safe syscalls, see `signal-safety(7)`;
/// - return allocation-free errors: an `Errno` or a plain `io::ErrorKind`, never a formatted
///   message.
///
/// Whatever is needed is built before the fork and moved into the closure.
///
/// Check <https://doc.rust-lang.org/std/os/unix/process/trait.CommandExt.html#tymethod.pre_exec>.
mod pre_exec {
    use super::{CgroupName, PROCS_FILE};
    use nix::errno::Errno;
    use nix::fcntl::{OFlag, openat};
    use nix::sys::stat::{Mode, mkdirat};
    use nix::unistd::write;
    use std::ffi::CStr;
    use std::fmt;
    use std::io::{self, Write};
    use std::os::fd::BorrowedFd;

    /// Fits `<name>/cgroup.procs` and a NUL byte for any valid [CgroupName].
    const PATH_BUF_LEN: usize = CgroupName::MAX_LEN + 1 + PROCS_FILE.len() + 1;

    /// Creates the cgroup `<name_prefix><pid>` in the `root` directory and moves the calling
    /// process into it. An existing cgroup is an error, see
    /// [CgroupTracker::spawn_named_after_pid](super::CgroupTracker::spawn_named_after_pid).
    ///
    /// `<name_prefix><pid>` must be a valid [CgroupName], so it fits [PATH_BUF_LEN].
    pub(super) fn create_and_attach(
        root: BorrowedFd<'_>,
        name_prefix: &str,
        pid: u32,
    ) -> io::Result<()> {
        // Only a `&str` and a `u32` are formatted, with the non-allocating impls of core. Don't
        // format types of this crate here, their `Display` may change.
        let mut buf = [0u8; PATH_BUF_LEN];
        let cgroup = c_str_in(&mut buf, format_args!("{name_prefix}{pid}\0"))?;
        // The same permissions `fs::create_dir_all` uses, subject to the umask.
        mkdirat(root, cgroup, Mode::S_IRWXU | Mode::S_IRWXG | Mode::S_IRWXO)?;
        let procs = c_str_in(&mut buf, format_args!("{name_prefix}{pid}/{PROCS_FILE}\0"))?;
        // Moves the calling process into the cgroup of the `procs` file by writing `0` to it.
        let fd = openat(
            root,
            procs,
            OFlag::O_WRONLY | OFlag::O_CLOEXEC,
            Mode::empty(),
        )?;
        write(&fd, b"0")?;
        Ok(())
    }

    /// Formats `args`, which must end in a NUL byte, into `buf` as a C string. A `buf` too small
    /// is a constant `WriteZero` error. `args` must only format core types.
    /// It can be used instead of `format!(...)` for code that cannot call the allocator.
    pub(super) fn c_str_in<'a>(
        buf: &'a mut [u8],
        args: fmt::Arguments<'_>,
    ) -> io::Result<&'a CStr> {
        let mut cursor = io::Cursor::new(&mut *buf);
        cursor.write_fmt(args)?;
        let len = cursor.position() as usize;
        CStr::from_bytes_with_nul(&buf[..len]).map_err(|_| Errno::EINVAL.into())
    }

    /// Moves the calling process into the cgroup of the `procs` file by writing `0` to it.
    pub(super) fn attach_self(procs: &CStr) -> io::Result<()> {
        let fd = nix::fcntl::open(procs, OFlag::O_WRONLY | OFlag::O_CLOEXEC, Mode::empty())?;
        write(&fd, b"0")?;
        Ok(())
    }
}

/// Cheap, short-lived handle to the cgroup named [CgroupName] under a [CgroupTracker].
/// It borrows both, so build it where it is used. The cgroup may not exist on disk yet.
#[derive(Debug, Clone, Copy)]
pub struct CgroupHandle<'a> {
    tracker: &'a CgroupTracker,
    name: &'a CgroupName,
}

impl CgroupHandle<'_> {
    /// Absolute path of the cgroup. It may not exist yet, see [Self::prepare].
    pub fn path(&self) -> PathBuf {
        self.tracker.base.join(self.name.relative_path())
    }

    /// Pids of every process in the cgroup and its descendant cgroups.
    /// Empty if the cgroup does not exist. Members the kernel reports as pid `0` (outside the
    /// reader's PID namespace) are omitted, so every returned pid is safe to signal.
    pub fn members(&self) -> Result<Vec<i32>, CgroupTrackerError> {
        member_pids(&self.path())
    }

    /// Creates the cgroup. Idempotent.
    pub fn create(&self) -> Result<(), CgroupTrackerError> {
        let path = self.path();
        fs::create_dir_all(&path).map_err(CgroupTrackerError::io(CgroupOperation::Create, &path))
    }

    /// Creates the cgroup and configures `command` so the child joins it before `exec` and
    /// leads its own process group, keeping both invariants in a single place.
    pub fn prepare(&self, command: &mut Command) -> Result<(), CgroupTrackerError> {
        self.create()?;
        let procs_path = self.path().join(PROCS_FILE);
        // Built before the fork so the child does not allocate.
        let procs = CString::new(procs_path.as_os_str().as_bytes()).map_err(|source| {
            CgroupTrackerError::InvalidPath {
                path: procs_path.clone(),
                source,
            }
        })?;
        // Moves the child into its own process group (id == child pid), so group signals
        // reach it and its descendants without also hitting the parent process.
        command.process_group(0);
        // SAFETY: the closure only calls async-signal-safe syscalls (open, write, close) on a
        // `CString` built before the fork, so it neither allocates nor takes locks. Writing `0`
        // to `cgroup.procs` moves the calling process, so the child never execs outside the cgroup.
        // NOTE: the closure must keep the rules of the `pre_exec` module.
        unsafe {
            command.pre_exec(move || pre_exec::attach_self(&procs));
        }
        Ok(())
    }

    /// Creates the cgroup and spawns `command` inside it, see [Self::prepare].
    ///
    /// If the spawn fails, the cgroup is left in place (empty if it was created by this call).
    /// Callers should clean it up with [Self::kill_and_remove] if they do not retry.
    pub fn spawn(&self, mut command: Command) -> Result<Child, CgroupTrackerError> {
        self.prepare(&mut command)?;
        command.spawn().map_err(|source| CgroupTrackerError::Spawn {
            program: command.get_program().to_string_lossy().into_owned(),
            path: self.path(),
            source,
        })
    }

    /// Kills every process in the cgroup (and its descendants), then removes it along with
    /// its descendant cgroups.
    ///
    /// Uses `cgroup.kill` when available and falls back to signalling the members.
    pub fn kill_and_remove(&self) -> Result<(), CgroupTrackerError> {
        let path = self.path();
        if !path.exists() {
            debug!(path = %path.display(), "Cgroup does not exist, nothing to remove");
            return Ok(());
        }
        for attempt in 1..=MAX_KILL_ATTEMPTS {
            self.kill_members(&path)?;
            match remove_cgroup_tree(&path) {
                Ok(()) => break,
                // Members are still around (e.g. dying or not yet reaped).
                Err(err) if err.kind() == io::ErrorKind::ResourceBusy => {
                    debug!(
                        path = %path.display(),
                        attempt,
                        max_attempts = MAX_KILL_ATTEMPTS,
                        "Cgroup is still busy, retrying removal"
                    );
                    std::thread::sleep(KILL_RETRY_INTERVAL);
                    continue;
                }
                Err(err) => {
                    return Err(CgroupTrackerError::io(CgroupOperation::Remove, &path)(err));
                }
            }
        }
        if path.exists() {
            return Err(CgroupTrackerError::KillTimeout {
                path,
                attempts: MAX_KILL_ATTEMPTS,
            });
        }
        // Best effort: the shared root cgroup is only removed once no other cgroup is left in it.
        if let Some(parent) = path.parent() {
            let _ = fs::remove_dir(parent);
        }
        Ok(())
    }

    fn kill_members(&self, path: &Path) -> Result<(), CgroupTrackerError> {
        if self.tracker.version.supports_cgroup_kill() {
            match OpenOptions::new()
                .write(true)
                .open(path.join(KILL_FILE))
                .and_then(|mut f| f.write_all(b"1"))
            {
                Ok(()) => return Ok(()),
                // Missing cgroup, or a kernel older than 5.14: signal the members instead.
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => {
                    return Err(CgroupTrackerError::io(CgroupOperation::WriteKillFile, path)(err));
                }
            }
        }
        signal_members(path, &SystemSignaller)
    }
}

/// Sends SIGKILL to a process.
trait Signaller {
    fn sigkill(&self, pid: i32) -> Result<(), Errno>;
}

struct SystemSignaller;

impl Signaller for SystemSignaller {
    fn sigkill(&self, pid: i32) -> Result<(), Errno> {
        kill(Pid::from_raw(pid), Signal::SIGKILL)
    }
}

/// Whether a process with this pid exists. A pid that cannot be one is not alive.
fn is_process_alive(pid: u32) -> bool {
    match i32::try_from(pid) {
        // Signal 0 only checks that the process exists. `EPERM` means it does, but isn't ours.
        Ok(pid) if pid > 0 => !matches!(kill(Pid::from_raw(pid), None), Err(Errno::ESRCH)),
        _ => false,
    }
}

/// Signals every member of the cgroup. All pids are attempted, then the first failure
/// (other than an already exited process) is reported.
fn signal_members(path: &Path, signaller: &impl Signaller) -> Result<(), CgroupTrackerError> {
    let mut first_error = None;
    for pid in member_pids(path)? {
        match signaller.sigkill(pid) {
            Ok(()) => {}
            // The process exited in the meantime.
            Err(Errno::ESRCH) => {}
            Err(errno) => {
                tracing::debug!(pid, "Failed to kill cgroup member: {errno}");
                first_error.get_or_insert((pid, errno));
            }
        }
    }
    first_error.map_or(Ok(()), |(pid, source)| {
        Err(CgroupTrackerError::Signal {
            pid,
            path: path.to_path_buf(),
            source,
        })
    })
}

/// Pids of the cgroup and of its descendant cgroups.
///
/// Only positive pids are returned, since callers pass them to `kill`, where `0` targets the
/// caller's process group and negative values target other groups or every process. A `0` can
/// show up when:
/// - the kernel lists members outside the reader's PID namespace (e.g. Agent Control in a
///   container reading a host cgroup);
/// - a test uses a regular file as `cgroup.procs`, where attaching writes `0` ("move myself").
///
/// The kernel never prints negative pids, so filtering them is only defensive.
fn member_pids(path: &Path) -> Result<Vec<i32>, CgroupTrackerError> {
    let procs_path = path.join(PROCS_FILE);
    let mut pids = match fs::read_to_string(&procs_path) {
        Ok(content) => content
            .lines()
            .filter_map(|l| l.trim().parse::<i32>().ok())
            .filter(|pid| *pid > 0)
            .collect(),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Vec::new(),
        Err(err) => {
            return Err(CgroupTrackerError::io(CgroupOperation::Read, &procs_path)(
                err,
            ));
        }
    };
    for child in read_subdirs(path)? {
        pids.extend(member_pids(&child)?);
    }
    Ok(pids)
}

/// Removes the cgroup and its descendant cgroups, deepest first, since the kernel refuses to
/// remove a cgroup that still has children. A missing cgroup is not an error.
fn remove_cgroup_tree(path: &Path) -> io::Result<()> {
    let entries = match fs::read_dir(path) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err),
    };
    for entry in entries {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            remove_cgroup_tree(&entry.path())?;
        }
    }
    match fs::remove_dir(path) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

fn read_subdirs(path: &Path) -> Result<Vec<PathBuf>, CgroupTrackerError> {
    match fs::read_dir(path) {
        Ok(entries) => Ok(entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_dir())
            .collect()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(err) => Err(CgroupTrackerError::io(CgroupOperation::Read, path)(err)),
    }
}

#[cfg(test)]
mod tests {
    use super::pre_exec::{c_str_in, create_and_attach};
    use super::*;
    use assert_matches::assert_matches;
    use rstest::rstest;
    use std::cell::RefCell;
    use std::collections::HashMap;
    use tempfile::TempDir;

    fn name(value: &str) -> CgroupName {
        CgroupName::try_from(value).unwrap()
    }

    fn pid_prefix(value: &str) -> PidCgroupPrefix {
        PidCgroupPrefix::try_from(value).unwrap()
    }

    fn tracker() -> (TempDir, CgroupTracker) {
        let dir = TempDir::new().unwrap();
        // V1 so killing goes through signals, a tempdir has no `cgroup.kill`.
        let tracker = CgroupTracker::from_parts(dir.path(), CgroupVersion::V1);
        (dir, tracker)
    }

    #[test]
    fn path_of_joins_base_and_name() {
        let tracker = CgroupTracker::from_parts("/sys/fs/cgroup/test", CgroupVersion::V2);
        assert_eq!(
            tracker.cgroup(&name("agent-exec")).path(),
            PathBuf::from("/sys/fs/cgroup/test/_nr-ac/agent-exec")
        );
    }

    #[test]
    fn create_is_idempotent() {
        let (_dir, tracker) = tracker();
        let name = name("agent-exec");
        tracker.cgroup(&name).create().unwrap();
        tracker.cgroup(&name).create().unwrap();
        assert!(tracker.cgroup(&name).path().is_dir());
    }

    #[test]
    fn list_returns_the_existing_cgroups() {
        let (_dir, tracker) = tracker();
        tracker.cgroup(&name("agent-a_exec")).create().unwrap();
        tracker.cgroup(&name("agent-b_exec")).create().unwrap();

        let mut names = tracker.list().unwrap();
        names.sort_by_key(|name| name.to_string());

        assert_eq!(names, vec![name("agent-a_exec"), name("agent-b_exec")]);
    }

    #[test]
    fn list_is_empty_when_the_root_does_not_exist() {
        let (_dir, tracker) = tracker();

        assert_eq!(tracker.list().unwrap(), vec![]);
    }

    #[test]
    fn list_excludes_descendant_cgroups() {
        let (_dir, tracker) = tracker();
        let name = name("agent-a_exec");
        tracker.cgroup(&name).create().unwrap();
        fs::create_dir_all(tracker.cgroup(&name).path().join("child")).unwrap();

        assert_eq!(tracker.list().unwrap(), vec![name]);
    }

    #[test]
    fn list_skips_files_and_invalid_names() {
        let (_dir, tracker) = tracker();
        tracker.cgroup(&name("agent-a_exec")).create().unwrap();
        let root = tracker.base().join(CGROUP_ROOT);
        fs::write(root.join("not-a-cgroup"), "").unwrap();
        fs::create_dir(root.join("invalid.name")).unwrap();

        assert_eq!(tracker.list().unwrap(), vec![name("agent-a_exec")]);
    }

    #[test]
    fn spawn_failure_returns_spawn_error_and_keeps_cgroup() {
        let (_dir, tracker) = tracker();
        let name = name("agent-exec");

        let err = tracker
            .cgroup(&name)
            .spawn(Command::new("/nonexistent/binary"))
            .unwrap_err();

        assert_matches!(err, CgroupTrackerError::Spawn { program, path, .. } => {
            assert_eq!(program, "/nonexistent/binary");
            assert_eq!(path, tracker.cgroup(&name).path());
        });
        assert!(tracker.cgroup(&name).path().is_dir());
    }

    #[test]
    fn kill_and_remove_deletes_cgroup_and_empty_root_dir() {
        let (_dir, tracker) = tracker();
        let name = name("agent-exec");
        tracker.cgroup(&name).create().unwrap();

        tracker.cgroup(&name).kill_and_remove().unwrap();

        assert!(!tracker.cgroup(&name).path().exists());
        assert!(!tracker.cgroup(&name).path().parent().unwrap().exists());
    }

    #[test]
    fn kill_and_remove_keeps_root_dir_with_other_cgroups() {
        let (_dir, tracker) = tracker();
        let (a, b) = (name("agent-a"), name("agent-b"));
        tracker.cgroup(&a).create().unwrap();
        tracker.cgroup(&b).create().unwrap();

        tracker.cgroup(&a).kill_and_remove().unwrap();

        assert!(tracker.cgroup(&b).path().is_dir());
    }

    #[test]
    fn kill_and_remove_deletes_descendant_cgroups() {
        let (_dir, tracker) = tracker();
        let name = name("agent-exec");
        tracker.cgroup(&name).create().unwrap();
        let nested = tracker
            .cgroup(&name)
            .path()
            .join("child")
            .join("grandchild");
        fs::create_dir_all(&nested).unwrap();

        tracker.cgroup(&name).kill_and_remove().unwrap();

        assert!(!tracker.cgroup(&name).path().exists());
    }

    #[test]
    fn kill_and_remove_missing_cgroup_is_ok() {
        let (_dir, tracker) = tracker();
        tracker
            .cgroup(&name("agent-exec"))
            .kill_and_remove()
            .unwrap();
    }

    #[test]
    fn kill_and_remove_on_v2_without_kill_file_falls_back_to_signals() {
        // A tempdir has no `cgroup.kill`, like a kernel older than 5.14.
        let dir = TempDir::new().unwrap();
        let tracker = CgroupTracker::from_parts(dir.path(), CgroupVersion::V2);
        let name = name("agent-exec");
        tracker.cgroup(&name).create().unwrap();
        assert!(!tracker.cgroup(&name).path().join(KILL_FILE).exists());

        tracker.cgroup(&name).kill_and_remove().unwrap();

        assert!(!tracker.cgroup(&name).path().exists());
    }

    /// Records the signalled pids and fails the configured ones.
    struct FakeSignaller {
        failures: HashMap<i32, Errno>,
        calls: RefCell<Vec<i32>>,
    }

    impl FakeSignaller {
        fn failing_with(failures: impl IntoIterator<Item = (i32, Errno)>) -> Self {
            Self {
                failures: failures.into_iter().collect(),
                calls: RefCell::default(),
            }
        }
    }

    impl Signaller for FakeSignaller {
        fn sigkill(&self, pid: i32) -> Result<(), Errno> {
            self.calls.borrow_mut().push(pid);
            self.failures.get(&pid).map_or(Ok(()), |errno| Err(*errno))
        }
    }

    fn cgroup_with_members(pids: &[i32]) -> (TempDir, PathBuf) {
        let dir = TempDir::new().unwrap();
        let content: String = pids.iter().map(|p| format!("{p}\n")).collect();
        fs::write(dir.path().join(PROCS_FILE), content).unwrap();
        let path = dir.path().to_path_buf();
        (dir, path)
    }

    #[test]
    fn signal_members_ignores_exited_processes() {
        let (_dir, path) = cgroup_with_members(&[10, 11]);
        let signaller = FakeSignaller::failing_with([(10, Errno::ESRCH)]);

        signal_members(&path, &signaller).unwrap();

        assert_eq!(signaller.calls.take(), vec![10, 11]);
    }

    #[test]
    fn signal_members_reports_first_failure_after_signalling_all() {
        let (_dir, path) = cgroup_with_members(&[10, 11, 12]);
        let signaller = FakeSignaller::failing_with([(10, Errno::EPERM), (11, Errno::EINVAL)]);

        let err = signal_members(&path, &signaller).unwrap_err();

        // Every pid is attempted even though the first one fails.
        assert_eq!(signaller.calls.take(), vec![10, 11, 12]);
        assert_matches!(err, CgroupTrackerError::Signal { pid: 10, source, .. } => {
            assert_eq!(source, Errno::EPERM);
        });
    }

    #[test]
    fn members_includes_descendant_cgroups() {
        let (_dir, tracker) = tracker();
        let name = name("agent-exec");
        tracker.cgroup(&name).create().unwrap();
        let path = tracker.cgroup(&name).path();
        let child = path.join("child");
        fs::create_dir(&child).unwrap();
        fs::write(path.join(PROCS_FILE), "10\n11\n").unwrap();
        fs::write(child.join(PROCS_FILE), "12\n").unwrap();

        let mut pids = tracker.cgroup(&name).members().unwrap();
        pids.sort_unstable();

        assert_eq!(pids, vec![10, 11, 12]);
    }

    // `kill(0, ..)` signals the caller's process group and `kill(-1, ..)` every process it may
    // signal, so non-positive pids must never be reported as members.
    #[rstest]
    #[case::zero(&[0], &[])]
    #[case::zero_among_valid(&[10, 0, 11], &[10, 11])]
    #[case::negative(&[-1], &[])]
    #[case::negative_among_valid(&[10, -1, -42, 11], &[10, 11])]
    fn member_pids_skips_non_positive_pids(#[case] procs: &[i32], #[case] expected: &[i32]) {
        let (_dir, path) = cgroup_with_members(procs);

        assert_eq!(member_pids(&path).unwrap(), expected);
    }

    #[test]
    fn member_pids_skips_non_positive_pids_in_descendant_cgroups() {
        let (_dir, path) = cgroup_with_members(&[10]);
        let child = path.join("child");
        fs::create_dir(&child).unwrap();
        fs::write(child.join(PROCS_FILE), "0\n12\n").unwrap();

        let mut pids = member_pids(&path).unwrap();
        pids.sort_unstable();

        assert_eq!(pids, vec![10, 12]);
    }

    #[test]
    fn signal_members_never_signals_non_positive_pids() {
        let (_dir, path) = cgroup_with_members(&[10, 0, -1, 11]);
        let signaller = FakeSignaller::failing_with([]);

        signal_members(&path, &signaller).unwrap();

        assert_eq!(signaller.calls.take(), vec![10, 11]);
    }

    #[test]
    fn members_is_empty_when_cgroup_does_not_exist() {
        let (_dir, tracker) = tracker();

        let pids = tracker.cgroup(&name("missing")).members().unwrap();

        assert!(pids.is_empty());
    }

    #[test]
    fn prepare_attaches_child_before_exec() {
        let (_dir, tracker) = tracker();
        let name = name("agent-exec");
        tracker.cgroup(&name).create().unwrap();
        // A regular file stands in for the kernel interface file.
        let procs = tracker.cgroup(&name).path().join(PROCS_FILE);
        fs::write(&procs, "").unwrap();

        let mut command = Command::new("true");
        tracker.cgroup(&name).prepare(&mut command).unwrap();
        assert!(command.status().unwrap().success());

        assert_eq!(fs::read_to_string(procs).unwrap(), "0");
    }

    #[test]
    fn spawn_runs_command_attached_to_the_cgroup() {
        let (_dir, tracker) = tracker();
        let name = name("agent-exec");
        tracker.cgroup(&name).create().unwrap();
        // A regular file stands in for the kernel interface file.
        let procs = tracker.cgroup(&name).path().join(PROCS_FILE);
        fs::write(&procs, "").unwrap();

        let mut child = tracker.cgroup(&name).spawn(Command::new("true")).unwrap();

        assert!(child.wait().unwrap().success());
        assert_eq!(fs::read_to_string(procs).unwrap(), "0");
    }

    #[rstest]
    #[case::fits(16, "abc_42\0", "abc_42")]
    #[case::exact_fit(7, "abc_42\0", "abc_42")]
    #[case::empty(1, "\0", "")]
    fn c_str_in_formats_a_c_string(
        #[case] len: usize,
        #[case] input: &str,
        #[case] expected: &str,
    ) {
        let mut buf = vec![b'x'; len];

        let c_str = c_str_in(&mut buf, format_args!("{input}")).unwrap();

        assert_eq!(c_str.to_str().unwrap(), expected);
    }

    #[rstest]
    #[case::too_long(6, "abc_42\0", io::ErrorKind::WriteZero)]
    #[case::missing_nul(16, "abc_42", io::ErrorKind::InvalidInput)]
    #[case::inner_nul(16, "abc\0_42\0", io::ErrorKind::InvalidInput)]
    fn c_str_in_fails_without_panicking(
        #[case] len: usize,
        #[case] input: &str,
        #[case] expected: io::ErrorKind,
    ) {
        let mut buf = vec![0u8; len];

        let err = c_str_in(&mut buf, format_args!("{input}")).unwrap_err();

        assert_eq!(err.kind(), expected);
    }

    /// Creates the root cgroup of `tracker` and opens it, as `spawn_named_after_pid` does.
    fn open_root(tracker: &CgroupTracker) -> File {
        let root = tracker.base().join(CGROUP_ROOT);
        fs::create_dir_all(&root).unwrap();
        File::open(root).unwrap()
    }

    #[test]
    fn create_and_attach_fails_if_the_cgroup_exists() {
        let (_dir, tracker) = tracker();
        let root = open_root(&tracker);
        let existing = tracker.cgroup(&name("agent_exec_42")).path();
        fs::create_dir(&existing).unwrap();
        fs::write(existing.join(PROCS_FILE), "").unwrap();

        let err = create_and_attach(root.as_fd(), "agent_exec_", 42).unwrap_err();

        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        // The existing cgroup is not joined.
        assert_eq!(fs::read_to_string(existing.join(PROCS_FILE)).unwrap(), "");
    }

    #[rstest]
    #[case::short("agent_exec", 42)]
    // The longest name, so the paths must fit `PATH_BUF_LEN`.
    #[case::longest(&"a".repeat(PidCgroupPrefix::MAX_LEN), u32::MAX)]
    fn create_and_attach_creates_the_cgroup_of_the_pid(#[case] prefix: &str, #[case] pid: u32) {
        let (_dir, tracker) = tracker();
        let root = open_root(&tracker);
        let expected = pid_prefix(prefix).with_pid(pid);

        // A tempdir has no `cgroup.procs` in the new cgroup, so attaching fails after creating it.
        let err = create_and_attach(root.as_fd(), &format!("{prefix}_"), pid).unwrap_err();

        assert_eq!(err.kind(), io::ErrorKind::NotFound);
        assert_eq!(tracker.list().unwrap(), vec![expected]);
    }

    #[test]
    fn spawn_named_after_pid_failure_removes_only_empty_cgroups_of_dead_pids_of_the_prefix() {
        let (_dir, tracker) = tracker();
        let prefix = pid_prefix("agent_exec");
        // Populated (a tempdir stand-in), of another prefix, and not named after a pid.
        let populated = prefix.with_pid(1);
        tracker.cgroup(&populated).create().unwrap();
        fs::write(tracker.cgroup(&populated).path().join(PROCS_FILE), "1\n").unwrap();
        let other_prefix = name("agent_other_2");
        tracker.cgroup(&other_prefix).create().unwrap();
        let not_a_pid = name("agent_exec");
        tracker.cgroup(&not_a_pid).create().unwrap();
        // Empty, but of a process that is alive, like the cgroup of a concurrent spawn.
        let alive = prefix.with_pid(std::process::id());
        tracker.cgroup(&alive).create().unwrap();
        // No process has this pid, the highest a kernel allows is lower.
        let stale = prefix.with_pid(i32::MAX as u32);
        tracker.cgroup(&stale).create().unwrap();

        // The child creates its cgroup, then fails to attach to it, as a tempdir has no
        // `cgroup.procs` in it.
        let err = tracker
            .spawn_named_after_pid(&prefix, Command::new("true"))
            .unwrap_err();

        assert_matches!(err, CgroupTrackerError::Spawn { program, path, .. } => {
            assert_eq!(program, "true");
            assert_eq!(path, tracker.base().join(CGROUP_ROOT));
        });
        let mut names = tracker.list().unwrap();
        names.sort_by_key(|name| name.to_string());
        let mut expected = vec![alive, not_a_pid, populated, other_prefix];
        expected.sort_by_key(|name| name.to_string());
        assert_eq!(names, expected);
    }

    #[test]
    fn prepare_fails_to_spawn_when_attach_fails() {
        let (_dir, tracker) = tracker();
        let mut command = Command::new("true");
        // No `cgroup.procs` file, so attaching fails and the command must not run.
        tracker
            .cgroup(&name("agent-exec"))
            .prepare(&mut command)
            .unwrap();
        assert!(command.spawn().is_err());
    }
}
