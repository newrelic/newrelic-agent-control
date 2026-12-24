//! Tracking of the processes of an executable, so everything it spawns can be stopped together.

use crate::agent_control::agent_id::AgentID;
use crate::agent_type::runtime_config::on_host::executable::ExecId;
use std::fmt::{self, Debug, Display, Formatter};
use std::process::{Child, Command, ExitStatus};
use tracing::{Span, info, info_span, warn};

mod process_id;
mod tracked_process;

#[cfg(target_family = "unix")]
mod unix;

#[cfg(target_family = "windows")]
mod windows;

pub use process_id::{InvalidProcessId, ProcessId};
pub use tracked_process::{ProcessState, TrackedProcess};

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

impl ProcessGroupTrackerError {
    fn new(err: impl fmt::Display) -> Self {
        Self(err.to_string())
    }
}

/// How a process ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcessExit {
    Status(ExitStatus),
    /// How the process ended is not known: on Unix only the parent of a process can read its exit
    /// status, and an adopted process is not a child of Agent Control.
    Unknown,
}

impl ProcessExit {
    /// Whether the process ended successfully. An unknown exit is never a success.
    pub fn success(&self) -> bool {
        matches!(self, Self::Status(status) if status.success())
    }

    pub fn code(&self) -> Option<i32> {
        match self {
            Self::Status(status) => status.code(),
            Self::Unknown => None,
        }
    }
}

impl Display for ProcessExit {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::Status(status) => Display::fmt(status, formatter),
            Self::Unknown => write!(formatter, "unknown exit status"),
        }
    }
}

/// The part of the identity of a group known before its process is spawned: the agent and the
/// executable. Trackers with named groups start their names with it, `<agent_id>_<exec_id>`, and
/// may complete them with what is only known later: the trackers add the pid of the process,
/// `<agent_id>_<exec_id>_<pid>`, so several groups can share the same prefix.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupPrefix {
    agent_id: AgentID,
    exec_id: ExecId,
}

impl GroupPrefix {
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

    /// Parses a prefix written as [fmt::Display] writes it, `<agent_id>_<exec_id>`. Agent ids
    /// contain no `_`, so the first one splits it. A string that does not follow that format is
    /// not one of ours.
    fn parse(prefix: &str) -> Option<Self> {
        let (agent_id, exec_id) = prefix.split_once('_')?;
        Some(Self {
            agent_id: AgentID::try_from(agent_id).ok()?,
            exec_id: ExecId::try_from(exec_id).ok()?,
        })
    }
}

/// The prefix as it starts the name of a group, for the trackers whose groups are named:
/// `<agent_id>_<exec_id>`.
impl fmt::Display for GroupPrefix {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}_{}", self.agent_id, self.exec_id)
    }
}

