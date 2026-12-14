//! Cgroups for the short-lived processes Agent Control starts, such as the verification of a new
//! version and the post-download hooks.
//!
//! A process group can be left with `setsid`, and a cgroup cannot, so killing the cgroup reaches
//! every descendant. A cgroup does not kill its members when the process that created it dies,
//! so [`EphemeralCgroups::remove_leftovers`] removes at startup the ones a previous run left.
//!
//! Hosts that cannot create cgroups, or that are not Linux, get no ephemeral cgroups and the
//! callers fall back to a process group.

use cgroup_tracker::{CgroupName, CgroupTracker, CgroupTrackerError, PidCgroupPrefix};
use std::process::{Child, Command, Stdio};
use std::sync::{Mutex, OnceLock, PoisonError};
use tracing::{debug, info, warn};

/// Prefix of the cgroups, which are named `<prefix>_<pid>`. The pid is only digits, so the name
/// never parses as the `<agent_id>_<exec_id>` of the cgroup of a sub-agent executable.
pub(crate) const PREFIX: &str = "ac-ephemeral";

static EPHEMERAL_CGROUPS: OnceLock<Option<EphemeralCgroups>> = OnceLock::new();

/// A failed spawn removes the empty cgroups of the prefix, including the one of a concurrent spawn
/// that has not joined it yet. Spawning one at a time avoids that.
static SPAWN_LOCK: Mutex<()> = Mutex::new(());

/// The cgroups of the processes started for a short time.
#[derive(Debug)]
pub(super) struct EphemeralCgroups {
    tracker: CgroupTracker,
    prefix: PidCgroupPrefix,
}

impl EphemeralCgroups {
    /// The ephemeral cgroups of this host, `None` if it cannot create them. It is decided on the
    /// first call, by starting a process in one.
    pub(super) fn detect() -> Option<&'static Self> {
        EPHEMERAL_CGROUPS.get_or_init(Self::probe).as_ref()
    }

    fn probe() -> Option<Self> {
        if !cfg!(target_os = "linux") {
            return None;
        }
        let prefix = PidCgroupPrefix::try_from(PREFIX).ok()?;
        let tracker = CgroupTracker::detect()
            .inspect_err(|err| debug!(%err, "Cgroups are not available for short-lived processes"))
            .ok()?;
        let cgroups = Self { tracker, prefix };

        // Detecting the cgroup hierarchy does not prove this process can write to it, starting a
        // process in a cgroup does.
        let mut command = Command::new("true");
        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let (mut child, name) = cgroups
            .spawn(command)
            .inspect_err(|err| debug!(%err, "Cannot create cgroups for short-lived processes"))
            .ok()?;
        let _ = child.wait();
        if let Err(err) = cgroups.kill_and_remove(&name) {
            warn!(%err, cgroup = %name, "Failed to remove the cgroup used to probe cgroup support");
        }
        info!("Short-lived processes run in cgroups");
        Some(cgroups)
    }

    /// Spawns `command` in a new cgroup, returning the child and the name of its cgroup.
    pub(super) fn spawn(
        &self,
        command: Command,
    ) -> Result<(Child, CgroupName), CgroupTrackerError> {
        let _one_at_a_time = SPAWN_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        self.tracker.spawn_named_after_pid(&self.prefix, command)
    }

    /// Kills every process in the cgroup and removes it.
    pub(super) fn kill_and_remove(&self, name: &CgroupName) -> Result<(), CgroupTrackerError> {
        self.tracker.cgroup(name).kill_and_remove()
    }

    /// Kills and removes the ephemeral cgroups that exist, which a previous run of Agent Control
    /// left behind if it stopped while they were in use.
    fn remove_leftovers(&self) {
        let names = match self.tracker.list() {
            Ok(names) => names,
            Err(err) => {
                warn!(%err, "Failed to list the cgroups of short-lived processes left behind");
                return;
            }
        };
        let leftovers = names.into_iter().filter(|name| {
            name.split_pid()
                .is_some_and(|(prefix, _)| prefix == self.prefix.as_ref())
        });
        for name in leftovers {
            info!(cgroup = %name, "Removing the cgroup of a short-lived process left behind");
            if let Err(err) = self.kill_and_remove(&name) {
                warn!(%err, cgroup = %name, "Failed to remove the cgroup of a short-lived process left behind");
            }
        }
    }
}

/// Kills and removes the cgroups of short-lived processes that a previous run left behind. It must
/// run before Agent Control starts any of them.
pub fn remove_leftover_cgroups() {
    if let Some(cgroups) = EphemeralCgroups::detect() {
        cgroups.remove_leftovers();
    }
}
