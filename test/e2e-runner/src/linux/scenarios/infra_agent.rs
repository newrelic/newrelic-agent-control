use crate::common::agent_metadata::{AgentKind, AgentMetadata};
use crate::common::config::{DEBUG_LOGGING_CONFIG, update_config, write_agent_local_config};
use crate::common::nrql::Region;
use crate::common::ohi::{
    EMBEDDED_LINUX_OHI_BINARIES, EMBEDDED_LINUX_OHI_CONFIGS, SHARED_LINUX_FILESYSTEM_DIR,
    check_ohi_shared_filesystem,
};
use crate::common::on_drop::CleanUp;
use crate::common::test::retry_panic;
use crate::common::{InstallationArgs, RecipeData};
use crate::{
    common::nrql,
    linux::{
        self,
        bash::check_file_exists,
        install::{install_agent_control_from_recipe, tear_down_test},
        redis::Redis,
    },
};
use std::time::Duration;
use tracing::info;

pub fn test_installation_with_infra_agent(args: InstallationArgs) {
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

    let _clean_up = CleanUp::new(tear_down_test);

    install_agent_control_from_recipe(&recipe_data);

    // Start a docker container so that we can check nri-docker is working properly
    let _redis = Redis::start();

    let test_id = format!(
        "onhost-e2e-infra-agent_{}",
        jiff::ZonedDateTime::now().strftime("%Y-%m-%d_%H-%M-%S%.3f")
    );

    info!("Setup Agent Control config");
    update_config(
        linux::DEFAULT_AC_CONFIG_PATH,
        format!(
            r#"
host_id: {test_id}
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
  custom_attributes:
    test.id: {test_id}
config_logging:
    logging.yml:
      logs:
      - name: syslog
        file: /var/log/syslog
        attributes:
          host.id: {test_id}
version: {}
"#,
            infra_version
        ),
    );

    linux::service::restart_service(linux::SERVICE_NAME);

    let log_file = linux::sub_agent_log_path(infra_sub_agent_id, "newrelic-infra.log");
    info!(
        path = log_file,
        "Checking the infra-agent log file is created"
    );
    retry_panic(30, Duration::from_secs(2), "infra-agent log file", || {
        check_file_exists(&log_file)
    });

    let nrql_query = format!(r#"SELECT * FROM SystemSample WHERE `host.id` = '{test_id}' LIMIT 1"#);
    info!(
        nrql = nrql_query,
        "Checking results of NRQL to check SystemSample"
    );
    let retries = 60;
    retry_panic(retries, Duration::from_secs(10), "nrql assertion", || {
        nrql::check_query_results_are_not_empty(&recipe_data.args, &nrql_query)
    });

    let nrql_query = format!(r#"SELECT * FROM Log WHERE `host.id` = '{test_id}' LIMIT 1"#);
    info!(nrql = nrql_query, "Checking results of NRQL to check logs");
    let retries = 30;
    retry_panic(retries, Duration::from_secs(10), "nrql assertion", || {
        nrql::check_query_results_are_not_empty(&recipe_data.args, &nrql_query)
    });

    info!("Checking embedded OHI binaries and configs were copied to the shared filesystem");
    retry_panic(
        30,
        Duration::from_secs(2),
        "shared filesystem OHI binaries and configs",
        || {
            check_ohi_shared_filesystem(
                SHARED_LINUX_FILESYSTEM_DIR,
                EMBEDDED_LINUX_OHI_BINARIES.as_slice(),
                EMBEDDED_LINUX_OHI_CONFIGS.as_slice(),
            )
        },
    );

    let nrql_query =
        format!(r#"SELECT * FROM ContainerSample WHERE `test.id` = '{test_id}' LIMIT 1"#);
    info!(
        nrql = nrql_query,
        "Checking results of NRQL to check ContainerSample"
    );
    let retries = 30;
    retry_panic(retries, Duration::from_secs(10), "nrql assertion", || {
        nrql::check_query_results_are_not_empty(&recipe_data.args, &nrql_query)
    });

    info!("Test completed successfully");
}
