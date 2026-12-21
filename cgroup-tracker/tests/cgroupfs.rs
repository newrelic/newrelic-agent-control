//! Integration tests against the real cgroupfs.
//!
//! They are ignored by default. They run against the cgroup hierarchy the host provides, which
//! is the one Agent Control uses in production (v2, or the `name=systemd` hierarchy on v1 hosts), so
//! the cgroup version the tests exercise depends on the host. They need a cgroup the tests can
//! write to: run them in a scope with a delegated cgroup, so systemd leaves the subtree alone.
//!
//! As root, like Agent Control:
//!
//! ```sh
//! CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER="sudo systemd-run --scope --quiet --collect -p Delegate=yes --" \
//!   cargo nextest run -p cgroup-tracker --test cgroupfs --run-ignored only
//! ```
//!
//! Root is not required: the same works as a regular user in a systemd user session (`/run/user/<uid>`):
//!
//! ```sh
//! CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER="systemd-run --user --scope --quiet --collect -p Delegate=yes --" \
//!   cargo nextest run -p cgroup-tracker --test cgroupfs --run-ignored only
//! ```
//!
//! Use the `CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_RUNNER` variable on aarch64.
//!
//! Without cargo, run the test binary in the same way and pass `--ignored`.

#![cfg(target_os = "linux")]

#[path = "cgroupfs/helpers.rs"]
mod helpers;

use assert_matches::assert_matches;
use cgroup_tracker::{CgroupName, CgroupTracker, CgroupTrackerError, CgroupVersion};
use helpers::{TestBase, is_alive, sh, stat, wait_for_members, wait_until};
use nix::sys::signal::{Signal, kill};
use nix::sys::statfs::{CGROUP2_SUPER_MAGIC, statfs};
use nix::unistd::{Pid, getpgid};
use std::fs;
use std::io::ErrorKind;
use std::os::unix::process::ExitStatusExt;
use std::process::{Command, Stdio};

/// A shell with an orphaned grandchild (the subshell exits before the shell goes on), a child in
/// a new session and a plain background child:
/// - `(sleep 300 &)`: the subshell exits at once, so `sleep` is orphaned (double fork).
/// - `setsid sleep 300 &`: `sleep` runs in a new session (no fork, as the shell has no job control).
/// - `sleep 300 &`: plain background child.
/// - `wait`: keeps the shell alive as a member of the cgroup.
const TREE_SCRIPT: &str = "(sleep 300 &); setsid sleep 300 & sleep 300 & wait";
/// Processes in [TREE_SCRIPT]. Transient states never reach it, as the subshell is gone first.
const TREE_SIZE: usize = 4;
/// A shell with a single background child.
const PAIR_SCRIPT: &str = "sleep 300 & wait";

fn sigkill(pid: i32) {
    kill(Pid::from_raw(pid), Signal::SIGKILL).unwrap();
}

#[test]
#[ignore = "requires a delegated cgroup"]
fn child_execs_inside_cgroup_named_after_its_pid() {
    let base = TestBase::new();
    let mut command = Command::new("cat");
    command.arg("/proc/self/cgroup").stdout(Stdio::piped());
    let (name, child) = base.spawn_command("cat", command);
    let cgroup = base.tracker().cgroup(&name, child.id());

    let output = child.wait_with_output().unwrap();

    assert!(cgroup.path().ends_with(format!("cat_{}", cgroup.pid())));
    // The child reports its own cgroup, so it was attached before running any of its code.
    assert!(output.status.success());
    let proc_cgroup = String::from_utf8(output.stdout).unwrap();
    assert!(
        base.is_cgroup(&cgroup.path(), &proc_cgroup),
        "child ran in {proc_cgroup}"
    );
}