impl GroupPrefix {
    /// A span that decorates the events logged while it is entered with the agent and the
    /// executable of the group. It must be short lived.
    pub fn span(&self) -> Span {
        info_span!("process_group", id = %self.agent_id, exec_id = %self.exec_id)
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
    /// A group as a previous run left it, which holds no process of this run yet.
    type Group: TrackedProcessGroup;
    /// The main process of a group, with the group: the process supervised.
    type Process: TrackedProcess<Group = Self::Group>;

    /// Creates a new group for the executable and starts the command as its first member, the
    /// main process of the group. If the command fails to start, the group is removed before
    /// returning the error.
    ///
    /// On Unix the command also leads a new OS process group, so its process group id equals its
    /// pid: signaling `-pid` reaches it and everything it spawns. Implementations must keep this,
    /// as it is what [`TrackedProcessGroup::running_main_pid`] relies on to tell the main
    /// process apart.
    fn spawn_in_new_group(
        &self,
        prefix: &GroupPrefix,
        command: Command,
    ) -> Result<SpawnedProcess<Self>, ProcessGroupTrackerError>;

    /// Gets the groups ever created with [`Self::spawn_in_new_group`] that still exist
    /// and whose prefix `filter` accepts. Trackers whose groups cannot be found again return none.
    /// The groups the filter rejects are never opened.
    fn filter_tracked_groups(
        &self,
        filter: impl Fn(&GroupPrefix) -> bool,
    ) -> Result<Vec<Self::Group>, ProcessGroupTrackerError>;
}

/// A new group, with the command [`ProcessGroupTracker::spawn_in_new_group`] started in it.
pub struct SpawnedProcess<T: ProcessGroupTracker> {
    /// The started command, the main process of the new group, with the group.
    pub process: T::Process,
    pub child: Child,
}

/// The processes of one executable, kept together by the operating system.
pub trait TrackedProcessGroup: Sized {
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

/// Kills the groups of `agent_id` that belong to an executable `is_declared` rejects, whether they hold
/// processes or not. A previous run left them behind and, as nothing starts an executable of that
/// name anymore, nothing else would reclaim them. A group that fails to be killed is logged and
/// does not stop the others.
pub fn kill_groups_of_other_executables<T: ProcessGroupTracker>(
    tracker: &T,
    agent_id: &AgentID,
    is_declared: impl Fn(&ExecId) -> bool,
) -> Result<(), ProcessGroupTrackerError> {
    let stale_groups = tracker.filter_tracked_groups(|prefix| {
        prefix.agent_id() == agent_id && !is_declared(prefix.exec_id())
    })?;

    for group in stale_groups {
        // Cloned because `kill_and_remove` consumes the group and the failure log still needs the exec id.
        let exec_id = group.prefix().exec_id().clone();
        info!(%agent_id, %exec_id, "Killing the process group of an executable the agent no longer declares");
        if let Err(err) = group.kill_and_remove() {
            warn!(%agent_id, %exec_id, %err, "Failed to kill a process group");
        }
    }
    Ok(())
}

/// Takes over the process a previous Agent Control run left running in the group with the prefix
/// `prefix`. Only a single group is adopted: nothing tells which one of several groups runs the
/// executable. Every group that is not adopted is killed, and `None` is returned when none is.
pub fn adopt_previous_process<T: ProcessGroupTracker>(
    tracker: &T,
    prefix: &GroupPrefix,
) -> Result<Option<T::Process>, ProcessGroupTrackerError> {
    let mut previous_groups = tracker.filter_tracked_groups(|candidate| candidate == prefix)?;

    if previous_groups.len() > 1 {
        warn!(agent_id = %prefix.agent_id(), exec_id = %prefix.exec_id(), groups = previous_groups.len(), "Found several process groups of the executable, killing all of them and starting a new one");
        for group in previous_groups {
            group.kill_and_remove()?;
        }
        return Ok(None);
    }

    match previous_groups.pop() {
        Some(group) => T::Process::adopt(group),
        None => Ok(None),
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::sub_agent::on_host::executable;
    use crate::sub_agent::on_host::executable::error::CommandError;
    use crate::sub_agent::on_host::executable::executable_data::ExecutableData;
    #[cfg(target_family = "unix")]
    use crate::sub_agent::on_host::process_group_tracker::tracked_process::UnixTrackedProcess as PlatformTrackedProcess;
    #[cfg(target_family = "windows")]
    use crate::sub_agent::on_host::process_group_tracker::tracked_process::{
        WindowsProcessHandle, WindowsTrackedProcess as PlatformTrackedProcess,
    };
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use tracing_test::traced_test;

    #[cfg(target_family = "unix")]
    use crate::utils::retry::retry;
    #[cfg(target_family = "unix")]
    use nix::{errno::Errno, sys::signal::kill, unistd::Pid, unistd::getpgid};
    #[cfg(target_family = "unix")]
    use std::os::unix::process::CommandExt;
    use std::thread;
    use std::time::Duration;

    /// Tracker the tests that do not exercise tracking run with.
    pub type TestProcessGroupTracker = PlatformProcessGroupTracker;

    pub type TestProcessGroup = <TestProcessGroupTracker as ProcessGroupTracker>::Group;

    /// The tracked process of the platform, which the test groups use too, so their main process is
    /// waited for and stopped as it is on the platform.
    pub type TestTrackedProcess = <TestProcessGroupTracker as ProcessGroupTracker>::Process;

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
    ) -> Result<TestTrackedProcess, CommandError> {
        executable::start(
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
        type Process = TestTrackedProcess;

        fn spawn_in_new_group(
            &self,
            _prefix: &GroupPrefix,
            _command: Command,
        ) -> Result<SpawnedProcess<Self>, ProcessGroupTrackerError> {
            Err(tracker_error("invalid name"))
        }

        fn filter_tracked_groups(
            &self,
            _filter: impl Fn(&GroupPrefix) -> bool,
        ) -> Result<Vec<Self::Group>, ProcessGroupTrackerError> {
            Ok(Vec::new())
        }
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
        killed_groups: Arc<Mutex<Vec<(AgentID, ExecId)>>>,
        kill_fails: Arc<AtomicBool>,
        main_process: Arc<Mutex<TestMainProcess>>,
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
            Self::adopting(vec![previous_group], TestMainProcess::Fails)
        }

        pub fn fail_kills(&self) {
            self.kill_fails.store(true, Ordering::SeqCst);
        }

        /// A tracker with the groups a previous run left, each of them answering as
        /// `main_process` says.
        pub fn adopting(
            previous_groups: Vec<(AgentID, ExecId)>,
            main_process: TestMainProcess,
        ) -> Self {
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
        type Process = CountingTrackedProcess;

        fn spawn_in_new_group(
            &self,
            prefix: &GroupPrefix,
            mut command: Command,
        ) -> Result<SpawnedProcess<Self>, ProcessGroupTrackerError> {
            #[cfg(target_family = "unix")]
            command.process_group(0);
            let child = command.spawn().map_err(ProcessGroupTrackerError::new)?;
            let group = CountingProcessGroup {
                tracker: self.clone(),
                prefix: prefix.clone(),
            };
            Ok(SpawnedProcess {
                process: counting_tracked_process(group, child.id())?,
                child,
            })
        }

        fn filter_tracked_groups(
            &self,
            filter: impl Fn(&GroupPrefix) -> bool,
        ) -> Result<Vec<CountingProcessGroup>, ProcessGroupTrackerError> {
            Ok(self
                .tracked_groups
                .iter()
                .map(|(agent_id, exec_id)| GroupPrefix::new(agent_id, exec_id))
                .filter(|prefix| filter(prefix))
                .map(|prefix| CountingProcessGroup {
                    tracker: self.clone(),
                    prefix,
                })
                .collect())
        }
    }

    /// The process `pid` as the main process of a [`CountingProcessGroup`], tracked as the platform
    /// does.
    fn counting_tracked_process(
        group: CountingProcessGroup,
        pid: u32,
    ) -> Result<CountingTrackedProcess, ProcessGroupTrackerError> {
        let pid = ProcessId::try_from(pid).map_err(ProcessGroupTrackerError::new)?;
        cfg_select! {
            target_family = "unix" => Ok(PlatformTrackedProcess::new(group, pid)),
            target_family = "windows" => {
                let process = WindowsProcessHandle::open(pid)
                    .map_err(ProcessGroupTrackerError::new)?;
                Ok(PlatformTrackedProcess::new(group, process))
            }
        }
    }

    /// Stands for the tracked process of the platform: the platform waits for the process and
    /// stops it, but its group counts its kills, which kill nothing.
    pub type CountingTrackedProcess = PlatformTrackedProcess<CountingProcessGroup>;

    /// Stands for the group of the platform: it counts its kills, which kill nothing, and answers
    /// `running_main_pid` as its tracker says.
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
            self.tracker.killed_groups.lock().unwrap().push((
                self.prefix.agent_id().clone(),
                self.prefix.exec_id().clone(),
            ));
            if self.tracker.kill_fails.load(Ordering::SeqCst) {
                return Err(tracker_error("kill failed"));
            }
            Ok(())
        }

        fn running_main_pid(&self) -> Result<Option<ProcessId>, ProcessGroupTrackerError> {
            match *self.tracker.main_process.lock().unwrap() {
                TestMainProcess::Gone => Ok(None),
                TestMainProcess::Fails => Err(tracker_error("main process lookup failed")),
                TestMainProcess::Runs(pid) => Ok(Some(ProcessId::try_from(pid).unwrap())),
                #[cfg(target_family = "unix")]
                TestMainProcess::RunsWhileExists(pid) => {
                    match nix::sys::signal::kill(
                        nix::unistd::Pid::from(ProcessId::try_from(pid).unwrap()),
                        None,
                    ) {
                        Ok(()) => Ok(Some(ProcessId::try_from(pid).unwrap())),
                        Err(nix::errno::Errno::ESRCH) => Ok(None),
                        Err(err) => Err(tracker_error(&err.to_string())),
                    }
                }
            }
        }
    }

