//! Process tracking on unix targets.
//!
//! Two kernel mechanisms are at play. Control groups (cgroups) keep every process of an executable
//! so they can be found again by a later Agent Control run. Process groups let a signal reach an
//! executable and its descendants: every executable is spawned as the leader of its own.

use super::{GroupPrefix, ProcessGroupTracker, ProcessGroupTrackerError, TrackedProcessGroup};
use cgroup_tracker::CgroupName;
use nix::errno::Errno;
use nix::unistd::{Pid, getpgid};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command};

/// Tracker chosen at startup: cgroups when the sub-agents are detached on stop, no tracking otherwise.
#[derive(Debug, Clone, Default)]
pub enum UnixProcessGroupTracker {
    /// Nothing outlives Agent Control: the processes are not kept in a cgroup. Each one still leads
    /// a process group of its own.
    #[default]
    Passthrough,
    /// The processes of every executable are kept in a cgroup of its own, so they can outlive Agent
    /// Control.
    Cgroup(cgroup_tracker::CgroupTracker),
}

impl UnixProcessGroupTracker {
    pub fn detect_cgroup() -> Result<Self, ProcessGroupTrackerError> {
        cgroup_tracker::CgroupTracker::detect()
            .map(Self::Cgroup)
            .map_err(|err| ProcessGroupTrackerError(err.to_string()))
    }
}

impl ProcessGroupTracker for UnixProcessGroupTracker {
    type Group = UnixProcessGroup;

    /// The child creates its cgroup, named after its pid, and joins it before `exec`, so nothing
    /// it starts escapes it.
    fn spawn_process_in_new_group(
        &self,
        prefix: &GroupPrefix,
        mut command: Command,
    ) -> Result<(UnixProcessGroup, Child), ProcessGroupTrackerError> {
        match self {
            Self::Passthrough => {
                let child = command
                    .process_group(0)
                    .spawn()
                    .map_err(|err| ProcessGroupTrackerError(err.to_string()))?;
                let group = UnixProcessGroup {
                    prefix: prefix.clone(),
                    kind: UnixGroupKind::Passthrough,
                };
                Ok((group, child))
            }
            Self::Cgroup(cgroup_tracker) => {
                let name = CgroupName::try_from(prefix)?;
                // A failed spawn leaves no cgroup behind, the tracker removes it.
                let (cgroup, child) = cgroup_tracker
                    .spawn_in_new_cgroup(&name, command)
                    .map_err(|err| ProcessGroupTrackerError(err.to_string()))?;
                let pid = cgroup.pid();
                let group = UnixProcessGroup {
                    prefix: prefix.clone(),
                    kind: UnixGroupKind::Cgroup(Cgroup {
                        tracker: cgroup_tracker.clone(),
                        name,
                        pid,
                    }),
                };
                Ok((group, child))
            }
        }
    }

    fn filter_tracked_groups(
        &self,
        filter: impl Fn(&GroupPrefix) -> bool,
    ) -> Result<Vec<UnixProcessGroup>, ProcessGroupTrackerError> {
        match self {
            Self::Passthrough => Ok(Vec::new()),
            Self::Cgroup(tracker) => {
                let cgroups = tracker
                    .list()
                    .map_err(|err| ProcessGroupTrackerError(err.to_string()))?;
                Ok(cgroups
                    .into_iter()
                    .filter_map(|(name, pid)| {
                        let prefix = GroupPrefix::parse(name.as_ref()).filter(&filter)?;
                        Some(UnixProcessGroup {
                            prefix,
                            kind: UnixGroupKind::Cgroup(Cgroup {
                                tracker: tracker.clone(),
                                name,
                                pid,
                            }),
                        })
                    })
                    .collect())
            }
        }
    }
}

/// The name is always valid, as any `ExecId` and `AgentID` make a valid one. The error is kept
/// because `CgroupName` is the one that decides.
impl TryFrom<&GroupPrefix> for CgroupName {
    type Error = ProcessGroupTrackerError;

    fn try_from(prefix: &GroupPrefix) -> Result<Self, Self::Error> {
        CgroupName::try_from(prefix.to_string())
            .map_err(|err| ProcessGroupTrackerError(err.to_string()))
    }
}