#[test]
#[ignore = "requires a delegated cgroup"]
fn forks_double_forks_and_setsid_stay_tracked() {
    let base = TestBase::new();
    let (name, mut child) = base.spawn_command("tree", sh(TREE_SCRIPT));
    let cgroup = base.tracker().cgroup(&name, child.id());
    let shell = child.id() as i32;
    let test_process = std::process::id() as i32;

    // `setsid` may still be running when the count is reached, so wait for the new session too.
    let mut members = Vec::new();
    wait_until("a member in a new session and an orphaned member", || {
        members = cgroup.members().unwrap();
        let shell_session = stat(shell).map(|s| s.session);
        let stats: Vec<_> = members.iter().filter_map(|pid| stat(*pid)).collect();
        members.len() == TREE_SIZE
            && stats.iter().any(|s| Some(s.session) != shell_session)
            && stats
                .iter()
                .any(|s| s.ppid != shell && s.ppid != test_process)
    });

    assert!(members.contains(&shell));
    for pid in members {
        assert!(base.is_in(pid, &cgroup.path()));
    }

    cgroup.kill_and_remove().unwrap();
    child.wait().unwrap();
}

#[test]
#[ignore = "requires a delegated cgroup"]
fn kill_and_remove_kills_whole_tree() {
    let base = TestBase::new();
    let (name, mut child) = base.spawn_command("tree", sh(TREE_SCRIPT));
    let cgroup = base.tracker().cgroup(&name, child.id());
    let members = wait_for_members(&cgroup, TREE_SIZE);

    cgroup.kill_and_remove().unwrap();

    assert!(!cgroup.path().exists());
    assert!(cgroup.members().unwrap().is_empty());
    assert_eq!(child.wait().unwrap().signal(), Some(Signal::SIGKILL as i32));
    wait_until("every member to exit", || {
        members.iter().all(|pid| !is_alive(*pid))
    });
}

#[test]
#[ignore = "requires a delegated cgroup"]
fn kill_and_remove_with_unreaped_child() {
    let base = TestBase::new();
    let (name, mut child) = base.spawn_command("pair", sh(PAIR_SCRIPT));
    let cgroup = base.tracker().cgroup(&name, child.id());
    let shell = child.id() as i32;
    let members = wait_for_members(&cgroup, 2);
    sigkill(shell);
    wait_until("the shell to become a zombie", || {
        stat(shell).is_some_and(|s| s.state == 'Z')
    });

    // The shell is not reaped yet while its child is still running.
    cgroup.kill_and_remove().unwrap();

    assert!(!cgroup.path().exists());
    wait_until("every member to exit", || {
        members.iter().all(|pid| !is_alive(*pid))
    });
    child.wait().unwrap();
}

#[test]
#[ignore = "requires a delegated cgroup"]
fn kill_and_remove_removes_descendant_cgroups() {
    let base = TestBase::new();
    let (name, mut child) = base.spawn_command("pair", sh(PAIR_SCRIPT));
    let cgroup = base.tracker().cgroup(&name, child.id());
    let shell = child.id() as i32;
    let members = wait_for_members(&cgroup, 2);
    let sleep = *members.iter().find(|pid| **pid != shell).unwrap();
    let nested = cgroup.path().join("nested");
    fs::create_dir(&nested).unwrap();
    fs::write(nested.join("cgroup.procs"), sleep.to_string()).unwrap();
    assert!(base.is_in(sleep, &nested));
    // Members of descendant cgroups are still reported.
    assert_eq!(wait_for_members(&cgroup, 2), members);

    cgroup.kill_and_remove().unwrap();

    assert!(!cgroup.path().exists());
    wait_until("every member to exit", || {
        members.iter().all(|pid| !is_alive(*pid))
    });
    child.wait().unwrap();
}

#[test]
#[ignore = "requires a delegated cgroup"]
fn list_returns_populated_and_empty_cgroups() {
    let base = TestBase::new();
    let (populated, mut populated_child) = base.spawn_command("populated", sh(PAIR_SCRIPT));
    wait_for_members(&base.tracker().cgroup(&populated, populated_child.id()), 2);
    // A cgroup stays in place once its processes exit.
    let (empty, mut empty_child) = base.spawn_command("empty", sh("true"));
    empty_child.wait().unwrap();

    let cgroups = base.tracker().list().unwrap();

    assert_eq!(cgroups.len(), 2);
    assert!(cgroups.contains(&(populated, populated_child.id())));
    assert!(cgroups.contains(&(empty, empty_child.id())));
    for (name, pid) in &cgroups {
        base.tracker().cgroup(name, *pid).kill_and_remove().unwrap();
    }
    populated_child.wait().unwrap();
}

