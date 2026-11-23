use crate::common::agent_metadata::{AgentKind, AgentMetadata};
use crate::common::config::nrdot_config;
use crate::common::config::{DEBUG_LOGGING_CONFIG, update_config, write_agent_local_config};
use crate::common::on_drop::CleanUp;
use crate::common::test::retry_panic;
use crate::common::{InstallationArgs, RecipeData};
use crate::linux::bash::check_file_exists;
use crate::linux::install::tear_down_test;
use crate::{
    common::nrql,
    linux::{self, install::install_agent_control_from_recipe},
};
use std::time::Duration;
use tracing::info;

pub fn test_nrdot_agent(args: InstallationArgs) {
    let AgentMetadata {
        sub_agent_id: nrdot_sub_agent_id,
        agent_type_id: nrdot_agent_type,
        package_version: nrdot_version,
    } = args.agent(AgentKind::Nrdot);
    let recipe_data = RecipeData {
        args,
        recipe_list: "agent-control".to_string(),
        ..Default::default()
    };

    let _clean_up = CleanUp::new(tear_down_test);

    install_agent_control_from_recipe(&recipe_data);
    let test_id = format!(
        "onhost-e2e-infra-agent_{}",
        jiff::ZonedDateTime::now().strftime("%Y-%m-%d_%H-%M-%S%.3f")
    );

    info!("Setup Agent Control config with nr-dot");
    update_config(
        linux::DEFAULT_AC_CONFIG_PATH,
        format!(
            r#"
host_id: {test_id}
agents:
  {nrdot_sub_agent_id}:
    agent_type: {nrdot_agent_type}
{DEBUG_LOGGING_CONFIG}
"#
        ),
    );

    write_agent_local_config(
        &linux::local_config_path(nrdot_sub_agent_id),
        nrdot_config(&nrdot_version),
    );

    linux::service::restart_service(linux::SERVICE_NAME);

    let log_file = linux::sub_agent_log_path(nrdot_sub_agent_id, "nrdot-collector.log");
    info!(path = log_file, "Checking the nr-dot log file is created");
    retry_panic(30, Duration::from_secs(2), "nr-dot log file", || {
        check_file_exists(&log_file)
    });

    let nrql_query = format!(
        r#"SELECT `system.memory.utilization` FROM Metric WHERE `host.id` = '{test_id}' LIMIT 1"#
    );
    info!(nrql = nrql_query, "Checking results of NRQL");
    let retries = 60;
    retry_panic(retries, Duration::from_secs(10), "nrql assertion", || {
        nrql::check_query_results_are_not_empty(&recipe_data.args, &nrql_query)
    });
}
