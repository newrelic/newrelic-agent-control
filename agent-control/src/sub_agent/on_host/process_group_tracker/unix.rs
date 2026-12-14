//! Process tracking on unix targets.
//!
//! Two kernel mechanisms are at play. Control groups (cgroups) keep every process of an executable
//! so they can be found again by a later Agent Control run. Process groups let a signal reach an
//! executable and its descendants: every executable is spawned as the leader of its own.

use super::{GroupId, ProcessGroupTracker, ProcessGroupTrackerError, TrackedProcessGroup};
use crate::sub_agent::on_host::managed_process::ProcessId;
use cgroup_tracker::CgroupName;
use nix::errno::Errno;
use nix::unistd::getpgid;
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

    fn group(&self, id: &GroupId) -> Result<UnixProcessGroup, ProcessGroupTrackerError> {
        let kind = match self {
            Self::Passthrough => UnixGroupKind::Passthrough,
            Self::Cgroup(cgroup_tracker) => {
                let name = CgroupName::try_from(id)?;
                UnixGroupKind::Cgroup(Cgroup {
                    tracker: cgroup_tracker.clone(),
                    name,
                })
            }
        };
        Ok(UnixProcessGroup {
            id: id.clone(),
            kind,
        })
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

    fn spawn(&self, mut command: Command) -> Result<Child, ProcessGroupTrackerError> {
        match &self.kind {
            UnixGroupKind::Passthrough => command
                .process_group(0)
                .spawn()
                .map_err(|err| ProcessGroupTrackerError(err.to_string())),
            UnixGroupKind::Cgroup(cgroup) => cgroup.spawn(command),
        }
    }

    fn kill(self) -> Result<(), ProcessGroupTrackerError> {
        match self.kind {
            UnixGroupKind::Passthrough => Ok(()),
            UnixGroupKind::Cgroup(cgroup) => cgroup.kill(),
        }
    }

    fn try_adopt(&self) -> Result<Option<ProcessId>, ProcessGroupTrackerError> {
        match &self.kind {
            UnixGroupKind::Passthrough => Ok(None),
            UnixGroupKind::Cgroup(cgroup) => cgroup.try_adopt(),
        }
    }

    fn is_leader(&self, pid: ProcessId) -> Result<bool, ProcessGroupTrackerError> {
        match &self.kind {
            UnixGroupKind::Passthrough => Err(ProcessGroupTrackerError(
                "leader is not supported by passthrough groups".to_string(),
            )),
            UnixGroupKind::Cgroup(cgroup) => cgroup.is_leader(pid),
        }
    }
}

/// The cgroup of an executable.
#[derive(Debug)]
struct Cgroup {
    tracker: cgroup_tracker::CgroupTracker,
    name: CgroupName,
}

impl Cgroup {
    fn spawn(&self, command: Command) -> Result<Child, ProcessGroupTrackerError> {
        self.tracker
            .cgroup(&self.name)
            .spawn(command)
            .map_err(|err| ProcessGroupTrackerError(err.to_string()))
    }

    fn kill(self) -> Result<(), ProcessGroupTrackerError> {
        self.tracker
            .cgroup(&self.name)
            .kill_and_remove()
            .map_err(|err| ProcessGroupTrackerError(err.to_string()))
    }

    fn try_adopt(&self) -> Result<Option<ProcessId>, ProcessGroupTrackerError> {
        leader_among(self.members()?)
    }

    fn is_leader(&self, pid: ProcessId) -> Result<bool, ProcessGroupTrackerError> {
        if !self.members()?.contains(&pid) {
            return Ok(false);
        }
        leads_its_process_group(pid)
    }

    fn members(&self) -> Result<Vec<ProcessId>, ProcessGroupTrackerError> {
        let members = self
            .tracker
            .cgroup(&self.name)
            .members()
            .map_err(|err| ProcessGroupTrackerError(err.to_string()))?;
        // The kernel never lists a negative id, so none is dropped.
        Ok(members
            .into_iter()
            .filter_map(|member| ProcessId::try_from(member).ok())
            .collect())
    }
}

/// The main process of the executable among the members of its cgroup.
///
/// The cgroup also holds every process the executable started. To tell the main one apart, this
/// relies on `spawn`: it makes the executable the leader of a new process group (its process
/// group id equals its pid), and the processes it starts join that group without leading it. So
/// the main process is the member whose process group id equals its own pid. A descendant that
/// creates a group of its own would match too.
fn leader_among(members: Vec<ProcessId>) -> Result<Option<ProcessId>, ProcessGroupTrackerError> {
    for member in members {
        if leads_its_process_group(member)? {
            return Ok(Some(member));
        }
    }
    Ok(None)
}

