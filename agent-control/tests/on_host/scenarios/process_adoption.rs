//! Scenarios of what happens to the processes of the sub-agents when Agent Control stops and starts
//! again, which the experimental `--experimental-detach-sub-agents-on-stop` flag changes.
//!
//! The default behavior (sub-agent processes are terminated when Agent Control stops) is covered by
//! `no_orphan_processes`.
//!
//! On Linux the flag keeps the processes of each executable in a cgroup, and a new Agent Control
//! adopts the processes the previous one left running. On Windows the Job Objects do not kill them
//! on close, and a new Agent Control starts new processes next to them. The scenarios of the flag
//! are ignored, as they need a delegated cgroup on Unix. Run them, together with the ones of the
//! `cgroups` module, with `make -C agent-control test/onhost/detached-processes/integration`: on
//! Linux it wraps the test binary in a delegated scope and on Windows it needs nothing. They
//! deliberately avoid the `_as_root` suffix: the root test job has no delegated scope and writing
//! cgroups there can confuse systemd.

use crate::common::agent_control::{
    StartedAgentControl, start_agent_control_detaching_sub_agents_on_stop,
};
use crate::common::base_paths::TempBasePaths;
use crate::common::process_finder::{find_processes_by_pattern, kill_processes};
use crate::common::remote_config_status::check_latest_remote_config_status_is_expected;
use crate::common::retry::{retry, retry_never};
use crate::common::runtime::tokio_runtime;
use crate::common::util::unique_agent_id;
#[cfg(target_family = "unix")]
use crate::on_host::tools::config::create_remote_config;
use crate::on_host::tools::config::{OnHostAgentControlConfigBuilder, create_local_config};
use crate::on_host::tools::custom_agent_type::OnHostCustomAgentTypeBuilder;
use crate::on_host::tools::instance_id::get_instance_id;
#[cfg(target_family = "unix")]
use cgroup_tracker::CgroupTracker;
use fake_opamp_server::FakeServer;
use newrelic_agent_control::agent_control::agent_id::AgentID;
use newrelic_agent_control::agent_control::run::on_host::AGENT_CONTROL_MODE_ON_HOST;
use opamp_client::opamp::proto::RemoteConfigStatuses;
#[cfg(target_family = "unix")]
use std::fs;
use std::time::Duration;
#[cfg(target_family = "unix")]
use tempfile::TempDir;

const VARIABLES_YAML: &str = r#"
used_variable:
  description: "variable the executables run with"
  type: "string"
  required: false
  default: "default"
unused_variable:
  description: "variable no executable uses"
  type: "string"
  required: false
  default: "default"
"#;

const DEFAULT_AGENT_TYPE: &str = "newrelic/com.newrelic.custom_agent:0.1.0";

const DEFAULT_LOCAL_CONFIG: &str = "used_variable: value\nunused_variable: one";

const RESTART_POLICY_YAML: &str =
    "    backoff_strategy:\n      type: fixed\n      max_retries: 2\n      backoff_delay: 0s\n";

/// How long the processes of the scenarios sleep: they run until a test stops them.
const SLEEP_SECONDS: u32 = 3600;

/// The id and marker of the executables that tests do not name.
const DEFAULT_EXECUTABLE: &str = "executable";

/// An executable of the sub-agent. The processes get the agent id and a marker as arguments, which
/// is what the tests look for among the running processes: the agent id is different for every
/// test, so tests running in parallel do not see each other's processes.
struct Executable {
    id: &'static str,
    marker: String,
    /// The shell script of the process, which starts the script of a child where it says `{child}`.
    #[cfg(target_family = "unix")]
    script: String,
}

impl Executable {
    /// A single `sleep` process.
    fn sleeping() -> Self {
        Self {
            id: DEFAULT_EXECUTABLE,
            marker: DEFAULT_EXECUTABLE.to_string(),
            #[cfg(target_family = "unix")]
            script: format!("sleep {SLEEP_SECONDS}"),
        }
    }

    /// A `sleep` process that ignores the graceful stop signal, so only the kill stops it.
    #[cfg(target_family = "unix")]
    fn ignoring_sigterm() -> Self {
        Self {
            script: format!("trap '' TERM\nsleep {SLEEP_SECONDS}"),
            ..Self::sleeping()
        }
    }

    /// A `sleep` process that started another `sleep` as its child.
    #[cfg(target_family = "unix")]
    fn with_child() -> Self {
        Self {
            script: format!("sh {{child}} \"$1\" \"child-$2\" &\nsleep {SLEEP_SECONDS}"),
            ..Self::sleeping()
        }
    }

    /// Exits by itself after three seconds, leaving a `sleep` that outlives it in a session of its
    /// own.
    #[cfg(target_family = "unix")]
    fn exiting_with_detached_child() -> Self {
        Self {
            script: "setsid sh {child} \"$1\" \"child-$2\" &\nsleep 3".to_string(),
            ..Self::sleeping()
        }
    }

