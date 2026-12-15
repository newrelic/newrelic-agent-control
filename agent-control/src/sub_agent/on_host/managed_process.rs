//! A process supervised by Agent Control, exposing the operations the supervisor needs.

pub mod spawned_process;

#[cfg(target_family = "unix")]
mod unix;
#[cfg(target_family = "windows")]
mod windows;

use crate::agent_control::agent_id::AgentID;
use crate::sub_agent::on_host::process_group_tracker::{
    GroupId, ProcessGroupTracker, TrackedProcessGroup,
};
use spawned_process::{
    error::CommandError, executable_data::ExecutableData, log_files::std_streams,
};
use std::fmt::{self, Display, Formatter};
use std::path::PathBuf;
use std::process::{Child, ChildStderr, ChildStdout, Command, ExitStatus, Stdio};
#[cfg(target_family = "unix")]
use std::thread;
use std::time::Duration;
#[cfg(target_family = "unix")]
use std::time::Instant;
use tracing::{info, warn};

#[cfg(target_family = "windows")]
use windows::process_handle::ProcessHandle;

const POLL_INTERVAL: Duration = Duration::from_millis(100);

/// A process supervised by Agent Control that has not yet exited.
///
/// Invariant: the underlying OS process is alive. Transitions to an exit status via
/// [`Self::try_wait`] or [`Self::shutdown`].
pub struct SupervisedProcess<G> {
    pid: u32,
    agent_id: AgentID,
    #[cfg(target_family = "unix")]
    shutdown_timeout: Duration,
    /// Tracked process group the process runs in, killed when the process ends.
    group: G,
    /// Keeps the process object alive so the exit code remains retrievable even after the
    /// process exits quickly and before we get a chance to query it.
    #[cfg(target_family = "windows")]
    process_handle: ProcessHandle,
}

/// The piped output streams of a process started with [`SupervisedProcess::spawn_piped`].
pub struct PipedOutput {
    pub stdout: Option<ChildStdout>,
    pub stderr: Option<ChildStderr>,
}

/// How a process ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcessExit {
    Status(ExitStatus),
    /// The process is not a child of Agent Control (e.g. adopted from a previous run), so the
    /// operating system does not report how it ended.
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
            Self::Status(status) => status.fmt(formatter),
            Self::Unknown => write!(formatter, "unknown exit status"),
        }
    }
}

/// Result of a non-blocking liveness check.
pub enum ProcessState<G> {
    /// The process is still running; ownership of the [`SupervisedProcess`] is returned.
    Running(SupervisedProcess<G>),
    /// The process has exited.
    Exited(ProcessExit),
}

impl<G: TrackedProcessGroup> SupervisedProcess<G> {
    /// Supervises the executable: the process a previous Agent Control run left running in its
    /// group, or a new one. Its stdout/stderr are written to log files in `maybe_log_dir` when
    /// provided, and discarded otherwise.
    pub fn start<T: ProcessGroupTracker<Group = G>>(
        process_group_tracker: &T,
        agent_id: &AgentID,
        executable: &ExecutableData,
        maybe_log_dir: Option<PathBuf>,
    ) -> Result<Self, CommandError> {
        let group_id = GroupId::new(agent_id, &executable.id);
        match Self::adopt_previous_group(process_group_tracker, &group_id, agent_id, executable)? {
            Some((pid, group)) => {
                info!(%agent_id, exec_id = %executable.id, pid, "Adopted running executable");
                Self::new(pid, agent_id, executable.shutdown_timeout, group)
            }
            None => Self::spawn_in_new_group(
                process_group_tracker,
                &group_id,
                agent_id,
                executable,
                maybe_log_dir,
            ),
        }
    }

