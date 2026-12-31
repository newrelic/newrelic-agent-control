//! Tracking of the processes of an executable, so everything it spawns can be stopped together.

use crate::agent_control::agent_id::AgentID;
use crate::agent_type::runtime_config::on_host::executable::ExecId;
use crate::sub_agent::config_hash::ConfigHash;
use std::fmt::{self, Debug};
use std::process::{Child, Command};
use tracing::{info, warn};

mod process_id;

#[cfg(target_family = "unix")]
mod unix;

#[cfg(target_family = "windows")]
mod windows;

pub use process_id::{InvalidProcessId, ProcessId};

#[cfg(target_family = "unix")]
pub type PlatformProcessGroupTracker = unix::UnixProcessGroupTracker;
#[cfg(target_family = "windows")]
pub type PlatformProcessGroupTracker = windows::WindowsProcessGroupTracker;

/// The tracker of the current platform. With `detach_on_stop` the processes of an executable must
/// survive Agent Control exiting: on Unix they are kept in cgroups, which are left in place on
/// exit, and on Windows in permanent named Job Objects, which do not kill them on close. Without
/// it the Unix processes are not tracked. A host that cannot support the tracker fails here.
pub fn platform_process_group_tracker(
    detach_on_stop: bool,
) -> Result<PlatformProcessGroupTracker, ProcessGroupTrackerError> {
    cfg_select! {
        target_family = "windows" => {
            if detach_on_stop {
                Ok(windows::WindowsProcessGroupTracker::Permanent)
            } else {
                Ok(windows::WindowsProcessGroupTracker::default())
            }
        }
        target_family = "unix" => {
            if detach_on_stop {
                unix::UnixProcessGroupTracker::detect_cgroup()
            } else {
                Ok(unix::UnixProcessGroupTracker::default())
            }
        }
    }
}

/// The trackers that find the groups a detached Agent Control left behind, wherever it ran. On Unix
/// there is one per place in the cgroup hierarchy holding cgroups, as the sub-agents are not
/// under the cgroup of the caller but of the Agent Control that started them. On Windows the Job
/// Objects are named in a namespace shared by the host, so one is enough. No tracker is returned
/// when nothing was ever tracked.
pub fn trackers_of_detached_groups()
-> Result<Vec<PlatformProcessGroupTracker>, ProcessGroupTrackerError> {
    cfg_select! {
        target_family = "windows" => {
            Ok(vec![windows::WindowsProcessGroupTracker::Permanent])
        }
        target_family = "unix" => {
            unix::UnixProcessGroupTracker::discover_cgroups()
        }
    }
}

/// Error of an operation of a process tracker, whatever mechanism it uses.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct ProcessGroupTrackerError(String);

impl ProcessGroupTrackerError {
    fn new(err: impl fmt::Display) -> Self {
        Self(err.to_string())
    }
}

/// The identity of a group: the agent, the executable and the configuration the agent runs with.
/// Trackers with named groups start their names with it, `<agent_id>_<exec_id>_<config_hash>`, so a
/// new Agent Control finds the groups of a previous run and can tell whether their process was
/// started with the current configuration. They may complete the name with what is only known
/// later: the trackers add the pid of the process, `<agent_id>_<exec_id>_<config_hash>_<pid>`, so
/// several groups can share the same prefix. The group of a short-lived process has no
/// configuration and no hash.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupPrefix {
    agent_id: AgentID,
    exec_id: ExecId,
    config_hash: Option<ConfigHash>,
}

impl GroupPrefix {
    pub fn new(agent_id: &AgentID, exec_id: &ExecId, config_hash: &ConfigHash) -> Self {
        Self {
            agent_id: agent_id.clone(),
            exec_id: exec_id.clone(),
            config_hash: Some(config_hash.clone()),
        }
    }

    /// The prefix of the group of a process that runs without a sub-agent configuration.
    pub fn new_short_lived(agent_id: &AgentID, exec_id: &ExecId) -> Self {
        Self {
            agent_id: agent_id.clone(),
            exec_id: exec_id.clone(),
            config_hash: None,
        }
    }

    pub fn agent_id(&self) -> &AgentID {
        &self.agent_id
    }

    pub fn exec_id(&self) -> &ExecId {
        &self.exec_id
    }

    pub fn config_hash(&self) -> Option<&ConfigHash> {
        self.config_hash.as_ref()
    }

