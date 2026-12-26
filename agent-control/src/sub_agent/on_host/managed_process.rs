//! A process supervised by Agent Control, exposing the operations the supervisor needs.

pub mod error;
pub mod executable_data;
pub mod log_files;
pub mod restart_policy;
pub mod short_lived;

pub use crate::sub_agent::on_host::process_group_tracker::ProcessExit;

use crate::agent_control::agent_id::AgentID;
use crate::sub_agent::on_host::process_group_tracker::process_handle::ProcessHandle;
use crate::sub_agent::on_host::process_group_tracker::{
    GroupPrefix, ProcessGroupTracker, SpawnedGroup, TrackedProcessGroup,
};
use error::CommandError;
use executable_data::ExecutableData;
use log_files::std_streams;
use std::path::PathBuf;
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};
use tracing::{info, warn};

/// A process supervised by Agent Control that has not yet exited.
///
/// Invariant: the underlying OS process is alive. Transitions to an exit status via
/// [`Self::try_wait`] or [`Self::shutdown`].
pub struct SupervisedProcess<T: ProcessGroupTracker> {
    agent_id: AgentID,
    /// Tracked process group the process runs in, killed when the process ends.
    group: T::Group,
    /// The main process of the executable.
    main_process: T::MainProcess,
}

/// Result of a non-blocking liveness check of a process of type `P`, such as a
/// [`SupervisedProcess`] or a [`short_lived::ShortLivedProcess`].
pub enum ProcessState<P> {
    /// The process is still running; ownership of it is returned.
    Running(P),
    /// The process has exited.
    Exited(ProcessExit),
}

impl<T: ProcessGroupTracker> SupervisedProcess<T> {
    /// Supervises the executable: the process a previous Agent Control run left running in its
    /// group, or a new one. Its stdout/stderr are written to log files in `maybe_log_dir` when
    /// provided, and discarded otherwise.
    pub fn start(
        process_group_tracker: &T,
        agent_id: &AgentID,
        executable: &ExecutableData,
        maybe_log_dir: Option<PathBuf>,
    ) -> Result<Self, CommandError> {
        let group_prefix = GroupPrefix::new(agent_id, &executable.id);
        match Self::adopt_previous_group(
            process_group_tracker,
            &group_prefix,
            agent_id,
            executable,
        )? {
            Some(adopted) => {
                info!(%agent_id, exec_id = %executable.id, pid = %adopted.main_process.pid(), "Adopting running executable");
                Ok(adopted)
            }
            None => {
                info!(%agent_id, exec_id = %executable.id, "Spawning new executable");

                let command = Self::executable_command(executable, maybe_log_dir)?;
                // The tracker removes the new group itself when the spawn fails. The `Child` is not
                // needed once the main process is open.
                let SpawnedGroup {
                    group,
                    main_process,
                    ..
                } = process_group_tracker
                    .spawn_in_new_group(&group_prefix, command)
                    .map_err(CommandError::Tracker)?;
                Ok(Self::new(agent_id, group, main_process))
            }
        }
    }

    /// Adopts the process a previous run left in the group with the prefix `group_prefix`, to
    /// supervise it. Only a single group is adopted: nothing tells which one of several groups
    /// runs the executable. Every group that is not adopted is killed, and `None` is returned when
    /// none is.
    fn adopt_previous_group(
        process_group_tracker: &T,
        group_prefix: &GroupPrefix,
        agent_id: &AgentID,
        executable: &ExecutableData,
    ) -> Result<Option<Self>, CommandError> {
        let mut previous_groups = process_group_tracker
            .filter_tracked_groups(|prefix| prefix == group_prefix)
            .map_err(CommandError::Tracker)?;

        if previous_groups.len() > 1 {
            warn!(%agent_id, exec_id = %executable.id, groups = previous_groups.len(), "Found several process groups of the executable, killing all of them and starting a new one");
            for group in previous_groups {
                group.kill_and_remove().map_err(CommandError::Tracker)?;
            }
            return Ok(None);
        }

        if previous_groups.is_empty() {
            return Ok(None);
        }

        // Exactly one group is left.
        let group = previous_groups.remove(0);

        // An adoption error must not leave the agent down: start a new process instead.
        match Self::open_running_main_process(&group) {
            Ok(Some(main_process)) => Ok(Some(Self::new(agent_id, group, main_process))),
            Ok(None) => {
                group.kill_and_remove().map_err(CommandError::Tracker)?;
                Ok(None)
            }
            Err(err) => {
                warn!(%agent_id, exec_id = %executable.id, "Failed to adopt a running executable, starting a new one: {err}");
                group.kill_and_remove().map_err(CommandError::Tracker)?;
                Ok(None)
            }
        }
    }

