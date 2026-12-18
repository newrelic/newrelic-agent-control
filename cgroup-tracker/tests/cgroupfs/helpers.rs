//! Helpers for the cgroupfs tests.

use cgroup_tracker::{CgroupHandle, CgroupName, CgroupTracker, CgroupVersion};
use std::cell::RefCell;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

const WAIT_TIMEOUT: Duration = Duration::from_secs(10);
const POLL_INTERVAL: Duration = Duration::from_millis(50);
/// Distinguishes the bases created within this process. The pid covers other processes.
static BASE_COUNTER: AtomicUsize = AtomicUsize::new(0);

/// Cgroup base private to a single test, so tests can run in parallel.
///
/// On drop, every cgroup spawned through [TestBase::spawn] or [TestBase::spawn_command] is killed
/// and removed, so a failing test doesn't leave processes behind.
pub struct TestBase {
    tracker: CgroupTracker,
    cgroups: RefCell<Vec<(CgroupName, u32)>>,
}

impl TestBase {
    /// The base is a child of the cgroup the test process runs in, in the hierarchy the host
    /// provides.
    pub fn new() -> Self {
        let detected = CgroupTracker::detect().expect("detecting the test process cgroup");
        let unique = format!(
            "test-{}-{}",
            std::process::id(),
            BASE_COUNTER.fetch_add(1, Ordering::Relaxed)
        );
        Self {
            tracker: CgroupTracker::from_parts(detected.base().join(unique), detected.version()),
            cgroups: RefCell::default(),
        }
    }

    pub fn tracker(&self) -> &CgroupTracker {
        &self.tracker
    }

    /// Spawns `sh -c <script>` in a new cgroup `name`, see [Self::spawn_command].
    pub fn spawn(&self, name: &str, script: &str) -> (CgroupName, Child) {
        self.spawn_command(name, sh(script))
    }

    /// Spawns `command` in a new cgroup `name`, which is cleaned up when the base is dropped.
    /// Returns the name and the child, whose pid completes the cgroup.
    pub fn spawn_command(&self, name: &str, command: Command) -> (CgroupName, Child) {
        let name = CgroupName::try_from(name).unwrap();
        let (_, child) = self.tracker.spawn_in_new_cgroup(&name, command).unwrap();
        self.cgroups.borrow_mut().push((name.clone(), child.id()));
        (name, child)
    }

    /// Whether the process belongs to the cgroup at `path`.
    pub fn is_in(&self, pid: i32, path: &Path) -> bool {
        let content = fs::read_to_string(format!("/proc/{pid}/cgroup")).unwrap();
        self.is_cgroup(path, &content)
    }

    /// Whether `/proc/<pid>/cgroup` content places the process in the cgroup at `path`.
    pub fn is_cgroup(&self, path: &Path, proc_cgroup: &str) -> bool {
        let cgroup_path = self.cgroup_path(proc_cgroup);
        // Paths in `/proc/<pid>/cgroup` are relative to the hierarchy root, not the mount point.
        let relative = cgroup_path.strip_prefix("/").unwrap_or(&cgroup_path);
        relative.as_os_str() != "" && path.ends_with(relative)
    }

    /// Extracts the path of the tracker hierarchy from `/proc/<pid>/cgroup` content.
    pub fn cgroup_path(&self, proc_cgroup: &str) -> PathBuf {
        let controllers = match self.tracker.version() {
            CgroupVersion::V2 => String::new(),
            CgroupVersion::V1 => "name=systemd".to_string(),
        };
        proc_cgroup
            .lines()
            .filter_map(|line| {
                let mut parts = line.splitn(3, ':');
                Some((parts.next()?, parts.next()?, parts.next()?))
            })
            .find(|(_, c, _)| *c == controllers)
            .map(|(_, _, path)| PathBuf::from(path))
            .unwrap_or_else(|| panic!("no `{controllers}` hierarchy in:\n{proc_cgroup}"))
    }
}

impl Drop for TestBase {
    fn drop(&mut self) {
        for (name, pid) in self.cgroups.take() {
            if let Err(err) = self.tracker.cgroup(&name, pid).kill_and_remove() {
                eprintln!("cleaning up cgroup {name} of {pid}: {err}");
            }
        }
        if let Err(err) = fs::remove_dir(self.tracker.base())
            && err.kind() != std::io::ErrorKind::NotFound
        {
            eprintln!("removing {}: {err}", self.tracker.base().display());
        }
    }
}

/// Waits until the cgroup has exactly `count` members and returns them sorted.
pub fn wait_for_members(cgroup: &CgroupHandle, count: usize) -> Vec<i32> {
    let mut members = Vec::new();
    wait_until(
        &format!("{count} members in cgroup {}", cgroup.path().display()),
        || {
            members = cgroup.members().unwrap();
            members.len() == count
        },
    );
    members.sort_unstable();
    members
}

/// `sh -c <script>` with its stdio detached.
pub fn sh(script: &str) -> Command {
    let mut command = Command::new("sh");
    command
        .args(["-c", script])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    command
}

/// Fields of `/proc/<pid>/stat`.
#[derive(Debug)]
pub struct Stat {
    pub state: char,
    pub ppid: i32,
    pub session: i32,
}

/// Reads `/proc/<pid>/stat`. `None` once the process is fully gone.
pub fn stat(pid: i32) -> Option<Stat> {
    let content = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // The command name is wrapped in parentheses and may contain spaces.
    let (_, rest) = content.rsplit_once(')')?;
    let fields: Vec<&str> = rest.split_whitespace().collect();
    Some(Stat {
        state: fields.first()?.chars().next()?,
        ppid: fields.get(1)?.parse().ok()?,
        session: fields.get(3)?.parse().ok()?,
    })
}

/// Whether the process exists and is not a zombie.
pub fn is_alive(pid: i32) -> bool {
    stat(pid).is_some_and(|s| !matches!(s.state, 'Z' | 'X'))
}

/// Polls `condition` until it holds, panicking after [WAIT_TIMEOUT].
pub fn wait_until(description: &str, mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + WAIT_TIMEOUT;
    while !condition() {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {description}"
        );
        std::thread::sleep(POLL_INTERVAL);
    }
}
