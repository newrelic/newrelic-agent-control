mod common;
mod linux;
mod macos;
mod windows;

use crate::common::ohi_agent::OhiAgentArgs;
use crate::common::{FleetControlApiArgs, FleetControlInstallationArgs, InstallationArgs};
use clap::Parser;
use std::process;
use tracing_subscriber::EnvFilter;

fn main() {
    if cfg!(target_os = "windows") {
        windows::run_windows_e2e()
    } else if cfg!(target_os = "linux") {
        linux::run_linux_e2e()
    } else if cfg!(target_os = "macos") {
        macos::run_macos_e2e()
    } else {
        panic!("Unsupported OS -- only Linux, Windows, and macOS are supported")
    }
    process::exit(0);
}

#[derive(Debug, clap::Subcommand)]
enum LinuxScenarios {
    /// Local installation of Agent Control with Infrastructure Agent. It checks that the infra-agent eventually reports data.
    InfraAgent(InstallationArgs),
    /// Local installation of Agent Control with eBPF agent. Uses the infra agent to generate traffic and checks that
    /// the eBPF agent reports data.
    EBPFAgent(InstallationArgs),
    /// Local installation of Agent Control with NRDot. It checks that nr-dot eventually reports data.
    NrdotAgent(InstallationArgs),
    /// Checks that remote configuration for a sub-agent has been applied.
    RemoteConfig(InstallationArgs),
    /// Checks that the Agent Control proxy support works as expected. It uses mitproxy as a docker service.
    Proxy(InstallationArgs),
    /// Tests Fleet Control integration by installing Agent Control with fleet configuration and triggering Fleet Control tests.
    ///
    /// This relies on polling certain fixed Fleet Control endpoints, failing if the response is not expected or a timeout is reached.
    FleetControl(FleetControlInstallationArgs),
    /// Installs Agent Control with the infra-agent and the provided agent (agent type,
    /// package and config served from a local registry), and verifies that the NRQL assertion passes.
    OhiAgent(OhiAgentArgs),
    /// Triggers Fleet Control tests via API and polls for completion (without installing Agent Control).
    ///
    /// This is useful when Agent Control is already deployed and you only need to trigger and monitor Fleet Control tests.
    /// Requires --fleet-id and --fleet-control-token arguments.
    FleetControlApi(FleetControlApiArgs),
    /// Tests self-update functionality by installing latest released Agent Control, and verifying that AC updates itself,
    /// when instructed via OpAMP, to the current compiled version (pushed to local registry).
    SelfUpdateLatestToCurrent(InstallationArgs),
    /// Self-updates from the current branch build to a published version, then to another, then
    /// rolls back, verifying that it succeeds. See
    /// `returning_to_a_self_updated_version_after_a_cli_reinstall_reuses_the_retained_package`
    /// for the regression test covering the OCI package retention fix specifically.
    SelfUpdateRollback(InstallationArgs),
    /// Installs Agent Control with the infra-agent and nri-redis, spins up a local Redis instance, and verifies that
    /// RedisSample data lands in NRDB.
    NriRedis(InstallationArgs),
    /// Installs Agent Control with the infra-agent and nri-flex.
    /// Checks that data reported by nri-flex lands in NRDB.
    NriFlex(InstallationArgs),
    /// Installs Agent Control with the infra-agent and every OHI sub-agent side-by-side
    /// but does NOT start any monitored service. Verifies from the AC log that the
    /// infra-agent invoked each OHI binary with the expected config
    AllOhisNoService(InstallationArgs),
    /// Installs a pinned older Agent Control release, then upgrades it via the OS package
    /// manager (not the OCI self-update path) to the version under test, and verifies the
    /// service is still enabled and running afterward. Regression test for the preremove.sh fix.
    PackageUpgrade(InstallationArgs),
    /// Starts the infra-agent on a pinned older agent type and package version, then switches both
    /// to the version under test and verifies the updated agent reports data.
    SwitchInfraAgentVersion(InstallationArgs),
    /// Installs Agent Control, runs the bundled uninstall.sh, asserts full removal, then
    /// reinstalls and asserts the service is running and enabled.
    UninstallAndReinstall(InstallationArgs),
    /// Exercises the systemd service lifecycle end to end: breaks the config to force immediate
    /// exits and asserts systemd auto-restarts ≥5 times without setting StartLimitHit, fixes the
    /// config and asserts the service recovers and reports healthy, then stops the healthy
    /// service and asserts the stop completes as a clean exit (not a timeout/signal/kill).
    ServiceLifecycle(InstallationArgs),
    /// Runs Agent Control with the experimental flag that leaves sub-agents running when it stops.
    /// Stops Agent Control and checks the infra-agent keeps running, starts it again and checks it
    /// adopts the same infra-agent process (same pid), then stops it, kills the infra-agent and
    /// checks a new start respawns it.
    DetachedAdoption(InstallationArgs),
}