/// The process group of an executable. What identifies the executable is common to every
/// mechanism, only what keeps its processes together depends on the [`UnixGroupKind`].
#[derive(Debug)]
pub struct UnixProcessGroup {
    prefix: GroupPrefix,
    kind: UnixGroupKind,
}

#[derive(Debug)]
enum UnixGroupKind {
    /// It holds no cgroup, so there is nothing to kill.
    Passthrough,
    Cgroup(Cgroup),
}

impl TrackedProcessGroup for UnixProcessGroup {
    fn prefix(&self) -> &GroupPrefix {
        &self.prefix
    }

    fn kill(self) -> Result<(), ProcessGroupTrackerError> {
        match self.kind {
            UnixGroupKind::Passthrough => Ok(()),
            UnixGroupKind::Cgroup(cgroup) => cgroup.kill(),
        }
    }

    fn try_adopt(&self) -> Result<Option<u32>, ProcessGroupTrackerError> {
        match &self.kind {
            UnixGroupKind::Passthrough => Ok(None),
            UnixGroupKind::Cgroup(cgroup) => cgroup.try_adopt(),
        }
    }

    fn is_leader(&self, pid: u32) -> Result<bool, ProcessGroupTrackerError> {
        match &self.kind {
            UnixGroupKind::Passthrough => Err(ProcessGroupTrackerError(
                "leader is not supported by passthrough groups".to_string(),
            )),
            // Only the main process, the one the cgroup is named after, can be the leader.
            UnixGroupKind::Cgroup(cgroup) => Ok(pid == cgroup.pid && cgroup.main_process_runs()?),
        }
    }
}

// TODO why this exists? can we remove it?
/// The cgroup of an executable, named after the pid of its main process.
#[derive(Debug)]
struct Cgroup {
    tracker: cgroup_tracker::CgroupTracker,
    name: CgroupName,
    pid: u32,
}

impl Cgroup {
    fn kill(self) -> Result<(), ProcessGroupTrackerError> {
        self.tracker
            .cgroup(&self.name, self.pid)
            .kill_and_remove()
            .map_err(|err| ProcessGroupTrackerError(err.to_string()))
    }

    /// The main process, the one the cgroup is named after, while it is still running.
    fn try_adopt(&self) -> Result<Option<u32>, ProcessGroupTrackerError> {
        Ok(self.main_process_runs()?.then_some(self.pid))
    }

    /// Whether the main process, the one the cgroup is named after, is still running.
    ///
    /// Membership alone is not enough: after the main process exits, its pid can be reused by a
    /// descendant still in the cgroup. `spawn_process_in_new_group` makes the main process lead its
    /// own process group, and such a descendant doesn't, unless it starts a group of its own.
    fn main_process_runs(&self) -> Result<bool, ProcessGroupTrackerError> {
        let members = self
            .tracker
            .cgroup(&self.name, self.pid)
            .members()
            .map_err(|err| ProcessGroupTrackerError(err.to_string()))?;
        let pid = self.pid as i32;
        if !members.contains(&pid) {
            return Ok(false);
        }
        leads_its_process_group(pid)
    }
}

