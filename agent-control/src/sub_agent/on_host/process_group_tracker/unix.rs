//! Process tracking on unix targets.
//!
//! Two kernel mechanisms are at play. Control groups (cgroups) keep every process of an executable
//! so they can be found again by a later Agent Control run. Process groups let a signal reach an
//! executable and its descendants: every executable is spawned as the leader of its own.

use super::{
    GroupPrefix, ProcessGroupTracker, ProcessGroupTrackerError, ProcessId, TrackedProcessGroup,
};
use cgroup_tracker::{CgroupHandle, CgroupName, CgroupTracker};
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
    Cgroup(CgroupTracker),
}

impl UnixProcessGroupTracker {
    pub fn detect_cgroup() -> Result<Self, ProcessGroupTrackerError> {
        CgroupTracker::detect()
            .map(Self::Cgroup)
            .map_err(ProcessGroupTrackerError::new)
    }

    /// A tracker for each place of the cgroup hierarchy where cgroups were created, see
    /// [`cgroup_tracker::CgroupTracker::discover`].
    pub fn discover_cgroups() -> Result<Vec<Self>, ProcessGroupTrackerError> {
        let trackers =
            cgroup_tracker::CgroupTracker::discover().map_err(ProcessGroupTrackerError::new)?;
        Ok(trackers.into_iter().map(Self::Cgroup).collect())
    }
}

impl ProcessGroupTracker for UnixProcessGroupTracker {
    type Group = UnixProcessGroup;