#[test]
#[ignore = "requires a delegated cgroup"]
fn populated_cgroup_cannot_be_removed() {
    let base = TestBase::new();
    let (name, mut child) = base.spawn_command("pair", sh(PAIR_SCRIPT));
    let cgroup = base.tracker().cgroup(&name, child.id());
    wait_for_members(&cgroup, 2);

    let err = fs::remove_dir(cgroup.path()).unwrap_err();

    assert_eq!(err.kind(), ErrorKind::ResourceBusy);
    cgroup.kill_and_remove().unwrap();
    child.wait().unwrap();
}

#[test]
#[ignore = "requires a delegated cgroup"]
fn tree_survives_parent_death_and_is_readopted() {
    let base = TestBase::new();
    let (name, mut child) = base.spawn_command("pair", sh(PAIR_SCRIPT));
    let cgroup = base.tracker().cgroup(&name, child.id());
    let shell = child.id() as i32;
    let sleep = *wait_for_members(&cgroup, 2)
        .iter()
        .find(|pid| **pid != shell)
        .unwrap();

    sigkill(shell);
    child.wait().unwrap();

    // The orphan is re-parented but stays in the cgroup.
    assert_eq!(wait_for_members(&cgroup, 1), vec![sleep]);
    assert!(is_alive(sleep));
    assert_ne!(stat(sleep).unwrap().ppid, shell);
    assert!(base.is_in(sleep, &cgroup.path()));

    // A new tracker, as after a restart, finds the tree and stops it.
    let restarted = CgroupTracker::from_parts(base.tracker().base(), base.tracker().version());
    let restarted_cgroup = restarted.cgroup(&name, shell as u32);
    assert_eq!(restarted_cgroup.members().unwrap(), vec![sleep]);
    restarted_cgroup.kill_and_remove().unwrap();

    assert!(!restarted_cgroup.path().exists());
    wait_until("the orphan to exit", || !is_alive(sleep));
}

#[test]
#[ignore = "requires a delegated cgroup"]
fn stopping_one_cgroup_does_not_affect_another() {
    let base = TestBase::new();
    let (stopped_name, mut stopped_child) = base.spawn_command("stopped", sh(PAIR_SCRIPT));
    let (kept_name, mut kept_child) = base.spawn_command("kept", sh(PAIR_SCRIPT));
    let stopped = base.tracker().cgroup(&stopped_name, stopped_child.id());
    let kept = base.tracker().cgroup(&kept_name, kept_child.id());
    let stopped_members = wait_for_members(&stopped, 2);
    let kept_members = wait_for_members(&kept, 2);

    stopped.kill_and_remove().unwrap();

    assert!(!stopped.path().exists());
    assert_eq!(
        stopped_child.wait().unwrap().signal(),
        Some(Signal::SIGKILL as i32)
    );
    wait_until("every member of the stopped cgroup to exit", || {
        stopped_members.iter().all(|pid| !is_alive(*pid))
    });
    // The other cgroup keeps its tree, which is still attached to it.
    assert!(kept.path().exists());
    assert_eq!(wait_for_members(&kept, 2), kept_members);
    for pid in &kept_members {
        assert!(is_alive(*pid));
        assert!(base.is_in(*pid, &kept.path()));
    }
    assert!(kept_child.try_wait().unwrap().is_none());

    kept.kill_and_remove().unwrap();
    assert_eq!(
        kept_child.wait().unwrap().signal(),
        Some(Signal::SIGKILL as i32)
    );
}