    /// Gives the executable an id of its own, for scenarios with several executables.
    #[cfg(target_family = "unix")]
    fn named(self, id: &'static str) -> Self {
        Self {
            id,
            marker: id.to_string(),
            ..self
        }
    }

    /// Changes what the tests look for, for a new definition of the same executable.
    #[cfg(target_family = "unix")]
    fn marked(self, marker: &str) -> Self {
        Self {
            marker: marker.to_string(),
            ..self
        }
    }
}

/// An Agent Control with the experimental flag running one sub-agent, which can be stopped and
/// started again.
struct Scenario {
    agent_control: Option<StartedAgentControl>,
    agent_id: String,
    /// A second sub-agent with the same executables, which tests never remove.
    other_agent_id: Option<String>,
    agent_type: String,
    dirs: TempBasePaths,
    opamp_server: FakeServer,
    #[cfg(target_family = "unix")]
    scripts: TempDir,
    exec_ids: Vec<&'static str>,
    markers: Vec<String>,
}

impl Scenario {
    /// The scenario with Agent Control not running yet, see [`Self::start_agent_control`].
    fn new(executables: &[Executable]) -> Self {
        Self::build(executables, None)
    }

    /// The scenario of [`Self::new`] with a second sub-agent, see [`Self::other_pattern`].
    fn with_other_agent(executables: &[Executable]) -> Self {
        Self::build(executables, Some(unique_agent_id()))
    }

    fn build(executables: &[Executable], other_agent_id: Option<String>) -> Self {
        let mut scenario = Self {
            agent_control: None,
            agent_id: unique_agent_id(),
            other_agent_id,
            agent_type: DEFAULT_AGENT_TYPE.to_string(),
            dirs: TempBasePaths::default(),
            opamp_server: FakeServer::start(tokio_runtime().handle()),
            #[cfg(target_family = "unix")]
            scripts: TempDir::new().unwrap(),
            exec_ids: Vec::new(),
            markers: Vec::new(),
        };
        scenario.configure(executables);
        scenario
    }

    /// Finds the process of the executable with the marker, or its main process if it starts others.
    fn pattern_of(&self, marker: &str) -> String {
        format!("{} {marker}", self.agent_id)
    }

    /// Finds the process of the executable that tests do not name.
    fn pattern(&self) -> String {
        self.pattern_of(DEFAULT_EXECUTABLE)
    }

    /// Finds the process of the executable that tests do not name, of the second sub-agent.
    fn other_pattern(&self) -> String {
        let other_agent_id = self.other_agent_id.as_ref().expect("no second sub-agent");
        format!("{other_agent_id} {DEFAULT_EXECUTABLE}")
    }

    /// Finds the process the executable that tests do not name started as a child of its main
    /// process.
    #[cfg(target_family = "unix")]
    fn child_pattern(&self) -> String {
        self.pattern_of(&format!("child-{DEFAULT_EXECUTABLE}"))
    }

    /// Replaces the executables of the sub-agent, which take effect when Agent Control starts.
    fn configure(&mut self, executables: &[Executable]) {
        let executables_yaml: String = executables
            .iter()
            .map(|executable| self.executable_yaml(executable))
            .collect();
        self.agent_type = OnHostCustomAgentTypeBuilder::empty()
            .with_agent_type_id(&self.agent_type)
            .with_variables(VARIABLES_YAML)
            .with_executables(Some(&executables_yaml))
            .write(self.dirs.local_dir());
        let mut config = OnHostAgentControlConfigBuilder::new(
            self.opamp_server.endpoint(),
            self.opamp_server.jwks_endpoint(),
        )
        .with_agent(&self.agent_id, &self.agent_type);
        create_local_config(
            self.agent_id.clone(),
            DEFAULT_LOCAL_CONFIG.to_string(),
            self.dirs.local_dir(),
        );
        if let Some(other_agent_id) = &self.other_agent_id {
            config = config.with_agent(other_agent_id, &self.agent_type);
            create_local_config(
                other_agent_id.clone(),
                DEFAULT_LOCAL_CONFIG.to_string(),
                self.dirs.local_dir(),
            );
        }
        config.write(self.dirs.local_dir());
        for executable in executables {
            self.exec_ids.push(executable.id);
            self.markers.push(executable.marker.clone());
            self.markers.push(format!("child-{}", executable.marker));
        }
    }

    fn executable_yaml(&self, executable: &Executable) -> String {
        let (path, args) = self.command_of(executable);
        let args: String = args
            .iter()
            .map(|arg| format!("    - \"{arg}\"\n"))
            .collect();
        let args = format!("{args}    - \"${{nr-var:used_variable}}\"\n");
        format!(
            "- id: {}\n  path: {path}\n  args:\n{args}  restart_policy:\n{RESTART_POLICY_YAML}",
            executable.id
        )
    }

