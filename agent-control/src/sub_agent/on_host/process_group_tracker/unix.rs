//! Process tracking on unix targets.

use super::{ProcessGroupTracker, ProcessGroupTrackerError, TrackedProcessGroup};
use crate::agent_control::agent_id::AgentID;
use cgroup_tracker::CgroupName;
use nix::errno::Errno;
use nix::unistd::{Pid, getpgid};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command};

/// Tracker chosen at startup: cgroups when the sub-agents are detached on stop, no tracking otherwise.
#[derive(Debug, Clone)]
pub enum UnixProcessGroupTracker {
    Passthrough(PassthroughProcessGroupTracker),
    Cgroup(CgroupTracker),
}

impl Default for UnixProcessGroupTracker {
    fn default() -> Self {
        Self::Passthrough(PassthroughProcessGroupTracker)
    }
}

impl ProcessGroupTracker for UnixProcessGroupTracker {
    type Group = UnixProcessGroup;

    fn group(
        &self,
        agent_id: &AgentID,
        exec_id: &str,
    ) -> Result<UnixProcessGroup, ProcessGroupTrackerError> {
        match self {
            Self::Passthrough(tracker) => tracker
                .group(agent_id, exec_id)
                .map(UnixProcessGroup::Passthrough),
            Self::Cgroup(tracker) => tracker
                .group(agent_id, exec_id)
                .map(UnixProcessGroup::Cgroup),
        }
    }
}

#[derive(Debug)]
pub enum UnixProcessGroup {
    Passthrough(PassthroughProcessGroup),
    Cgroup(CgroupProcessGroup),
}

impl TrackedProcessGroup for UnixProcessGroup {
    fn spawn(&self, command: Command) -> Result<Child, ProcessGroupTrackerError> {
        match self {
            Self::Passthrough(group) => group.spawn(command),
            Self::Cgroup(group) => group.spawn(command),
        }
    }

    fn kill(self) -> Result<(), ProcessGroupTrackerError> {
        match self {
            Self::Passthrough(group) => group.kill(),
            Self::Cgroup(group) => group.kill(),
        }
    }

    fn adopt(&self) -> Result<Option<u32>, ProcessGroupTrackerError> {
        match self {
            Self::Passthrough(group) => group.adopt(),
            Self::Cgroup(group) => group.adopt(),
        }
    }

    fn is_leader(&self, pid: u32) -> Result<bool, ProcessGroupTrackerError> {
        match self {
            Self::Passthrough(group) => group.is_leader(pid),
            Self::Cgroup(group) => group.is_leader(pid),
        }
    }
}

/// Spawns the processes of every executable as they are, without keeping them in any group.
#[derive(Debug, Clone, Default)]
pub struct PassthroughProcessGroupTracker;

impl ProcessGroupTracker for PassthroughProcessGroupTracker {
    type Group = PassthroughProcessGroup;

    fn group(
        &self,
        _agent_id: &AgentID,
        _exec_id: &str,
    ) -> Result<PassthroughProcessGroup, ProcessGroupTrackerError> {
        Ok(PassthroughProcessGroup)
    }
}

/// Group of the passthrough tracker: it holds no processes, so there is nothing to kill.
#[derive(Debug)]
pub struct PassthroughProcessGroup;

impl TrackedProcessGroup for PassthroughProcessGroup {
    fn spawn(&self, mut command: Command) -> Result<Child, ProcessGroupTrackerError> {
        command
            .process_group(0)
            .spawn()
            .map_err(|err| ProcessGroupTrackerError(err.to_string()))
    }

    fn kill(self) -> Result<(), ProcessGroupTrackerError> {
        Ok(())
    }

    fn adopt(&self) -> Result<Option<u32>, ProcessGroupTrackerError> {
        Ok(None)
    }

    fn is_leader(&self, _pid: u32) -> Result<bool, ProcessGroupTrackerError> {
        Err(ProcessGroupTrackerError(
            "leader is not supported by passthrough groups".to_string(),
        ))
    }
}

/// Keeps the processes of every executable in a cgroup of its own.
#[derive(Debug, Clone)]
pub struct CgroupTracker(cgroup_tracker::CgroupTracker);

impl CgroupTracker {
    pub fn new(tracker: cgroup_tracker::CgroupTracker) -> Self {
        Self(tracker)
    }

    pub fn detect() -> Result<Self, ProcessGroupTrackerError> {
        cgroup_tracker::CgroupTracker::detect()
            .map(Self::new)
            .map_err(|err| ProcessGroupTrackerError(err.to_string()))
    }
}

impl ProcessGroupTracker for CgroupTracker {
    type Group = CgroupProcessGroup;

    /// An invalid executable id fails only this executable, it never gets a cgroup.
    fn group(
        &self,
        agent_id: &AgentID,
        exec_id: &str,
    ) -> Result<CgroupProcessGroup, ProcessGroupTrackerError> {
        // `<agent_id>_<exec_id>`: agent ids contain no `_`, so the agent can be told apart from the
        // executable, and the `_` keeps the name away from the names the kernel reserves.
        let name = CgroupName::try_from(format!("{agent_id}_{exec_id}"))
            .map_err(|err| ProcessGroupTrackerError(err.to_string()))?;
        Ok(CgroupProcessGroup {
            tracker: self.0.clone(),
            name,
        })
    }
}

