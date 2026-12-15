//! Scenarios of the cgroup tracking of on-host executables, which the experimental
//! `--experimental-detach-sub-agents-on-stop` flag enables. They look at the cgroups themselves; what
//! happens to the processes is covered by `process_adoption`.
//!
//! Except for the first one they write to the cgroup filesystem, so they are ignored by default
//! and need a delegated cgroup. Run them with
//! `make -C agent-control test/onhost/detached-processes/integration`, which wraps the test binary
//! in a delegated scope. They deliberately avoid the `_as_root` suffix:
//! the root test job has no delegated scope and writing cgroups there can confuse systemd.

use crate::common::agent_control::{
    StartedAgentControl, start_agent_control_detaching_sub_agents_on_stop,
    start_agent_control_with_custom_config,
};
use crate::common::base_paths::TempBasePaths;
use crate::common::remote_config_status::check_latest_remote_config_status_is_expected;
use crate::common::retry::{retry, retry_never, wait_until};
use crate::common::runtime::tokio_runtime;
use crate::common::util::unique_agent_id;
use crate::on_host::tools::config::{OnHostAgentControlConfigBuilder, create_local_config};
use crate::on_host::tools::custom_agent_type::OnHostCustomAgentTypeBuilder;
use crate::on_host::tools::instance_id::get_instance_id;
use cgroup_tracker::{CgroupName, CgroupTracker};
use fake_opamp_server::FakeServer;
use newrelic_agent_control::agent_control::agent_id::AgentID;
use newrelic_agent_control::agent_control::run::on_host::AGENT_CONTROL_MODE_ON_HOST;
use newrelic_agent_control::utils::process_group::ProcessGroupSpawner;
use opamp_client::opamp::proto::RemoteConfigStatuses;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;
use tempfile::TempDir;

const EXEC_ID: &str = "test-executable";

/// Writes its pid to `{pid_dir}/{exec_id}.pid`, see [`Scenario::pid_of`].
const PID_FILE_SLEEP: &str = "echo $$ > {pid_dir}/{exec_id}.pid; exec sleep 3600";
/// Leaves a `setsid` child that is out of the executable's process group but still in its cgroup.
const DETACHED_SLEEP: &str = "setsid sleep 3600 & wait";

/// An agent control running one sub-agent with the given `(exec_id, script)` executables.
///
/// Each executable runs its script with `sh -c`. In the script, `{pid_dir}` is replaced with a
/// directory that belongs to the scenario and `{exec_id}` with the id of the executable, so the
/// script can leave files (such as its pid) for the test to read.
struct Scenario {
    agent_id: String,
    dirs: TempBasePaths,
    opamp_server: FakeServer,
    pid_dir: TempDir,
    exec_ids: Vec<String>,
    agent_control: Option<StartedAgentControl>,
}

impl Scenario {
    fn start(executables: &[(&str, &str)], detach_on_stop: bool) -> Self {
        let mut scenario = Self::new(executables);
        scenario.agent_control = Some(if detach_on_stop {
            start_agent_control_detaching_sub_agents_on_stop(
                scenario.dirs.base_paths(),
                AGENT_CONTROL_MODE_ON_HOST,
            )
        } else {
            start_agent_control_with_custom_config(
                scenario.dirs.base_paths(),
                AGENT_CONTROL_MODE_ON_HOST,
            )
        });
        scenario
    }

    /// The scenario without a running Agent Control, see [`Self::restart_agent_control`].
    fn new(executables: &[(&str, &str)]) -> Self {
        let agent_id = unique_agent_id();
        let opamp_server = FakeServer::start(tokio_runtime().handle());
        let dirs = TempBasePaths::default();
        let pid_dir = TempDir::new().unwrap();
        let executables_yaml: String = executables
            .iter()
            .map(|(exec_id, script)| {
                let script = script
                    .replace("{pid_dir}", &pid_dir.path().to_string_lossy())
                    .replace("{exec_id}", exec_id);
                format!(
                    r#"- id: {exec_id}
  path: sh
  args:
    - "-c"
    - "{script}"
  restart_policy:
    backoff_strategy:
      type: fixed
      max_retries: 2
      backoff_delay: 0s
"#
                )
            })
            .collect();
        let agent_type = OnHostCustomAgentTypeBuilder::empty()
            .with_executables(Some(&executables_yaml))
            .write(dirs.local_dir());
        OnHostAgentControlConfigBuilder::new(opamp_server.endpoint(), opamp_server.jwks_endpoint())
            .with_agent(&agent_id, agent_type)
            .write(dirs.local_dir());
        create_local_config(
            agent_id.clone(),
            "fake_variable: value".to_string(),
            dirs.local_dir(),
        );
        Self {
            agent_id,
            dirs,
            opamp_server,
            pid_dir,
            exec_ids: executables
                .iter()
                .map(|(exec_id, _)| exec_id.to_string())
                .collect(),
            agent_control: None,
        }
    }