    /// Waits for the process to exit, failing the test if it is still running after 10 seconds.
    pub fn wait_for_exit(mut process: impl TrackedProcess) -> ProcessExit {
        for _ in 0..100 {
            process = match process.try_wait() {
                ProcessState::Exited(exit) => return exit,
                ProcessState::Running(running) => {
                    thread::sleep(Duration::from_millis(100));
                    running
                }
            };
        }
        panic!("the process did not exit in time");
    }

    /// Checks that the process runs, failing the test if it ended, and gives it back.
    pub fn assert_running<P: TrackedProcess>(process: P) -> P {
        match process.try_wait() {
            ProcessState::Running(running) => running,
            ProcessState::Exited(exit) => panic!("the process ended: {exit:?}"),
        }
    }

    /// A running process that is not a child of this test: its parent already exited. It leads a
    /// process group of its own, as the processes Agent Control starts and adopts do.
    #[cfg(target_family = "unix")]
    pub fn start_process_that_is_not_our_child() -> u32 {
        // The `&` backgrounds the process, so the shell prints its pid and exits right away,
        // leaving it orphaned instead of being the shell's child. `setsid` makes it the leader of a
        // new session and process group, and `exec` keeps its pid for `sleep`. Perl is used because
        // the `setsid` command is not available everywhere and job control (`set -m`) is not
        // honored by every `sh`.
        let output = Command::new("sh")
            .args([
                "-c",
                r#"perl -MPOSIX -e 'POSIX::setsid(); exec "sleep", "30"' >/dev/null 2>&1 & echo $!"#,
            ])
            .output()
            .unwrap();
        let pid: u32 = String::from_utf8(output.stdout)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        // Stopping it signals the process group, so the fixture must lead its own.
        retry(50, Duration::from_millis(100), || {
            match getpgid(Some(Pid::from_raw(pid as i32))) {
                Ok(group) if group == Pid::from_raw(pid as i32) => Ok(()),
                other => Err(format!("process {pid} does not lead its group: {other:?}")),
            }
        })
        .unwrap();
        pid
    }