fn leads_its_process_group(pid: i32) -> Result<bool, ProcessGroupTrackerError> {
    let pid = Pid::from_raw(pid);
    match getpgid(Some(pid)) {
        Ok(group_id) => Ok(group_id == pid),
        // It exited after the members were read.
        Err(Errno::ESRCH) => Ok(false),
        Err(err) => Err(ProcessGroupTrackerError(format!(
            "getting the process group of process {pid}: {err}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_control::agent_id::AgentID;
    use crate::agent_type::runtime_config::on_host::executable::ExecId;
    use crate::agent_type::runtime_config::on_host::executable::tests::exec_id;
    use cgroup_tracker::CgroupVersion;
    use rstest::rstest;
    use std::fs::{create_dir_all, write};
    use tempfile::TempDir;

    fn group_prefix(exec: &str) -> GroupPrefix {
        GroupPrefix::new(&agent_id(), &exec_id(exec))
    }

    fn agent_id() -> AgentID {
        AgentID::try_from("agent-a").unwrap()
    }

    fn passthrough_group() -> UnixProcessGroup {
        UnixProcessGroup {
            prefix: group_prefix("exec-b"),
            kind: UnixGroupKind::Passthrough,
        }
    }

    #[test]
    fn default_tracker_is_passthrough() {
        assert!(matches!(
            UnixProcessGroupTracker::default(),
            UnixProcessGroupTracker::Passthrough
        ));
    }

    fn cgroup_tracker_in(dir: &TempDir) -> UnixProcessGroupTracker {
        UnixProcessGroupTracker::Cgroup(cgroup_tracker::CgroupTracker::from_parts(
            dir.path(),
            CgroupVersion::V1,
        ))
    }

    fn create_cgroup(dir: &TempDir, dir_name: &str) {
        create_dir_all(dir.path().join("_nr-ac").join(dir_name)).unwrap();
    }

    fn sorted_agent_ids(groups: &[impl TrackedProcessGroup]) -> Vec<String> {
        let mut agent_ids: Vec<_> = groups
            .iter()
            .map(|group| group.prefix().agent_id().to_string())
            .collect();
        agent_ids.sort();
        agent_ids
    }

    #[rstest]
    #[case::every_agent(&["agent-a_exec-1_1", "agent-a_exec-2_2", "agent-b_exec-1_3"], &["agent-a", "agent-a", "agent-b"])]
    #[case::invalid_executable_id(&["agent-a_my_exec_1"], &[])]
    #[case::without_pid(&["agent-a_exec"], &[])]
    #[case::without_separator(&["agentexec_1"], &[])]
    #[case::empty_agent(&["_exec_1"], &[])]
    #[case::invalid_agent(&["Agent_exec_1"], &[])]
    #[case::unrelated_next_to_agent(&["agent-a_exec_1", "unrelated"], &["agent-a"])]
    #[case::no_cgroups(&[], &[])]
    fn cgroup_tracker_tracks_the_groups_of_agent_executables(
        #[case] cgroups: &[&str],
        #[case] expected_agent_ids: &[&str],
    ) {
        let dir = TempDir::new().unwrap();
        cgroups.iter().for_each(|name| create_cgroup(&dir, name));

        let groups = cgroup_tracker_in(&dir)
            .filter_tracked_groups(|_| true)
            .unwrap();

        assert_eq!(sorted_agent_ids(&groups), expected_agent_ids);
    }

    #[test]
    fn cgroup_tracker_only_returns_the_groups_the_filter_accepts() {
        let dir = TempDir::new().unwrap();
        create_cgroup(&dir, "agent-a_exec_1");
        create_cgroup(&dir, "agent-b_exec_2");

        let groups = cgroup_tracker_in(&dir)
            .filter_tracked_groups(|prefix| prefix.agent_id() == &agent_id())
            .unwrap();

        assert_eq!(sorted_agent_ids(&groups), ["agent-a"]);
    }

    #[test]
    fn cgroup_tracker_returns_every_group_of_an_executable() {
        let dir = TempDir::new().unwrap();
        create_cgroup(&dir, "agent-a_exec-b_1");
        create_cgroup(&dir, "agent-a_exec-b_2");

        let groups = cgroup_tracker_in(&dir)
            .filter_tracked_groups(|prefix| prefix == &group_prefix("exec-b"))
            .unwrap();

        let mut pids: Vec<u32> = groups
            .into_iter()
            .map(|group| cgroup_group_of(group).pid)
            .collect();
        pids.sort_unstable();
        assert_eq!(pids, [1, 2]);
    }

    #[test]
    fn killing_a_tracked_group_removes_its_cgroup_only() {
        let dir = TempDir::new().unwrap();
        create_cgroup(&dir, "agent-a_exec_1");
        create_cgroup(&dir, "agent-b_exec_2");
        let groups = cgroup_tracker_in(&dir)
            .filter_tracked_groups(|_| true)
            .unwrap();
        let group = groups
            .into_iter()
            .find(|group| group.prefix().agent_id() == &agent_id())
            .unwrap();

        group.kill().unwrap();

        assert!(!dir.path().join("_nr-ac/agent-a_exec_1").exists());
        assert!(dir.path().join("_nr-ac/agent-b_exec_2").exists());
    }

    #[test]
    fn passthrough_tracker_tracks_nothing() {
        let tracker = UnixProcessGroupTracker::default();

        assert!(tracker.filter_tracked_groups(|_| true).unwrap().is_empty());
    }

    #[test]
    fn unix_tracker_gives_the_groups_of_its_cgroup_tracker() {
        let dir = TempDir::new().unwrap();
        create_cgroup(&dir, "agent-a_exec_42");
        let tracker = cgroup_tracker_in(&dir);

        let groups = tracker.filter_tracked_groups(|_| true).unwrap();

        assert!(matches!(
            groups.as_slice(),
            [UnixProcessGroup {
                kind: UnixGroupKind::Cgroup(Cgroup { pid: 42, .. }),
                ..
            }]
        ));
        assert_eq!(groups[0].prefix().agent_id(), &agent_id());
    }

    #[test]
    fn passthrough_group_knows_its_agent() {
        assert_eq!(passthrough_group().prefix().agent_id(), &agent_id());
    }

    #[test]
    fn passthrough_group_knows_its_executable() {
        assert_eq!(passthrough_group().prefix().exec_id(), &exec_id("exec-b"));
    }

    #[test]
    fn cgroup_name_joins_agent_and_executable() {
        let name = CgroupName::try_from(&group_prefix("exec-b")).unwrap();

        assert_eq!(name.to_string(), "agent-a_exec-b");
    }

    #[rstest]
    #[case::shortest("a")]
    #[case::longest("a".repeat(ExecId::MAX_LENGTH))]
    #[case::digits_and_dashes("a0-9-z")]
    fn cgroup_name_accepts_every_executable_id(#[case] exec_id: String) {
        let longest_agent_id = AgentID::try_from(format!("a{}", "b".repeat(31))).unwrap();
        let exec_id = ExecId::try_from(exec_id).unwrap();

        let prefix = GroupPrefix::new(&longest_agent_id, &exec_id);

        let name = CgroupName::try_from(&prefix).unwrap();

        assert_eq!(GroupPrefix::parse(name.as_ref()), Some(prefix));
    }

    fn cgroup_group_of(group: UnixProcessGroup) -> Cgroup {
        match group.kind {
            UnixGroupKind::Cgroup(cgroup) => cgroup,
            UnixGroupKind::Passthrough => panic!("expected a cgroup group"),
        }
    }

    /// The cgroup of the main process `pid` of the executable, which may not exist, under `dir`.
    fn cgroup_of(dir: &TempDir, pid: u32) -> Cgroup {
        Cgroup {
            tracker: cgroup_tracker::CgroupTracker::from_parts(dir.path(), CgroupVersion::V1),
            name: CgroupName::try_from(&group_prefix("exec-b")).unwrap(),
            pid,
        }
    }

    /// Stands in for the kernel keeping `cgroup.procs` of the cgroup.
    fn set_members(cgroup: &Cgroup, pids: &[u32]) {
        let path = cgroup.tracker.cgroup(&cgroup.name, cgroup.pid).path();
        create_dir_all(&path).unwrap();
        let content: String = pids.iter().map(|pid| format!("{pid}\n")).collect();
        write(path.join("cgroup.procs"), content).unwrap();
    }

    /// A running process, leading a process group of its own if `leader`, like the main process
    /// `spawn_process_in_new_group` starts.
    fn sleeping(leader: bool) -> Child {
        let mut command = Command::new("sleep");
        command.arg("5");
        if leader {
            command.process_group(0);
        }
        command.spawn().unwrap()
    }

    /// A process that already exited, so its pid is gone.
    fn gone_pid() -> u32 {
        let mut child = Command::new("true").process_group(0).spawn().unwrap();
        child.wait().unwrap();
        child.id()
    }

    fn stop(mut child: Child) {
        child.kill().unwrap();
        child.wait().unwrap();
    }

    #[test]
    fn adopt_returns_the_main_process_while_it_leads_its_process_group() {
        let dir = TempDir::new().unwrap();
        let child = sleeping(true);
        let cgroup = cgroup_of(&dir, child.id());
        set_members(&cgroup, &[child.id()]);

        assert_eq!(cgroup.try_adopt().unwrap(), Some(child.id()));
        stop(child);
    }

    #[test]
    fn adopt_returns_none_when_the_cgroup_does_not_exist() {
        let dir = TempDir::new().unwrap();
        let cgroup = cgroup_of(&dir, 42);

        assert_eq!(cgroup.try_adopt().unwrap(), None);
        assert!(!cgroup.tracker.cgroup(&cgroup.name, 42).path().exists());
    }

    #[test]
    fn adopt_returns_none_when_the_main_process_does_not_lead_its_process_group() {
        let dir = TempDir::new().unwrap();
        let child = sleeping(false);
        let cgroup = cgroup_of(&dir, child.id());
        set_members(&cgroup, &[child.id()]);

        assert_eq!(cgroup.try_adopt().unwrap(), None);
        stop(child);
    }

    #[test]
    fn adopt_returns_none_when_the_main_process_is_gone() {
        let dir = TempDir::new().unwrap();
        let pid = gone_pid();
        let cgroup = cgroup_of(&dir, pid);
        set_members(&cgroup, &[pid]);

        assert_eq!(cgroup.try_adopt().unwrap(), None);
    }

    #[test]
    fn adopt_ignores_other_members_that_lead_their_process_group() {
        let dir = TempDir::new().unwrap();
        // A descendant that called `setsid`, left behind by a main process that exited.
        let descendant = sleeping(true);
        let cgroup = cgroup_of(&dir, gone_pid());
        set_members(&cgroup, &[descendant.id()]);

        assert_eq!(cgroup.try_adopt().unwrap(), None);
        stop(descendant);
    }

    fn group_of(cgroup: Cgroup) -> UnixProcessGroup {
        UnixProcessGroup {
            prefix: group_prefix("exec-b"),
            kind: UnixGroupKind::Cgroup(cgroup),
        }
    }

    #[test]
    fn is_leader_is_true_for_the_main_process_that_leads_its_process_group() {
        let dir = TempDir::new().unwrap();
        let child = sleeping(true);
        let cgroup = cgroup_of(&dir, child.id());
        set_members(&cgroup, &[child.id()]);

        assert!(group_of(cgroup).is_leader(child.id()).unwrap());
        stop(child);
    }

    #[test]
    fn is_leader_is_false_for_a_member_other_than_the_main_process() {
        let dir = TempDir::new().unwrap();
        let (main, other) = (sleeping(true), sleeping(true));
        let cgroup = cgroup_of(&dir, main.id());
        set_members(&cgroup, &[main.id(), other.id()]);

        assert!(!group_of(cgroup).is_leader(other.id()).unwrap());
        stop(main);
        stop(other);
    }

    #[test]
    fn is_leader_is_false_when_the_main_process_is_not_a_member() {
        let dir = TempDir::new().unwrap();
        let child = sleeping(true);
        let cgroup = cgroup_of(&dir, child.id());
        set_members(&cgroup, &[]);

        assert!(!group_of(cgroup).is_leader(child.id()).unwrap());
        stop(child);
    }

    #[test]
    fn passthrough_group_never_adopts() {
        assert_eq!(passthrough_group().try_adopt().unwrap(), None);
    }

    #[test]
    fn passthrough_group_cannot_tell_the_leader() {
        assert!(passthrough_group().is_leader(1).is_err());
    }

    #[test]
    fn passthrough_tracker_spawns_the_command_and_kill_succeeds() {
        let tracker = UnixProcessGroupTracker::default();

        let (group, mut child) = tracker
            .spawn_process_in_new_group(&group_prefix("exec-b"), Command::new("true"))
            .unwrap();
        child.wait().unwrap();

        assert!(matches!(group.kind, UnixGroupKind::Passthrough));
        assert!(group.kill().is_ok());
    }

    #[test]
    fn passthrough_tracker_spawns_the_command_as_a_process_group_leader() {
        let tracker = UnixProcessGroupTracker::default();
        let mut command = Command::new("sleep");
        command.arg("5");

        let (_group, child) = tracker
            .spawn_process_in_new_group(&group_prefix("exec-b"), command)
            .unwrap();

        assert!(leads_its_process_group(child.id() as i32).unwrap());
        stop(child);
    }

    #[test]
    fn cgroup_tracker_leaves_no_cgroup_when_the_spawn_fails() {
        let dir = TempDir::new().unwrap();
        let tracker = cgroup_tracker_in(&dir);

        // A tempdir has no `cgroup.procs` in the cgroup the child creates, so it fails to join it.
        let result =
            tracker.spawn_process_in_new_group(&group_prefix("exec-b"), Command::new("true"));

        assert!(result.is_err());
        assert!(tracker.filter_tracked_groups(|_| true).unwrap().is_empty());
    }
}