    fn pid_file(&self, name: &str) -> PathBuf {
        self.pid_dir.path().join(name)
    }

    /// Pid written by an executable running [`PID_FILE_SLEEP`].
    fn pid_of(&self, exec_id: &str) -> i32 {
        wait_for_pid_file(&self.pid_file(&format!("{exec_id}.pid")))
    }

    fn stop(&mut self) {
        drop(self.agent_control.take());
    }

    /// Starts Agent Control again, detaching the sub-agents on stop. The executables Agent Control
    /// left running are still children of the test process, as they are of no other process.
    fn restart_agent_control(&mut self) {
        self.agent_control = Some(start_agent_control_detaching_sub_agents_on_stop(
            self.dirs.base_paths(),
            AGENT_CONTROL_MODE_ON_HOST,
        ));
    }

    /// Removes the sub-agent from the local config, as when it is removed while Agent Control is
    /// stopped.
    fn remove_sub_agent_from_local_config(&self) {
        OnHostAgentControlConfigBuilder::new(
            self.opamp_server.endpoint(),
            self.opamp_server.jwks_endpoint(),
        )
        .write(self.dirs.local_dir());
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
        self.stop();
        for exec_id in &self.exec_ids {
            let cgroup = ExecutableCgroup::new(&self.agent_id, exec_id);
            let _ = cgroup.tracker.cgroup(&cgroup.name).kill_and_remove();
        }
    }
}

/// The cgroup Agent Control creates for an executable of an agent.
struct ExecutableCgroup {
    tracker: CgroupTracker,
    name: CgroupName,
}

impl ExecutableCgroup {
    fn new(agent_id: &str, exec_id: &str) -> Self {
        Self {
            tracker: CgroupTracker::detect().unwrap(),
            name: CgroupName::try_from(format!("{agent_id}_{exec_id}")).unwrap(),
        }
    }

    fn members(&self) -> Result<Vec<i32>, String> {
        self.tracker
            .cgroup(&self.name)
            .members()
            .map_err(|err| err.to_string())
    }

    /// Pids in the cgroup once it has at least `expected` of them.
    fn wait_for_members(&self, expected: usize) -> Vec<i32> {
        retry(30, Duration::from_secs(1), || {
            let members = self.members()?;
            if members.len() >= expected {
                Ok(members)
            } else {
                Err(format!("members: {members:?}").into())
            }
        })
    }

    /// Pid of the only process in the cgroup, once there is exactly one.
    fn wait_for_single_member(&self) -> i32 {
        retry(30, Duration::from_secs(1), || {
            let members = self.members()?;
            match members.as_slice() {
                [pid] => Ok(*pid),
                _ => Err(format!("members: {members:?}").into()),
            }
        })
    }

    /// Starts a process in the cgroup that leads its own process group and whose parent has
    /// already exited, so it is not a child of this process, like the process a previous Agent
    /// Control run left behind. Returns its pid.
    fn spawn_orphan(&self) -> i32 {
        let mut command = Command::new("sh");
        command
            .args(["-c", "setsid sleep 3600 >/dev/null 2>&1 & echo $!"])
            .stdout(Stdio::piped());
        let child = self.tracker.cgroup(&self.name).spawn(command).unwrap();
        let output = child.wait_with_output().unwrap();
        String::from_utf8(output.stdout)
            .unwrap()
            .trim()
            .parse()
            .unwrap()
    }