    /// The child creates its cgroup, named after its pid, and joins it before `exec`, so nothing
    /// it starts escapes it.
    fn spawn_in_new_group(
        &self,
        prefix: &GroupPrefix,
        mut command: Command,
    ) -> Result<(UnixProcessGroup, Child), ProcessGroupTrackerError> {
        match self {
            Self::Passthrough => {
                let child = command
                    .process_group(0)
                    .spawn()
                    .map_err(ProcessGroupTrackerError::new)?;
                let group = UnixProcessGroup {
                    prefix: prefix.clone(),
                    cgroup: None,
                };
                Ok((group, child))
            }
            Self::Cgroup(tracker) => {
                let name = CgroupName::try_from(prefix)?;
                // A failed spawn leaves no cgroup behind, the tracker removes it.
                let (cgroup, child) = tracker
                    .spawn_in_new_cgroup(&name, command)
                    .map_err(ProcessGroupTrackerError::new)?;
                let group = UnixProcessGroup {
                    prefix: prefix.clone(),
                    cgroup: Some(cgroup),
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
                let cgroups = tracker.list().map_err(ProcessGroupTrackerError::new)?;
                Ok(cgroups
                    .into_iter()
                    .filter_map(|(name, pid)| {
                        let prefix = GroupPrefix::parse(name.as_ref()).filter(&filter)?;
                        Some(UnixProcessGroup {
                            prefix,
                            cgroup: Some(tracker.cgroup(&name, pid)),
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
        CgroupName::try_from(prefix.to_string()).map_err(ProcessGroupTrackerError::new)
    }
}

/// The process group of an executable: its prefix and, if it is tracked, the cgroup holding its
/// processes, named after the pid of its main process.
#[derive(Debug)]
pub struct UnixProcessGroup {
    prefix: GroupPrefix,
    /// `None` for the passthrough tracker, so there is nothing to kill or adopt.
    cgroup: Option<CgroupHandle>,
}

impl TrackedProcessGroup for UnixProcessGroup {
    fn prefix(&self) -> &GroupPrefix {
        &self.prefix
    }

    fn kill_and_remove(self) -> Result<(), ProcessGroupTrackerError> {
        let Some(cgroup) = self.cgroup else {
            return Ok(());
        };
        cgroup
            .kill_and_remove()
            .map_err(ProcessGroupTrackerError::new)
    }

    /// The pid the cgroup is named after, while it is a member and leads its own process group.
    ///
    /// Membership alone is not enough: after the main process exits, its pid can be reused by a
    /// descendant still in the cgroup. `spawn_in_new_group` makes the main process lead its
    /// own process group, and such a descendant doesn't, unless it starts a group of its own.
    fn running_main_pid(&self) -> Result<Option<ProcessId>, ProcessGroupTrackerError> {
        let Some(cgroup) = &self.cgroup else {
            return Ok(None);
        };
        let pid = ProcessId::try_from(cgroup.pid()).map_err(ProcessGroupTrackerError::new)?;
        let members = cgroup.members().map_err(ProcessGroupTrackerError::new)?;
        if !members.contains(&Pid::from(pid).as_raw()) {
            return Ok(None);
        }
        Ok(leads_its_process_group(pid)?.then_some(pid))
    }
}

fn leads_its_process_group(pid: ProcessId) -> Result<bool, ProcessGroupTrackerError> {
    let pid = Pid::from(pid);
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
    use crate::sub_agent::config_hash::ConfigHash;
    use crate::sub_agent::on_host::process_group_tracker::tests::process_id;
    use cgroup_tracker::CgroupVersion;
    use rstest::rstest;
    use std::fs::{create_dir_all, write};
    use tempfile::TempDir;

    fn group_prefix(exec: &str) -> GroupPrefix {
        GroupPrefix::new(&agent_id(), &exec_id(exec), &ConfigHash::test_default())
    }

    fn agent_id() -> AgentID {
        "agent-a".parse::<AgentID>().unwrap()
    }

    fn passthrough_group() -> UnixProcessGroup {
        UnixProcessGroup {
            prefix: group_prefix("exec-b"),
            cgroup: None,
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
        UnixProcessGroupTracker::Cgroup(CgroupTracker::from_parts(dir.path(), CgroupVersion::V1))
    }

    /// Where the hash of the test configuration goes in the names of the cgroups the tests create.
    const HASH: &str = "HASH";

    /// Replaces [HASH] in `name` by the hash of the test configuration.
    fn with_hash(name: &str) -> String {
        name.replace(HASH, &ConfigHash::test_default().to_string())
    }

    fn create_cgroup(dir: &TempDir, dir_name: &str) {
        create_dir_all(dir.path().join("_nr-ac").join(with_hash(dir_name))).unwrap();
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
    #[case::every_agent(&["agent-a_exec-1_HASH_1", "agent-a_exec-2_HASH_2", "agent-b_exec-1_HASH_3"], &["agent-a", "agent-a", "agent-b"])]
    #[case::invalid_executable_id(&["agent-a_my_exec_HASH_1"], &[])]
    #[case::short_lived_without_hash(&["agent-a_exec_1"], &["agent-a"])]
    #[case::without_pid(&["agent-a_exec_HASH"], &[])]
    #[case::without_separator(&["agentexec_HASH_1"], &[])]
    #[case::empty_agent(&["_exec_HASH_1"], &[])]
    #[case::invalid_agent(&["Agent_exec_HASH_1"], &[])]
    #[case::unrelated_next_to_agent(&["agent-a_exec_HASH_1", "unrelated"], &["agent-a"])]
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
        create_cgroup(&dir, "agent-a_exec_HASH_1");
        create_cgroup(&dir, "agent-b_exec_HASH_2");

        let groups = cgroup_tracker_in(&dir)
            .filter_tracked_groups(|prefix| prefix.agent_id() == &agent_id())
            .unwrap();

        assert_eq!(sorted_agent_ids(&groups), ["agent-a"]);
    }

    #[test]
    fn cgroup_tracker_returns_every_group_of_an_executable() {
        let dir = TempDir::new().unwrap();
        create_cgroup(&dir, "agent-a_exec-b_HASH_1");
        create_cgroup(&dir, "agent-a_exec-b_HASH_2");

        let groups = cgroup_tracker_in(&dir)
            .filter_tracked_groups(|prefix| prefix == &group_prefix("exec-b"))
            .unwrap();

        let mut pids: Vec<u32> = groups
            .into_iter()
            .map(|group| group.cgroup.unwrap().pid())
            .collect();
        pids.sort_unstable();
        assert_eq!(pids, [1, 2]);
    }

    #[test]
    fn killing_a_tracked_group_removes_its_cgroup_only() {
        let dir = TempDir::new().unwrap();
        create_cgroup(&dir, "agent-a_exec_HASH_1");
        create_cgroup(&dir, "agent-b_exec_HASH_2");
        let groups = cgroup_tracker_in(&dir)
            .filter_tracked_groups(|_| true)
            .unwrap();
        let group = groups
            .into_iter()
            .find(|group| group.prefix().agent_id() == &agent_id())
            .unwrap();

        group.kill_and_remove().unwrap();

        assert!(
            !dir.path()
                .join(with_hash("_nr-ac/agent-a_exec_HASH_1"))
                .exists()
        );
        assert!(
            dir.path()
                .join(with_hash("_nr-ac/agent-b_exec_HASH_2"))
                .exists()
        );
    }

    #[test]
    fn passthrough_tracker_tracks_nothing() {
        let tracker = UnixProcessGroupTracker::default();

        assert!(tracker.filter_tracked_groups(|_| true).unwrap().is_empty());
    }

    #[test]
    fn unix_tracker_gives_the_groups_of_its_cgroup_tracker() {
        let dir = TempDir::new().unwrap();
        create_cgroup(&dir, "agent-a_exec_HASH_42");
        let tracker = cgroup_tracker_in(&dir);

        let groups = tracker.filter_tracked_groups(|_| true).unwrap();

        assert!(matches!(
            groups.as_slice(),
            [UnixProcessGroup { cgroup: Some(cgroup), .. }] if cgroup.pid() == 42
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

        assert_eq!(name.to_string(), with_hash("agent-a_exec-b_HASH"));
    }

    #[rstest]
    #[case::shortest("a")]
    #[case::longest("a".repeat(ExecId::MAX_LENGTH))]
    #[case::digits_and_dashes("a0-9-z")]
    fn cgroup_name_accepts_every_executable_id(#[case] exec_id: String) {
        let longest_agent_id = AgentID::try_from(format!("a{}", "b".repeat(31))).unwrap();
        let exec_id = ExecId::try_from(exec_id).unwrap();

        let prefix = GroupPrefix::new(&longest_agent_id, &exec_id, &ConfigHash::test_default());

        let name = CgroupName::try_from(&prefix).unwrap();

        assert_eq!(GroupPrefix::parse(name.as_ref()), Some(prefix));
    }

    /// The group in the cgroup of the main process `pid` of the executable, which may not exist,
    /// under `dir`.
    fn cgroup_group(dir: &TempDir, pid: u32) -> UnixProcessGroup {
        let prefix = group_prefix("exec-b");
        let name = CgroupName::try_from(&prefix).unwrap();
        let tracker = CgroupTracker::from_parts(dir.path(), CgroupVersion::V1);
        UnixProcessGroup {
            prefix,
            cgroup: Some(tracker.cgroup(&name, pid)),
        }
    }

    fn cgroup_path(group: &UnixProcessGroup) -> std::path::PathBuf {
        group.cgroup.as_ref().unwrap().path()
    }

    /// Stands in for the kernel keeping `cgroup.procs` of the cgroup.
    fn set_members(group: &UnixProcessGroup, pids: &[u32]) {
        let path = cgroup_path(group);
        create_dir_all(&path).unwrap();
        let content: String = pids.iter().map(|pid| format!("{pid}\n")).collect();
        write(path.join("cgroup.procs"), content).unwrap();
    }

    /// A running process, leading a process group of its own if `leader`, like the main process
    /// `spawn_in_new_group` starts.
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
    fn running_main_pid_is_the_main_process_while_it_leads_its_process_group() {
        let dir = TempDir::new().unwrap();
        let child = sleeping(true);
        let group = cgroup_group(&dir, child.id());
        set_members(&group, &[child.id()]);

        assert_eq!(
            group.running_main_pid().unwrap(),
            Some(process_id(child.id()))
        );
        stop(child);
    }

    #[test]
    fn running_main_pid_is_none_when_the_cgroup_does_not_exist() {
        let dir = TempDir::new().unwrap();
        let group = cgroup_group(&dir, 42);

        assert_eq!(group.running_main_pid().unwrap(), None);
        assert!(!cgroup_path(&group).exists());
    }

    #[test]
    fn running_main_pid_is_none_when_the_main_process_does_not_lead_its_process_group() {
        let dir = TempDir::new().unwrap();
        let child = sleeping(false);
        let group = cgroup_group(&dir, child.id());
        set_members(&group, &[child.id()]);

        assert_eq!(group.running_main_pid().unwrap(), None);
        stop(child);
    }

    #[test]
    fn running_main_pid_is_none_when_the_main_process_is_gone() {
        let dir = TempDir::new().unwrap();
        let pid = gone_pid();
        let group = cgroup_group(&dir, pid);
        set_members(&group, &[pid]);

        assert_eq!(group.running_main_pid().unwrap(), None);
    }

    #[test]
    fn running_main_pid_ignores_other_members_that_lead_their_process_group() {
        let dir = TempDir::new().unwrap();
        // A descendant that called `setsid`, left behind by a main process that exited.
        let descendant = sleeping(true);
        let group = cgroup_group(&dir, gone_pid());
        set_members(&group, &[descendant.id()]);

        assert_eq!(group.running_main_pid().unwrap(), None);
        stop(descendant);
    }

    #[test]
    fn cgroup_group_reports_its_main_process_among_other_members() {
        let dir = TempDir::new().unwrap();
        let (main, other) = (sleeping(true), sleeping(true));
        let group = cgroup_group(&dir, main.id());
        set_members(&group, &[main.id(), other.id()]);

        assert_eq!(
            group.running_main_pid().unwrap(),
            Some(process_id(main.id()))
        );
        stop(main);
        stop(other);
    }

    #[test]
    fn cgroup_group_has_no_running_main_pid_when_it_is_not_a_member() {
        let dir = TempDir::new().unwrap();
        let child = sleeping(true);
        let group = cgroup_group(&dir, child.id());
        set_members(&group, &[]);

        assert_eq!(group.running_main_pid().unwrap(), None);
        stop(child);
    }

    #[test]
    fn passthrough_group_has_no_running_main_pid() {
        assert_eq!(passthrough_group().running_main_pid().unwrap(), None);
    }

    #[test]
    fn passthrough_tracker_spawns_the_command_and_kill_succeeds() {
        let tracker = UnixProcessGroupTracker::default();

        let (group, mut child) = tracker
            .spawn_in_new_group(&group_prefix("exec-b"), Command::new("true"))
            .unwrap();
        child.wait().unwrap();

        assert!(group.cgroup.is_none());
        assert!(group.kill_and_remove().is_ok());
    }

    #[test]
    fn passthrough_tracker_spawns_the_command_as_a_process_group_leader() {
        let tracker = UnixProcessGroupTracker::default();
        let mut command = Command::new("sleep");
        command.arg("5");

        let (_group, child) = tracker
            .spawn_in_new_group(&group_prefix("exec-b"), command)
            .unwrap();

        assert!(leads_its_process_group(process_id(child.id())).unwrap());
        stop(child);
    }

    #[test]
    fn cgroup_tracker_leaves_no_cgroup_when_the_spawn_fails() {
        let dir = TempDir::new().unwrap();
        let tracker = cgroup_tracker_in(&dir);

        // A tempdir has no `cgroup.procs` in the cgroup the child creates, so it fails to join it.
        let result = tracker.spawn_in_new_group(&group_prefix("exec-b"), Command::new("true"));

        assert!(result.is_err());
        assert!(tracker.filter_tracked_groups(|_| true).unwrap().is_empty());
    }
}