    /// Waits for the process to be gone, which includes being reaped by its new parent.
    #[cfg(target_family = "unix")]
    pub fn wait_until_gone(pid: u32) {
        retry(50, Duration::from_millis(100), || {
            match kill(Pid::from_raw(pid as i32), None) {
                Err(Errno::ESRCH) => Ok(()),
                _ => Err(format!("process {pid} still exists")),
            }
        })
        .unwrap();
    }

    #[test]
    fn unknown_exit_is_not_a_success() {
        assert!(!ProcessExit::Unknown.success());
        assert_eq!(ProcessExit::Unknown.code(), None);
        assert_eq!(ProcessExit::Unknown.to_string(), "unknown exit status");
    }

    #[cfg(target_family = "unix")]
    #[test]
    fn status_exit_delegates_to_the_exit_status() {
        use std::os::unix::process::ExitStatusExt;

        let failed = ProcessExit::Status(ExitStatus::from_raw(3 << 8));

        assert!(!failed.success());
        assert_eq!(failed.code(), Some(3));
        assert!(ProcessExit::Status(ExitStatus::from_raw(0)).success());
    }

    fn agent(id: &str) -> AgentID {
        AgentID::try_from(id).unwrap()
    }

    fn exec(id: &str) -> ExecId {
        ExecId::try_from(id).unwrap()
    }

    #[test]
    fn a_group_name_gives_back_its_agent_and_executable() {
        let prefix = GroupPrefix::new(&agent("agent-a"), &exec("exec-1"));

        assert_eq!(prefix.to_string(), "agent-a_exec-1");
        assert_eq!(GroupPrefix::parse(&prefix.to_string()), Some(prefix));
    }

