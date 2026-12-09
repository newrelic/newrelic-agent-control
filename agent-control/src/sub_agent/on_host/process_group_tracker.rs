//! Tracking of the processes of an executable, so everything it spawns can be stopped together.

use crate::agent_control::agent_id::AgentID;
use crate::agent_type::runtime_config::on_host::executable::ExecId;
use std::fmt::Debug;
use std::process::{Child, Command};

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

/// Name of the group of an executable, for the trackers whose groups are named: `<agent_id>_<exec_id>`.
/// Agent ids contain no `_`, so the agent can be told apart from the executable.
fn group_name(agent_id: &AgentID, exec_id: &ExecId) -> String {
    format!("{agent_id}_{exec_id}")
}

/// Keeps the processes of every executable in a group the operating system can kill together.
///
/// A group is the operating system object that holds the processes of one
/// executable of an agent. Agent Control keeps it to stop the whole process tree, and trackers
/// that give groups a stable identity can also use it to find the processes of a previous
/// Agent Control run and adopt them.
pub trait ProcessGroupTracker: Clone + Send + 'static {
    type Group: TrackedProcessGroup;

    /// Group of the processes of one executable of an agent. `agent_id` and `exec_id` identify
    /// the executable, so trackers with named groups get the same group on every run.
    fn group(
        &self,
        agent_id: &AgentID,
        exec_id: &ExecId,
    ) -> Result<Self::Group, ProcessGroupTrackerError>;

    /// Gets all groups ever created with [`Self::group`] that still exist.
    fn tracked_groups(&self) -> Result<Vec<Self::Group>, ProcessGroupTrackerError>;
}

/// The processes of one executable, kept together by the operating system.
pub trait TrackedProcessGroup {
    /// The agent the group was created for.
    fn agent_id(&self) -> &AgentID;

    /// Starts the command as a member of the group.
    fn spawn(&self, command: Command) -> Result<Child, ProcessGroupTrackerError>;

    /// Kills every member and removes the group.
    fn kill(self) -> Result<(), ProcessGroupTrackerError>;

    /// The process a previous Agent Control run started for the executable and that is still
    /// running, to keep supervising it instead of spawning another. `None` if it has to be
    /// spawned. Groups that cannot be found again never adopt.
    fn try_adopt(&self) -> Result<Option<u32>, ProcessGroupTrackerError>;

    /// Whether `pid` is still the process the executable was started as. Trackers that cannot
    /// answer return an explicit "not supported" error.
    fn is_leader(&self, pid: u32) -> Result<bool, ProcessGroupTrackerError>;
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

        fn group(
            &self,
            _agent_id: &AgentID,
            _exec_id: &ExecId,
        ) -> Result<Self::Group, ProcessGroupTrackerError> {
            Err(ProcessGroupTrackerError("invalid name".to_string()))
        }

        fn tracked_groups(&self) -> Result<Vec<Self::Group>, ProcessGroupTrackerError> {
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

    /// Tracker whose groups spawn the command as it is and count how many times they are killed.
    /// They adopt `adopted_pid` when set and answer `is_leader` as the leadership says.
    #[derive(Clone, Default)]
    pub struct CountingProcessGroupTracker {
        kills: Arc<AtomicUsize>,
        killed_agent_ids: Arc<Mutex<Vec<AgentID>>>,
        kill_fails: Arc<AtomicBool>,
        adopted_pid: Option<u32>,
        adoption_fails: bool,
        leadership: Leadership,
        tracked_agent_ids: Vec<AgentID>,
    }

    impl CountingProcessGroupTracker {
        pub fn with_failing_kill() -> Self {
            let tracker = Self::default();
            tracker.fail_kills();
            tracker
        }

        pub fn with_failing_adoption() -> Self {
            Self {
                adoption_fails: true,
                ..Self::default()
            }
        }

        pub fn fail_kills(&self) {
            self.kill_fails.store(true, Ordering::SeqCst);
        }

        pub fn adopting(pid: u32, leadership: Leadership) -> Self {
            Self {
                adopted_pid: Some(pid),
                leadership,
                ..Self::default()
            }
        }

        /// A tracker whose `tracked_groups` are one group of each of the agents.
        pub fn tracking(tracked_agent_ids: Vec<AgentID>) -> Self {
            Self {
                tracked_agent_ids,
                ..Self::default()
            }
        }

        /// The agent of each group killed, in order.
        pub fn killed_agent_ids(&self) -> Vec<AgentID> {
            self.killed_agent_ids.lock().unwrap().clone()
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

        fn group(
            &self,
            agent_id: &AgentID,
            _exec_id: &ExecId,
        ) -> Result<CountingProcessGroup, ProcessGroupTrackerError> {
            Ok(CountingProcessGroup {
                tracker: self.clone(),
                agent_id: agent_id.clone(),
            })
        }

        fn tracked_groups(&self) -> Result<Vec<CountingProcessGroup>, ProcessGroupTrackerError> {
            Ok(self
                .tracked_agent_ids
                .iter()
                .map(|agent_id| CountingProcessGroup {
                    tracker: self.clone(),
                    agent_id: agent_id.clone(),
                })
                .collect())
        }
    }

    pub struct CountingProcessGroup {
        tracker: CountingProcessGroupTracker,
        agent_id: AgentID,
    }

    impl TrackedProcessGroup for CountingProcessGroup {
        fn agent_id(&self) -> &AgentID {
            &self.agent_id
        }

        fn spawn(&self, mut command: Command) -> Result<Child, ProcessGroupTrackerError> {
            #[cfg(target_family = "unix")]
            command.process_group(0);
            command
                .spawn()
                .map_err(|err| ProcessGroupTrackerError(err.to_string()))
        }

        fn kill(self) -> Result<(), ProcessGroupTrackerError> {
            self.tracker.kills.fetch_add(1, Ordering::SeqCst);
            self.tracker
                .killed_agent_ids
                .lock()
                .unwrap()
                .push(self.agent_id.clone());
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
}