    /// The command that runs the executable, with the agent id and the marker as arguments.
    #[cfg(target_family = "unix")]
    fn command_of(&self, executable: &Executable) -> (&'static str, Vec<String>) {
        let child_path = self
            .scripts
            .path()
            .join(format!("{}-child.sh", executable.id));
        fs::write(&child_path, format!("sleep {SLEEP_SECONDS}")).unwrap();
        let script_path = self.scripts.path().join(format!("{}.sh", executable.id));
        let script = executable
            .script
            .replace("{child}", &child_path.display().to_string());
        fs::write(&script_path, script).unwrap();
        (
            "sh",
            vec![
                script_path.display().to_string(),
                "${nr-sub:agent_id}".to_string(),
                executable.marker.clone(),
            ],
        )
    }

    #[cfg(target_family = "windows")]
    fn command_of(&self, executable: &Executable) -> (&'static str, Vec<String>) {
        (
            "powershell",
            vec![
                "-Command".to_string(),
                format!(
                    "Start-Sleep -Seconds {SLEEP_SECONDS} # ${{nr-sub:agent_id}} {}",
                    executable.marker
                ),
            ],
        )
    }

    fn start_agent_control(&mut self) {
        self.agent_control = Some(start_agent_control_detaching_sub_agents_on_stop(
            self.dirs.base_paths(),
            AGENT_CONTROL_MODE_ON_HOST,
        ));
    }

    fn stop_agent_control(&mut self) {
        drop(self.agent_control.take());
    }

    fn restart_agent_control(&mut self) {
        self.stop_agent_control();
        self.start_agent_control();
    }

    #[cfg(target_family = "unix")]
    fn change_agent_type(&mut self, agent_type_id: &str, executables: &[Executable]) {
        self.agent_type = agent_type_id.to_string();
        self.configure(executables);
    }

    #[cfg(target_family = "unix")]
    fn change_local_config(&self, config: &str) {
        create_local_config(
            self.agent_id.clone(),
            config.to_string(),
            self.dirs.local_dir(),
        );
    }

    #[cfg(target_family = "unix")]
    fn store_remote_config(&self, values: &str) {
        let values: String = values.lines().map(|line| format!("  {line}\n")).collect();
        create_remote_config(
            self.agent_id.clone(),
            // The hash here is the one computed by fleet.
            // We don't care about it in these tests, so we use a placeholder value.
            format!("config:\n{values}hash: hash-test\nstate: applied\n"),
            self.dirs.remote_dir(),
        );
    }

    /// Removes the sub-agent from the local config, as when it is removed while Agent Control is
    /// stopped. The second sub-agent stays.
    fn remove_sub_agent_from_local_config(&self) {
        let mut config = OnHostAgentControlConfigBuilder::new(
            self.opamp_server.endpoint(),
            self.opamp_server.jwks_endpoint(),
        );
        if let Some(other_agent_id) = &self.other_agent_id {
            config = config.with_agent(other_agent_id, &self.agent_type);
        }
        config.write(self.dirs.local_dir());
    }

    /// Removes the sub-agent through a remote config and waits for it to be applied.
    fn remove_sub_agent(&mut self) {
        let ac_instance_id = get_instance_id(&AgentID::AgentControl, self.dirs.base_paths());
        self.opamp_server
            .set_config_response(ac_instance_id.clone(), "agents: {}");
        retry(60, Duration::from_secs(1), || {
            check_latest_remote_config_status_is_expected(
                &self.opamp_server,
                &ac_instance_id,
                RemoteConfigStatuses::Applied as i32,
            )
        });
    }
}

impl Drop for Scenario {
    /// Agent Control leaves the processes running when it detaches, so they are killed here.
    fn drop(&mut self) {
        self.stop_agent_control();
        let mut agent_ids = vec![&self.agent_id];
        if let Some(other_agent_id) = &self.other_agent_id {
            agent_ids.push(other_agent_id);
        }
        for agent_id in agent_ids {
            for marker in &self.markers {
                kill_processes(&find_processes_by_pattern(&format!("{agent_id} {marker}")));
            }
            #[cfg(target_family = "unix")]
            if let Ok(tracker) = CgroupTracker::detect()
                && let Ok(cgroups) = tracker.list()
            {
                // The name of the cgroups holds the hash of the config, which changes depending on the scenario.
                let prefixes: Vec<String> = self
                    .exec_ids
                    .iter()
                    .map(|exec_id| format!("{agent_id}_{exec_id}_"))
                    .collect();
                for (name, pid) in cgroups.iter().filter(|(name, _)| {
                    prefixes
                        .iter()
                        .any(|prefix| name.as_ref().starts_with(prefix))
                }) {
                    let _ = tracker.cgroup(name, *pid).kill_and_remove();
                }
            }
        }
    }
}

