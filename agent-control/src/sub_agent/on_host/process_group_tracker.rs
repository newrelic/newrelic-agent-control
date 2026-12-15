//! Tracking of the processes of an executable, so everything it spawns can be stopped together.

use crate::agent_control::agent_id::AgentID;
use crate::agent_type::runtime_config::on_host::executable::ExecId;
use std::fmt::{self, Debug};
use std::io;
use std::process::{Child, ChildStderr, ChildStdout, Command, ExitStatus};
use tracing::{info, warn};

#[cfg(target_family = "unix")]
mod unix;

#[cfg(target_family = "windows")]
mod windows;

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

/// Error of an operation of a process tracker, whatever mechanism it uses.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct ProcessGroupTrackerError(String);

/// What identifies the group of an executable: the agent and the executable. Trackers with named
/// groups name them `<agent_id>_<exec_id>`, so they get the same group on every run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupId {
    agent_id: AgentID,
    exec_id: ExecId,
}

impl GroupId {
    pub fn new(agent_id: &AgentID, exec_id: &ExecId) -> Self {
        Self {
            agent_id: agent_id.clone(),
            exec_id: exec_id.clone(),
        }
    }

    pub fn agent_id(&self) -> &AgentID {
        &self.agent_id
    }

    pub fn exec_id(&self) -> &ExecId {
        &self.exec_id
    }

    /// The id of a group named `<agent_id>_<exec_id>`. Agent ids contain no `_`, so the first one
    /// splits the name. A name that does not follow that format is not one of ours.
    fn from_name(name: &str) -> Option<Self> {
        let (agent_id, exec_id) = name.split_once('_')?;
        Some(Self {
            agent_id: AgentID::try_from(agent_id).ok()?,
            exec_id: ExecId::try_from(exec_id).ok()?,
        })
    }
}

/// The name of the group, for the trackers whose groups are named: `<agent_id>_<exec_id>`.
impl fmt::Display for GroupId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}_{}", self.agent_id, self.exec_id)
    }
}

/// Keeps the processes of every executable in a group the operating system can kill together.
///
/// A group is the operating system object that holds the processes of one
/// executable of an agent. Agent Control keeps it to stop the whole process tree, and trackers
/// that give groups a stable identity can also use it to find the processes of a previous
/// Agent Control run and adopt them.
pub trait ProcessGroupTracker: Clone + Send + 'static {
    type Group: TrackedProcessGroup;

    /// Creates a new group for the executable and starts the command as its first member. If the
    /// command fails to start, the group is removed before returning the error.
    fn spawn_process_in_new_group(
        &self,
        id: &GroupId,
        command: Command,
    ) -> Result<(Self::Group, Child), ProcessGroupTrackerError>;

    /// Gets the groups ever created with [`Self::spawn_process_in_new_group`] that still exist
    /// and whose id `filter` accepts. Trackers whose groups cannot be found again return none. The
    /// groups the filter rejects are never opened.
    fn filter_tracked_groups(
        &self,
        filter: impl Fn(&GroupId) -> bool,
    ) -> Result<Vec<Self::Group>, ProcessGroupTrackerError>;
}

/// The processes of one executable, kept together by the operating system.
pub trait TrackedProcessGroup {
    /// The agent and executable the group was created for.
    fn id(&self) -> &GroupId;

    /// Kills every member and removes the group.
    fn kill(self) -> Result<(), ProcessGroupTrackerError>;

    /// Starts the command as a member of the group, keeping the group together with the process
    /// to stop the whole tree it spawns later. For the processes Agent Control runs and waits for
    /// itself, as opposed to [`Self::spawn`], whose group outlives the `Child`.
    fn spawn_tree(self, command: Command) -> Result<SpawnedProcess<Self>, ProcessGroupTrackerError>
    where
        Self: Sized,
    {
        let child = self.spawn(command)?;
        Ok(SpawnedProcess {
            child,
            group: Some(self),
            reaped: false,
        })
    }

    /// The process a previous Agent Control run started for the executable and that is still
    /// running, to keep supervising it instead of spawning another. `None` if it has to be
    /// spawned. Groups that cannot be found again never adopt.
    fn try_adopt(&self) -> Result<Option<u32>, ProcessGroupTrackerError>;