    fn wait_until_removed(&self) {
        wait_until("the cgroup to be removed", || {
            !self.tracker.cgroup(&self.name).path().exists()
        });
    }
}

/// Pid a script wrote with `echo $$ > file`.
fn wait_for_pid_file(path: &Path) -> i32 {
    retry(30, Duration::from_secs(1), || {
        let content = fs::read_to_string(path).map_err(|e| e.to_string())?;
        content
            .trim()
            .parse::<i32>()
            .map_err(|e| e.to_string().into())
    })
}

/// Checks if the pid is still alive. False if zombie.
fn is_alive(pid: i32) -> bool {
    fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| {
        let state = stat.rsplit(')').next().unwrap_or_default().trim_start();
        !state.starts_with('Z')
    })
}

fn cgroup_of(pid: i32) -> String {
    fs::read_to_string(format!("/proc/{pid}/cgroup"))
        .unwrap()
        .trim()
        .to_string()
}

#[test]
fn flag_off_creates_no_cgroups() {
    let scenario = Scenario::start(&[(EXEC_ID, PID_FILE_SLEEP)], false);

    let pid = scenario.pid_of(EXEC_ID);

    assert!(!cgroup_of(pid).contains("_nr-ac"));
}

#[test]
#[ignore = "run by the detached-processes integration target"]
fn spawn_places_the_executable_in_its_cgroup() {
    let scenario = Scenario::start(&[(EXEC_ID, PID_FILE_SLEEP)], true);
    let cgroup = ExecutableCgroup::new(&scenario.agent_id, EXEC_ID);

    let member = cgroup.wait_for_single_member();

    let pid = scenario.pid_of(EXEC_ID);
    assert_eq!(member, pid);
    assert!(
        cgroup_of(pid).ends_with(&format!("_nr-ac/{}_{EXEC_ID}", scenario.agent_id)),
        "unexpected cgroup: {}",
        cgroup_of(pid)
    );
}

#[test]
#[ignore = "run by the detached-processes integration target"]
fn removing_the_sub_agent_sweeps_descendants_that_left_the_process_group() {
    let mut scenario = Scenario::start(&[(EXEC_ID, DETACHED_SLEEP)], true);
    let cgroup = ExecutableCgroup::new(&scenario.agent_id, EXEC_ID);
    let members = cgroup.wait_for_members(2);

    scenario.remove_sub_agent();

    wait_until("every member to exit", || {
        members.iter().all(|pid| !is_alive(*pid))
    });
    cgroup.wait_until_removed();
}

/// Given a process in the cgroup of an executable that leads its own process group and is not a
/// child of this Agent Control, when a new Agent Control starts, then it takes that process for the
/// main process of the executable: it adopts it and does not start the real executable. When the
/// sub-agent is removed, the adopted process is stopped and the cgroup removed.
///
/// `waitpid` cannot observe a process that is not our child, so Agent Control asks the cgroup: the
/// main process is the member that leads its own process group, and it runs while it is still a
/// member.
///
/// Known issue of this leader detection: a descendant that calls `setsid` also leads a process
/// group of its own, so it cannot be told apart from the main process. The process here is started
/// with `setsid` for that same reason, and this test relies on that detection: it has to change
/// when the detection is replaced.
#[test]
#[ignore = "run by the detached-processes integration target"]
fn a_process_that_leads_its_own_process_group_is_taken_for_the_main_process() {
    let mut scenario = Scenario::new(&[(EXEC_ID, PID_FILE_SLEEP)]);
    let cgroup = ExecutableCgroup::new(&scenario.agent_id, EXEC_ID);
    let orphan_pid = cgroup.spawn_orphan();

    scenario.restart_agent_control();

    // It is adopted: the real executable is not started, so nothing else joins the cgroup and the
    // executable never writes its pid.
    retry_never(5, Duration::from_secs(1), || {
        let members = cgroup.members()?;
        if members != vec![orphan_pid] {
            return Err(format!("expected members [{orphan_pid}], found {members:?}").into());
        }
        if scenario.pid_file(&format!("{EXEC_ID}.pid")).exists() {
            return Err("the real executable was started".into());
        }
        Ok(())
    });

    // It is supervised like the main process: stopping the sub-agent stops it and notices its exit.
    scenario.remove_sub_agent();
    wait_until("the adopted process to exit", || !is_alive(orphan_pid));
    cgroup.wait_until_removed();
}