#[test]
#[ignore = "requires a delegated cgroup"]
fn trackers_with_the_same_base_share_their_cgroups() {
    let base = TestBase::new();
    let first = base.tracker().clone();
    let second = CgroupTracker::from_parts(base.tracker().base(), base.tracker().version());
    let name = CgroupName::try_from("shared").unwrap();

    // Each tracker spawns a child with the same name, which gets a cgroup of its own.
    let (first_cgroup, mut first_child) =
        first.spawn_in_new_cgroup(&name, sh(PAIR_SCRIPT)).unwrap();
    let (second_cgroup, mut second_child) =
        second.spawn_in_new_cgroup(&name, sh(PAIR_SCRIPT)).unwrap();
    assert_ne!(first_cgroup.path(), second_cgroup.path());
    let first_members = wait_for_members(&first_cgroup, 2);
    let second_members = wait_for_members(&second_cgroup, 2);

    // Both trackers find both cgroups.
    let mut listed = first.list().unwrap();
    listed.sort_by_key(|(_, pid)| *pid);
    let mut expected = vec![
        (name.clone(), first_child.id()),
        (name.clone(), second_child.id()),
    ];
    expected.sort_by_key(|(_, pid)| *pid);
    assert_eq!(listed, expected);
    assert_eq!(second.list().unwrap().len(), 2);

    // Stopping through one tracker takes down what the other one spawned too.
    for (name, pid) in second.list().unwrap() {
        second.cgroup(&name, pid).kill_and_remove().unwrap();
    }

    assert!(first.list().unwrap().is_empty());
    assert_eq!(
        first_child.wait().unwrap().signal(),
        Some(Signal::SIGKILL as i32)
    );
    assert_eq!(
        second_child.wait().unwrap().signal(),
        Some(Signal::SIGKILL as i32)
    );
    wait_until("every member to exit", || {
        first_members
            .iter()
            .chain(&second_members)
            .all(|pid| !is_alive(*pid))
    });
    // Stopping again through the other tracker is a no-op.
    first_cgroup.kill_and_remove().unwrap();
}

#[test]
#[ignore = "requires a delegated cgroup"]
fn main_process_is_found_by_the_name_of_its_cgroup_after_a_restart() {
    let base = TestBase::new();
    let (name, mut child) = base.spawn_command("pair", sh(PAIR_SCRIPT));
    let members = wait_for_members(&base.tracker().cgroup(&name, child.id()), 2);

    // A new tracker, as after a restart, finds the cgroup and its main process from the name.
    let restarted = CgroupTracker::from_parts(base.tracker().base(), base.tracker().version());
    let found = restarted.list().unwrap();
    assert_eq!(found, vec![(name.clone(), child.id())]);
    let pid = found[0].1 as i32;
    assert!(members.contains(&pid));
    // It still is the process the cgroup was created for: it leads its own process group.
    assert_eq!(getpgid(Some(Pid::from_raw(pid))).unwrap().as_raw(), pid);

    restarted
        .cgroup(&name, child.id())
        .kill_and_remove()
        .unwrap();
    assert_eq!(child.wait().unwrap().signal(), Some(Signal::SIGKILL as i32));
    wait_until("every member to exit", || {
        members.iter().all(|pid| !is_alive(*pid))
    });
}

#[test]
#[ignore = "requires a delegated cgroup"]
fn failed_exec_leaves_no_cgroup() {
    let base = TestBase::new();
    let name = CgroupName::try_from("missing").unwrap();

    // The child creates and joins its cgroup, then fails to exec.
    let err = base
        .tracker()
        .spawn_in_new_cgroup(&name, Command::new("/nonexistent/binary"))
        .unwrap_err();

    assert_matches!(err, CgroupTrackerError::Spawn { source, .. } => {
        assert_eq!(source.kind(), ErrorKind::NotFound);
    });
    assert!(base.tracker().list().unwrap().is_empty());
}

/// The hierarchy the host provides, found the way systemd does: from the file system type of the
/// cgroup mount points, not from the `/proc` files the tracker reads.
fn host_cgroup_version() -> CgroupVersion {
    let is_cgroup2 =
        |path: &str| statfs(path).is_ok_and(|stat| stat.filesystem_type() == CGROUP2_SUPER_MAGIC);
    // Unified, or hybrid, where the unified hierarchy is mounted below the v1 ones and preferred.
    if is_cgroup2("/sys/fs/cgroup") || is_cgroup2("/sys/fs/cgroup/unified") {
        CgroupVersion::V2
    } else {
        CgroupVersion::V1
    }
}

#[test]
#[ignore = "requires a delegated cgroup"]
fn detect_resolves_own_cgroup() {
    let tracker = CgroupTracker::detect().unwrap();

    assert_eq!(tracker.version(), host_cgroup_version());
    let procs = fs::read_to_string(tracker.base().join("cgroup.procs")).unwrap();
    assert!(
        procs.lines().any(|l| l == std::process::id().to_string()),
        "test process not in {}",
        tracker.base().display()
    );
}