    /// Whether `pid` is still the process the executable was started as. Trackers that cannot
    /// answer return an explicit "not supported" error.
    fn is_leader(&self, pid: u32) -> Result<bool, ProcessGroupTrackerError>;
}

/// A process started in its group that Agent Control waits for. It owns both, so killing the tree
/// is only possible while the pid still is the process's: a reaped pid may have been recycled.
pub struct SpawnedProcess<G: TrackedProcessGroup> {
    child: Child,
    group: Option<G>,
    reaped: bool,
}

impl<G: TrackedProcessGroup> SpawnedProcess<G> {
    /// The output stream of the process, once: `None` if it was not piped or was already taken.
    pub fn take_stdout(&mut self) -> Option<ChildStdout> {
        self.child.stdout.take()
    }

    /// The error stream of the process, once: `None` if it was not piped or was already taken.
    pub fn take_stderr(&mut self) -> Option<ChildStderr> {
        self.child.stderr.take()
    }

    /// Whether the process has exited, without blocking.
    pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        let status = self.child.try_wait()?;
        self.reaped |= status.is_some();
        Ok(status)
    }

    /// Kills the process and everything it spawned, and reaps it. Nothing is signaled by pid once
    /// the process was reaped, only its group is killed.
    pub fn kill_tree(&mut self) -> Result<(), ProcessGroupTrackerError> {
        #[cfg(target_family = "unix")]
        if !self.reaped {
            use nix::errno::Errno;
            use nix::sys::signal::{Signal, killpg};
            use nix::unistd::Pid;

            // The group holds nothing when it is not tracked, so the process group the process
            // leads is signaled. It leads its own, so its pid is the pgid.
            match killpg(Pid::from_raw(self.child.id() as i32), Signal::SIGKILL) {
                Ok(()) | Err(Errno::ESRCH) => {}
                Err(err) => return Err(ProcessGroupTrackerError(err.to_string())),
            }
        }
        let killed = self.group.take().map_or(Ok(()), TrackedProcessGroup::kill);
        // Reaps it so it does not linger as a zombie.
        self.reaped |= self.child.wait().is_ok();
        killed
    }
}