    /// Opens the main process a previous run left running in `group`, to adopt it. `None` if it no
    /// longer runs.
    fn open_running_main_process(group: &T::Group) -> Result<Option<T::MainProcess>, CommandError> {
        let Some(pid) = group.running_main_pid().map_err(CommandError::Tracker)? else {
            return Ok(None);
        };
        let main_process = T::MainProcess::open(pid).map_err(CommandError::IOError)?;
        // On Windows the open handle keeps the pid from going to another process, so if the group
        // still reports it as the main process, it is the process that was checked.
        #[cfg(target_family = "windows")]
        if group.running_main_pid().map_err(CommandError::Tracker)? != Some(pid) {
            return Ok(None);
        }
        Ok(Some(main_process))
    }

    /// Supervises `main_process`, spawned by this run or adopted from a previous one, which runs in
    /// `group`.
    fn new(agent_id: &AgentID, group: T::Group, main_process: T::MainProcess) -> Self {
        Self {
            agent_id: agent_id.clone(),
            group,
            main_process,
        }
    }

    /// The command that runs `executable`, with its output going to the log files in
    /// `maybe_log_dir`.
    fn executable_command(
        executable: &ExecutableData,
        maybe_log_dir: Option<PathBuf>,
    ) -> Result<Command, CommandError> {
        let (stdout, stderr) = std_streams(&maybe_log_dir)?;
        let mut command = Command::new(&executable.bin);
        command
            .args(&executable.args)
            .envs(&executable.env)
            .stdout(stdout)
            .stderr(stderr);
        Ok(command)
    }

    /// Non-blocking check of whether the process has exited. Once it has, the group is killed
    /// with whatever the process left in it.
    pub fn try_wait(self) -> ProcessState<Self> {
        match self.main_process.try_wait(&self.group) {
            Ok(None) => ProcessState::Running(self),
            Ok(Some(exit)) => {
                // Killed while the main process is still held: on Unix the process was just
                // reaped, so it is no longer a zombie member of the group, and on Windows its pid
                // cannot be reused by a process left in the group, which would be adopted as the
                // main one.
                if let Err(err) = self.group.kill_and_remove() {
                    warn!(agent_id = %self.agent_id, "Failed to kill the process group after the executable exited: {err}");
                }
                ProcessState::Exited(exit)
            }
            // A failed check evaluates to considering the process to be still running, a safer
            // outcome than risking having orphan processes around treated as stopped, incurring
            // in re-spawn, double-handling, resource leaks and other problems that are hard to
            // troubleshoot.
            Err(err) => {
                warn!(agent_id = %self.agent_id, pid = %self.main_process.pid(), "Failed to check whether the executable exited, treating it as running: {err}");
                ProcessState::Running(self)
            }
        }
    }

    /// Stops the process: it is asked to exit and killed, together with everything it spawned, if
    /// it is still running after `shutdown_timeout`. With a zero `shutdown_timeout`, or where
    /// processes cannot be asked to, as on Windows, it is killed right away.
    pub fn shutdown(self, shutdown_timeout: Duration) -> Result<ProcessExit, CommandError> {
        self.main_process
            .stop_with_group(self.group, shutdown_timeout)
            .map_err(CommandError::Tracker)
    }