/// Given Agent Control left a sub-agent running, when the sub-agent is removed from the config
/// while Agent Control is stopped, then a new Agent Control kills its processes and removes its
/// cgroup.
#[test]
#[ignore = "run by the detached-processes integration target"]
fn a_sub_agent_removed_while_agent_control_is_stopped_is_cleaned_up_on_start() {
    let mut scenario = Scenario::start(&[(EXEC_ID, DETACHED_SLEEP)], true);
    let cgroup = ExecutableCgroup::new(&scenario.agent_id, EXEC_ID);
    let members = cgroup.wait_for_members(2);
    scenario.stop();
    assert!(members.iter().all(|pid| is_alive(*pid)));

    scenario.remove_sub_agent_from_local_config();
    scenario.restart_agent_control();

    wait_until("every member to exit", || {
        members.iter().all(|pid| !is_alive(*pid))
    });
    cgroup.wait_until_removed();
}

/// Given a process left in the cgroup of a sub-agent, when the sub-agent is removed by a remote
/// config right after a new Agent Control starts, then the process is killed and the cgroup removed
/// whether or not the new Agent Control had adopted the process yet. It does not wait for the
/// adoption, so it covers the stop that arrives before the supervisor started the executable.
#[test]
#[ignore = "run by the detached-processes integration target"]
fn a_sub_agent_removed_right_after_start_leaves_no_process_or_cgroup() {
    let mut scenario = Scenario::new(&[(EXEC_ID, PID_FILE_SLEEP)]);
    let cgroup = ExecutableCgroup::new(&scenario.agent_id, EXEC_ID);
    let orphan_pid = cgroup.spawn_orphan();

    scenario.restart_agent_control();
    scenario.remove_sub_agent();

    wait_until("the process to exit", || !is_alive(orphan_pid));
    cgroup.wait_until_removed();
}

/// Given a command that leaves a process out of its process group, when its group is killed, then
/// that process is killed too: unlike a process group, nothing can leave a cgroup.
#[test]
#[ignore = "run by the detached-processes integration target"]
fn killing_a_short_lived_process_group_reaches_descendants_that_left_the_process_group() {
    let dir = TempDir::new().unwrap();
    let pid_file = dir.path().join("detached.pid");
    let mut command = Command::new("sh");
    command
        .arg("-c")
        .arg(format!(
            "setsid sleep 3600 & echo $! > {}; wait",
            pid_file.display()
        ))
        .stdout(Stdio::null());

    let (mut child, group) = ProcessGroupSpawner::detect().spawn(command).unwrap();
    let detached = wait_for_pid_file(&pid_file);
    assert!(
        cgroup_of(detached).contains("ac-ephemeral_"),
        "the process is not in an ephemeral cgroup"
    );

    group.kill().unwrap();
    let _ = child.wait();

    wait_until("the detached process to exit", || !is_alive(detached));
}

/// Given a short-lived process whose group was never killed, as when Agent Control stopped while it
/// ran, when the leftovers are removed, then the process is killed and its cgroup removed.
#[test]
#[ignore = "run by the detached-processes integration target"]
fn the_cgroups_of_short_lived_processes_left_by_a_previous_run_are_removed() {
    let mut command = Command::new("sleep");
    command.arg("3600");
    let (mut child, group) = ProcessGroupSpawner::detect().spawn(command).unwrap();
    let pid = child.id() as i32;
    let cgroup_name = format!("ac-ephemeral_{pid}");
    let tracker = CgroupTracker::detect().unwrap();
    let exists = || {
        tracker
            .list()
            .unwrap()
            .iter()
            .any(|name| name.to_string() == cgroup_name)
    };
    assert!(exists(), "the cgroup was not created");
    // The handle is lost without killing the group, like a crash would.
    std::mem::forget(group);

    ProcessGroupSpawner::detect().remove_leftovers();

    let _ = child.wait();
    assert!(!is_alive(pid));
    assert!(!exists(), "the cgroup was not removed");
}