/// Kills the groups of `agent_id` that belong to an executable `is_declared` rejects, whether they hold
/// processes or not. A previous run left them behind and, as nothing starts an executable of that
/// name anymore, nothing else would reclaim them. A group that fails to be killed is logged and
/// does not stop the others.
pub fn kill_groups_of_other_executables<T: ProcessGroupTracker>(
    tracker: &T,
    agent_id: &AgentID,
    is_declared: impl Fn(&ExecId) -> bool,
) -> Result<(), ProcessGroupTrackerError> {
    let stale_groups = tracker
        .filter_tracked_groups(|id| id.agent_id() == agent_id && !is_declared(id.exec_id()))?;

    for group in stale_groups {
        // Cloned because `kill` consumes the group and the failure log still needs the id.
        let exec_id = group.id().exec_id().clone();
        info!(%agent_id, %exec_id, "Killing the process group of an executable the agent no longer declares");
        if let Err(err) = group.kill() {
            warn!(%agent_id, %exec_id, %err, "Failed to kill a process group");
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
            maybe_log_dir,
        )
    }

    /// Tracker that cannot create the group of an executable, as with an invalid executable id.
    #[derive(Clone)]
    pub struct FailingProcessGroupTracker;

    impl ProcessGroupTracker for FailingProcessGroupTracker {
        type Group = TestProcessGroup;

        fn spawn_process_in_new_group(
            &self,
            _id: &GroupId,
            _command: Command,
        ) -> Result<(Self::Group, Child), ProcessGroupTrackerError> {
            Err(ProcessGroupTrackerError("invalid name".to_string()))
        }

        fn filter_tracked_groups(
            &self,
            _filter: impl Fn(&GroupId) -> bool,
        ) -> Result<Vec<Self::Group>, ProcessGroupTrackerError> {
            Ok(Vec::new())
        }
    }

    pub fn tracker_error(message: &str) -> ProcessGroupTrackerError {
        ProcessGroupTrackerError(message.to_string())
    }

    /// What the groups of a [`CountingProcessGroupTracker`] answer to `is_leader`.
    #[derive(Clone, Copy, Default)]
    pub enum Leadership {
        #[default]
        NotSupported,
        Fails,
        Is(bool),
        /// The pid is the leader while a process with that pid exists.
        #[cfg(target_family = "unix")]
        WhileProcessExists,
    }

    /// Tracker that spawns the command as it is and counts how many times its groups are killed.
    /// Its `tracked_groups` stand in for the groups a previous run left behind. The groups adopt
    /// `adopted_pid` when set and answer `is_leader` as the leadership says.
    #[derive(Clone, Default)]
    pub struct CountingProcessGroupTracker {
        kills: Arc<AtomicUsize>,
        killed_groups: Arc<Mutex<Vec<(AgentID, ExecId)>>>,
        kill_fails: Arc<AtomicBool>,
        adopted_pid: Option<u32>,
        adoption_fails: bool,
        leadership: Leadership,
        tracked_groups: Vec<(AgentID, ExecId)>,
    }

    impl CountingProcessGroupTracker {
        pub fn with_failing_kill() -> Self {
            let tracker = Self::default();
            tracker.fail_kills();
            tracker
        }

        /// A tracker with the group a previous run left for an executable, which fails to adopt.
        pub fn with_failing_adoption(previous_group: (AgentID, ExecId)) -> Self {
            Self {
                adoption_fails: true,
                tracked_groups: vec![previous_group],
                ..Self::default()
            }
        }

        pub fn fail_kills(&self) {
            self.kill_fails.store(true, Ordering::SeqCst);
        }

        /// A tracker with the groups a previous run left, each of them still running `pid`.
        pub fn adopting(
            previous_groups: Vec<(AgentID, ExecId)>,
            pid: u32,
            leadership: Leadership,
        ) -> Self {
            Self {
                adopted_pid: Some(pid),
                leadership,
                tracked_groups: previous_groups,
                ..Self::default()
            }
        }

        /// A tracker whose `tracked_groups` are one group of each of the agents.
        pub fn tracking(tracked_agent_ids: Vec<AgentID>) -> Self {
            let exec_id = ExecId::try_from("exec").unwrap();
            Self::tracking_groups(
                tracked_agent_ids
                    .into_iter()
                    .map(|agent_id| (agent_id, exec_id.clone()))
                    .collect(),
            )
        }

        /// A tracker whose `tracked_groups` are the groups of the given agents and executables.
        pub fn tracking_groups(tracked_groups: Vec<(AgentID, ExecId)>) -> Self {
            Self {
                tracked_groups,
                ..Self::default()
            }
        }

        /// The agent and executable of each group killed, in order.
        pub fn killed_groups(&self) -> Vec<(AgentID, ExecId)> {
            self.killed_groups.lock().unwrap().clone()
        }

        /// The agent of each group killed, in order.
        pub fn killed_agent_ids(&self) -> Vec<AgentID> {
            self.killed_groups()
                .into_iter()
                .map(|(agent_id, _)| agent_id)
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

        fn spawn_process_in_new_group(
            &self,
            id: &GroupId,
            mut command: Command,
        ) -> Result<(CountingProcessGroup, Child), ProcessGroupTrackerError> {
            #[cfg(target_family = "unix")]
            command.process_group(0);
            let child = command
                .spawn()
                .map_err(|err| ProcessGroupTrackerError(err.to_string()))?;
            let group = CountingProcessGroup {
                tracker: self.clone(),
                id: id.clone(),
            };
            Ok((group, child))
        }

        fn filter_tracked_groups(
            &self,
            filter: impl Fn(&GroupId) -> bool,
        ) -> Result<Vec<CountingProcessGroup>, ProcessGroupTrackerError> {
            Ok(self
                .tracked_groups
                .iter()
                .map(|(agent_id, exec_id)| GroupId::new(agent_id, exec_id))
                .filter(|id| filter(id))
                .map(|id| CountingProcessGroup {
                    tracker: self.clone(),
                    id,
                })
                .collect())
        }
    }

    pub struct CountingProcessGroup {
        tracker: CountingProcessGroupTracker,
        id: GroupId,
    }

    impl TrackedProcessGroup for CountingProcessGroup {
        fn id(&self) -> &GroupId {
            &self.id
        }

        fn kill(self) -> Result<(), ProcessGroupTrackerError> {
            self.tracker.kills.fetch_add(1, Ordering::SeqCst);
            self.tracker
                .killed_groups
                .lock()
                .unwrap()
                .push((self.id.agent_id().clone(), self.id.exec_id().clone()));
            if self.tracker.kill_fails.load(Ordering::SeqCst) {
                return Err(tracker_error("kill failed"));
            }
            Ok(())
        }

        fn try_adopt(&self) -> Result<Option<u32>, ProcessGroupTrackerError> {
            if self.tracker.adoption_fails {
                return Err(tracker_error("adoption failed"));
            }
            Ok(self.tracker.adopted_pid)
        }

        #[cfg_attr(target_family = "windows", allow(unused_variables))]
        fn is_leader(&self, pid: u32) -> Result<bool, ProcessGroupTrackerError> {
            match self.tracker.leadership {
                Leadership::NotSupported => Err(tracker_error(
                    "leader is not supported by the counting groups",
                )),
                Leadership::Fails => Err(tracker_error("leader lookup failed")),
                Leadership::Is(is_leader) => Ok(is_leader),
                #[cfg(target_family = "unix")]
                Leadership::WhileProcessExists => {
                    match nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid as i32), None) {
                        Ok(()) => Ok(true),
                        Err(nix::errno::Errno::ESRCH) => Ok(false),
                        Err(err) => Err(tracker_error(&err.to_string())),
                    }
                }
            }
        }
    }

    fn agent(id: &str) -> AgentID {
        AgentID::try_from(id).unwrap()
    }

    fn exec(id: &str) -> ExecId {
        ExecId::try_from(id).unwrap()
    }

    #[test]
    fn a_group_name_gives_back_its_agent_and_executable() {
        let id = GroupId::new(&agent("agent-a"), &exec("exec-1"));

        assert_eq!(id.to_string(), "agent-a_exec-1");
        assert_eq!(GroupId::from_name(&id.to_string()), Some(id));
    }

    #[test]
    fn names_that_are_not_ours_are_not_parsed() {
        assert_eq!(GroupId::from_name("noseparator"), None);
        assert_eq!(GroupId::from_name("agent-a_"), None);
        assert_eq!(GroupId::from_name("_exec"), None);
        assert_eq!(GroupId::from_name("agent-a_Not-Valid"), None);
    }

    fn declared(ids: &[&str]) -> impl Fn(&ExecId) -> bool {
        let ids: Vec<ExecId> = ids.iter().map(|id| exec(id)).collect();
        move |exec_id| ids.contains(exec_id)
    }

    #[test]
    fn kills_only_the_groups_of_the_agent_whose_executable_is_not_current() {
        let tracker = CountingProcessGroupTracker::tracking_groups(vec![
            (agent("agent-a"), exec("old")),
            (agent("agent-a"), exec("current")),
            (agent("agent-b"), exec("old")),
        ]);

        kill_groups_of_other_executables(&tracker, &agent("agent-a"), declared(&["current"]))
            .unwrap();

        assert_eq!(
            tracker.killed_groups(),
            vec![(agent("agent-a"), exec("old"))]
        );
    }

    #[test]
    fn kills_nothing_when_every_executable_is_current() {
        let tracker = CountingProcessGroupTracker::tracking_groups(vec![
            (agent("agent-a"), exec("one")),
            (agent("agent-a"), exec("two")),
        ]);

        kill_groups_of_other_executables(&tracker, &agent("agent-a"), declared(&["one", "two"]))
            .unwrap();

        assert_eq!(tracker.kills(), 0);
    }

    #[test]
    fn kills_every_group_of_the_agent_when_it_has_no_executables() {
        let tracker = CountingProcessGroupTracker::tracking_groups(vec![
            (agent("agent-a"), exec("one")),
            (agent("agent-a"), exec("two")),
        ]);

        kill_groups_of_other_executables(&tracker, &agent("agent-a"), declared(&[])).unwrap();

        assert_eq!(tracker.kills(), 2);
    }

    #[test]
    fn a_failing_kill_does_not_stop_the_others() {
        let tracker = CountingProcessGroupTracker::tracking_groups(vec![
            (agent("agent-a"), exec("one")),
            (agent("agent-a"), exec("two")),
        ]);
        tracker.fail_kills();

        kill_groups_of_other_executables(&tracker, &agent("agent-a"), declared(&[])).unwrap();

        assert_eq!(tracker.kills(), 2);
    }
}