/// The cgroup of an executable.
#[derive(Debug)]
pub struct CgroupProcessGroup {
    tracker: cgroup_tracker::CgroupTracker,
    name: CgroupName,
}

impl TrackedProcessGroup for CgroupProcessGroup {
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

    fn adopt(&self) -> Result<Option<u32>, ProcessGroupTrackerError> {
        leader_among(self.members()?)
    }

    fn is_leader(&self, pid: u32) -> Result<bool, ProcessGroupTrackerError> {
        let pid = pid as i32;
        if !self.members()?.contains(&pid) {
            return Ok(false);
        }
        leads_its_process_group(pid)
    }
}

impl CgroupProcessGroup {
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
/// relies on `spawn`: it makes the executable the leader of a new process group (its process
/// group id equals its pid), and the processes it starts join that group without leading it. So
/// the main process is the member whose process group id equals its own pid. A descendant that
/// creates a group of its own would match too.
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
        Err(err) => Err(ProcessGroupTrackerError(err.to_string())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cgroup_tracker::CgroupVersion;
    use rstest::rstest;
    use std::fs::{create_dir_all, write};
    use tempfile::TempDir;

    fn agent_id() -> AgentID {
        AgentID::try_from("agent-a").unwrap()
    }

    #[test]
    fn default_tracker_is_passthrough() {
        assert!(matches!(
            UnixProcessGroupTracker::default(),
            UnixProcessGroupTracker::Passthrough(_)
        ));
    }

    #[test]
    fn passthrough_tracker_gives_passthrough_groups() {
        let tracker = UnixProcessGroupTracker::default();

        let group = tracker.group(&agent_id(), "exec-b").unwrap();

        assert!(matches!(group, UnixProcessGroup::Passthrough(_)));
    }

    #[test]
    fn cgroup_tracker_gives_cgroup_groups() {
        let dir = TempDir::new().unwrap();
        let tracker = UnixProcessGroupTracker::Cgroup(CgroupTracker::new(
            cgroup_tracker::CgroupTracker::from_parts(dir.path(), CgroupVersion::V1),
        ));

        let group = tracker.group(&agent_id(), "exec-b").unwrap();

        assert!(matches!(group, UnixProcessGroup::Cgroup(_)));
    }

    #[test]
    fn cgroup_name_joins_agent_and_executable() {
        let dir = TempDir::new().unwrap();
        let tracker = CgroupTracker::new(cgroup_tracker::CgroupTracker::from_parts(
            dir.path(),
            CgroupVersion::V1,
        ));

        let group = tracker.group(&agent_id(), "exec-b").unwrap();

        assert_eq!(group.name.to_string(), "agent-a_exec-b");
    }

    #[rstest]
    #[case::slash("a/b")]
    #[case::space("a b")]
    fn cgroup_group_fails_for_an_invalid_executable_id(#[case] exec_id: &str) {
        let dir = TempDir::new().unwrap();
        let tracker = CgroupTracker::new(cgroup_tracker::CgroupTracker::from_parts(
            dir.path(),
            CgroupVersion::V1,
        ));

        assert!(tracker.group(&agent_id(), exec_id).is_err());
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

        fn group(&self) -> CgroupProcessGroup {
            CgroupTracker::new(cgroup_tracker::CgroupTracker::from_parts(
                self.dir.path(),
                CgroupVersion::V1,
            ))
            .group(&agent_id(), "exec-b")
            .unwrap()
        }

        /// Stands in for the kernel keeping `cgroup.procs` of the group.
        fn set_members(&self, group: &CgroupProcessGroup, pids: &[u32]) {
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

        assert_eq!(group.adopt().unwrap(), Some(child.id()));
        child.kill().unwrap();
        child.wait().unwrap();
    }

    #[test]
    fn adopt_returns_none_when_the_group_has_no_members() {
        let fixture = CgroupFixture::new();

        assert_eq!(fixture.group().adopt().unwrap(), None);
    }

    #[test]
    fn adopt_does_not_create_the_cgroup() {
        let fixture = CgroupFixture::new();
        let group = fixture.group();

        group.adopt().unwrap();

        assert!(!group.tracker.cgroup(&group.name).path().exists());
    }

    #[test]
    fn adopt_returns_none_when_no_member_leads_its_process_group() {
        let fixture = CgroupFixture::new();
        let group = fixture.group();
        let mut child = Command::new("sleep").arg("5").spawn().unwrap();
        fixture.set_members(&group, &[child.id()]);

        assert_eq!(group.adopt().unwrap(), None);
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

        assert_eq!(group.adopt().unwrap(), None);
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
        assert_eq!(PassthroughProcessGroup.adopt().unwrap(), None);
    }

    #[test]
    fn passthrough_group_cannot_tell_the_leader() {
        assert!(PassthroughProcessGroup.is_leader(1).is_err());
    }

    #[test]
    fn passthrough_group_spawns_the_command_and_kill_succeeds() {
        let group = PassthroughProcessGroup;

        let mut child = group.spawn(Command::new("true")).unwrap();
        child.wait().unwrap();

        assert!(group.kill().is_ok());
    }
}
