//! Process tracking on unix targets.
//!
//! Two kernel mechanisms are at play. Control groups (cgroups) keep every process of an executable
//! so they can be found again by a later Agent Control run. Process groups let a signal reach an
//! executable and its descendants: every executable is spawned as the leader of its own.

use super::{ProcessGroupTracker, ProcessGroupTrackerError, TrackedProcessGroup};
use crate::agent_control::agent_id::AgentID;
use crate::agent_type::runtime_config::on_host::executable::ExecId;
use cgroup_tracker::CgroupName;
use nix::errno::Errno;
use nix::unistd::{Pid, getpgid};
use std::fs::read;
use std::io::ErrorKind;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command};

/// Tracker chosen at startup: cgroups when the sub-agents are detached on stop, no tracking otherwise.
#[derive(Debug, Clone)]
pub enum UnixProcessGroupTracker {
    /// Nothing outlives Agent Control: the processes are not kept in a cgroup.
    Passthrough(PassthroughProcessGroupTracker),
    /// The processes of every executable are kept in a cgroup, so they can outlive Agent Control.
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
        exec_id: &ExecId,
    ) -> Result<UnixProcessGroup, ProcessGroupTrackerError> {
        match self {
            Self::Passthrough(passthrough_tracker) => passthrough_tracker
                .group(agent_id, exec_id)
                .map(UnixProcessGroup::Passthrough),
            Self::Cgroup(cgroup_tracker) => cgroup_tracker
                .group(agent_id, exec_id)
                .map(UnixProcessGroup::Cgroup),
        }
    }

    fn tracked_groups(&self) -> Result<Vec<UnixProcessGroup>, ProcessGroupTrackerError> {
        match self {
            Self::Passthrough(tracker) => Ok(tracker
                .tracked_groups()?
                .into_iter()
                .map(UnixProcessGroup::Passthrough)
                .collect()),
            Self::Cgroup(tracker) => Ok(tracker
                .tracked_groups()?
                .into_iter()
                .map(UnixProcessGroup::Cgroup)
                .collect()),
        }
    }
}

#[derive(Debug)]
pub enum UnixProcessGroup {
    Passthrough(PassthroughProcessGroup),
    Cgroup(CgroupProcessGroup),
}

impl TrackedProcessGroup for UnixProcessGroup {
    fn agent_id(&self) -> &AgentID {
        match self {
            Self::Passthrough(group) => group.agent_id(),
            Self::Cgroup(group) => group.agent_id(),
        }
    }

    fn spawn(&self, command: Command) -> Result<Child, ProcessGroupTrackerError> {
        match self {
            Self::Passthrough(process_group) => process_group.spawn(command),
            Self::Cgroup(cgroup) => cgroup.spawn(command),
        }
    }

    fn kill(self) -> Result<(), ProcessGroupTrackerError> {
        match self {
            Self::Passthrough(process_group) => process_group.kill(),
            Self::Cgroup(cgroup) => cgroup.kill(),
        }
    }

    fn try_adopt(&self) -> Result<Option<u32>, ProcessGroupTrackerError> {
        match self {
            Self::Passthrough(process_group) => process_group.try_adopt(),
            Self::Cgroup(cgroup) => cgroup.try_adopt(),
        }
    }

    fn is_leader(&self, pid: u32) -> Result<bool, ProcessGroupTrackerError> {
        match self {
            Self::Passthrough(process_group) => process_group.is_leader(pid),
            Self::Cgroup(cgroup) => cgroup.is_leader(pid),
        }
    }
}

/// Spawns the processes of every executable without a cgroup. Each one still leads a process group
/// of its own.
#[derive(Debug, Clone, Default)]
pub struct PassthroughProcessGroupTracker;

impl ProcessGroupTracker for PassthroughProcessGroupTracker {
    type Group = PassthroughProcessGroup;

    fn group(
        &self,
        agent_id: &AgentID,
        _exec_id: &ExecId,
    ) -> Result<PassthroughProcessGroup, ProcessGroupTrackerError> {
        Ok(PassthroughProcessGroup(agent_id.clone()))
    }