    /// Adopts the process a previous run left in the group `group_id`, returning its pid together
    /// with the group. Only a single group is adopted: nothing tells which one of several groups
    /// runs the executable. Every group that is not adopted is killed, and `None` is returned when
    /// none is.
    // TODO: groups are named after the agent and the executable, so there is at most one. Once the
    // name also holds the pid of the process, several groups can exist, and killing all of them
    // restarts the executable: decide which one to adopt.
    fn adopt_previous_group<T: ProcessGroupTracker<Group = G>>(
        process_group_tracker: &T,
        group_id: &GroupId,
        agent_id: &AgentID,
        executable: &ExecutableData,
    ) -> Result<Option<(u32, G)>, CommandError> {
        let mut previous_groups = process_group_tracker
            .filter_tracked_groups(|id| id == group_id)
            .map_err(CommandError::Tracker)?;

        if previous_groups.len() > 1 {
            warn!(%agent_id, exec_id = %executable.id, groups = previous_groups.len(), "Found several process groups of the executable, killing all of them and starting a new one");
            for group in previous_groups {
                group.kill().map_err(CommandError::Tracker)?;
            }
            return Ok(None);
        }

        if previous_groups.is_empty() {
            return Ok(None);
        }

        // Exactly one group is left.
        let group = previous_groups.remove(0);

        // An adoption error must not leave the agent down: start a new process instead.
        match group.try_adopt() {
            Ok(Some(pid)) => Ok(Some((pid, group))),
            Ok(None) => {
                group.kill().map_err(CommandError::Tracker)?;
                Ok(None)
            }
            Err(err) => {
                warn!(%agent_id, exec_id = %executable.id, "Failed to adopt a running executable, starting a new one: {err}");
                group.kill().map_err(CommandError::Tracker)?;
                Ok(None)
            }
        }
    }

    /// Supervises the process `pid`, spawned by this run or adopted from a previous one. The
    /// `Child` handle of a spawned process is dropped after this returns: the process keeps
    /// running and is managed by its pid alone. A process that is not our child has no exit
    /// status, its exit is observed through its group.
    ///
    /// Callers guarantee the pid cannot have been recycled: a spawned process holds its `Child`
    /// until this returns, an adopted one is vouched for by its group.
    #[cfg_attr(target_family = "windows", allow(unused_variables))]
    fn new(
        pid: u32,
        agent_id: &AgentID,
        shutdown_timeout: Duration,
        group: G,
    ) -> Result<Self, CommandError> {
        Ok(Self {
            pid,
            agent_id: agent_id.clone(),
            #[cfg(target_family = "unix")]
            shutdown_timeout,
            group,
            // Pins the process object so its exit code stays retrievable once the `Child` is gone.
            #[cfg(target_family = "windows")]
            process_handle: ProcessHandle::open(pid)?,
        })
    }

    fn spawn_in_new_group<T: ProcessGroupTracker<Group = G>>(
        process_group_tracker: &T,
        group_id: &GroupId,
        agent_id: &AgentID,
        executable: &ExecutableData,
        maybe_log_dir: Option<PathBuf>,
    ) -> Result<Self, CommandError> {
        let (stdout, stderr) = std_streams(&maybe_log_dir)?;
        let mut command = Command::new(&executable.bin);
        command
            .args(&executable.args)
            .envs(&executable.env)
            .stdout(stdout)
            .stderr(stderr);
        Self::spawn_command(
            process_group_tracker,
            group_id,
            agent_id,
            executable.shutdown_timeout,
            command,
        )
        .map(|(process, _)| process)
    }

    /// Supervises a short-lived `command` Agent Control waits for, such as a hook, with its output
    /// piped to the returned streams. It is meant for [`Self::try_wait`] and [`Self::force_kill`],
    /// there is no graceful shutdown for it.
    pub fn spawn_piped<T: ProcessGroupTracker<Group = G>>(
        process_group_tracker: &T,
        group_id: &GroupId,
        agent_id: &AgentID,
        mut command: Command,
    ) -> Result<(Self, PipedOutput), CommandError> {
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
        let (process, mut child) = Self::spawn_command(
            process_group_tracker,
            group_id,
            agent_id,
            Duration::ZERO,
            command,
        )?;
        let output = PipedOutput {
            stdout: child.stdout.take(),
            stderr: child.stderr.take(),
        };
        Ok((process, output))
    }

