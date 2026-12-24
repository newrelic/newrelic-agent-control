//! What Agent Control runs for a sub-agent: the declared executables, their log files and restart
//! policy, and how a process is started for one of them.

pub mod error;
pub mod executable_data;
pub mod log_files;
pub mod restart_policy;

use crate::agent_control::agent_id::AgentID;
use crate::sub_agent::on_host::process_group_tracker::{
    GroupPrefix, ProcessGroupTracker, SpawnedProcess, adopt_previous_process,
};
use error::CommandError;
use executable_data::ExecutableData;
use log_files::std_streams;
use std::path::PathBuf;
use std::process::Command;
use tracing::info;

/// Starts the executable: the process a previous Agent Control run left running in its group, or
/// a new one. Its stdout/stderr are written to log files in `maybe_log_dir` when provided, and
/// discarded otherwise.
pub fn start<T: ProcessGroupTracker>(
    process_group_tracker: &T,
    agent_id: &AgentID,
    executable: &ExecutableData,
    maybe_log_dir: Option<PathBuf>,
) -> Result<T::Process, CommandError> {
    let group_prefix = GroupPrefix::new(agent_id, &executable.id);
    let adopted = adopt_previous_process(process_group_tracker, &group_prefix)
        .map_err(CommandError::Tracker)?;
    if let Some(process) = adopted {
        info!(%agent_id, exec_id = %executable.id, "Adopting running executable");
        return Ok(process);
    }

    info!(%agent_id, exec_id = %executable.id, "Spawning new executable");
    let (stdout, stderr) = std_streams(&maybe_log_dir)?;
    let mut command = Command::new(&executable.bin);
    command
        .args(&executable.args)
        .envs(&executable.env)
        .stdout(stdout)
        .stderr(stderr);
    // The tracker removes the new group itself when the spawn fails. The `Child` is not needed
    // once the main process is held.
    let SpawnedProcess { process, .. } = process_group_tracker
        .spawn_in_new_group(&group_prefix, command)
        .map_err(CommandError::Tracker)?;
    Ok(process)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_control::agent_id::AgentID;
    use crate::agent_control::defaults::STDOUT_LOG_FILE_NAME;
    use crate::agent_type::runtime_config::on_host::executable::tests::exec_id;
    use crate::sub_agent::on_host::executable::executable_data::ExecutableData;
    use crate::sub_agent::on_host::executable::restart_policy::RestartPolicy;
    use crate::sub_agent::on_host::process_group_tracker::TrackedProcess;
    use crate::sub_agent::on_host::process_group_tracker::tests::{
        CountingProcessGroupTracker, TestTrackedProcess, assert_running, start_test_process,
        wait_for_exit,
    };
    use crate::utils::retry::retry;
    use std::collections::HashMap;
    use std::time::Duration;

    /// How long the tests give a process to exit once asked to, before killing it.
    const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(10);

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

        fn spawn(&self) -> (TestTrackedProcess, u32) {
            let process = start_test_process(AgentID::AgentControl, self, None).unwrap();
            let pid = u32::from(process.pid());
            (process, pid)
        }
    }

    #[test]
    fn started_process_reports_the_pid_of_the_command() {
        let (process, pid) = ExecutableData::long_running().spawn();

        assert_eq!(u32::from(process.pid()), pid);

        process.stop(SHUTDOWN_TIMEOUT).unwrap();
    }

    #[test]
    fn started_process_is_running_until_stopped() {
        let (process, _) = ExecutableData::long_running().spawn();

        let process = assert_running(process);

        process.stop(SHUTDOWN_TIMEOUT).unwrap();
    }

    #[test]
    fn started_process_reports_its_exit_status() {
        let (process, _) = ExecutableData::short_lived().spawn();

        let exited = wait_for_exit(process);

        assert!(exited.success());
    }

    #[test]
    fn stopping_a_started_process_returns_its_exit_status() {
        let (process, _) = ExecutableData::short_lived().spawn();

        let exited = process.stop(SHUTDOWN_TIMEOUT).unwrap();

        cfg_select! {
            target_family = "unix" => assert!(!exited.success()),
            // TerminateJobObject exits processes with code 0.
            target_family = "windows" => { let _ = exited; },
        }
    }

    #[test]
    fn started_process_that_exits_on_its_own_is_detected() {
        // Verifies that try_wait correctly detects a process that exits on its own.
        let (process, _) = ExecutableData::short_lived().spawn();

        wait_for_exit(process);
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

        // The tracked process keeps no handle to the log files: the command writes to them itself.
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

    #[cfg(target_family = "unix")]
    mod grouped {
        use super::*;
        use crate::agent_type::runtime_config::on_host::executable::ExecId;
        use crate::sub_agent::on_host::process_group_tracker::tests::TestMainProcess;
        use tracing_test::traced_test;

        /// The group a previous run left for [ExecutableData::long_running].
        fn previous_group() -> (AgentID, ExecId) {
            (AgentID::AgentControl, ExecutableData::long_running().id)
        }

        #[test]
        fn start_spawns_without_killing_when_no_group_was_left() {
            let tracker = CountingProcessGroupTracker::default();

            let process = start(
                &tracker,
                &AgentID::AgentControl,
                &ExecutableData::long_running(),
                None,
            )
            .unwrap();

            assert_eq!(tracker.kills(), 0);
            process.stop(SHUTDOWN_TIMEOUT).unwrap();
        }

        #[test]
        fn start_kills_the_group_left_by_a_gone_process_before_spawning() {
            let tracker = CountingProcessGroupTracker::tracking_groups(vec![previous_group()]);

            let process = start(
                &tracker,
                &AgentID::AgentControl,
                &ExecutableData::long_running(),
                None,
            )
            .unwrap();

            assert_eq!(tracker.killed_groups(), vec![previous_group()]);
            process.stop(SHUTDOWN_TIMEOUT).unwrap();
        }

        #[test]
        fn start_ignores_the_groups_of_other_executables() {
            let other_group = (AgentID::AgentControl, exec_id("other"));
            let tracker = CountingProcessGroupTracker::tracking_groups(vec![other_group]);

            let process = start(
                &tracker,
                &AgentID::AgentControl,
                &ExecutableData::long_running(),
                None,
            )
            .unwrap();

            assert_eq!(tracker.kills(), 0);
            process.stop(SHUTDOWN_TIMEOUT).unwrap();
        }

        #[test]
        fn start_does_not_spawn_when_clearing_the_group_fails() {
            let tracker = CountingProcessGroupTracker::tracking_groups(vec![previous_group()]);
            tracker.fail_kills();

            let result = start(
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

            let result = start(&tracker, &AgentID::AgentControl, &executable, None);

            assert!(matches!(result, Err(CommandError::Tracker(_))));
        }

        #[test]
        fn start_spawns_a_new_process_when_adopting_fails() {
            let tracker = CountingProcessGroupTracker::with_failing_adoption(previous_group());

            let process = start(
                &tracker,
                &AgentID::AgentControl,
                &ExecutableData::long_running(),
                None,
            )
            .unwrap();

            // The group is cleared once before spawning.
            assert_eq!(tracker.kills(), 1);
            process.stop(SHUTDOWN_TIMEOUT).unwrap();
        }

        #[test]
        fn start_does_not_spawn_when_adopting_and_clearing_the_group_fail() {
            let tracker = CountingProcessGroupTracker::with_failing_adoption(previous_group());
            tracker.fail_kills();

            let result = start(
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

            let process = start(
                &tracker,
                &AgentID::AgentControl,
                &ExecutableData::long_running(),
                None,
            )
            .unwrap();

            assert_eq!(u32::from(process.pid()), 4242);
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

            let process = start(
                &tracker,
                &AgentID::AgentControl,
                &ExecutableData::long_running(),
                None,
            )
            .unwrap();

            assert_ne!(u32::from(process.pid()), 4242);
            assert_eq!(tracker.kills(), 2);
            assert!(logs_contain(
                "Found several process groups of the executable, killing all of them and starting a new one"
            ));
            process.stop(SHUTDOWN_TIMEOUT).unwrap();
        }
    }

    #[cfg(target_family = "windows")]
    mod windows {
        use super::*;
        use crate::sub_agent::on_host::process_group_tracker::tests::TestMainProcess;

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
            let process = start(
                &tracker,
                &AgentID::AgentControl,
                &ExecutableData::short_lived(),
                None,
            )
            .unwrap();

            // The group of the gone process is killed once before spawning.
            assert_eq!(tracker.kills(), 1);
            assert_ne!(u32::from(process.pid()), u32::MAX - 3);
            wait_for_exit(process);
        }
    }
}