fn leads_its_process_group(pid: ProcessId) -> Result<bool, ProcessGroupTrackerError> {
    let pid = pid.as_nix_pid();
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

    fn group_id(exec: &str) -> GroupId {
        GroupId::new(&agent_id(), &exec_id(exec))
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

    #[test]
    fn passthrough_tracker_gives_passthrough_groups() {
        let tracker = UnixProcessGroupTracker::default();

        let group = tracker.group(&group_id("exec-b")).unwrap();

        assert!(matches!(group.kind, UnixGroupKind::Passthrough));
    }

    #[test]
    fn cgroup_tracker_gives_cgroup_groups() {
        let dir = TempDir::new().unwrap();
        let tracker = cgroup_tracker_in(&dir);

        let group = tracker.group(&group_id("exec-b")).unwrap();

        assert!(matches!(group.kind, UnixGroupKind::Cgroup(_)));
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

    fn create_cgroup(dir: &TempDir, name: &str) {
        create_dir_all(dir.path().join("_nr-ac").join(name)).unwrap();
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

        assert!(!dir.path().join("_nr-ac/agent-a_exec").exists());
        assert!(dir.path().join("_nr-ac/agent-b_exec").exists());
    }

    #[test]
    fn group_knows_its_agent() {
        let dir = TempDir::new().unwrap();

        let group = cgroup_tracker_in(&dir).group(&group_id("exec")).unwrap();

        assert_eq!(group.id().agent_id(), &agent_id());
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
        let dir = TempDir::new().unwrap();
        let tracker = cgroup_tracker_in(&dir);

        let group = tracker.group(&group_id("exec-b")).unwrap();

        assert_eq!(cgroup_group_of(group).name.to_string(), "agent-a_exec-b");
    }

    #[rstest]
    #[case::shortest("a")]
    #[case::longest("a".repeat(ExecId::MAX_LENGTH))]
    #[case::digits_and_dashes("a0-9-z")]
    fn cgroup_name_accepts_every_executable_id(#[case] exec_id: String) {
        let longest_agent_id = AgentID::try_from(format!("a{}", "b".repeat(31))).unwrap();
        let exec_id = ExecId::try_from(exec_id).unwrap();

        let id = GroupId::new(&longest_agent_id, &exec_id);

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

        fn group(&self) -> Cgroup {
            let group = cgroup_tracker_in(&self.dir)
                .group(&group_id("exec-b"))
                .unwrap();
            cgroup_group_of(group)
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
        let group = fixture.group();
        fixture.set_members(&group, &[]);
        let mut command = Command::new("sleep");
        command.arg("5");

        let mut child = group.spawn(command).unwrap();
        fixture.set_members(&group, &[child.id()]);

        assert_eq!(
            group.try_adopt().unwrap(),
            Some(ProcessId::from(child.id()))
        );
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
        let group = fixture.group();
        fixture.set_members(&group, &[]);
        let mut command = Command::new("sleep");
        command.arg("5");
        let mut child = group.spawn(command).unwrap();
        fixture.set_members(&group, &[child.id()]);

        assert!(group.is_leader(ProcessId::from(child.id())).unwrap());
        child.kill().unwrap();
        child.wait().unwrap();
    }

    #[test]
    fn is_leader_is_false_for_a_member_of_another_process_group() {
        let fixture = CgroupFixture::new();
        let group = fixture.group();
        let mut child = Command::new("sleep").arg("5").spawn().unwrap();
        fixture.set_members(&group, &[child.id()]);

        assert!(!group.is_leader(ProcessId::from(child.id())).unwrap());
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

        assert!(!group.is_leader(ProcessId::from(child.id())).unwrap());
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

        assert!(!group.is_leader(ProcessId::from(child.id())).unwrap());
    }

    #[test]
    fn passthrough_group_never_adopts() {
        assert_eq!(passthrough_group().try_adopt().unwrap(), None);
    }

    #[test]
    fn passthrough_group_cannot_tell_the_leader() {
        assert!(passthrough_group().is_leader(ProcessId::from(1)).is_err());
    }

    #[test]
    fn passthrough_group_spawns_the_command_and_kill_succeeds() {
        let group = passthrough_group();

        let mut child = group.spawn(Command::new("true")).unwrap();
        child.wait().unwrap();

        assert!(group.kill().is_ok());
    }
}