    /// Starts `command` in a new group and supervises it. The `Child` is returned to let the
    /// caller take what it needs from it, as its streams, before dropping it.
    fn spawn_command<T: ProcessGroupTracker<Group = G>>(
        process_group_tracker: &T,
        group_id: &GroupId,
        agent_id: &AgentID,
        shutdown_timeout: Duration,
        command: Command,
    ) -> Result<(Self, Child), CommandError> {
        // The tracker removes the new group itself when the spawn fails.
        let (group, child) = process_group_tracker
            .spawn_process_in_new_group(group_id, command)
            .map_err(CommandError::Tracker)?;
        Self::new(child.id(), agent_id, shutdown_timeout, group).map(|process| (process, child))
    }

    pub fn shutdown(self) -> Result<ProcessExit, CommandError> {
        cfg_select! {
            target_family = "windows" => {
                // On Windows there is no direct equivalent to sending SIGTERM. Applications that run as
                // services handle stop signals via Service Control Manager (SCM), and console applications
                // can handle Ctrl-C or Ctrl-Break events via attached consoles.
                // The current implementation uses Job Objects to manage process groups, and there is no
                // graceful shutdown signal sent to the processes.
                warn!(agent_id = %self.agent_id, pid = self.pid, "No graceful shutdown on Windows, stopping forcefully");
                self.force_kill()
            }
            _ => {
                let agent_id = self.agent_id.clone();
                let pid = self.pid;
                let shutdown_timeout = self.shutdown_timeout;

                if let Err(e) = self.graceful_signal() {
                    warn!(agent_id = %agent_id, pid, %e, "Graceful shutdown failed, stopping forcefully");
                    return self.force_kill();
                }

                let deadline = Instant::now() + shutdown_timeout;
                let mut current = self;
                loop {
                    match current.try_wait() {
                        ProcessState::Exited(exit_status) => break Ok(exit_status),
                        ProcessState::Running(running) => {
                            if Instant::now() >= deadline {
                                warn!(agent_id = %agent_id, pid, "Graceful shutdown timeout exceeded, stopping forcefully");
                                break running.force_kill();
                            }
                            thread::sleep(POLL_INTERVAL);
                            current = running;
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_control::agent_id::AgentID;
    use crate::agent_control::defaults::STDOUT_LOG_FILE_NAME;
    use crate::agent_type::runtime_config::on_host::executable::tests::exec_id;
    use crate::sub_agent::on_host::managed_process::spawned_process::executable_data::ExecutableData;
    use crate::sub_agent::on_host::managed_process::spawned_process::restart_policy::RestartPolicy;
    use crate::sub_agent::on_host::process_group_tracker::tests::{
        TestProcessGroup, start_test_process,
    };
    use crate::utils::retry::retry;
    use std::collections::HashMap;
    use std::time::Instant;

    /// Blocking wait used only in Windows tests to verify exit-code retrieval via `ProcessHandle`.
    #[cfg(target_family = "windows")]
    impl SupervisedProcess<TestProcessGroup> {
        pub(crate) fn wait(self) -> Result<ProcessExit, spawned_process::error::CommandError> {
            let mut current = self;
            loop {
                match current.try_wait() {
                    ProcessState::Exited(exit_status) => break Ok(exit_status),
                    ProcessState::Running(running) => {
                        std::thread::sleep(POLL_INTERVAL);
                        current = running;
                    }
                }
            }
        }
    }

    impl ExecutableData {
        fn long_running() -> Self {
            cfg_select! {
                target_family = "unix" => Self::new(exec_id("test"), "sleep".to_owned()).with_args(vec!["30".to_owned()]),
                target_family = "windows" => {
                    Self::new(exec_id("test"), "ping".to_owned()).with_args(vec![
                        "-n".to_owned(),
                        "30".to_owned(),
                        "127.0.0.1".to_owned(),
                    ])
                }
            }
        }

        fn short_lived() -> Self {
            cfg_select! {
                target_family = "unix" => Self::new(exec_id("test"), "true".to_owned()),
                target_family = "windows" => {
                    Self::new(exec_id("test"), "cmd".to_owned()).with_args(vec![
                        "/C".to_owned(),
                        "exit".to_owned(),
                        "0".to_owned(),
                    ])
                },
            }
        }

        fn spawn(&self) -> (SupervisedProcess<TestProcessGroup>, u32) {
            let process = start_test_process(AgentID::AgentControl, self, None).unwrap();
            let pid = process.pid;
            (process, pid)
        }
    }

    #[test]
    fn spawned_reports_the_pid_of_the_started_command() {
        let (process, pid) = ExecutableData::long_running().spawn();

        assert_eq!(process.pid, pid);

        process.shutdown().unwrap();
    }

    #[test]
    fn spawned_is_running_until_shutdown() {
        let (process, _) = ExecutableData::long_running().spawn();

        let ProcessState::Running(process) = process.try_wait() else {
            panic!("expected process to be running immediately after spawn");
        };

        process.shutdown().unwrap();
    }

    #[test]
    fn spawned_wait_returns_the_exit_status() {
        let (process, _) = ExecutableData::short_lived().spawn();

        let exited = process.wait().unwrap();

        assert!(exited.success());
    }

    #[test]
    fn spawned_shutdown_returns_the_exit_status() {
        let (process, _) = ExecutableData::short_lived().spawn();

        let exited = process.shutdown().unwrap();

        cfg_select! {
            target_family = "unix" => assert!(!exited.success()),
            // TerminateJobObject exits processes with code 0.
            target_family = "windows" => { let _ = exited; },
        }
    }

    #[test]
    fn spawned_exits_naturally() {
        // Verifies that try_wait correctly detects a process that exits on its own.
        let (process, _) = ExecutableData::short_lived().spawn();
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut current = process;
        loop {
            match current.try_wait() {
                ProcessState::Exited(_) => return,
                ProcessState::Running(running) => {
                    assert!(Instant::now() < deadline, "process did not exit in time");
                    std::thread::sleep(POLL_INTERVAL);
                    current = running;
                }
            }
        }
    }

    /// Prints `late-output` to stdout after a short delay.
    fn delayed_output_command() -> (String, Vec<String>) {
        #[cfg(target_family = "unix")]
        let (bin, args) = ("sh", ["-c", "sleep 1; echo late-output"]);
        #[cfg(target_family = "windows")]
        let (bin, args) = (
            "powershell",
            [
                "-NoProfile",
                "-Command",
                "Start-Sleep -Seconds 1; Write-Output late-output",
            ],
        );
        (bin.to_string(), args.map(String::from).to_vec())
    }

    #[test]
    fn process_output_is_appended_to_the_existing_log_file() {
        let log_dir = tempfile::tempdir().unwrap();
        let stdout_log = log_dir.path().join(STDOUT_LOG_FILE_NAME);
        std::fs::write(&stdout_log, "previous-output\n").unwrap();
        let (bin, args) = delayed_output_command();
        let exec_data = ExecutableData {
            id: exec_id("late-writer"),
            bin,
            args,
            env: HashMap::new(),
            restart_policy: RestartPolicy::default(),
            shutdown_timeout: Default::default(),
        };

        // A supervised process holds no handle to the process or its log files, only its group.
        let _process = start_test_process(
            AgentID::AgentControl,
            &exec_data,
            Some(log_dir.path().to_path_buf()),
        )
        .unwrap();

        retry(10, Duration::from_millis(500), || {
            let content = std::fs::read_to_string(&stdout_log).map_err(|e| e.to_string())?;
            // The pre-existing content must be preserved, with the new output appended after it.
            (content.starts_with("previous-output\n") && content.contains("late-output"))
                .then_some(())
                .ok_or_else(|| format!("process output was not appended, got: {content:?}"))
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

    #[cfg(target_family = "unix")]
    mod grouped {
        use super::*;
        use crate::agent_type::runtime_config::on_host::executable::ExecId;
        use crate::sub_agent::on_host::process_group_tracker::tests::{
            CountingProcessGroup, CountingProcessGroupTracker, Leadership,
        };
        use tracing_test::traced_test;

        /// Starts the executable. The kills `start` does to clear the group are forgotten, so the
        /// tests count what happens afterwards.
        fn spawn_in_group(
            executable: &ExecutableData,
            tracker: &CountingProcessGroupTracker,
        ) -> SupervisedProcess<CountingProcessGroup> {
            let process =
                SupervisedProcess::start(tracker, &AgentID::AgentControl, executable, None)
                    .unwrap();
            tracker.reset_kills();
            process
        }

        fn wait_for_exit(process: SupervisedProcess<CountingProcessGroup>) -> ProcessExit {
            let deadline = Instant::now() + Duration::from_secs(10);
            let mut current = process;
            loop {
                match current.try_wait() {
                    ProcessState::Exited(exit_status) => break exit_status,
                    ProcessState::Running(running) => {
                        assert!(Instant::now() < deadline, "process did not exit in time");
                        std::thread::sleep(POLL_INTERVAL);
                        current = running;
                    }
                }
            }
        }

        #[test]
        fn natural_exit_kills_the_group_once() {
            let tracker = CountingProcessGroupTracker::default();
            let process = spawn_in_group(&ExecutableData::short_lived(), &tracker);

            let exit_status = wait_for_exit(process);

            assert!(exit_status.success());
            assert_eq!(tracker.kills(), 1);
        }

        #[test]
        fn shutdown_kills_the_group_once() {
            let tracker = CountingProcessGroupTracker::default();
            let process = spawn_in_group(&ExecutableData::long_running(), &tracker);

            process.shutdown().unwrap();

            assert_eq!(tracker.kills(), 1);
        }

        #[test]
        fn force_kill_kills_the_group_once() {
            let tracker = CountingProcessGroupTracker::default();
            let process = spawn_in_group(&ExecutableData::long_running(), &tracker);

            let exit_status = process.force_kill().unwrap();

            assert!(!exit_status.success());
            assert_eq!(tracker.kills(), 1);
        }

        #[test]
        fn running_process_does_not_kill_the_group() {
            let tracker = CountingProcessGroupTracker::default();
            let process = spawn_in_group(&ExecutableData::long_running(), &tracker);

            let ProcessState::Running(process) = process.try_wait() else {
                panic!("expected process to be running");
            };

            assert_eq!(tracker.kills(), 0);
            process.shutdown().unwrap();
        }

        #[test]
        fn a_failing_group_kill_does_not_change_the_exit_status() {
            let tracker = CountingProcessGroupTracker::default();
            let process = spawn_in_group(&ExecutableData::short_lived(), &tracker);
            tracker.fail_kills();

            let exit_status = wait_for_exit(process);

            assert!(exit_status.success());
            assert_eq!(tracker.kills(), 1);
        }

        /// The group a previous run left for [ExecutableData::long_running].
        fn previous_group() -> (AgentID, ExecId) {
            (AgentID::AgentControl, ExecutableData::long_running().id)
        }

        #[test]
        fn start_spawns_without_killing_when_no_group_was_left() {
            let tracker = CountingProcessGroupTracker::default();

            let process = SupervisedProcess::start(
                &tracker,
                &AgentID::AgentControl,
                &ExecutableData::long_running(),
                None,
            )
            .unwrap();

            assert_eq!(tracker.kills(), 0);
            process.shutdown().unwrap();
        }

        #[test]
        fn start_kills_the_group_left_by_a_gone_process_before_spawning() {
            let tracker = CountingProcessGroupTracker::tracking_groups(vec![previous_group()]);

            let process = SupervisedProcess::start(
                &tracker,
                &AgentID::AgentControl,
                &ExecutableData::long_running(),
                None,
            )
            .unwrap();

            assert_eq!(tracker.killed_groups(), vec![previous_group()]);
            process.shutdown().unwrap();
        }

        #[test]
        fn start_ignores_the_groups_of_other_executables() {
            let other_group = (AgentID::AgentControl, exec_id("other"));
            let tracker = CountingProcessGroupTracker::tracking_groups(vec![other_group]);

            let process = SupervisedProcess::start(
                &tracker,
                &AgentID::AgentControl,
                &ExecutableData::long_running(),
                None,
            )
            .unwrap();

            assert_eq!(tracker.kills(), 0);
            process.shutdown().unwrap();
        }

        #[test]
        fn start_does_not_spawn_when_clearing_the_group_fails() {
            let tracker = CountingProcessGroupTracker::tracking_groups(vec![previous_group()]);
            tracker.fail_kills();

            let result = SupervisedProcess::start(
                &tracker,
                &AgentID::AgentControl,
                &ExecutableData::long_running(),
                None,
            );

            // Spawning `long_running` succeeds, so an error means nothing was spawned.
            assert!(matches!(result, Err(CommandError::Tracker(_))));
        }

        #[test]
        fn start_fails_with_the_tracker_error_when_the_spawn_fails() {
            let tracker = CountingProcessGroupTracker::default();
            let executable =
                ExecutableData::new(exec_id("exec-b"), "/nonexistent/binary".to_string());

            let result =
                SupervisedProcess::start(&tracker, &AgentID::AgentControl, &executable, None);

            assert!(matches!(result, Err(CommandError::Tracker(_))));
        }

        #[test]
        fn start_spawns_a_new_process_when_adopting_fails() {
            let tracker = CountingProcessGroupTracker::with_failing_adoption(previous_group());

            let process = SupervisedProcess::start(
                &tracker,
                &AgentID::AgentControl,
                &ExecutableData::long_running(),
                None,
            )
            .unwrap();

            // The group is cleared once before spawning.
            assert_eq!(tracker.kills(), 1);
            process.shutdown().unwrap();
        }

        #[test]
        fn start_does_not_spawn_when_adopting_and_clearing_the_group_fail() {
            let tracker = CountingProcessGroupTracker::with_failing_adoption(previous_group());
            tracker.fail_kills();

            let result = SupervisedProcess::start(
                &tracker,
                &AgentID::AgentControl,
                &ExecutableData::long_running(),
                None,
            );

            // Spawning `long_running` succeeds, so an error means nothing was spawned.
            assert!(matches!(result, Err(CommandError::Tracker(_))));
        }

        #[test]
        fn start_adopts_the_process_the_group_reports() {
            let tracker = CountingProcessGroupTracker::adopting(
                vec![previous_group()],
                4242,
                Leadership::Is(true),
            );

            let process = SupervisedProcess::start(
                &tracker,
                &AgentID::AgentControl,
                &ExecutableData::long_running(),
                None,
            )
            .unwrap();

            assert_eq!(process.pid, 4242);
            assert_eq!(tracker.kills(), 0);
        }

        #[test]
        #[traced_test]
        fn start_kills_every_group_and_spawns_when_several_were_left() {
            // Both groups report a running process, so only their number prevents the adoption.
            let tracker = CountingProcessGroupTracker::adopting(
                vec![previous_group(), previous_group()],
                4242,
                Leadership::Is(true),
            );

            let process = SupervisedProcess::start(
                &tracker,
                &AgentID::AgentControl,
                &ExecutableData::long_running(),
                None,
            )
            .unwrap();

            assert_ne!(process.pid, 4242);
            assert_eq!(tracker.kills(), 2);
            assert!(logs_contain(
                "Found several process groups of the executable, killing all of them and starting a new one"
            ));
            process.shutdown().unwrap();
        }
    }
}