/// Waits until exactly one process matches the pattern and returns its PID.
fn wait_for_single_process(pattern: &str) -> String {
    retry(60, Duration::from_secs(1), || {
        let pids = find_processes_by_pattern(pattern);
        match pids.as_slice() {
            [pid] => Ok(pid.clone()),
            _ => Err(format!("expected exactly one '{pattern}' process, found: {pids:?}").into()),
        }
    })
}

fn wait_for_no_process(pattern: &str) {
    retry(30, Duration::from_secs(1), || {
        let pids = find_processes_by_pattern(pattern);
        if pids.is_empty() {
            Ok(())
        } else {
            Err(format!("'{pattern}' is still running: {pids:?}").into())
        }
    });
}

/// Checks for a while that each `(pattern, pid)` is still the only matching process, so a late
/// replacement or a duplicate is noticed too.
fn assert_processes_unchanged(processes: &[(&str, &str)]) {
    retry_never(5, Duration::from_secs(1), || {
        for (pattern, pid) in processes {
            let pids = find_processes_by_pattern(pattern);
            if pids != [pid.to_string()] {
                return Err(format!(
                    "expected only process {pid} for '{pattern}', found: {pids:?}"
                )
                .into());
            }
        }
        Ok(())
    });
}

/// Given Agent Control runs a sub-agent with the experimental flag enabled, when Agent Control
/// stops, then the sub-agent process keeps running, and it is the same process.
#[test]
#[ignore = "run by the detached-processes integration target"]
fn test_sub_agent_survives_agent_control_stop_when_detaching() {
    let mut scenario = Scenario::new(&[Executable::sleeping()]);
    let pattern = scenario.pattern();
    scenario.start_agent_control();
    let pid = wait_for_single_process(&pattern);

    scenario.stop_agent_control();

    assert_processes_unchanged(&[(&pattern, &pid)]);
}

/// Given Agent Control runs a sub-agent with the experimental flag enabled, when the sub-agent is
/// removed by a remote config, then its process is terminated: the flag only applies when Agent
/// Control exits.
#[test]
#[ignore = "run by the detached-processes integration target"]
fn test_removed_sub_agent_is_terminated_when_detaching() {
    let mut scenario = Scenario::new(&[Executable::sleeping()]);
    let pattern = scenario.pattern();
    scenario.start_agent_control();
    wait_for_single_process(&pattern);

    scenario.remove_sub_agent();

    wait_for_no_process(&pattern);
}

/// Given Agent Control with the experimental flag left a sub-agent process running, when the
/// sub-agent is removed from the config while Agent Control is stopped, then a new Agent Control
/// terminates the process when it starts.
#[test]
#[ignore = "run by the detached-processes integration target"]
fn test_sub_agent_removed_while_agent_control_is_stopped_is_terminated_on_start() {
    let mut scenario = Scenario::new(&[Executable::sleeping()]);
    let pattern = scenario.pattern();
    scenario.start_agent_control();
    let pid = wait_for_single_process(&pattern);
    scenario.stop_agent_control();
    assert_processes_unchanged(&[(&pattern, &pid)]);

    scenario.remove_sub_agent_from_local_config();
    scenario.start_agent_control();

    wait_for_no_process(&pattern);
}

/// Given Agent Control with the experimental flag left the processes of two sub-agents running,
/// when one of them is removed from the config while Agent Control is stopped, then a new Agent
/// Control terminates only the process of the removed one. The other sub-agent keeps running: on
/// Linux its process is adopted, on Windows it is replaced, see
/// `test_process_is_terminated_and_replaced_instead_of_adopted_on_windows`.
#[test]
#[ignore = "run by the detached-processes integration target"]
fn test_only_the_sub_agent_removed_while_agent_control_is_stopped_is_terminated_on_start() {
    let mut scenario = Scenario::with_other_agent(&[Executable::sleeping()]);
    let pattern = scenario.pattern();
    let other_pattern = scenario.other_pattern();
    scenario.start_agent_control();
    let pid = wait_for_single_process(&pattern);
    let other_pid = wait_for_single_process(&other_pattern);
    scenario.stop_agent_control();
    assert_processes_unchanged(&[(&pattern, &pid), (&other_pattern, &other_pid)]);

    scenario.remove_sub_agent_from_local_config();
    scenario.start_agent_control();

    wait_for_no_process(&pattern);
    #[cfg(target_family = "unix")]
    assert_processes_unchanged(&[(&other_pattern, &other_pid)]);
    #[cfg(target_family = "windows")]
    wait_for_single_process(&other_pattern);
}