    /// Parses a prefix written as [fmt::Display] writes it, `<agent_id>_<exec_id>` for a
    /// short-lived process and `<agent_id>_<exec_id>_<config_hash>` otherwise. Neither the ids nor
    /// the hash contain `_`, so it splits the prefix on it. A string that does not follow that
    /// format is not one of ours.
    fn parse(prefix: &str) -> Option<Self> {
        let mut parts = prefix.split('_');
        let (agent_id, exec_id) = (parts.next()?, parts.next()?);
        let config_hash = match parts.next() {
            Some(hash) => Some(hash.parse().ok()?),
            None => None,
        };
        if parts.next().is_some() {
            return None;
        }
        Some(Self {
            agent_id: agent_id.parse::<AgentID>().ok()?,
            exec_id: exec_id.parse().ok()?,
            config_hash,
        })
    }
}

/// The prefix as it starts the name of a group, for the trackers whose groups are named:
/// `<agent_id>_<exec_id>_<config_hash>`.
impl fmt::Display for GroupPrefix {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.config_hash {
            Some(hash) => write!(f, "{}_{}_{}", self.agent_id, self.exec_id, hash),
            None => write!(f, "{}_{}", self.agent_id, self.exec_id),
        }
    }
}

/// Keeps the processes of every executable in a group the operating system can kill together.
///
/// A group is the operating system object that holds the processes of one
/// executable of an agent. Agent Control keeps it to stop the whole process tree, and trackers
/// that give groups a stable identity can also use it to find the processes of a previous
/// Agent Control run and adopt them.
///
/// Clones act as the same tracker: any state an implementation holds must be shared among them.
pub trait ProcessGroupTracker: Clone + Send + 'static {
    type Group: TrackedProcessGroup;

    /// Creates a new group for the executable and starts the command as its first member. If the
    /// command fails to start, the group is removed before returning the error.
    ///
    /// On Unix the command also leads a new OS process group, so its process group id equals its
    /// pid: signaling `-pid` reaches it and everything it spawns. Implementations must keep this,
    /// as it is what [`TrackedProcessGroup::running_main_pid`] relies on to tell the main
    /// process apart.
    fn spawn_in_new_group(
        &self,
        prefix: &GroupPrefix,
        command: Command,
    ) -> Result<(Self::Group, Child), ProcessGroupTrackerError>;

    /// Gets the groups ever created with [`Self::spawn_in_new_group`] that still exist
    /// and whose prefix `filter` accepts. Trackers whose groups cannot be found again return none.
    /// The groups the filter rejects are never opened.
    fn filter_tracked_groups(
        &self,
        filter: impl Fn(&GroupPrefix) -> bool,
    ) -> Result<Vec<Self::Group>, ProcessGroupTrackerError>;
}

/// The processes of one executable, kept together by the operating system.
pub trait TrackedProcessGroup {
    /// The prefix of the group: the agent and executable it was created for.
    fn prefix(&self) -> &GroupPrefix;

    /// Kills every member and removes the group.
    fn kill_and_remove(self) -> Result<(), ProcessGroupTrackerError>;

    /// The pid of the process the group was created for, while it still runs as the main process
    /// of the executable. `None` if it is gone or the group cannot be found again.
    ///
    /// It tells whether a group left by a previous run can be adopted, and whether a process that
    /// is not our child, so only an adopted one, is still running. Folding "cannot tell" into
    /// `None` is safe: a group that cannot tell never adopts, so it is never asked about liveness.
    fn running_main_pid(&self) -> Result<Option<ProcessId>, ProcessGroupTrackerError>;
}

