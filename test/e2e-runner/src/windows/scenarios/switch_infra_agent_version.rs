use crate::common::agent_metadata::{AgentKind, AgentMetadata};
use crate::common::config::update_config;
use crate::common::health::check_health;
use crate::common::on_drop::CleanUp;
use crate::common::test::retry_panic;
use crate::common::{InstallationArgs, RecipeData};
use crate::windows::install::{SERVICE_NAME, tear_down_test};
use crate::windows::scenarios::DEFAULT_STATUS_PORT;
use crate::windows::service::STATUS_RUNNING;
use crate::{
    common::{config, nrql},
    windows::{self, install::install_agent_control_from_recipe},
};
use std::thread;
use std::time::Duration;
use tracing::info;

/// Windows path for environment variables file
const ENV_VARS_FILE: &str =
    r"C:\Program Files\New Relic\newrelic-agent-control\environment_variables.yaml";

const UPDATE_FROM_INFRA_AGENT_VERSION: &str = "1.71.4";

/// Agent type version matching the update-from package: later versions also copy files
/// (e.g. `nrjmx.bat`) that this package does not ship.
const UPDATE_FROM_INFRA_AGENT_TYPE_VERSION: &str = "1.0.1";

pub fn switch_infra_agent_version(args: InstallationArgs) {
    let AgentMetadata {
        sub_agent_id: infra_sub_agent_id,
        agent_type_id: update_to_infra_agent_type,
        package_version: update_to_infra_agent_version,
    } = args.agent(AgentKind::InfraAgent);
    let (agent_type_name, _) = update_to_infra_agent_type
        .rsplit_once(':')
        .unwrap_or_else(|| panic!("invalid agent type id '{update_to_infra_agent_type}'"));
    let update_from_infra_agent_type =
        format!("{agent_type_name}:{UPDATE_FROM_INFRA_AGENT_TYPE_VERSION}");
    assert!(
        UPDATE_FROM_INFRA_AGENT_VERSION != update_to_infra_agent_version,
        "the resolved infra agent version must be different from the built-in update-from version ({UPDATE_FROM_INFRA_AGENT_VERSION}) for this test to be meaningful."
    );

    // Setup recipe data with fleet configuration
    let recipe_data = RecipeData {
        args,
        ..RecipeData::default()
    };

    let _clean_up = CleanUp::new(tear_down_test);

    // Install Agent Control with fleet disabled
    install_agent_control_from_recipe(&recipe_data);

    // Generate unique test ID with timestamp
    let test_id = format!(
        "onhost-e2e-infra-agent_switch-version_windows_{}",
        jiff::ZonedDateTime::now().strftime("%Y-%m-%d_%H-%M-%S%.3f")
    );

    // Set up TEST_ID environment variable
    info!("Setting up `TEST_ID` environment variable");
    config::append_to_config_file(ENV_VARS_FILE, format!("TEST_ID: {test_id}").as_str());

    info!("Adding infra-agent to AC config");
    update_config(
        windows::DEFAULT_AC_CONFIG_PATH,
        format!(
            r#"
host_id: {test_id}
agents:
  {infra_sub_agent_id}:
    agent_type: {update_from_infra_agent_type}
"#
        ),
    );

    // Setup infra-agent config
    info!("Setup infra-agent config");
    config::write_agent_local_config(
        &windows::local_config_path(infra_sub_agent_id),
        format!(
            r#"
config_agent:
  license_key: '{{{{NEW_RELIC_LICENSE_KEY}}}}'
  custom_attributes:
    test_id: '{{{{TEST_ID}}}}'
version: {UPDATE_FROM_INFRA_AGENT_VERSION}
"#
        ),
    );

    // Restart service and wait for it to be running
    windows::service::restart_service(SERVICE_NAME, STATUS_RUNNING);

    info!("Waiting 10 seconds for service to start");
    thread::sleep(Duration::from_secs(10));

    windows::service::check_service_status(SERVICE_NAME, STATUS_RUNNING)
        .expect("service should be running");

    info!("Verifying service health");
    let status_endpoint = format!("http://localhost:{DEFAULT_STATUS_PORT}/status");
    let status = retry_panic(30, Duration::from_secs(2), "health check", || {
        check_health(&status_endpoint)
    });

    info!("Agent Control is healthy");
    let status_json = serde_json::to_string_pretty(&status)
        .unwrap_or_else(|err| panic!("Failed to serialize status to JSON: {err}"));
    info!(response = status_json, "Agent Control is healthy");

    // Validate infra agent is reporting with local config
    info!("Check infra agent is reporting");
    let nrql_query = format!(
        r#"SELECT * FROM SystemSample WHERE `test_id` = '{test_id}' AND `agentVersion` = '{UPDATE_FROM_INFRA_AGENT_VERSION}' LIMIT 1"#
    );
    info!(nrql = nrql_query, "Checking results of NRQL");
    let retries = 60;
    retry_panic(retries, Duration::from_secs(5), "nrql assertion", || {
        nrql::check_query_results_are_not_empty(&recipe_data.args, &nrql_query)
    });

    // Now change the version for the infra-agent installation, restart AC and check everything all
    // over again.

    // Setup infra-agent config with different version
    info!("Replace infra-agent agent type and version");
    config::modify_agents_config(
        windows::DEFAULT_AC_CONFIG_PATH,
        &update_from_infra_agent_type,
        &update_to_infra_agent_type,
    );
    config::modify_agents_config(
        windows::local_config_path(infra_sub_agent_id),
        UPDATE_FROM_INFRA_AGENT_VERSION,
        update_to_infra_agent_version.to_string().as_str(),
    );

    // Restart service and wait for it to be running
    windows::service::restart_service(SERVICE_NAME, STATUS_RUNNING);

    info!("Waiting 10 seconds for service to start");
    thread::sleep(Duration::from_secs(10));

    windows::service::check_service_status(SERVICE_NAME, STATUS_RUNNING)
        .expect("service should be running");

    info!("Verifying service health");
    let status_endpoint = format!("http://localhost:{DEFAULT_STATUS_PORT}/status");
    let status = retry_panic(30, Duration::from_secs(2), "health check", || {
        check_health(&status_endpoint)
    });

    info!("Agent Control is healthy");
    let status_json = serde_json::to_string_pretty(&status)
        .unwrap_or_else(|err| panic!("Failed to serialize status to JSON: {err}"));
    info!(response = status_json, "Agent Control is healthy");

    // Validate remote configuration has been applied
    info!("Check that remote configuration has been applied and agent update occurred");
    let nrql_query = format!(
        r#"SELECT * FROM SystemSample WHERE `test_id` = '{test_id}' AND `agentVersion` = '{update_to_infra_agent_version}' LIMIT 1"#
    );
    info!(nrql = nrql_query, "Checking results of NRQL");
    let retries = 120; // This might take a while, so duplicating retries
    retry_panic(retries, Duration::from_secs(5), "nrql assertion", || {
        nrql::check_query_results_are_not_empty(&recipe_data.args, &nrql_query)
    });
}