/// Given Agent Control with the experimental flag left a sub-agent process running, when a new
/// Agent Control starts on Windows, then it does not adopt the process: it terminates it and starts
/// a new one.
#[test]
#[ignore = "run by the detached-processes integration target"]
#[cfg(target_family = "windows")]
fn test_process_is_terminated_and_replaced_instead_of_adopted_on_windows() {
    let mut scenario = Scenario::new(&[Executable::sleeping()]);
    let pattern = scenario.pattern();
    scenario.start_agent_control();
    let pid = wait_for_single_process(&pattern);

    scenario.restart_agent_control();

    retry(30, Duration::from_secs(1), || {
        let pids = find_processes_by_pattern(&pattern);
        if pids.len() == 1 && !pids.contains(&pid) {
            Ok(())
        } else {
            Err(
                format!("expected only a new process, not the first one {pid}, found: {pids:?}")
                    .into(),
            )
        }
    });
}

#[cfg(target_family = "unix")]
mod adoption {
    use super::*;
    use nix::sys::wait::waitpid;
    use nix::unistd::Pid;
    use rstest::rstest;

    /// Waits until the only process matching the pattern is not `old_pid`, and returns its PID.
    fn wait_for_replacement(pattern: &str, old_pid: &str) -> String {
        retry(30, Duration::from_secs(1), || {
            let pids = find_processes_by_pattern(pattern);
            match pids.as_slice() {
                [pid] if pid != old_pid => Ok(pid.clone()),
                _ => Err(format!(
                    "expected only a new '{pattern}' process, not {old_pid}, found: {pids:?}"
                )
                .into()),
            }
        })
    }

    /// Kills a process that is a child of this test and waits for it. A killed child that nobody
    /// waits for stays a zombie, which a real orphan never does: its new parent reaps it.
    fn kill_and_reap(pid: &str) {
        kill_processes(&[pid.to_string()]);
        waitpid(Pid::from_raw(pid.parse().unwrap()), None).unwrap();
    }

    /// Given Agent Control with the experimental flag left a sub-agent process running, when a new
    /// Agent Control starts, then it keeps that process and does not start another one.
    #[test]
    #[ignore = "run by the detached-processes integration target"]
    fn test_running_process_is_adopted_by_the_next_agent_control() {
        let mut scenario = Scenario::new(&[Executable::sleeping()]);
        let pattern = scenario.pattern();
        scenario.start_agent_control();
        let pid = wait_for_single_process(&pattern);

        scenario.restart_agent_control();

        assert_processes_unchanged(&[(&pattern, &pid)]);
    }

    /// Given a sub-agent process adopted by a new Agent Control, when the sub-agent is removed,
    /// then the adopted process is terminated like any other.
    #[test]
    #[ignore = "run by the detached-processes integration target"]
    fn test_adopted_process_is_terminated_when_its_sub_agent_is_removed() {
        let mut scenario = Scenario::new(&[Executable::sleeping()]);
        let pattern = scenario.pattern();
        scenario.start_agent_control();
        let pid = wait_for_single_process(&pattern);
        scenario.restart_agent_control();
        assert_processes_unchanged(&[(&pattern, &pid)]);

        scenario.remove_sub_agent();

        wait_for_no_process(&pattern);
    }

    /// Given a sub-agent process adopted by a new Agent Control, when the process dies, then the
    /// restart policy starts a new one.
    #[test]
    #[ignore = "run by the detached-processes integration target"]
    fn test_adopted_process_is_restarted_when_it_dies() {
        let mut scenario = Scenario::new(&[Executable::sleeping()]);
        let pattern = scenario.pattern();
        scenario.start_agent_control();
        let pid = wait_for_single_process(&pattern);
        scenario.restart_agent_control();
        assert_processes_unchanged(&[(&pattern, &pid)]);

        kill_processes(std::slice::from_ref(&pid));

        wait_for_replacement(&pattern, &pid);
    }

    /// Given a sub-agent process with a child left running, when a new Agent Control starts, then
    /// it adopts the process and its child stays untouched, with nothing started next to them.
    /// When the sub-agent is removed, both are terminated.
    #[test]
    #[ignore = "run by the detached-processes integration target"]
    fn test_process_with_a_child_is_adopted_together_with_its_child() {
        let mut scenario = Scenario::new(&[Executable::with_child()]);
        let main_pattern = scenario.pattern();
        let child_pattern = scenario.child_pattern();
        scenario.start_agent_control();
        let main_pid = wait_for_single_process(&main_pattern);
        let child_pid = wait_for_single_process(&child_pattern);

        scenario.restart_agent_control();

        assert_processes_unchanged(&[(&main_pattern, &main_pid), (&child_pattern, &child_pid)]);
        scenario.remove_sub_agent();
        wait_for_no_process(&main_pattern);
        wait_for_no_process(&child_pattern);
    }