    #[test]
    fn names_that_are_not_ours_are_not_parsed() {
        assert_eq!(GroupPrefix::parse("noseparator"), None);
        assert_eq!(GroupPrefix::parse("agent-a_"), None);
        assert_eq!(GroupPrefix::parse("_exec"), None);
        assert_eq!(GroupPrefix::parse("agent-a_Not-Valid"), None);
    }

    fn declared(ids: &[&str]) -> impl Fn(&ExecId) -> bool {
        let ids: Vec<ExecId> = ids.iter().map(|id| exec(id)).collect();
        move |exec_id| ids.contains(exec_id)
    }

    fn left_group() -> (AgentID, ExecId) {
        (agent("agent-a"), exec("exec-1"))
    }

    fn left_prefix() -> GroupPrefix {
        GroupPrefix::new(&agent("agent-a"), &exec("exec-1"))
    }

    #[test]
    fn nothing_is_adopted_when_no_group_was_left() {
        let tracker = CountingProcessGroupTracker::default();

        let adopted = adopt_previous_process(&tracker, &left_prefix()).unwrap();

        assert!(adopted.is_none());
        assert_eq!(tracker.kills(), 0);
    }

    #[test]
    fn the_groups_of_other_executables_are_left_alone() {
        let tracker =
            CountingProcessGroupTracker::tracking_groups(vec![(agent("agent-a"), exec("other"))]);

        let adopted = adopt_previous_process(&tracker, &left_prefix()).unwrap();

        assert!(adopted.is_none());
        assert_eq!(tracker.kills(), 0);
    }

    #[test]
    fn the_group_of_a_gone_process_is_killed_and_nothing_is_adopted() {
        let tracker =
            CountingProcessGroupTracker::adopting(vec![left_group()], TestMainProcess::Gone);

        let adopted = adopt_previous_process(&tracker, &left_prefix()).unwrap();

        assert!(adopted.is_none());
        assert_eq!(tracker.killed_groups(), vec![left_group()]);
    }

    #[test]
    fn the_group_of_a_process_that_cannot_be_checked_is_killed_and_nothing_is_adopted() {
        let tracker = CountingProcessGroupTracker::with_failing_adoption(left_group());

        let adopted = adopt_previous_process(&tracker, &left_prefix()).unwrap();

        assert!(adopted.is_none());
        assert_eq!(tracker.killed_groups(), vec![left_group()]);
    }

    #[test]
    fn failing_to_kill_the_group_of_a_gone_process_is_an_error() {
        let tracker =
            CountingProcessGroupTracker::adopting(vec![left_group()], TestMainProcess::Gone);
        tracker.fail_kills();

        assert!(adopt_previous_process(&tracker, &left_prefix()).is_err());
    }

    #[test]
    fn failing_to_check_the_process_and_to_kill_its_group_is_an_error() {
        let tracker = CountingProcessGroupTracker::with_failing_adoption(left_group());
        tracker.fail_kills();

        assert!(adopt_previous_process(&tracker, &left_prefix()).is_err());
    }

    #[test]
    #[traced_test]
    fn every_group_is_killed_and_nothing_is_adopted_when_several_were_left() {
        // Both groups report a running process, so only their number prevents the adoption.
        let tracker = CountingProcessGroupTracker::adopting(
            vec![left_group(), left_group()],
            TestMainProcess::Runs(4242),
        );

        let adopted = adopt_previous_process(&tracker, &left_prefix()).unwrap();

        assert!(adopted.is_none());
        assert_eq!(tracker.kills(), 2);
        assert!(logs_contain(
            "Found several process groups of the executable, killing all of them and starting a new one"
        ));
    }

    // Adopting a process on Windows opens it, and no process has the pid of the double.
    #[cfg(target_family = "unix")]
    #[test]
    fn the_process_the_group_reports_is_adopted() {
        let tracker =
            CountingProcessGroupTracker::adopting(vec![left_group()], TestMainProcess::Runs(4242));

        let adopted = adopt_previous_process(&tracker, &left_prefix())
            .unwrap()
            .unwrap();

        assert_eq!(u32::from(adopted.pid()), 4242);
        assert_eq!(tracker.kills(), 0);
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
