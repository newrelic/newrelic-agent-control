use crate::common::RecipeData;
use crate::common::config::update_config;
use crate::common::nrql::Region;
use crate::common::on_drop::CleanUp;
use crate::common::test::unique_test_id;
use crate::common::{FleetControlInstallationArgs, fleet_control_api};
use crate::linux;
use crate::linux::install::{install_agent_control_from_recipe, tear_down_test};
use std::time::Duration;
use tracing::info;

/// Same as the shared debug logging config, but at trace level so that `tear_down_test` prints the
/// "remote config received" line (hash and raw file bodies) from the OpAMP callbacks.
const TRACE_LOGGING_CONFIG: &str = r#"
log:
  level: trace
  file:
    enabled: true
  format:
    target: false
    formatter: pretty
"#;

/// Installs Agent Control with Fleet Control enabled, then triggers Fleet Control tests via API.
///
/// This scenario installs Agent Control from recipe with a fleet-enabled configuration,
/// waits for it to connect to the Fleet Control backend, then delegates to
/// [`fleet_control_api::trigger_and_wait_for_fleet_control_tests`] to run the suite.
/// Only runs on the staging environment.
pub fn test_fleet_control(args: FleetControlInstallationArgs) {
    let fleet_id = &args.fleet_control.fleet_id;
    let fleet_control_token = &args.fleet_control.fleet_control_token;
    let include_test_tags = &args.fleet_control.include_test_tags;
    let test_scenarios = &args.fleet_control.test_scenarios;

    assert_eq!(
        args.installation.nr_region,
        Region::Staging,
        "This test can only run on staging environment"
    );

    info!("Starting Fleet Control E2E test");
    info!("Using Fleet ID: {fleet_id}");

    let recipe_data = RecipeData {
        args: args.installation,
        fleet_enabled: true,
        fleet_id: fleet_id.clone(),
        ..Default::default()
    };

    let _clean_up = CleanUp::new(tear_down_test);

    info!("Installing Agent Control with Fleet Control configuration");
    install_agent_control_from_recipe(&recipe_data);

    let test_id = unique_test_id("onhost-e2e-fleet-control");

    info!("Configuring Agent Control for Fleet Control");
    update_config(
        linux::DEFAULT_AC_CONFIG_PATH,
        format!(
            r#"
host_id: {test_id}
agents:
  infra:
    agent_type: newrelic/com.newrelic.infrastructure:0.1.0
{TRACE_LOGGING_CONFIG}
"#
        ),
    );

    info!("Restarting Agent Control service");
    linux::service::restart_service(linux::SERVICE_NAME);

    // Wait a bit for Agent Control to start and connect to Fleet Control
    info!("Waiting for Agent Control to connect to Fleet Control...");
    std::thread::sleep(Duration::from_secs(30));

    // Trigger Fleet Control tests and wait for completion
    let test_response = fleet_control_api::trigger_and_wait_for_fleet_control_tests(
        fleet_id,
        fleet_control_token,
        include_test_tags,
        test_scenarios,
    );

    // Write test report to JSON file
    fleet_control_api::write_test_report(&test_response);

    // Check if tests failed and exit with error if so
    if test_response.is_failed() {
        panic!(
            "❌ Tests failed: {} failed, {} inconclusive",
            test_response.failed_count, test_response.inconclusive_count
        );
    }
}