    /// Given Agent Control left a sub-agent process and its child running, when the process dies
    /// while Agent Control is stopped, then a new Agent Control kills the child and starts the
    /// executable from scratch.
    #[test]
    #[ignore = "run by the detached-processes integration target"]
    fn test_leftover_child_without_its_process_is_replaced_by_a_new_start() {
        let mut scenario = Scenario::new(&[Executable::with_child()]);
        let main_pattern = scenario.pattern();
        let child_pattern = scenario.child_pattern();
        scenario.start_agent_control();
        let main_pid = wait_for_single_process(&main_pattern);
        let child_pid = wait_for_single_process(&child_pattern);
        scenario.stop_agent_control();
        kill_and_reap(&main_pid);

        scenario.start_agent_control();

        wait_for_replacement(&main_pattern, &main_pid);
        wait_for_replacement(&child_pattern, &child_pid);
    }

    /// Given two executables left running, when one of them dies while Agent Control is stopped,
    /// then a new Agent Control adopts the other and starts only the one that died.
    #[test]
    #[ignore = "run by the detached-processes integration target"]
    fn test_executables_are_adopted_independently() {
        let mut scenario = Scenario::new(&[
            Executable::sleeping().named("first"),
            Executable::sleeping().named("second"),
        ]);
        let first_pattern = scenario.pattern_of("first");
        let second_pattern = scenario.pattern_of("second");
        scenario.start_agent_control();
        let first_pid = wait_for_single_process(&first_pattern);
        let second_pid = wait_for_single_process(&second_pattern);
        scenario.stop_agent_control();
        kill_and_reap(&first_pid);

        scenario.start_agent_control();

        wait_for_replacement(&first_pattern, &first_pid);
        assert_processes_unchanged(&[(&second_pattern, &second_pid)]);
    }

    /// Given an executable that exits by itself leaving a descendant in a session of its own, when
    /// it exits, then the descendant is terminated and the restart policy starts the executable
    /// again.
    #[test]
    #[ignore = "run by the detached-processes integration target"]
    fn test_descendants_of_an_exited_process_are_terminated() {
        let mut scenario = Scenario::new(&[Executable::exiting_with_detached_child()]);
        let pattern = scenario.child_pattern();
        scenario.start_agent_control();
        let child_pid = wait_for_single_process(&pattern);

        wait_for_replacement(&pattern, &child_pid);
    }

    /// Given Agent Control left a sub-agent process running, when the executable changes while
    /// Agent Control is stopped, then a new Agent Control still adopts the old process. The new
    /// definition takes effect when that process restarts.
    #[test]
    #[ignore = "run by the detached-processes integration target"]
    fn test_adopted_process_keeps_its_definition_until_it_restarts() {
        let mut scenario = Scenario::new(&[Executable::sleeping().marked("before")]);
        let old_pattern = scenario.pattern_of("before");
        let new_pattern = scenario.pattern_of("after");
        scenario.start_agent_control();
        let old_pid = wait_for_single_process(&old_pattern);
        scenario.stop_agent_control();
        scenario.configure(&[Executable::sleeping().marked("after")]);

        scenario.start_agent_control();

        assert_processes_unchanged(&[(&old_pattern, &old_pid)]);
        assert!(find_processes_by_pattern(&new_pattern).is_empty());
        kill_processes(std::slice::from_ref(&old_pid));
        wait_for_single_process(&new_pattern);
        wait_for_no_process(&old_pattern);
    }

    #[rstest]
    #[case::used_value_changed("used_variable: another-value\nunused_variable: one")]
    #[case::unused_value_changed("used_variable: value\nunused_variable: two")]
    #[case::undefined_value_added("used_variable: value\nunused_variable: one\nundefined: 1")]
    #[ignore = "run by the detached-processes integration target"]
    fn test_process_is_replaced_when_the_local_config_changed_while_agent_control_was_stopped(
        #[case] changed_config: &str,
    ) {
        let mut scenario = Scenario::new(&[Executable::sleeping()]);
        let pattern = scenario.pattern();
        scenario.start_agent_control();
        let pid = wait_for_single_process(&pattern);
        scenario.stop_agent_control();
        assert_processes_unchanged(&[(&pattern, &pid)]);

        scenario.change_local_config(changed_config);
        scenario.start_agent_control();

        wait_for_replacement(&pattern, &pid);
    }

    #[test]
    #[ignore = "run by the detached-processes integration target"]
    fn test_process_is_replaced_when_the_agent_type_changed_while_agent_control_was_stopped() {
        let mut scenario = Scenario::new(&[Executable::sleeping()]);
        let pattern = scenario.pattern();
        scenario.start_agent_control();
        let pid = wait_for_single_process(&pattern);
        scenario.stop_agent_control();
        assert_processes_unchanged(&[(&pattern, &pid)]);

        scenario.change_agent_type(
            "newrelic/com.newrelic.custom_agent:0.2.0",
            &[Executable::sleeping()],
        );
        scenario.start_agent_control();

        wait_for_replacement(&pattern, &pid);
    }