/// Kills the groups a previous run left behind for `agent_id` that this run will not reuse.
///
/// A group is kept only if it was created for `config_hash` and for one of `exec_ids`. Any other
/// group of the agent is killed, whether or not it still holds processes.
///
/// A group that fails to be killed is logged and does not stop the others.
pub fn kill_stale_groups<T: ProcessGroupTracker>(
    tracker: &T,
    agent_id: &AgentID,
    config_hash: &ConfigHash,
    exec_ids: &[&ExecId],
) -> Result<(), ProcessGroupTrackerError> {
    let is_current = |prefix: &GroupPrefix| {
        prefix.config_hash() == Some(config_hash) && exec_ids.contains(&prefix.exec_id())
    };
    let stale_groups = tracker
        .filter_tracked_groups(|prefix| prefix.agent_id() == agent_id && !is_current(prefix))?;

    for group in stale_groups {
        // Cloned because `kill_and_remove` consumes the group and the failure log still needs the prefix.
        let exec_id = group.prefix().exec_id().clone();
        let config_hash = group.prefix().config_hash().cloned();
        info!(%agent_id, %exec_id, ?config_hash, "Killing a stale process group");
        if let Err(err) = group.kill_and_remove() {
            warn!(%agent_id, %exec_id, ?config_hash, %err, "Failed to kill a process group");
        }
    }
    Ok(())
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::sub_agent::on_host::managed_process::SupervisedProcess;
    use crate::sub_agent::on_host::managed_process::spawned_process::error::CommandError;
    use crate::sub_agent::on_host::managed_process::spawned_process::executable_data::ExecutableData;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    #[cfg(target_family = "unix")]
    use std::os::unix::process::CommandExt;

    /// Tracker the tests that do not exercise tracking run with.
    pub type TestProcessGroupTracker = PlatformProcessGroupTracker;

    pub type TestProcessGroup = <TestProcessGroupTracker as ProcessGroupTracker>::Group;

    /// The tracker of the tests that do not exercise tracking: processes are killed when Agent
    /// Control stops them.
    pub fn test_process_group_tracker() -> TestProcessGroupTracker {
        platform_process_group_tracker(false).expect("the platform tracker without detaching")
    }

    /// Starts the executable with the tracker of the tests that do not exercise tracking.
    pub fn start_test_process(
        agent_id: AgentID,
        executable_data: &ExecutableData,
        maybe_log_dir: Option<PathBuf>,
    ) -> Result<SupervisedProcess<TestProcessGroup>, CommandError> {
        SupervisedProcess::start(
            &test_process_group_tracker(),
            &agent_id,
            executable_data,
            &ConfigHash::test_default(),
            maybe_log_dir,
        )
    }

    /// Tracker that cannot create the group of an executable, as with an invalid executable id.
    #[derive(Clone)]
    pub struct FailingProcessGroupTracker;

    impl ProcessGroupTracker for FailingProcessGroupTracker {
        type Group = TestProcessGroup;

        fn spawn_in_new_group(
            &self,
            _prefix: &GroupPrefix,
            _command: Command,
        ) -> Result<(Self::Group, Child), ProcessGroupTrackerError> {
            Err(tracker_error("invalid name"))
        }

        fn filter_tracked_groups(
            &self,
            _filter: impl Fn(&GroupPrefix) -> bool,
        ) -> Result<Vec<Self::Group>, ProcessGroupTrackerError> {
            Ok(Vec::new())
        }
    }

    /// A valid process id, whether or not a process has it.
    pub fn process_id(pid: u32) -> ProcessId {
        ProcessId::try_from(pid).unwrap()
    }

    pub fn tracker_error(message: &str) -> ProcessGroupTrackerError {
        ProcessGroupTrackerError::new(message)
    }

    /// What the groups of a [`CountingProcessGroupTracker`] answer to `running_main_pid`.
    #[derive(Clone, Copy, Default)]
    pub enum TestMainProcess {
        #[default]
        Gone,
        Fails,
        Runs(u32),
        /// The pid runs while a process with that pid exists.
        #[cfg(target_family = "unix")]
        RunsWhileExists(u32),
    }

    /// Tracker that spawns the command as it is and counts how many times its groups are killed.
    /// Its `tracked_groups` stand in for the groups a previous run left behind. Every group
    /// answers `running_main_pid` as `main_process` says, which tests can change to stand in
    /// for the process exiting.
    #[derive(Clone, Default)]
    pub struct CountingProcessGroupTracker {
        kills: Arc<AtomicUsize>,
        killed_groups: Arc<Mutex<Vec<GroupPrefix>>>,
        kill_fails: Arc<AtomicBool>,
        main_process: Arc<Mutex<TestMainProcess>>,
        tracked_groups: Vec<GroupPrefix>,
    }

    impl CountingProcessGroupTracker {
        pub fn with_failing_kill() -> Self {
            let tracker = Self::default();
            tracker.fail_kills();
            tracker
        }

        /// A tracker with the group a previous run left for an executable, which fails to adopt.
        pub fn with_failing_adoption(previous_group: GroupPrefix) -> Self {
            Self::adopting(vec![previous_group], TestMainProcess::Fails)
        }

        pub fn fail_kills(&self) {
            self.kill_fails.store(true, Ordering::SeqCst);
        }

        /// A tracker with the groups a previous run left, each of them answering as
        /// `main_process` says.
        pub fn adopting(previous_groups: Vec<GroupPrefix>, main_process: TestMainProcess) -> Self {
            Self {
                main_process: Arc::new(Mutex::new(main_process)),
                tracked_groups: previous_groups,
                ..Self::default()
            }
        }

        /// Changes what every group answers from now on, as when the main process exits.
        pub fn set_main_process(&self, main_process: TestMainProcess) {
            *self.main_process.lock().unwrap() = main_process;
        }

        /// A tracker whose `tracked_groups` are one group of each of the agents.
        pub fn tracking(tracked_agent_ids: Vec<AgentID>) -> Self {
            let exec_id = "exec".parse::<ExecId>().unwrap();
            let config_hash = ConfigHash::test_default();
            Self::tracking_groups(
                tracked_agent_ids
                    .iter()
                    .map(|agent_id| GroupPrefix::new(agent_id, &exec_id, &config_hash))
                    .collect(),
            )
        }

        /// A tracker whose `tracked_groups` are the given groups.
        pub fn tracking_groups(tracked_groups: Vec<GroupPrefix>) -> Self {
            Self {
                tracked_groups,
                ..Self::default()
            }
        }

        /// The prefix of each group killed, in order.
        pub fn killed_groups(&self) -> Vec<GroupPrefix> {
            self.killed_groups.lock().unwrap().clone()
        }

        /// The agent of each group killed, in order.
        pub fn killed_agent_ids(&self) -> Vec<AgentID> {
            self.killed_groups()
                .iter()
                .map(|id| id.agent_id().clone())
                .collect()
        }

        pub fn kills(&self) -> usize {
            self.kills.load(Ordering::SeqCst)
        }

        /// Forgets the kills so far, to count only what happens after a process started.
        pub fn reset_kills(&self) {
            self.kills.store(0, Ordering::SeqCst);
        }
    }

    impl ProcessGroupTracker for CountingProcessGroupTracker {
        type Group = CountingProcessGroup;

        fn spawn_in_new_group(
            &self,
            prefix: &GroupPrefix,
            mut command: Command,
        ) -> Result<(CountingProcessGroup, Child), ProcessGroupTrackerError> {
            #[cfg(target_family = "unix")]
            command.process_group(0);
            let child = command.spawn().map_err(ProcessGroupTrackerError::new)?;
            let group = CountingProcessGroup {
                tracker: self.clone(),
                prefix: prefix.clone(),
            };
            Ok((group, child))
        }

        fn filter_tracked_groups(
            &self,
            filter: impl Fn(&GroupPrefix) -> bool,
        ) -> Result<Vec<CountingProcessGroup>, ProcessGroupTrackerError> {
            Ok(self
                .tracked_groups
                .iter()
                .filter(|prefix| filter(prefix))
                .cloned()
                .map(|prefix| CountingProcessGroup {
                    tracker: self.clone(),
                    prefix,
                })
                .collect())
        }
    }

    pub struct CountingProcessGroup {
        tracker: CountingProcessGroupTracker,
        prefix: GroupPrefix,
    }

    impl TrackedProcessGroup for CountingProcessGroup {
        fn prefix(&self) -> &GroupPrefix {
            &self.prefix
        }

        fn kill_and_remove(self) -> Result<(), ProcessGroupTrackerError> {
            self.tracker.kills.fetch_add(1, Ordering::SeqCst);
            self.tracker
                .killed_groups
                .lock()
                .unwrap()
                .push(self.prefix.clone());
            if self.tracker.kill_fails.load(Ordering::SeqCst) {
                return Err(tracker_error("kill failed"));
            }
            Ok(())
        }

        fn running_main_pid(&self) -> Result<Option<ProcessId>, ProcessGroupTrackerError> {
            match *self.tracker.main_process.lock().unwrap() {
                TestMainProcess::Gone => Ok(None),
                TestMainProcess::Fails => Err(tracker_error("main process lookup failed")),
                TestMainProcess::Runs(pid) => Ok(Some(process_id(pid))),
                #[cfg(target_family = "unix")]
                TestMainProcess::RunsWhileExists(pid) => {
                    match nix::sys::signal::kill(nix::unistd::Pid::from(process_id(pid)), None) {
                        Ok(()) => Ok(Some(process_id(pid))),
                        Err(nix::errno::Errno::ESRCH) => Ok(None),
                        Err(err) => Err(tracker_error(&err.to_string())),
                    }
                }
            }
        }
    }

    fn agent(id: &str) -> AgentID {
        id.parse::<AgentID>().unwrap()
    }

    fn exec(id: &str) -> ExecId {
        id.parse::<ExecId>().unwrap()
    }

    #[test]
    fn a_short_lived_group_has_no_hash_and_a_two_part_name() {
        let prefix = GroupPrefix::new_short_lived(&agent("agent-a"), &exec("exec-1"));

        assert_eq!(prefix.config_hash(), None);
        assert_eq!(prefix.to_string(), "agent-a_exec-1");
    }

    #[test]
    fn a_group_name_round_trips_to_the_same_group_prefix() {
        let hash = ConfigHash::test_default();
        let prefix = GroupPrefix::new(&agent("agent-a"), &exec("exec-1"), &hash);

        assert_eq!(prefix.to_string(), format!("agent-a_exec-1_{}", hash));
        assert_eq!(GroupPrefix::parse(&prefix.to_string()), Some(prefix));
    }

    #[test]
    fn a_short_lived_group_name_round_trips_to_the_same_group_prefix() {
        let prefix = GroupPrefix::new_short_lived(&agent("agent-a"), &exec("exec-1"));

        assert_eq!(GroupPrefix::parse(&prefix.to_string()), Some(prefix));
    }

    #[test]
    fn names_that_are_not_ours_are_not_parsed() {
        assert_eq!(GroupPrefix::parse("noseparator"), None);
        assert_eq!(GroupPrefix::parse("agent-a_"), None);
        assert_eq!(GroupPrefix::parse("_exec"), None);
        assert_eq!(GroupPrefix::parse("agent-a_Not-Valid"), None);
        assert_eq!(GroupPrefix::parse("agent-a_exec-1_not-a-hash"), None);
        let hash = ConfigHash::test_default();
        assert_eq!(
            GroupPrefix::parse(&format!("agent-a_exec-1_{}_1234", hash)),
            None
        );
    }

    #[test]
    fn kills_only_the_groups_of_the_agent_whose_executable_is_not_current() {
        let hash = ConfigHash::test_default();
        let tracker = CountingProcessGroupTracker::tracking_groups(vec![
            GroupPrefix::new(&agent("agent-a"), &exec("old"), &hash),
            GroupPrefix::new(&agent("agent-a"), &exec("new"), &hash),
            GroupPrefix::new(&agent("agent-b"), &exec("old"), &hash),
        ]);

        kill_stale_groups(&tracker, &agent("agent-a"), &hash, &[&exec("new")]).unwrap();

        assert_eq!(
            tracker.killed_groups(),
            vec![GroupPrefix::new(&agent("agent-a"), &exec("old"), &hash)]
        );
    }

    #[test]
    fn kills_the_groups_created_for_another_configuration() {
        let (old, new) = (ConfigHash::test("old"), ConfigHash::test("new"));
        let tracker = CountingProcessGroupTracker::tracking_groups(vec![
            GroupPrefix::new(&agent("agent-a"), &exec("one"), &old),
            GroupPrefix::new(&agent("agent-a"), &exec("one"), &new),
            GroupPrefix::new(&agent("agent-b"), &exec("one"), &old),
        ]);

        kill_stale_groups(&tracker, &agent("agent-a"), &new, &[&exec("one")]).unwrap();

        assert_eq!(
            tracker.killed_groups(),
            vec![GroupPrefix::new(&agent("agent-a"), &exec("one"), &old)]
        );
    }

    #[test]
    fn kills_nothing_when_every_group_is_current() {
        let hash = ConfigHash::test_default();
        let tracker = CountingProcessGroupTracker::tracking_groups(vec![
            GroupPrefix::new(&agent("agent-a"), &exec("one"), &hash),
            GroupPrefix::new(&agent("agent-a"), &exec("two"), &hash),
        ]);

        kill_stale_groups(
            &tracker,
            &agent("agent-a"),
            &hash,
            &[&exec("one"), &exec("two")],
        )
        .unwrap();

        assert_eq!(tracker.kills(), 0);
    }

    #[test]
    fn kills_every_group_of_the_agent_when_it_has_no_executables() {
        let hash = ConfigHash::test_default();
        let tracker = CountingProcessGroupTracker::tracking_groups(vec![
            GroupPrefix::new(&agent("agent-a"), &exec("one"), &hash),
            GroupPrefix::new(&agent("agent-a"), &exec("two"), &hash),
        ]);

        kill_stale_groups(&tracker, &agent("agent-a"), &hash, &[]).unwrap();

        assert_eq!(tracker.kills(), 2);
    }

    #[test]
    fn a_failing_kill_does_not_stop_the_others() {
        let hash = ConfigHash::test_default();
        let tracker = CountingProcessGroupTracker::tracking_groups(vec![
            GroupPrefix::new(&agent("agent-a"), &exec("one"), &hash),
            GroupPrefix::new(&agent("agent-a"), &exec("two"), &hash),
        ]);
        tracker.fail_kills();

        kill_stale_groups(&tracker, &agent("agent-a"), &hash, &[]).unwrap();

        assert_eq!(tracker.kills(), 2);
    }
}