    /// Checks the process every `poll_interval` until it exits or `timeout` runs out. A process
    /// still running once the time is out is returned as it is, for the caller to decide.
    fn wait_for_exit(self, timeout: Duration, poll_interval: Duration) -> ProcessState<Self> {
        let deadline = Instant::now() + timeout;
        let mut current = self;
        loop {
            match current.try_wait() {
                ProcessState::Exited(exit_status) => return ProcessState::Exited(exit_status),
                ProcessState::Running(running) => {
                    if Instant::now() >= deadline {
                        return ProcessState::Running(running);
                    }
                    thread::sleep(poll_interval);
                    current = running;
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
    use crate::sub_agent::on_host::managed_process::executable_data::ExecutableData;
    use crate::sub_agent::on_host::managed_process::restart_policy::RestartPolicy;
    use crate::sub_agent::on_host::process_group_tracker::tests::{
        CountingProcessGroupTracker, TestProcessGroupTracker, start_test_process,
    };
    use crate::utils::retry::retry;
    use std::collections::HashMap;

    /// How long the tests give a process to exit once asked to, before killing it.
    const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(10);

    /// How often the tests check whether a process exited.
    const POLL_INTERVAL: Duration = Duration::from_millis(100);

    /// Waits for the process to exit, failing the test if it is still running after 10 seconds.
    pub(super) fn wait_for_exit_in_tests<T: ProcessGroupTracker>(
        process: SupervisedProcess<T>,
    ) -> ProcessExit {
        match process.wait_for_exit(Duration::from_secs(10), POLL_INTERVAL) {
            ProcessState::Exited(exit_status) => exit_status,
            ProcessState::Running(_) => panic!("process did not exit in time"),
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

        fn spawn(&self) -> (SupervisedProcess<TestProcessGroupTracker>, u32) {
            let process = start_test_process(AgentID::AgentControl, self, None).unwrap();
            let pid = u32::from(process.main_process.pid());
            (process, pid)
        }
    }

    #[test]
    fn spawned_reports_the_pid_of_the_started_command() {
        let (process, pid) = ExecutableData::long_running().spawn();

        assert_eq!(u32::from(process.main_process.pid()), pid);

        process.shutdown(SHUTDOWN_TIMEOUT).unwrap();
    }

    #[test]
    fn spawned_is_running_until_shutdown() {
        let (process, _) = ExecutableData::long_running().spawn();

        let ProcessState::Running(process) = process.try_wait() else {
            panic!("expected process to be running immediately after spawn");
        };

        process.shutdown(SHUTDOWN_TIMEOUT).unwrap();
    }

    #[test]
    fn spawned_wait_returns_the_exit_status() {
        let (process, _) = ExecutableData::short_lived().spawn();

        let exited = wait_for_exit_in_tests(process);

        assert!(exited.success());
    }

    #[test]
    fn spawned_shutdown_returns_the_exit_status() {
        let (process, _) = ExecutableData::short_lived().spawn();

        let exited = process.shutdown(SHUTDOWN_TIMEOUT).unwrap();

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

        wait_for_exit_in_tests(process);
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

    /// Starts the executable. The kills `start` does to clear the group are forgotten, so the
    /// tests count what happens afterwards.
    fn spawn_in_group(
        executable: &ExecutableData,
        tracker: &CountingProcessGroupTracker,
    ) -> SupervisedProcess<CountingProcessGroupTracker> {
        let process =
            SupervisedProcess::start(tracker, &AgentID::AgentControl, executable, None).unwrap();
        tracker.reset_kills();
        process
    }

    #[test]
    fn natural_exit_kills_the_group_once() {
        let tracker = CountingProcessGroupTracker::default();
        let process = spawn_in_group(&ExecutableData::short_lived(), &tracker);

        let exit_status = wait_for_exit_in_tests(process);

        assert!(exit_status.success());
        assert_eq!(tracker.kills(), 1);
    }

    #[test]
    fn a_failing_group_kill_does_not_change_the_exit_status() {
        let tracker = CountingProcessGroupTracker::default();
        let process = spawn_in_group(&ExecutableData::short_lived(), &tracker);
        tracker.fail_kills();

        let exit_status = wait_for_exit_in_tests(process);

        assert!(exit_status.success());
        assert_eq!(tracker.kills(), 1);
    }

    #[cfg(target_family = "unix")]
    mod grouped {
        use super::*;
        use crate::agent_type::runtime_config::on_host::executable::ExecId;
        use crate::sub_agent::on_host::process_group_tracker::tests::{
            TestMainProcess, start_process_that_is_not_our_child, wait_until_gone,
        };
        use nix::sys::signal::{Signal, kill};
        use nix::unistd::{Pid, getpgid};
        use std::process::Command;
        use tracing_test::traced_test;

        fn spawn(bin: &str, args: &[&str]) -> SupervisedProcess<TestProcessGroupTracker> {
            let executable = ExecutableData::new(exec_id("test"), bin.to_string())
                .with_args(args.iter().map(|arg| arg.to_string()).collect());
            start_test_process(AgentID::AgentControl, &executable, None).unwrap()
        }

        /// Supervises the process the group reports as `main_process`, which must run.
        fn adopt(
            main_process: TestMainProcess,
        ) -> (
            CountingProcessGroupTracker,
            SupervisedProcess<CountingProcessGroupTracker>,
        ) {
            let tracker = CountingProcessGroupTracker::adopting(
                vec![(AgentID::AgentControl, exec_id("test"))],
                main_process,
            );
            let process = SupervisedProcess::start(
                &tracker,
                &AgentID::AgentControl,
                &ExecutableData::new(exec_id("test"), "sleep".to_string()),
                None,
            )
            .unwrap();
            (tracker, process)
        }

        #[test]
        fn spawned_process_leads_its_own_process_group() {
            let process = spawn("sleep", &["5"]);
            let pid = Pid::from(process.main_process.pid());

            // Stopping the process signals `-pid`, which is only the child's group (and not Agent
            // Control's own) if the child is a group leader distinct from this process.
            assert_eq!(getpgid(Some(pid)).unwrap(), pid);
            assert_ne!(getpgid(Some(pid)).unwrap(), getpgid(None).unwrap());

            process.shutdown(Duration::ZERO).unwrap();
        }

        #[test]
        fn force_kill_kills_the_descendants_of_the_process() {
            let dir = tempfile::tempdir().unwrap();
            let pid_file = dir.path().join("descendant.pid");
            let script = format!("sleep 30 & echo $! > {}; wait", pid_file.display());
            let process = spawn("sh", &["-c", &script]);
            let descendant: u32 = retry(50, Duration::from_millis(100), || {
                std::fs::read_to_string(&pid_file)
                    .ok()
                    .and_then(|pid| pid.trim().parse().ok())
                    .ok_or("the descendant did not start")
            })
            .unwrap();

            process.shutdown(Duration::ZERO).unwrap();

            wait_until_gone(descendant);
        }

        #[test]
        fn force_kill_signals_the_process_when_it_does_not_lead_a_process_group() {
            // Without job control the background `sleep` stays in the process group of its parent
            // shell, so no group has its pid and only a signal to the pid can reach it.
            let output = Command::new("sh")
                .args(["-c", "sleep 30 >/dev/null 2>&1 & echo $!"])
                .output()
                .unwrap();
            let pid: u32 = String::from_utf8(output.stdout)
                .unwrap()
                .trim()
                .parse()
                .unwrap();
            let pid_t = Pid::from_raw(pid as i32);
            assert_ne!(getpgid(Some(pid_t)).unwrap(), pid_t);
            let (_tracker, process) = adopt(TestMainProcess::Runs(pid));

            process.shutdown(Duration::ZERO).unwrap();

            wait_until_gone(pid);
        }

        #[test]
        fn adopted_process_stays_running_while_the_group_reports_it_as_the_main_process() {
            let pid = start_process_that_is_not_our_child();
            let (tracker, process) = adopt(TestMainProcess::Runs(pid));

            let state = process.try_wait();

            assert!(matches!(state, ProcessState::Running(_)));
            assert_eq!(tracker.kills(), 0);
            kill(Pid::from_raw(pid as i32), Signal::SIGKILL).unwrap();
        }

        #[test]
        fn adopted_process_stays_running_when_the_main_process_lookup_fails() {
            let pid = start_process_that_is_not_our_child();
            let (tracker, process) = adopt(TestMainProcess::Runs(pid));
            tracker.set_main_process(TestMainProcess::Fails);

            let state = process.try_wait();

            assert!(matches!(state, ProcessState::Running(_)));
            assert_eq!(tracker.kills(), 0);
            kill(Pid::from_raw(pid as i32), Signal::SIGKILL).unwrap();
        }

        #[test]
        fn adopted_process_exits_with_unknown_status_when_the_main_process_is_gone() {
            let pid = start_process_that_is_not_our_child();
            let (tracker, process) = adopt(TestMainProcess::Runs(pid));
            tracker.set_main_process(TestMainProcess::Gone);

            let state = process.try_wait();

            assert!(matches!(state, ProcessState::Exited(ProcessExit::Unknown)));
            assert_eq!(tracker.kills(), 1);
            kill(Pid::from_raw(pid as i32), Signal::SIGKILL).unwrap();
        }

        #[test]
        fn shutting_down_an_adopted_process_terminates_it_and_removes_the_group() {
            let pid = start_process_that_is_not_our_child();
            let (tracker, process) = adopt(TestMainProcess::RunsWhileExists(pid));

            let exit = process.shutdown(Duration::from_millis(200)).unwrap();

            assert_eq!(exit, ProcessExit::Unknown);
            wait_until_gone(pid);
            assert_eq!(tracker.kills(), 1);
        }

        #[test]
        fn shutdown_kills_the_group_once() {
            let tracker = CountingProcessGroupTracker::default();
            let process = spawn_in_group(&ExecutableData::long_running(), &tracker);

            process.shutdown(SHUTDOWN_TIMEOUT).unwrap();

            assert_eq!(tracker.kills(), 1);
        }

        #[test]
        fn force_kill_kills_the_group_once() {
            let tracker = CountingProcessGroupTracker::default();
            let process = spawn_in_group(&ExecutableData::long_running(), &tracker);

            let exit_status = process.shutdown(Duration::ZERO).unwrap();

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
            process.shutdown(SHUTDOWN_TIMEOUT).unwrap();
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
            process.shutdown(SHUTDOWN_TIMEOUT).unwrap();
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
            process.shutdown(SHUTDOWN_TIMEOUT).unwrap();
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
            process.shutdown(SHUTDOWN_TIMEOUT).unwrap();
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
            process.shutdown(SHUTDOWN_TIMEOUT).unwrap();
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
                TestMainProcess::Runs(4242),
            );

            let process = SupervisedProcess::start(
                &tracker,
                &AgentID::AgentControl,
                &ExecutableData::long_running(),
                None,
            )
            .unwrap();

            assert_eq!(u32::from(process.main_process.pid()), 4242);
            assert_eq!(tracker.kills(), 0);
        }

        #[test]
        #[traced_test]
        fn start_kills_every_group_and_spawns_when_several_were_left() {
            // Both groups report a running process, so only their number prevents the adoption.
            let tracker = CountingProcessGroupTracker::adopting(
                vec![previous_group(), previous_group()],
                TestMainProcess::Runs(4242),
            );

            let process = SupervisedProcess::start(
                &tracker,
                &AgentID::AgentControl,
                &ExecutableData::long_running(),
                None,
            )
            .unwrap();

            assert_ne!(u32::from(process.main_process.pid()), 4242);
            assert_eq!(tracker.kills(), 2);
            assert!(logs_contain(
                "Found several process groups of the executable, killing all of them and starting a new one"
            ));
            process.shutdown(SHUTDOWN_TIMEOUT).unwrap();
        }
    }

    #[cfg(target_family = "windows")]
    mod windows {
        use super::*;
        use crate::sub_agent::on_host::process_group_tracker::tests::TestMainProcess;
        use std::process::Command;

        #[test]
        fn adopted_process_reports_its_exit_status() {
            let mut left_running = Command::new("ping")
                .args(["-n", "30", "127.0.0.1"])
                .spawn()
                .unwrap();
            let tracker = CountingProcessGroupTracker::adopting(
                vec![(AgentID::AgentControl, exec_id("test"))],
                TestMainProcess::Runs(left_running.id()),
            );
            let executable = ExecutableData::new(exec_id("test"), "ping".to_string());
            let process =
                SupervisedProcess::start(&tracker, &AgentID::AgentControl, &executable, None)
                    .unwrap();
            assert_eq!(u32::from(process.main_process.pid()), left_running.id());

            // Terminated with exit code 1.
            left_running.kill().unwrap();
            let exit = wait_for_exit_in_tests(process);
            let _ = left_running.wait();

            assert_eq!(exit.code(), Some(1));
            assert_eq!(tracker.kills(), 1);
        }

        #[test]
        fn start_spawns_a_new_process_when_the_adopted_process_is_gone() {
            // The pid of an exited process can be given to a new one right away, so a pid far
            // beyond the ones Windows hands out, which no process can have, stands for it.
            let tracker = CountingProcessGroupTracker::adopting(
                vec![(AgentID::AgentControl, exec_id("test"))],
                TestMainProcess::Runs(u32::MAX - 3),
            );

            // It exits on its own: the groups of the tracker count their kills but kill nothing,
            // and only the Job Object kills a process on Windows.
            let process = SupervisedProcess::start(
                &tracker,
                &AgentID::AgentControl,
                &ExecutableData::short_lived(),
                None,
            )
            .unwrap();

            // The group of the gone process is killed once before spawning.
            assert_eq!(tracker.kills(), 1);
            assert_ne!(u32::from(process.main_process.pid()), u32::MAX - 3);
            wait_for_exit_in_tests(process);
        }
    }
}