    #[test]
    #[ignore = "run by the detached-processes integration target"]
    fn test_process_is_replaced_when_a_remote_config_with_other_values_was_applied() {
        let mut scenario = Scenario::new(&[Executable::sleeping()]);
        let pattern = scenario.pattern();
        scenario.start_agent_control();
        let pid = wait_for_single_process(&pattern);
        scenario.stop_agent_control();

        scenario.store_remote_config("used_variable: remote-value\nunused_variable: one");
        scenario.start_agent_control();

        wait_for_replacement(&pattern, &pid);
    }

    #[test]
    #[ignore = "run by the detached-processes integration target"]
    fn test_process_is_adopted_when_a_remote_config_has_the_values_of_the_local_one() {
        let mut scenario = Scenario::new(&[Executable::sleeping()]);
        let pattern = scenario.pattern();
        scenario.start_agent_control();
        let pid = wait_for_single_process(&pattern);
        scenario.stop_agent_control();

        scenario.store_remote_config("unused_variable: one\nused_variable: value");
        scenario.start_agent_control();

        assert_processes_unchanged(&[(&pattern, &pid)]);
    }

    #[test]
    #[ignore = "run by the detached-processes integration target"]
    fn test_process_is_adopted_when_the_values_are_in_another_order() {
        let mut scenario = Scenario::new(&[Executable::sleeping()]);
        let pattern = scenario.pattern();
        scenario
            .change_local_config("first: 1\nsecond: 2\nnested:\n  one: 1\n  two: 2\n  three: 3");
        scenario.start_agent_control();
        let pid = wait_for_single_process(&pattern);
        scenario.stop_agent_control();

        scenario
            .change_local_config("nested:\n  three: 3\n  one: 1\n  two: 2\nsecond: 2\nfirst: 1");
        scenario.start_agent_control();

        assert_processes_unchanged(&[(&pattern, &pid)]);
    }

    #[rstest]
    #[case::blank_line("used_variable: value\n\nunused_variable: one\n")]
    #[case::whitespace("used_variable:   value  \n   \nunused_variable:\tone\t\n")]
    #[ignore = "run by the detached-processes integration target"]
    fn test_process_is_adopted_when_the_local_config_only_changed_its_formatting(
        #[case] reformatted_config: &str,
    ) {
        let mut scenario = Scenario::new(&[Executable::sleeping()]);
        let pattern = scenario.pattern();
        scenario.start_agent_control();
        let pid = wait_for_single_process(&pattern);
        scenario.stop_agent_control();

        scenario.change_local_config(reformatted_config);
        scenario.start_agent_control();

        assert_processes_unchanged(&[(&pattern, &pid)]);
    }
}

/// Runs `stop-agents`, which stops the sub-agents of every Agent Control run of the host: the tests
/// of this target run one at a time for that reason.
fn run_stop_agents(timeout: &str) -> (bool, String) {
    let output = assert_cmd::cargo_bin_cmd!("newrelic-agent-control")
        .args(["stop-agents", "--timeout", timeout])
        .output()
        .unwrap();
    let logs = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    (output.status.success(), logs)
}

/// Given Agent Control with the experimental flag left a sub-agent process running, when
/// `stop-agents` runs while Agent Control is stopped, then the process is stopped and the command
/// succeeds.
#[test]
#[ignore = "run by the detached-processes integration target"]
fn test_stop_agents_stops_the_sub_agents_left_by_agent_control() {
    let mut scenario = Scenario::new(&[Executable::sleeping()]);
    let pattern = scenario.pattern();
    scenario.start_agent_control();
    let pid = wait_for_single_process(&pattern);
    scenario.stop_agent_control();
    assert_processes_unchanged(&[(&pattern, &pid)]);

    let (success, logs) = run_stop_agents("2s");

    assert!(success, "stop-agents failed: {logs}");
    wait_for_no_process(&pattern);
}

