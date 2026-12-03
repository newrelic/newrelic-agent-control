use crate::common::fleet_control_api;
use crate::{WindowsCli, WindowsScenarios, init_logging};
use clap::Parser;

pub mod install;
pub mod redis;
pub mod scenarios;

mod powershell;
mod service;
mod utils;

const AGENT_CONTROL_DIRS: &[&str] = &[
    r"C:\Program Files\New Relic\newrelic-agent-control\",
    r"C:\ProgramData\New Relic\newrelic-agent-control\",
];

pub const DEFAULT_AC_CONFIG_PATH: &str =
    r"C:\Program Files\New Relic\newrelic-agent-control\local-data\agent-control\local_config.yaml";

const DEFAULT_LOG_PATH: &str =
    r"C:\ProgramData\New Relic\newrelic-agent-control\log\agent-control\";

/// Path of `file_name` inside the log directory Agent Control creates for the sub-agent
/// (`${nr-path:log_dir}`).
pub fn sub_agent_log_path(agent_id: &str, file_name: &str) -> String {
    format!(r"C:\ProgramData\New Relic\newrelic-agent-control\log\{agent_id}\{file_name}")
}

/// Directory where the infra-agent writes its own log file (`NRIA_APP_DATA_DIR` in its agent
/// type).
pub fn infra_agent_log_path(agent_id: &str) -> String {
    format!(
        r"C:\ProgramData\New Relic\newrelic-agent-control\filesystem\{agent_id}\newrelic-infra\"
    )
}

pub fn local_config_path(agent_id: &str) -> String {
    format!(
        r"C:\Program Files\New Relic\newrelic-agent-control\local-data\{agent_id}\local_config.yaml"
    )
}

/// Run Windows e2e corresponding scenario which will panic on failure
pub fn run_windows_e2e() {
    let cli = WindowsCli::parse();
    init_logging(&cli.log_level);

    // Run the requested test
    match cli.scenario {
        WindowsScenarios::InfraAgent(args) => {
            scenarios::installation_infra_agent::test_infra_agent(args);
        }
        WindowsScenarios::Proxy(args) => {
            scenarios::proxy::test_proxy(args);
        }
        WindowsScenarios::Nrdot(args) => {
            scenarios::installation_nrdot::test_nrdot(args);
        }
        WindowsScenarios::RemoteConfig(args) => {
            scenarios::remote_config::test_remote_config_is_applied(args);
        }
        WindowsScenarios::SwitchInfraAgentVersion(args) => {
            scenarios::switch_infra_agent_version::switch_infra_agent_version(args);
        }
        WindowsScenarios::SelfUpdateLatestToCurrent(args) => {
            scenarios::self_update::test_self_update_from_latest_to_current(args);
        }
        WindowsScenarios::SelfUpdateRollback(args) => {
            scenarios::self_update::test_self_update_rollback(args);
        }
        WindowsScenarios::FleetControl(args) => {
            scenarios::fleet_control::test_fleet_control(args);
        }
        WindowsScenarios::FleetControlApi(args) => {
            fleet_control_api::run_fleet_control_api(&args.fleet_control);
        }
        WindowsScenarios::NriRedis(args) => {
            scenarios::nri_redis::test_nri_redis(args);
        }
        WindowsScenarios::OhiAgent(args) => {
            scenarios::ohi_agent::test_ohi_agent(args);
        }
        WindowsScenarios::NriFlex(args) => {
            scenarios::nri_flex::test_nri_flex(args);
        }
        WindowsScenarios::AllOhisNoService(args) => {
            scenarios::all_ohis_no_service::test_all_ohis_no_service(args);
        }
        WindowsScenarios::UninstallAndReinstall(args) => {
            scenarios::uninstall::test_uninstall_and_reinstall(args);
        }
        WindowsScenarios::UninstallLockedDirectory(args) => {
            scenarios::uninstall::test_uninstall_locked_directory(args);
        }
        WindowsScenarios::PreseededDirectories(args) => {
            scenarios::preseeded_directories::test_preseeded_directories(args);
        }
        WindowsScenarios::PreseededDirectoriesRemediated(args) => {
            scenarios::preseeded_directories::test_preseeded_directories_remediated(args);
        }
        WindowsScenarios::ReinstallOverOwnDirectories(args) => {
            scenarios::preseeded_directories::test_reinstall_over_own_directories(args);
        }
        WindowsScenarios::ServiceLifecycle(args) => {
            scenarios::service_lifecycle::test_service_lifecycle(args);
        }
    }
}
