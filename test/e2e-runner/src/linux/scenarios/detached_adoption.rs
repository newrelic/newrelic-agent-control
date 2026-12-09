use crate::common::agent_metadata::{AgentKind, AgentMetadata};
use crate::common::config::{DEBUG_LOGGING_CONFIG, update_config, write_agent_local_config};
use crate::common::health::wait_until_healthy;
use crate::common::nrql::Region;
use crate::common::on_drop::CleanUp;
use crate::common::test::{TestResult, retry_panic};
use crate::common::{InstallationArgs, RecipeData};
use crate::linux::bash::exec_bash_command;
use crate::linux::install::{install_agent_control_from_recipe, tear_down_test};
use crate::linux::scenarios::DEFAULT_STATUS_PORT;
use crate::linux::service::{
    STATUS_RUNNING, add_or_modify_service_settings, get_service_status, restart_service,
    start_service, stop_service,
};
use crate::linux::{self, SERVICE_NAME};
use std::process::Command;
use std::time::Duration;
use tracing::info;

// Differences with the packaged unit, `build/package/newrelic-agent-control.service`:
// - the flag that leaves the sub-agents running when Agent Control stops;
// - KillMode=process, so systemd does not kill the processes left in the service cgroup;
// - Delegate=yes, so Agent Control can create the cgroup of each executable.
const SERVICE_SETTINGS: &[(&str, &str)] = &[
    (
        "ExecStart",
        "/usr/bin/newrelic-agent-control --experimental-detach-sub-agents-on-stop",
    ),
    ("KillMode", "process"),
    ("Delegate", "yes"),
];

// Only the infra-agent process has its config file in the command line, the integrations it starts do not.
const INFRA_AGENT_PROCESS_PATTERN: &str = "newrelic-infra.yaml";

/// Checks that the sub-agents survive Agent Control stopping and are adopted when it starts again:
/// - stopping the service leaves the infra-agent running;
/// - starting it again adopts that process, the pid does not change and there is no second process;
/// - if the infra-agent dies while Agent Control is stopped, starting it again respawns the infra-agent.
pub fn test_detached_adoption(args: InstallationArgs) {
    let AgentMetadata {
        sub_agent_id: infra_sub_agent_id,
        agent_type_id: infra_agent_type,
        package_version: infra_version,
    } = args.agent(AgentKind::InfraAgent);
    let staging = args.nr_region == Region::Staging;

    let recipe_data = RecipeData {
        args,
        ..Default::default()
    };

    let _clean_up = CleanUp::new(|| {
        stop_agent_control_ignoring_errors();
        kill_infra_agent_processes();
        tear_down_test();
    });

    install_agent_control_from_recipe(&recipe_data);

    add_or_modify_service_settings(SERVICE_NAME, SERVICE_SETTINGS);

    update_config(
        linux::DEFAULT_AC_CONFIG_PATH,
        format!(
            r#"
host_id: onhost-e2e-detached-adoption
agents:
  {infra_sub_agent_id}:
    agent_type: "{infra_agent_type}"
{DEBUG_LOGGING_CONFIG}
"#
        ),
    );

    write_agent_local_config(
        &linux::local_config_path(infra_sub_agent_id),
        format!(
            r#"
config_agent:
  license_key: '{{{{NEW_RELIC_LICENSE_KEY}}}}'
  staging: {staging}
  log:
    level: info
    file: '${{nr-path:log_dir}}/newrelic-infra.log'
version: {infra_version}
"#
        ),
    );

    // --- Phase 1: Agent Control runs the infra-agent ---

    restart_service(SERVICE_NAME);
    wait_until_healthy(DEFAULT_STATUS_PORT);
    let infra_agent_pid = wait_for_single_infra_agent();
    info!(infra_agent_pid, "Infra-agent is running");

    // --- Phase 2: stopping Agent Control leaves the infra-agent running ---

    stop_service(SERVICE_NAME);
    assert_ne!(
        get_service_status(SERVICE_NAME),
        STATUS_RUNNING,
        "Agent Control must be stopped"
    );
    assert_eq!(
        find_infra_agent_pids(),
        vec![infra_agent_pid],
        "the infra-agent must keep running after Agent Control stops"
    );

    // --- Phase 3: starting Agent Control adopts the running infra-agent ---

    start_service(SERVICE_NAME);
    wait_until_healthy(DEFAULT_STATUS_PORT);
    assert_eq!(
        find_infra_agent_pids(),
        vec![infra_agent_pid],
        "Agent Control must adopt the running infra-agent: same pid and no second process"
    );
    info!(infra_agent_pid, "Infra-agent was adopted");

    // --- Phase 4: the infra-agent dies while Agent Control is stopped, a new start respawns it ---

    stop_service(SERVICE_NAME);
    exec_bash_command(&format!("kill -9 {infra_agent_pid}")).unwrap_or_else(|err| {
        panic!("could not kill the infra-agent process {infra_agent_pid}: {err}")
    });
    retry_panic(10, Duration::from_secs(1), "infra-agent exit", || {
        if find_infra_agent_pids().is_empty() {
            Ok(())
        } else {
            Err("the infra-agent is still running".into())
        }
    });

    start_service(SERVICE_NAME);
    wait_until_healthy(DEFAULT_STATUS_PORT);
    let respawned_pid = wait_for_single_infra_agent();
    assert_ne!(
        respawned_pid, infra_agent_pid,
        "Agent Control must start a new infra-agent process"
    );

    info!(
        "Test passed: the infra-agent survives Agent Control stopping, is adopted with the same pid and is respawned when it died"
    );
}

fn find_infra_agent_pids() -> Vec<u32> {
    // pgrep exits with 1 when there is no match, so only the output matters
    let output = Command::new("pgrep")
        .args(["-f", INFRA_AGENT_PROCESS_PATTERN])
        .output()
        .unwrap_or_else(|err| panic!("could not look for the infra-agent process: {err}"));
    let mut pids: Vec<u32> = String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| line.trim().parse().ok())
        .collect();
    pids.sort_unstable();
    pids
}

fn wait_for_single_infra_agent() -> u32 {
    retry_panic(30, Duration::from_secs(2), "infra-agent process", || {
        single_pid(find_infra_agent_pids())
    })
}

fn single_pid(pids: Vec<u32>) -> TestResult<u32> {
    match pids.as_slice() {
        [pid] => Ok(*pid),
        _ => Err(format!("expected exactly one infra-agent process, found {pids:?}").into()),
    }
}

fn stop_agent_control_ignoring_errors() {
    let _ = exec_bash_command(&format!("systemctl stop {SERVICE_NAME}"));
}

fn kill_infra_agent_processes() {
    let _ = exec_bash_command(&format!(
        "pkill -9 -f '{INFRA_AGENT_PROCESS_PATTERN}' || true"
    ));
}