    fn tracked_groups(&self) -> Result<Vec<PassthroughProcessGroup>, ProcessGroupTrackerError> {
        Ok(Vec::new())
    }
}

/// Group of the passthrough tracker: it holds no cgroup, so there is nothing to kill.
#[derive(Debug)]
pub struct PassthroughProcessGroup(AgentID);

impl TrackedProcessGroup for PassthroughProcessGroup {
    fn agent_id(&self) -> &AgentID {
        &self.0
    }

    fn spawn(&self, mut command: Command) -> Result<Child, ProcessGroupTrackerError> {
        command
            .process_group(0)
            .spawn()
            .map_err(|err| ProcessGroupTrackerError(err.to_string()))
    }

    fn kill(self) -> Result<(), ProcessGroupTrackerError> {
        Ok(())
    }

    fn try_adopt(&self) -> Result<Option<u32>, ProcessGroupTrackerError> {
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

impl From<cgroup_tracker::CgroupTracker> for CgroupTracker {
    fn from(tracker: cgroup_tracker::CgroupTracker) -> Self {
        Self(tracker)
    }
}

impl CgroupTracker {
    pub fn detect() -> Result<Self, ProcessGroupTrackerError> {
        cgroup_tracker::CgroupTracker::detect()
            .map(Self)
            .map_err(|err| ProcessGroupTrackerError(err.to_string()))
    }
}

impl ProcessGroupTracker for CgroupTracker {
    type Group = CgroupProcessGroup;

    /// The name is always valid for a cgroup, as any [`ExecId`] and [`AgentID`] make a valid one.
    /// The error is kept because `CgroupName` is the one that decides.
    fn group(
        &self,
        agent_id: &AgentID,
        exec_id: &ExecId,
    ) -> Result<CgroupProcessGroup, ProcessGroupTrackerError> {
        // `<agent_id>_<exec_id>`: agent ids contain no `_`, so the agent can be told apart from the
        // executable, and the `_` keeps the name away from the names the kernel reserves.
        let name = CgroupName::try_from(format!("{agent_id}_{exec_id}"))
            .map_err(|err| ProcessGroupTrackerError(err.to_string()))?;
        Ok(CgroupProcessGroup {
            tracker: self.0.clone(),
            name,
            agent_id: agent_id.clone(),
        })
    }

    fn tracked_groups(&self) -> Result<Vec<CgroupProcessGroup>, ProcessGroupTrackerError> {
        let names = self
            .0
            .list()
            .map_err(|err| ProcessGroupTrackerError(err.to_string()))?;
        Ok(names
            .into_iter()
            .filter_map(|name| {
                let agent_id = agent_id_of(&name)?;
                Some(CgroupProcessGroup {
                    tracker: self.0.clone(),
                    name,
                    agent_id,
                })
            })
            .collect())
    }
}

/// The agent of a cgroup named `<agent_id>_<exec_id>`, see [`CgroupTracker::group`]. A name that
/// does not follow that format is not one of ours.
fn agent_id_of(name: &CgroupName) -> Option<AgentID> {
    let (agent_id, _) = name.as_ref().split_once('_')?;
    AgentID::try_from(agent_id).ok()
}

/// The cgroup of an executable.
#[derive(Debug)]
pub struct CgroupProcessGroup {
    tracker: cgroup_tracker::CgroupTracker,
    name: CgroupName,
    agent_id: AgentID,
}

impl TrackedProcessGroup for CgroupProcessGroup {
    fn agent_id(&self) -> &AgentID {
        &self.agent_id
    }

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
/// the main process is the member whose process group id equals its own pid.
///
/// A descendant that creates a group of its own (`setsid`, `setpgid`) matches too. The main
/// process starts before anything it starts, so among several matches the oldest one is the main
/// process. A lone descendant that outlived the main process is still taken for it, but this is not
/// a use-case we need to cover right now.
fn leader_among(members: Vec<i32>) -> Result<Option<u32>, ProcessGroupTrackerError> {
    let mut leaders = Vec::new();
    for member in members {
        if leads_its_process_group(member)? {
            leaders.push(member);
        }
    }
    match leaders.as_slice() {
        [] => Ok(None),
        [leader] => Ok(Some(*leader as u32)),
        _ => oldest_of(leaders),
    }
}

fn oldest_of(pids: Vec<i32>) -> Result<Option<u32>, ProcessGroupTrackerError> {
    let mut started = Vec::new();
    for pid in pids {
        if let Some(start_time) = start_time_of(pid)? {
            started.push((start_time, pid));
        }
    }
    Ok(started.into_iter().min().map(|(_, pid)| pid as u32))
}

/// Start time of the process in clock ticks since boot, `None` if it exited after the members
/// were read.
///
/// `/proc/<pid>/stat` is a single line of space separated fields, numbered from 1, see
/// <https://man7.org/linux/man-pages/man5/proc_pid_stat.5.html>. Fields 1 and 2 are the pid and the
/// command name in parentheses, then come the state (3), the parent pid (4), the process group (5)
/// and so on up to the start time (22), followed by more fields that are not used here:
///
/// ```text
/// <pid> (<command>) <state> <parent pid> <process group> <session> ... <start time> ...
/// ```
///
/// For example, a process with the state `S`, the parent pid 1, the process group 1234 and the
/// start time 98765:
///
/// ```text
/// 1234 (sleep) S 1 1234 1000 0 -1 4194560 100 0 0 0 0 0 0 0 20 0 1 0 98765 ...
/// ```
///
/// The command name can hold spaces and parentheses, so the fields are counted after the last `)`
/// and not from the start of the line:
///
/// ```text
/// 1234 (a) b (c) S 1 1234 1000 0 -1 4194560 100 0 0 0 0 0 0 0 20 0 1 0 98765 ...
/// ```
fn start_time_of(pid: i32) -> Result<Option<u64>, ProcessGroupTrackerError> {
    const START_TIME_FIELD: usize = 22;
    const FIELDS_BEFORE_STATE: usize = 2;

    let bytes = match read(format!("/proc/{pid}/stat")) {
        Ok(bytes) => bytes,
        // Exited after the members were read, either before the file was opened (`NotFound`) or
        // while it was read (`ESRCH`). If it was the main process, the descendant that outlived it
        // is taken for it, see `leader_among`.
        Err(err)
            if err.kind() == ErrorKind::NotFound
                || err.raw_os_error() == Some(Errno::ESRCH as i32) =>
        {
            return Ok(None);
        }
        Err(err) => {
            return Err(ProcessGroupTrackerError(format!(
                "reading the stat of process {pid}: {err}"
            )));
        }
    };
    // The command name is not necessarily UTF-8, and nothing else in the line is read from it.
    let stat = String::from_utf8_lossy(&bytes);
    stat.rsplit_once(')')
        .and_then(|(_, fields)| {
            fields
                .split_whitespace()
                .nth(START_TIME_FIELD - FIELDS_BEFORE_STATE - 1)
        })
        .and_then(|field| field.parse().ok())
        .map(Some)
        .ok_or_else(|| {
            ProcessGroupTrackerError(format!(
                "parsing the start time of process {pid} from its stat: {}",
                stat.trim_end()
            ))
        })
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
    use crate::agent_type::runtime_config::on_host::executable::tests::exec_id;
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

        let group = tracker.group(&agent_id(), &exec_id("exec-b")).unwrap();

        assert!(matches!(group, UnixProcessGroup::Passthrough(_)));
    }

    #[test]
    fn cgroup_tracker_gives_cgroup_groups() {
        let dir = TempDir::new().unwrap();
        let tracker = UnixProcessGroupTracker::Cgroup(cgroup_tracker_in(&dir));

        let group = tracker.group(&agent_id(), &exec_id("exec-b")).unwrap();

        assert!(matches!(group, UnixProcessGroup::Cgroup(_)));
    }

    fn cgroup_tracker_in(dir: &TempDir) -> CgroupTracker {
        CgroupTracker::from(cgroup_tracker::CgroupTracker::from_parts(
            dir.path(),
            CgroupVersion::V1,
        ))
    }

    fn create_cgroup(dir: &TempDir, name: &str) {
        create_dir_all(dir.path().join("_nr-ac").join(name)).unwrap();
    }

    fn sorted_agent_ids(groups: &[impl TrackedProcessGroup]) -> Vec<String> {
        let mut agent_ids: Vec<_> = groups
            .iter()
            .map(|group| group.agent_id().to_string())
            .collect();
        agent_ids.sort();
        agent_ids
    }

    #[rstest]
    #[case::every_agent(&["agent-a_exec-1", "agent-a_exec-2", "agent-b_exec-1"], &["agent-a", "agent-a", "agent-b"])]
    #[case::executable_with_underscore(&["agent-a_my_exec"], &["agent-a"])]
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

        let groups = cgroup_tracker_in(&dir).tracked_groups().unwrap();

        assert_eq!(sorted_agent_ids(&groups), expected_agent_ids);
    }

    #[test]
    fn killing_a_tracked_group_removes_its_cgroup_only() {
        let dir = TempDir::new().unwrap();
        create_cgroup(&dir, "agent-a_exec");
        create_cgroup(&dir, "agent-b_exec");
        let groups = cgroup_tracker_in(&dir).tracked_groups().unwrap();
        let group = groups
            .into_iter()
            .find(|group| group.agent_id() == &agent_id())
            .unwrap();

        group.kill().unwrap();

        assert!(!dir.path().join("_nr-ac/agent-a_exec").exists());
        assert!(dir.path().join("_nr-ac/agent-b_exec").exists());
    }

    #[test]
    fn group_knows_its_agent() {
        let dir = TempDir::new().unwrap();

        let group = cgroup_tracker_in(&dir)
            .group(&agent_id(), &exec_id("exec"))
            .unwrap();

        assert_eq!(group.agent_id(), &agent_id());
    }

    #[test]
    fn passthrough_tracker_tracks_nothing() {
        let tracker = UnixProcessGroupTracker::default();

        assert!(tracker.tracked_groups().unwrap().is_empty());
    }

    #[test]
    fn unix_tracker_gives_the_groups_of_its_cgroup_tracker() {
        let dir = TempDir::new().unwrap();
        create_cgroup(&dir, "agent-a_exec");
        let tracker = UnixProcessGroupTracker::Cgroup(cgroup_tracker_in(&dir));

        let groups = tracker.tracked_groups().unwrap();

        assert!(matches!(groups.as_slice(), [UnixProcessGroup::Cgroup(_)]));
        assert_eq!(groups[0].agent_id(), &agent_id());
    }

    #[test]
    fn passthrough_group_knows_its_agent() {
        assert_eq!(PassthroughProcessGroup(agent_id()).agent_id(), &agent_id());
    }

    #[test]
    fn cgroup_name_joins_agent_and_executable() {
        let dir = TempDir::new().unwrap();
        let tracker = cgroup_tracker_in(&dir);

        let group = tracker.group(&agent_id(), &exec_id("exec-b")).unwrap();

        assert_eq!(group.name.to_string(), "agent-a_exec-b");
    }

    #[rstest]
    #[case::shortest("a")]
    #[case::longest("a".repeat(64))]
    #[case::digits_and_dashes("a0-9-z")]
    fn cgroup_name_accepts_every_executable_id(#[case] exec_id: String) {
        let longest_agent_id = AgentID::try_from(format!("a{}", "b".repeat(31))).unwrap();
        let exec_id = ExecId::try_from(exec_id).unwrap();

        let name = CgroupName::try_from(format!("{longest_agent_id}_{exec_id}")).unwrap();

        assert_eq!(agent_id_of(&name), Some(longest_agent_id));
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
            cgroup_tracker_in(&self.dir)
                .group(&agent_id(), &exec_id("exec-b"))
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
        assert_eq!(
            PassthroughProcessGroup(agent_id()).try_adopt().unwrap(),
            None
        );
    }

    #[test]
    fn passthrough_group_cannot_tell_the_leader() {
        assert!(PassthroughProcessGroup(agent_id()).is_leader(1).is_err());
    }

    #[test]
    fn passthrough_group_spawns_the_command_and_kill_succeeds() {
        let group = PassthroughProcessGroup(agent_id());

        let mut child = group.spawn(Command::new("true")).unwrap();
        child.wait().unwrap();

        assert!(group.kill().is_ok());
    }

    /// Adoption when several members lead their process group, which compares their start times.
    /// They are read from `/proc`, so these tests run on Linux only.
    #[cfg(target_os = "linux")]
    mod several_leaders {
        use super::*;
        use std::ffi::OsStr;
        use std::fs::copy;
        use std::os::unix::ffi::OsStrExt;
        use std::thread;
        use std::time::Duration;

        /// Starts a process that leads a process group of its own, as the main process of an
        /// executable and any descendant that detaches do.
        fn spawn_leader(program: impl AsRef<OsStr>) -> Child {
            Command::new(program)
                .arg("5")
                .process_group(0)
                .spawn()
                .unwrap()
        }

        /// Longer than a clock tick (10 ms at 100 Hz), the resolution of the start time.
        fn wait_for_a_later_start_time() {
            thread::sleep(Duration::from_millis(100));
        }

        fn kill_and_wait(children: Vec<Child>) {
            for mut child in children {
                child.kill().unwrap();
                child.wait().unwrap();
            }
        }

        #[rstest]
        #[case::oldest_listed_first(false)]
        #[case::oldest_listed_last(true)]
        fn adopt_returns_the_oldest_of_the_members_leading_their_process_group(
            #[case] oldest_last: bool,
        ) {
            let fixture = CgroupFixture::new();
            let group = fixture.group();
            let oldest = spawn_leader("sleep");
            wait_for_a_later_start_time();
            let youngest = spawn_leader("sleep");
            let mut members = [oldest.id(), youngest.id()];
            if oldest_last {
                members.reverse();
            }
            fixture.set_members(&group, &members);

            assert_eq!(group.try_adopt().unwrap(), Some(oldest.id()));
            kill_and_wait(vec![oldest, youngest]);
        }

        #[rstest]
        #[case::parentheses_and_spaces(b"a) b (c")]
        #[case::spaces(b"a b")]
        #[case::closing_parenthesis(b")")]
        #[case::opening_parenthesis(b"(")]
        #[case::newline(b"a)\nb")]
        #[case::not_utf8(b"a\xff) b")]
        fn adopt_returns_the_oldest_member_whatever_its_name(#[case] name: &[u8]) {
            let dir = TempDir::new().unwrap();
            let program = dir.path().join(OsStr::from_bytes(name));
            copy("/bin/sleep", &program).unwrap();
            let fixture = CgroupFixture::new();
            let group = fixture.group();
            let oldest = spawn_leader(&program);
            wait_for_a_later_start_time();
            let youngest = spawn_leader("sleep");
            fixture.set_members(&group, &[youngest.id(), oldest.id()]);

            assert_eq!(group.try_adopt().unwrap(), Some(oldest.id()));
            kill_and_wait(vec![oldest, youngest]);
        }

        #[test]
        fn adopt_ignores_older_members_that_do_not_lead_their_process_group() {
            let fixture = CgroupFixture::new();
            let group = fixture.group();
            let oldest_not_leading = Command::new("sleep").arg("5").spawn().unwrap();
            wait_for_a_later_start_time();
            let leader = spawn_leader("sleep");
            fixture.set_members(&group, &[oldest_not_leading.id(), leader.id()]);

            assert_eq!(group.try_adopt().unwrap(), Some(leader.id()));
            kill_and_wait(vec![oldest_not_leading, leader]);
        }
    }
}
