//! Process tracking on unix targets.
//!
//! Two kernel mechanisms are at play. Control groups (cgroups) keep every process of an executable
//! so they can be found again by a later Agent Control run. Process groups let a signal reach an
//! executable and its descendants: every executable is spawned as the leader of its own.

use super::{GroupId, ProcessGroupTracker, ProcessGroupTrackerError, TrackedProcessGroup};
use cgroup_tracker::CgroupName;
use nix::errno::Errno;
use nix::unistd::{Pid, getpgid};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command};
use tracing::warn;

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

    /// The cgroup is created before the process: the child joins it before `exec`, so nothing it
    /// starts escapes it.
    fn spawn_process_in_new_group(
        &self,
        id: &GroupId,
        mut command: Command,
    ) -> Result<(UnixProcessGroup, Child), ProcessGroupTrackerError> {
        match self {
            Self::Passthrough => {
                let child = command
                    .process_group(0)
                    .spawn()
                    .map_err(|err| ProcessGroupTrackerError(err.to_string()))?;
                let group = UnixProcessGroup {
                    id: id.clone(),
                    kind: UnixGroupKind::Passthrough,
                };
                Ok((group, child))
            }
            Self::Cgroup(cgroup_tracker) => {
                let name = CgroupName::try_from(id)?;
                let child = match cgroup_tracker.spawn_in_new_cgroup(&name, command) {
                    Ok((_cgroup, child)) => child,
                    Err(err) => {
                        // A failed spawn can leave the cgroup behind.
                        if let Err(kill_err) = cgroup_tracker.cgroup(&name).kill_and_remove() {
                            warn!(agent_id = %id.agent_id(), exec_id = %id.exec_id(), "Failed to remove the cgroup after the executable failed to spawn: {kill_err}");
                        }
                        return Err(ProcessGroupTrackerError(err.to_string()));
                    }
                };
                let group = UnixProcessGroup {
                    id: id.clone(),
                    kind: UnixGroupKind::Cgroup(Cgroup {
                        tracker: cgroup_tracker.clone(),
                        name,
                    }),
                };
                Ok((group, child))
            }
        }
    }

    fn filter_tracked_groups(
        &self,
        filter: impl Fn(&GroupId) -> bool,
    ) -> Result<Vec<UnixProcessGroup>, ProcessGroupTrackerError> {
        match self {
            Self::Passthrough => Ok(Vec::new()),
            Self::Cgroup(tracker) => {
                let names = tracker
                    .list()
                    .map_err(|err| ProcessGroupTrackerError(err.to_string()))?;
                Ok(names
                    .into_iter()
                    .filter_map(|name| {
                        let id = GroupId::from_name(name.as_ref()).filter(&filter)?;
                        Some(UnixProcessGroup {
                            id,
                            kind: UnixGroupKind::Cgroup(Cgroup {
                                tracker: tracker.clone(),
                                name,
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
impl TryFrom<&GroupId> for CgroupName {
    type Error = ProcessGroupTrackerError;

    fn try_from(id: &GroupId) -> Result<Self, Self::Error> {
        CgroupName::try_from(id.to_string())
            .map_err(|err| ProcessGroupTrackerError(err.to_string()))
    }
}

/// The process group of an executable. What identifies the executable is common to every
/// mechanism, only what keeps its processes together depends on the [`UnixGroupKind`].
#[derive(Debug)]
pub struct UnixProcessGroup {
    id: GroupId,
    kind: UnixGroupKind,
}

#[derive(Debug)]
enum UnixGroupKind {
    /// It holds no cgroup, so there is nothing to kill.
    Passthrough,
    Cgroup(Cgroup),
}

impl TrackedProcessGroup for UnixProcessGroup {
    fn id(&self) -> &GroupId {
        &self.id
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
            UnixGroupKind::Cgroup(cgroup) => cgroup.is_leader(pid),
        }
    }
}

// TODO why this exists? can we remove it?
/// The cgroup of an executable.
#[derive(Debug)]
struct Cgroup {
    tracker: cgroup_tracker::CgroupTracker,
    name: CgroupName,
}

impl Cgroup {
    fn kill(self) -> Result<(), ProcessGroupTrackerError> {
        self.tracker
            .cgroup(&self.name)
            .kill_and_remove()
            .map_err(|err| ProcessGroupTrackerError(err.to_string()))
    }

    fn try_adopt(&self) -> Result<Option<u32>, ProcessGroupTrackerError> {
        leader_among(self.members()?)
    }

    fn is_leader(&self, pid: u32) -> Result<bool, ProcessGroupTrackerError> {
        let pid = pid as i32;
        if !self.members()?.contains(&pid) {
            return Ok(false);
        }
        leads_its_process_group(pid)
    }

    fn members(&self) -> Result<Vec<i32>, ProcessGroupTrackerError> {
        self.tracker
            .cgroup(&self.name)
            .members()
            .map_err(|err| ProcessGroupTrackerError(err.to_string()))
    }
}

/// The main process of the executable among the members of its cgroup.
///
/// The cgroup also holds every process the executable started. To tell the main one apart, this
/// relies on `spawn_process_in_new_group`: it makes the executable the leader of a new process
/// group (its process group id equals its pid), and the processes it starts join that group
/// without leading it. So the main process is the member whose process group id equals its own
/// pid. A descendant that creates a group of its own would match too.
fn leader_among(members: Vec<i32>) -> Result<Option<u32>, ProcessGroupTrackerError> {
    for member in members {
        if leads_its_process_group(member)? {
            return Ok(Some(member as u32));
        }
    }
    Ok(None)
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
    use crate::sub_agent::config_hash::ConfigHash;
    use cgroup_tracker::CgroupVersion;
    use rstest::rstest;
    use std::fs::{create_dir_all, write};
    use tempfile::TempDir;

    fn group_id(exec: &str) -> GroupId {
        GroupId::new(&agent_id(), &exec_id(exec), &ConfigHash::test_default())
    }

    fn agent_id() -> AgentID {
        AgentID::try_from("agent-a").unwrap()
    }

    fn passthrough_group() -> UnixProcessGroup {
        UnixProcessGroup {
            id: group_id("exec-b"),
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

    fn cgroup_group_of(group: UnixProcessGroup) -> Cgroup {
        match group.kind {
            UnixGroupKind::Cgroup(cgroup) => cgroup,
            UnixGroupKind::Passthrough => panic!("expected a cgroup group"),
        }
    }

    /// Name of the cgroup of a group named `name` that was created for the test configuration.
    fn with_hash(name: &str) -> String {
        format!("{name}_{}", ConfigHash::test_default())
    }

    fn create_cgroup(dir: &TempDir, name: &str) {
        create_dir_all(dir.path().join("_nr-ac").join(with_hash(name))).unwrap();
    }

    fn sorted_agent_ids(groups: &[impl TrackedProcessGroup]) -> Vec<String> {
        let mut agent_ids: Vec<_> = groups
            .iter()
            .map(|group| group.id().agent_id().to_string())
            .collect();
        agent_ids.sort();
        agent_ids
    }

    #[rstest]
    #[case::every_agent(&["agent-a_exec-1", "agent-a_exec-2", "agent-b_exec-1"], &["agent-a", "agent-a", "agent-b"])]
    #[case::invalid_executable_id(&["agent-a_my_exec"], &[])]
    #[case::without_separator(&["agentexec"], &[])]
    #[case::empty_agent(&["_exec"], &[])]
    #[case::invalid_agent(&["Agent_exec"], &[])]
    #[case::unrelated_next_to_agent(&["agent-a_exec", "unrelated"], &["agent-a"])]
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
        create_cgroup(&dir, "agent-a_exec");
        create_cgroup(&dir, "agent-b_exec");

        let groups = cgroup_tracker_in(&dir)
            .filter_tracked_groups(|id| id.agent_id() == &agent_id())
            .unwrap();

        assert_eq!(sorted_agent_ids(&groups), ["agent-a"]);
    }

    #[test]
    fn killing_a_tracked_group_removes_its_cgroup_only() {
        let dir = TempDir::new().unwrap();
        create_cgroup(&dir, "agent-a_exec");
        create_cgroup(&dir, "agent-b_exec");
        let groups = cgroup_tracker_in(&dir)
            .filter_tracked_groups(|_| true)
            .unwrap();
        let group = groups
            .into_iter()
            .find(|group| group.id().agent_id() == &agent_id())
            .unwrap();

        group.kill().unwrap();

        assert!(
            !dir.path()
                .join("_nr-ac")
                .join(with_hash("agent-a_exec"))
                .exists()
        );
        assert!(
            dir.path()
                .join("_nr-ac")
                .join(with_hash("agent-b_exec"))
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
        create_cgroup(&dir, "agent-a_exec");
        let tracker = cgroup_tracker_in(&dir);

        let groups = tracker.filter_tracked_groups(|_| true).unwrap();

        assert!(matches!(
            groups.as_slice(),
            [UnixProcessGroup {
                kind: UnixGroupKind::Cgroup(_),
                ..
            }]
        ));
        assert_eq!(groups[0].id().agent_id(), &agent_id());
    }

    #[test]
    fn passthrough_group_knows_its_agent() {
        assert_eq!(passthrough_group().id().agent_id(), &agent_id());
    }

    #[test]
    fn passthrough_group_knows_its_executable() {
        assert_eq!(passthrough_group().id().exec_id(), &exec_id("exec-b"));
    }

    #[test]
    fn cgroup_name_joins_agent_and_executable() {
        let name = CgroupName::try_from(&group_id("exec-b")).unwrap();

        assert_eq!(name.to_string(), with_hash("agent-a_exec-b"));
    }

    #[rstest]
    #[case::shortest("a")]
    #[case::longest("a".repeat(ExecId::MAX_LENGTH))]
    #[case::digits_and_dashes("a0-9-z")]
    fn cgroup_name_accepts_every_executable_id(#[case] exec_id: String) {
        let longest_agent_id = AgentID::try_from(format!("a{}", "b".repeat(31))).unwrap();
        let exec_id = ExecId::try_from(exec_id).unwrap();

        let id = GroupId::new(&longest_agent_id, &exec_id, &ConfigHash::test_default());

        let name = CgroupName::try_from(&id).unwrap();

        assert_eq!(GroupId::from_name(name.as_ref()), Some(id));
    }

    struct CgroupFixture {
        dir: TempDir,
    }

    impl CgroupFixture {
        fn new() -> Self {
            Self {
                dir: TempDir::new().unwrap(),
            }
        }

        /// The cgroup of the executable, which may not exist yet.
        fn group(&self) -> Cgroup {
            Cgroup {
                tracker: cgroup_tracker::CgroupTracker::from_parts(
                    self.dir.path(),
                    CgroupVersion::V1,
                ),
                name: CgroupName::try_from(&group_id("exec-b")).unwrap(),
            }
        }

        /// Spawns the command in a new group through the tracker. The `cgroup.procs` file the
        /// child joins must exist, see [Self::set_members].
        fn spawn(&self, command: Command) -> (Cgroup, Child) {
            let (group, child) = cgroup_tracker_in(&self.dir)
                .spawn_process_in_new_group(&group_id("exec-b"), command)
                .unwrap();
            (cgroup_group_of(group), child)
        }

        /// Stands in for the kernel keeping `cgroup.procs` of the group.
        fn set_members(&self, group: &Cgroup, pids: &[u32]) {
            let path = group.tracker.cgroup(&group.name).path();
            create_dir_all(&path).unwrap();
            let content: String = pids.iter().map(|pid| format!("{pid}\n")).collect();
            write(path.join("cgroup.procs"), content).unwrap();
        }
    }

    #[test]
    fn adopt_returns_the_member_that_leads_its_process_group() {
        let fixture = CgroupFixture::new();
        fixture.set_members(&fixture.group(), &[]);
        let mut command = Command::new("sleep");
        command.arg("5");

        let (group, mut child) = fixture.spawn(command);
        fixture.set_members(&group, &[child.id()]);

        assert_eq!(group.try_adopt().unwrap(), Some(child.id()));
        child.kill().unwrap();
        child.wait().unwrap();
    }

    #[test]
    fn adopt_returns_none_when_the_group_has_no_members() {
        let fixture = CgroupFixture::new();

        assert_eq!(fixture.group().try_adopt().unwrap(), None);
    }

    #[test]
    fn adopt_does_not_create_the_cgroup() {
        let fixture = CgroupFixture::new();
        let group = fixture.group();

        group.try_adopt().unwrap();

        assert!(!group.tracker.cgroup(&group.name).path().exists());
    }

    #[test]
    fn adopt_returns_none_when_no_member_leads_its_process_group() {
        let fixture = CgroupFixture::new();
        let group = fixture.group();
        let mut child = Command::new("sleep").arg("5").spawn().unwrap();
        fixture.set_members(&group, &[child.id()]);

        assert_eq!(group.try_adopt().unwrap(), None);
        child.kill().unwrap();
        child.wait().unwrap();
    }

    #[test]
    fn adopt_ignores_a_member_that_is_gone() {
        let fixture = CgroupFixture::new();
        let group = fixture.group();
        let mut child = Command::new("true").spawn().unwrap();
        child.wait().unwrap();
        fixture.set_members(&group, &[child.id()]);

        assert_eq!(group.try_adopt().unwrap(), None);
    }

    #[test]
    fn is_leader_is_true_for_the_member_that_leads_its_process_group() {
        let fixture = CgroupFixture::new();
        fixture.set_members(&fixture.group(), &[]);
        let mut command = Command::new("sleep");
        command.arg("5");
        let (group, mut child) = fixture.spawn(command);
        fixture.set_members(&group, &[child.id()]);

        assert!(group.is_leader(child.id()).unwrap());
        child.kill().unwrap();
        child.wait().unwrap();
    }

    #[test]
    fn is_leader_is_false_for_a_member_of_another_process_group() {
        let fixture = CgroupFixture::new();
        let group = fixture.group();
        let mut child = Command::new("sleep").arg("5").spawn().unwrap();
        fixture.set_members(&group, &[child.id()]);

        assert!(!group.is_leader(child.id()).unwrap());
        child.kill().unwrap();
        child.wait().unwrap();
    }

    #[test]
    fn is_leader_is_false_when_the_process_is_not_a_member() {
        let fixture = CgroupFixture::new();
        let group = fixture.group();
        fixture.set_members(&group, &[]);
        let mut child = Command::new("sleep")
            .arg("5")
            .process_group(0)
            .spawn()
            .unwrap();

        assert!(!group.is_leader(child.id()).unwrap());
        child.kill().unwrap();
        child.wait().unwrap();
    }

    #[test]
    fn is_leader_is_false_when_the_process_is_gone() {
        let fixture = CgroupFixture::new();
        let group = fixture.group();
        let mut child = Command::new("true").process_group(0).spawn().unwrap();
        child.wait().unwrap();
        fixture.set_members(&group, &[child.id()]);

        assert!(!group.is_leader(child.id()).unwrap());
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
            .spawn_process_in_new_group(&group_id("exec-b"), Command::new("true"))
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

        let (_group, mut child) = tracker
            .spawn_process_in_new_group(&group_id("exec-b"), command)
            .unwrap();

        assert!(leads_its_process_group(child.id() as i32).unwrap());
        child.kill().unwrap();
        child.wait().unwrap();
    }

    #[test]
    fn cgroup_tracker_finds_again_the_group_it_spawned_into() {
        let fixture = CgroupFixture::new();
        fixture.set_members(&fixture.group(), &[]);
        let (_group, mut child) = fixture.spawn(Command::new("true"));
        child.wait().unwrap();

        let groups = cgroup_tracker_in(&fixture.dir)
            .filter_tracked_groups(|id| id == &group_id("exec-b"))
            .unwrap();

        assert_eq!(groups.len(), 1);
    }

    #[test]
    fn cgroup_tracker_removes_the_cgroup_when_the_spawn_fails() {
        let dir = TempDir::new().unwrap();

        let result = cgroup_tracker_in(&dir)
            .spawn_process_in_new_group(&group_id("exec-b"), Command::new("/nonexistent/binary"));

        assert!(result.is_err());
        assert!(
            !dir.path()
                .join("_nr-ac")
                .join(with_hash("agent-a_exec-b"))
                .exists()
        );
    }
}