#[derive(Debug, clap::Subcommand)]
enum WindowsScenarios {
    /// Simple installation of Agent Control on Windows with an Infrastructure Agent.
    InfraAgent(InstallationArgs),
    /// Simple installation of Agent Control on Windows with NRDOT Agent.
    Nrdot(InstallationArgs),
    Proxy(InstallationArgs),
    /// Installs Agent Control with the infra-agent and the provided agent (agent type,
    /// package and config served from a local registry), and verifies that the NRQL assertion passes.
    OhiAgent(OhiAgentArgs),
    /// Checks that remote configuration for a sub-agent has been applied on Windows.
    RemoteConfig(InstallationArgs),
    /// Tests that remote configuration for infra-agent has been applied via fleet management. Includes new version download.
    /// Starts with a local-only installation of AC, then updates the installation to include fleet configuration that should
    /// trigger a sub-agent update.
    SwitchInfraAgentVersion(InstallationArgs),
    /// Tests self-update functionality by installing latest released Agent Control, and verifying that AC updates itself,
    /// when instructed via OpAMP, to the current compiled version (pushed to local registry).
    SelfUpdateLatestToCurrent(InstallationArgs),
    /// Self-updates from the current branch build to a published version, then to another, then
    /// rolls back, verifying that it succeeds. See
    /// `returning_to_a_self_updated_version_after_a_cli_reinstall_reuses_the_retained_package`
    /// for the regression test covering the OCI package retention fix specifically.
    SelfUpdateRollback(InstallationArgs),
    /// Tests Fleet Control integration by installing Agent Control with fleet configuration and triggering Fleet Control tests.
    ///
    /// This relies on polling certain fixed Fleet Control endpoints, failing if the response is not expected or a timeout is reached.
    FleetControl(FleetControlInstallationArgs),
    /// Triggers Fleet Control tests via API and polls for completion (without installing Agent Control).
    ///
    /// This is useful when Agent Control is already deployed and you only need to trigger and monitor Fleet Control tests.
    /// Requires --fleet-id and --fleet-control-token arguments.
    FleetControlApi(FleetControlApiArgs),
    /// Installs Agent Control with the infra-agent and nri-redis, spins up a local Redis instance, and verifies that
    /// RedisSample data lands in NRDB.
    NriRedis(InstallationArgs),
    /// Installs Agent Control with the infra-agent and nri-flex.
    /// Checks that data reported by nri-flex lands in NRDB.
    NriFlex(InstallationArgs),
    /// Installs Agent Control with the infra-agent and every OHI sub-agent side-by-side
    /// but does NOT start any monitored service. Verifies from the AC log that the
    /// infra-agent invoked each OHI binary with the expected config
    AllOhisNoService(InstallationArgs),
    /// Installs Agent Control, runs the bundled uninstall.ps1, asserts full removal, then
    /// reinstalls and asserts the service is running.
    UninstallAndReinstall(InstallationArgs),
    /// Installs Agent Control and runs the bundled uninstall.ps1 script while holding a file
    /// handle open in the install directory. Asserts that the
    /// script emits a warning and does not silently report success.
    UninstallLockedDirectory(InstallationArgs),
    /// Creates an ordinary (non-administrator) local user that pre-creates Agent Control's data
    /// directories before installation, and asserts that the installation is rejected instead of
    /// adopting them. Then takes the directories back as an administrator, as the installer asks,
    /// and asserts that installing succeeds, and that installing again over the result does too.
    PreseededDirectories(InstallationArgs),
    /// Exercises the Windows service lifecycle end to end: breaks the config to force immediate
    /// exits and asserts the SCM restarts the service ≥5 times via Event ID 7031 entries, fixes
    /// the config and asserts the service recovers and reports healthy, then stops the healthy
    /// service and asserts the stop completes gracefully (no new Event ID 7031 entry).
    ServiceLifecycle(InstallationArgs),
}

#[derive(Parser)]
#[command(
    name = "e2e-runner",
    about = "E2E Test Runner for newrelic-agent-control on Linux",
    long_about = "This tool runs end-to-end tests for newrelic-agent-control on Linux.\n
PREREQUISITES:
- Debian package manager
- Systemctl
- Run as root"
)]
struct LinuxCli {
    /// Log level (trace, debug, info, warn, error)
    #[arg(short, long, default_value = "info")]
    log_level: String,

    #[command(subcommand)]
    scenario: LinuxScenarios,
}

#[derive(Parser)]
#[command(
    name = "e2e-runner",
    about = "E2E Test Runner for newrelic-agent-control on Windows",
    long_about = "This tool runs end-to-end tests for newrelic-agent-control on Windows.\n
PREREQUISITES:
- Run as Administrator"
)]
struct WindowsCli {
    /// Log level (trace, debug, info, warn, error)
    #[arg(short, long, default_value = "info")]
    log_level: String,

    #[command(subcommand)]
    scenario: WindowsScenarios,
}

#[derive(Debug, clap::Subcommand)]
enum MacOSScenarios {
    /// Triggers Fleet Control tests via API and polls for completion (without installing Agent Control).
    ///
    /// This is useful when Agent Control is already deployed (e.g., in a minikube cluster) and you only need to trigger and monitor Fleet Control tests from macOS.
    /// Requires --fleet-id and --fleet-control-token arguments.
    FleetControlApi(FleetControlApiArgs),
}

#[derive(Parser)]
#[command(
    name = "e2e-runner",
    about = "E2E Test Runner for newrelic-agent-control on macOS",
    long_about = "This tool runs end-to-end tests for newrelic-agent-control on macOS."
)]
struct MacOSCli {
    /// Log level (trace, debug, info, warn, error)
    #[arg(short, long, default_value = "info")]
    log_level: String,

    #[command(subcommand)]
    scenario: MacOSScenarios,
}

fn init_logging(level: &str) {
    tracing_subscriber::fmt()
        .with_target(false)
        .with_env_filter(EnvFilter::new(level))
        .init();
}