/// Runs `stop-agents` from a cgroup of its own, as a shell or an uninstall script would: not the
/// cgroup the sub-agents were started under.
#[cfg(target_family = "unix")]
fn run_stop_agents_from_another_cgroup(timeout: &str) -> (bool, String) {
    let base = CgroupTracker::detect().unwrap().base().to_path_buf();
    let caller = base.join("stop-agents-caller");
    std::fs::create_dir(&caller).unwrap();
    let binary = assert_cmd::cargo_bin_cmd!("newrelic-agent-control")
        .get_program()
        .to_owned();
    // The shell moves itself into the cgroup before it becomes the command.
    let output = std::process::Command::new("sh")
        .arg("-c")
        .arg(r#"echo $$ > "$0/cgroup.procs" && exec "$1" stop-agents --timeout "$2""#)
        .arg(&caller)
        .arg(binary)
        .arg(timeout)
        .output()
        .unwrap();
    std::fs::remove_dir(&caller).unwrap();
    let logs = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    (output.status.success(), logs)
}

/// Given a sub-agent left running by Agent Control, when `stop-agents` runs from a different
/// cgroup than the one Agent Control ran in, then it still finds and stops it.
#[cfg(target_family = "unix")]
#[test]
#[ignore = "run by the detached-processes integration target"]
fn test_stop_agents_finds_the_sub_agents_from_another_cgroup() {
    let mut scenario = Scenario::new(&[Executable::sleeping()]);
    let pattern = scenario.pattern();
    scenario.start_agent_control();
    wait_for_single_process(&pattern);
    scenario.stop_agent_control();

    let (success, logs) = run_stop_agents_from_another_cgroup("2s");

    assert!(success, "stop-agents failed: {logs}");
    assert!(!logs.contains("No sub-agents found"), "logs: {logs}");
    wait_for_no_process(&pattern);
}

/// Given a sub-agent process that ignores the graceful stop signal, when `stop-agents` runs, then
/// the process is killed once the timeout has passed.
#[cfg(target_family = "unix")]
#[test]
#[ignore = "run by the detached-processes integration target"]
fn test_stop_agents_kills_a_sub_agent_that_ignores_sigterm() {
    let mut scenario = Scenario::new(&[Executable::ignoring_sigterm()]);
    let pattern = scenario.pattern();
    scenario.start_agent_control();
    wait_for_single_process(&pattern);
    scenario.stop_agent_control();

    let (success, logs) = run_stop_agents("1s");

    assert!(success, "stop-agents failed: {logs}");
    wait_for_no_process(&pattern);
}

/// Given no sub-agent was left running, when `stop-agents` runs, then it succeeds and says that it
/// found none, so an uninstall can always run it.
#[test]
#[ignore = "run by the detached-processes integration target"]
fn test_stop_agents_succeeds_when_no_sub_agent_is_left() {
    let (success, logs) = run_stop_agents("1s");

    assert!(success, "stop-agents failed: {logs}");
    assert!(
        logs.contains("No sub-agents found"),
        "unexpected logs: {logs}"
    );
}

/// Given a sub-agent process that started a child, left running by Agent Control, when
/// `stop-agents` runs, then the child is stopped too.
#[cfg(target_family = "unix")]
#[test]
#[ignore = "run by the detached-processes integration target"]
fn test_stop_agents_stops_the_child_of_a_sub_agent_process() {
    let mut scenario = Scenario::new(&[Executable::with_child()]);
    let main_pattern = scenario.pattern();
    let child_pattern = scenario.child_pattern();
    scenario.start_agent_control();
    wait_for_single_process(&main_pattern);
    wait_for_single_process(&child_pattern);
    scenario.stop_agent_control();

    let (success, logs) = run_stop_agents("2s");

    assert!(success, "stop-agents failed: {logs}");
    wait_for_no_process(&main_pattern);
    wait_for_no_process(&child_pattern);
}

/// Given `stop-agents` stopped a sub-agent, when it runs again, then it finds nothing: the group
/// of the sub-agent did not outlive its process.
#[test]
#[ignore = "run by the detached-processes integration target"]
fn test_stop_agents_leaves_no_group_behind() {
    let mut scenario = Scenario::new(&[Executable::sleeping()]);
    let pattern = scenario.pattern();
    scenario.start_agent_control();
    wait_for_single_process(&pattern);
    scenario.stop_agent_control();
    let (success, logs) = run_stop_agents("2s");
    assert!(success, "stop-agents failed: {logs}");
    wait_for_no_process(&pattern);

    let (success, logs) = run_stop_agents("2s");

    assert!(success, "second stop-agents failed: {logs}");
    assert!(
        logs.contains("No sub-agents found"),
        "a group was left: {logs}"
    );
    #[cfg(target_family = "unix")]
    {
        let prefix = format!("{}_", scenario.agent_id);
        let leftovers: Vec<_> = CgroupTracker::detect()
            .unwrap()
            .list()
            .unwrap()
            .into_iter()
            .filter(|(name, _)| name.as_ref().starts_with(&prefix))
            .collect();
        assert!(leftovers.is_empty(), "cgroups left: {leftovers:?}");
    }
}

/// Given two sub-agents left running by Agent Control, when `stop-agents` runs, then both are
/// stopped.
#[test]
#[ignore = "run by the detached-processes integration target"]
fn test_stop_agents_stops_every_sub_agent() {
    let mut scenario = Scenario::with_other_agent(&[Executable::sleeping()]);
    let pattern = scenario.pattern();
    let other_pattern = scenario.other_pattern();
    scenario.start_agent_control();
    wait_for_single_process(&pattern);
    wait_for_single_process(&other_pattern);
    scenario.stop_agent_control();

    let (success, logs) = run_stop_agents("2s");

    assert!(success, "stop-agents failed: {logs}");
    wait_for_no_process(&pattern);
    wait_for_no_process(&other_pattern);
}
