//! Command line interface for the agent control.
//!
//! Parses the command line arguments and decides how the application runs as defined in [Command].

use crate::agent_control::config::AgentControlConfig;
use crate::agent_control::defaults::ENVIRONMENT_VARIABLES_FILE_NAME;
use crate::agent_control::version_updater::on_host::verify::CommandResult;
use crate::agent_control::{
    config_repository::{repository::AgentControlConfigLoader, store::AgentControlConfigStore},
    run::BasePaths,
};
use crate::command::on_host_checks::config::check_config;
use crate::command::on_host_checks::opamp::check_connectivity;
use crate::environment::Environment;
use crate::event::ApplicationEvent;
use crate::event::channel::{EventConsumer, EventPublisher, pub_sub};
use crate::instrumentation::config::logs::config::LoggingConfig;
use crate::instrumentation::tracing::{
    TracingConfig, TracingGuardBox, try_init_stderr_tracing, try_init_tracing,
};
use crate::on_host::file_store::FileStore;
use crate::sub_agent::on_host::managed_process::{StopReport, stop_groups_of_trackers};
use crate::sub_agent::on_host::process_group_tracker::trackers_of_detached_groups;
use crate::utils::binary_metadata::binary_metadata;
use crate::utils::env_var::load_env_yaml_file;
#[cfg(not(feature = "disable-asroot"))]
use crate::utils::is_elevated::is_elevated;
use crate::values::ConfigRepo;
use clap::{Parser, Subcommand};
#[cfg(target_family = "windows")]
use job_object::{SE_CREATE_PERMANENT_PRIVILEGE, enable_privilege};
use std::error::Error;
use std::fmt::{Display, Formatter};
#[cfg(target_family = "windows")]
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;
use tracing::{error, info};

mod on_host_checks;

#[cfg(target_os = "windows")]
pub mod windows;

/// All possible errors that can happen while running the initialization.
#[derive(Debug, thiserror::Error)]
pub enum InitError {
    /// The config could not be read
    #[error("could not read Agent Control config from {0}: {1}")]
    LoaderError(String, String),
    /// The configuration is invalid
    #[error("invalid configuration: {0}")]
    InvalidConfig(String),
}

/// Command line arguments for Agent Control, as parsed by [`clap`].
#[derive(Parser, Debug)]
#[command(
    author,
    about = "New Relic Agent Control\n\
                  When run without a subcommand, starts the agent control as a long-running process \
                  that monitors and manages agents.\n\
                  Use 'verify', 'version' or 'stop-agents' subcommands for specific tasks.",
    long_about = "New Relic Agent Control\n\
                  When run without a subcommand, starts the agent control as a long-running process \
                  that monitors and manages agents.\n\
                  Use 'verify', 'version' or 'stop-agents' subcommands for specific tasks."
)]
pub struct Command {
    /// The subcommand to execute. Defaults to `Run` if not specified for backward compatibility.
    #[command(subcommand)]
    pub subcommand: Option<SubCommand>,

    /// Arguments for the Run command (flattened for backward compatibility)
    #[command(flatten)]
    pub args: Args,
}

/// Available subcommands for Agent Control
#[derive(Subcommand, Debug)]
pub enum SubCommand {
    /// Print version information
    Version,
    /// Verify the agent control configuration and ability to be run
    Verify,
    /// On-host only: stop the sub-agents a previous Agent Control run left running. It finds them
    /// through their cgroup (Linux) or permanent Job Object (Windows), which exist only when Agent
    /// Control ran with `--experimental-detach-sub-agents-on-stop`. Stop Agent Control first.
    StopAgents(StopAgentsArgs),
}

/// Arguments of the `stop-agents` subcommand
#[derive(Debug, clap::Args)]
pub struct StopAgentsArgs {
    /// Time to wait for each sub-agent to stop gracefully before it is killed.
    #[arg(long, default_value = "10s", value_parser = parse_timeout)]
    pub timeout: Duration,
}

fn parse_timeout(value: &str) -> Result<Duration, String> {
    duration_str::parse(value)
}

impl Display for SubCommand {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        let arg = match self {
            SubCommand::Version => format!("{:?}", self).to_lowercase(),
            SubCommand::Verify => format!("{:?}", self).to_lowercase(),
            SubCommand::StopAgents(_) => "stop-agents".to_string(),
        };
        write!(f, "{}", arg)
    }
}

/// Environment variable overriding the local directory. The self-update sets it on the verify
/// process (rather than passing a flag) so that binaries that don't know it simply ignore it.
#[cfg(debug_assertions)]
pub const LOCAL_DIR_ENV_VAR: &str = "NR_AC_LOCAL_DIR";
/// Environment variable overriding the remote directory, see [`LOCAL_DIR_ENV_VAR`].
#[cfg(debug_assertions)]
pub const REMOTE_DIR_ENV_VAR: &str = "NR_AC_REMOTE_DIR";

/// Args contains the list of available args for the agentControl run command
#[derive(Debug, Default, clap::Parser)]
pub struct Args {
    /// Overrides the default local configuration path `/etc/newrelic-agent-control/`.
    #[cfg(debug_assertions)]
    #[arg(long, env = LOCAL_DIR_ENV_VAR)]
    local_dir: Option<std::path::PathBuf>,

    /// Overrides the default remote configuration path `/var/lib/newrelic-agent-control`.
    #[cfg(debug_assertions)]
    #[arg(long, env = REMOTE_DIR_ENV_VAR)]
    remote_dir: Option<std::path::PathBuf>,

    /// Overrides the default log path `/var/log/newrelic-agent-control`.
    #[cfg(debug_assertions)]
    #[arg(long)]
    logs_dir: Option<std::path::PathBuf>,

    /// Experimental, on-host only: leave the sub-agent processes running when Agent Control stops
    /// (termination signal, service stop or self-update) instead of terminating them.
    #[arg(long, hide = true)]
    experimental_detach_sub_agents_on_stop: bool,
}

/// Minimal context shared by all commands
pub struct BootstrapContext {
    /// Agent Control bootstrap configuration (built with runtime information but with no remote)
    pub bootstrap_config: AgentControlConfig,
    /// Agent Control directories where configuration and logs are stored
    pub base_paths: BasePaths,
}

/// Context passed to the main loop, containing all initialized components.
pub struct Context {
    /// Context used to build and start [crate::agent_control::AgentControl]
    pub ac_runner_context: RunnerContext,
    /// A handler used to signal the application to stop when running as a Windows Service
    #[cfg(target_family = "windows")]
    pub stop_handler: Option<windows::WindowsServiceStopHandler>,
}

/// Runtime information used to build and start agent control
pub struct RunnerContext {
    /// Agent Control bootstrap configuration (built with runtime information but with no remote)
    pub bootstrap_config: AgentControlConfig,
    /// Agent Control directories where configuration and logs are stored
    pub base_paths: BasePaths,
    /// Running mode for the supported implementations as defined in [Environment].
    pub running_mode: Environment,
    /// The consuming end of the internal application event bus.
    pub application_event_consumer: EventConsumer<ApplicationEvent>,
    /// Overrides the binary that on-host self-update replaces. `None` means the current executable.
    pub self_replace_target: Option<std::path::PathBuf>,
    /// Leaves the sub-agent processes running when Agent Control stops. Only honored on-host.
    pub detach_sub_agents_on_stop: bool,
}

impl Command {
    /// Runs the provided main function or shows the binary information according to commands
    pub fn execute<F>(
        running_mode: Environment,
        main_fn: F,
        #[cfg(target_os = "windows")] as_windows_service: bool,
    ) -> ExitCode
    where
        F: FnOnce(Context) -> Result<(), Box<dyn Error>>,
    {
        let parsed = Command::parse();

        match parsed.subcommand {
            Some(SubCommand::Version) => Command::print_version(running_mode),
            Some(SubCommand::Verify) => {
                let (exit_code, message) = match Command::verify(&parsed.args) {
                    Ok(_) => (ExitCode::SUCCESS, "Verification succeeded".to_string()),
                    Err(err) => (ExitCode::FAILURE, err.to_string()),
                };

                let output = serde_json::to_string(&CommandResult { message })
                    .unwrap_or_else(|e| format!("failed to serialize command result: {e}"));
                println!("{}", output);

                exit_code
            }
            Some(SubCommand::StopAgents(args)) => Command::stop_agents(running_mode, &args),
            None => {
                // For backward compatibility, default to Run command using flattened args
                Command::run(
                    running_mode,
                    main_fn,
                    &parsed.args,
                    #[cfg(target_os = "windows")]
                    as_windows_service,
                )
            }
        }
    }

    /// Handles the stop-agents command. It succeeds when it stopped sub-agents and when it found
    /// none, so an uninstall can always run it.
    fn stop_agents(running_mode: Environment, args: &StopAgentsArgs) -> ExitCode {
        if let Err(err) = try_init_stderr_tracing(&LoggingConfig::default()) {
            eprintln!("failed to initialize tracing: {err}");
            return ExitCode::FAILURE;
        }

        match Command::run_stop_agents(running_mode, args) {
            Ok(report) => {
                if report.is_empty() {
                    info!("No sub-agents found");
                } else {
                    info!(
                        stopped = report.stopped.len(),
                        removed = report.removed.len(),
                        failed = report.failed.len(),
                        "Finished stopping the sub-agents"
                    );
                }
                stop_agents_exit_code(&report)
            }
            Err(err) => {
                error!("Failed to stop the sub-agents: {err}");
                ExitCode::FAILURE
            }
        }
    }

    fn run_stop_agents(
        running_mode: Environment,
        args: &StopAgentsArgs,
    ) -> Result<StopReport, Box<dyn Error>> {
        if matches!(running_mode, Environment::K8s) {
            return Err("stop-agents is only supported on-host".into());
        }

        // The cgroups and Job Objects that hold the sub-agents are only reachable as root or
        // Administrator, as when Agent Control creates them.
        #[cfg(not(feature = "disable-asroot"))]
        if !is_elevated()? {
            return Err("Program must run with elevated permissions".into());
        }

        // The Job Objects belong to the account Agent Control runs as, SYSTEM when it is the service.
        #[cfg(target_family = "windows")]
        enable_privilege(SE_CREATE_PERMANENT_PRIVILEGE).map_err(|err| {
            format!(
                "{err}; on Windows run stop-agents as the account Agent Control runs as (SYSTEM)"
            )
        })?;

        let trackers = trackers_of_detached_groups()?;
        Ok(stop_groups_of_trackers(&trackers, args.timeout)?)
    }

    /// Handles the version command
    fn print_version(running_mode: Environment) -> ExitCode {
        println!("{}", binary_metadata(running_mode));
        ExitCode::SUCCESS
    }

    /// Handles the run command
    fn run<F>(
        running_mode: Environment,
        main_fn: F,
        args: &Args,
        #[cfg(target_os = "windows")] as_windows_service: bool,
    ) -> ExitCode
    where
        F: FnOnce(Context) -> Result<(), Box<dyn Error>>,
    {
        match Command::build_context(
            running_mode,
            args,
            #[cfg(target_os = "windows")]
            as_windows_service,
        ) {
            Err(err) => {
                // On Windows, `build_context` already logged the failure to the default log file. We are
                // leveraging eprintln here for console runs, where stderr is still visible.
                eprintln!("Failed building the run context {}", err);
                ExitCode::FAILURE
            }
            // `_tracer` stays alive until `run_main` (and its terminal log) returns.
            Ok((_tracer, run_context)) => Command::run_main(run_context, main_fn),
        }
    }

    /// Runs `main_fn` and logs the terminal outcome.
    fn run_main<F>(run_context: Context, main_fn: F) -> ExitCode
    where
        F: FnOnce(Context) -> Result<(), Box<dyn Error>>,
    {
        match main_fn(run_context) {
            Ok(_) => {
                info!("The agent control main process exited successfully");
                ExitCode::SUCCESS
            }
            Err(err) => {
                error!("The agent control main process exited with an error: {err}");
                ExitCode::FAILURE
            }
        }
    }

    fn resolve_base_paths(
        #[cfg_attr(not(debug_assertions), allow(unused_variables))] args: &Args,
    ) -> BasePaths {
        let base_paths = BasePaths::default();

        #[cfg(debug_assertions)]
        let base_paths = set_debug_dirs(base_paths, args);

        base_paths
    }

    fn build_bootstrap_context(args: &Args) -> Result<BootstrapContext, Box<dyn Error>> {
        let base_paths = Self::resolve_base_paths(args);

        let env_file_path = base_paths.local_dir.join(ENVIRONMENT_VARIABLES_FILE_NAME);
        if env_file_path.exists() {
            load_env_yaml_file(env_file_path.as_path())
                .map_err(|e| format!("Failed to load environment: {e}"))?;
        }

        let bootstrap_config = Self::build_bootstrap_config(&base_paths)?;

        Ok(BootstrapContext {
            bootstrap_config,
            base_paths,
        })
    }

    /// Builds the complete context required to execute the application.
    /// The tracer is returned separately from [Context] so the caller can keep it alive for as
    /// long as it needs to log, rather than tying its lifetime to `main_fn`'s argument.
    /// On Windows, if the context cannot be built, the failure is logged to the default log file before returning.
    fn build_context(
        running_mode: Environment,
        args: &Args,
        #[cfg(target_os = "windows")] as_windows_service: bool,
    ) -> Result<(Vec<TracingGuardBox>, Context), Box<dyn Error>> {
        // We need to create the pub_sub here so the Windows Service Stop handler is capable
        // of publishing a stop signal to the application for a Graceful Shutdown.
        let (application_event_publisher, application_event_consumer) = pub_sub();

        #[cfg(target_family = "windows")]
        let stop_handler = as_windows_service
            .then(|| windows::setup_windows_service(application_event_publisher.clone()))
            .transpose()
            .map_err(|e| {
                let err = format!("Failed to setup Windows service: {e}");
                log_bootstrap_failure(args, &err);
                Box::<dyn Error>::from(err)
            })?;

        // Running as a Windows Service hands shutdown off to the SCM instead.
        #[cfg(target_family = "windows")]
        let needs_ctrlc_handler = stop_handler.is_none();
        #[cfg(not(target_family = "windows"))]
        let needs_ctrlc_handler = true;

        let runner_context = Self::build_runner_context(
            running_mode,
            args,
            application_event_publisher,
            application_event_consumer,
            needs_ctrlc_handler,
        );
        #[cfg(target_family = "windows")]
        let runner_context = runner_context.inspect_err(|err| log_bootstrap_failure(args, err));
        let (tracer, ac_runner_context) = runner_context?;

        Ok((
            tracer,
            Context {
                ac_runner_context,
                #[cfg(target_family = "windows")]
                stop_handler,
            },
        ))
    }

    /// Builds the [RunnerContext] and initializes tracing: the fallible part of [Self::build_context].
    /// It deliberately doesn't receive the Windows service stop handler, so an early return here
    /// can't drop it (reporting the service as stopped) before the caller has logged the failure.
    fn build_runner_context(
        running_mode: Environment,
        args: &Args,
        application_event_publisher: EventPublisher<ApplicationEvent>,
        application_event_consumer: EventConsumer<ApplicationEvent>,
        needs_ctrlc_handler: bool,
    ) -> Result<(Vec<TracingGuardBox>, RunnerContext), Box<dyn Error>> {
        if needs_ctrlc_handler {
            create_shutdown_signal_handler(application_event_publisher)
                .map_err(|e| format!("Failed to create shutdown signal handler: {e}"))?;
        }

        let BootstrapContext {
            base_paths,
            bootstrap_config,
        } = Self::build_bootstrap_context(args)?;

        let config_folder_name = base_paths.local_dir.display().to_string();

        // On-host deployments set NEW_RELIC_LICENSE_KEY; K8s deployments set NR_LICENSE_KEY.
        let api_key = bootstrap_config
            .fleet_control
            .as_ref()
            .and_then(|fc| {
                fc.headers
                    .get(crate::cli::on_host::config_gen::NR_OTLP_API_KEY_HEADER)
            })
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string())
            .or_else(|| std::env::var(crate::cli::on_host::config_gen::NR_LICENSE_ENV_VAR).ok())
            .or_else(|| {
                std::env::var(crate::cli::on_host::config_gen::K8S_NR_LICENSE_ENV_VAR).ok()
            });
        let default_otel_headers: std::collections::HashMap<String, String> = api_key
            .map(|key| {
                [(
                    crate::cli::on_host::config_gen::NR_OTLP_API_KEY_HEADER.to_string(),
                    key,
                )]
                .into()
            })
            .unwrap_or_default();
        let tracing_config = TracingConfig::from_logging_path(base_paths.log_dir.clone())
            .with_logging_config(bootstrap_config.log.clone())
            .with_instrumentation_config(
                bootstrap_config
                    .self_instrumentation
                    .clone()
                    .with_proxy_config(bootstrap_config.proxy.clone())
                    .with_headers_if_missing(default_otel_headers),
            );
        let tracer = try_init_tracing(tracing_config)
            .map_err(|e| format!("Error on Agent Control tracing initialization: {e}"))?;

        info!("{}", binary_metadata(running_mode));
        info!("Starting NewRelic Agent Control with config folder '{config_folder_name}'",);

        Ok((
            tracer,
            RunnerContext {
                bootstrap_config,
                base_paths,
                running_mode,
                application_event_consumer,
                // None uses the current running executable.
                self_replace_target: None,
                detach_sub_agents_on_stop: args.experimental_detach_sub_agents_on_stop,
            },
        ))
    }

    /// Builds the Agent Control configuration required to execute the application.
    /// Besides loading the configuration, it resolves specific environment variables that need to be resolved
    /// at runtime.
    fn build_bootstrap_config(base_paths: &BasePaths) -> Result<AgentControlConfig, InitError> {
        let file_store = Arc::new(FileStore::new_local_fs(
            base_paths.local_dir.clone(),
            base_paths.remote_dir.clone(),
        ));
        // AC config is treated as other agents configs and the location of the local config file follows the same
        // fs layout. Example for linux is expected to be in '/etc/newrelic-agent-control/local-data/agent-control/'
        // In both K8s and onHost we read here the agent-control config that is used to bootstrap the AC from file.
        // In the K8s such config is used create the k8s client to create the storer that reads configs from configMaps.
        // The real configStores are created in the run fn, the onhost reads file, the k8s one reads configMaps.
        let agent_control_config_repository = ConfigRepo::new(file_store);

        let mut agent_control_config =
            AgentControlConfigStore::new(Arc::new(agent_control_config_repository))
                .load()
                .map_err(|err| {
                    InitError::LoaderError(
                        base_paths.local_dir.to_string_lossy().to_string(),
                        err.to_string(),
                    )
                })?;

        agent_control_config.proxy = agent_control_config
            .proxy
            .clone()
            .try_with_url_from_env()
            .map_err(|err| InitError::InvalidConfig(err.to_string()))?;

        Ok(agent_control_config)
    }

    fn verify(args: &Args) -> Result<(), Box<dyn std::error::Error>> {
        try_init_stderr_tracing(&LoggingConfig::default())
            .map_err(|e| format!("failed to initialize tracing: {e}"))?;

        // `verify` is a dry run of startup that the self-update runs against the new binary
        // before applying it. It checks the same preconditions as a real start (elevation and,
        // on Windows, SeCreatePermanentPrivilege, needed to create the Job Objects that track
        // sub-agents) so a binary that would fail to start is rejected, even though no
        // sub-agent is launched here.
        #[cfg(not(feature = "disable-asroot"))]
        if !is_elevated()? {
            return Err("Program must run with elevated permissions".into());
        }

        #[cfg(target_family = "windows")]
        enable_privilege(SE_CREATE_PERMANENT_PRIVILEGE)?;

        let verified_config =
            check_config(args).map_err(|err| format!("configuration check failed: {err}"))?;

        if verified_config.maybe_opamp.is_some() {
            check_connectivity(verified_config)
                .map_err(|err| format!("OpAMP connectivity check failed: {err}"))?;
        } else {
            info!("OpAMP configuration not found. Skipping OpAMP connectivity check.");
        }

        Ok(())
    }
}

/// Fails only when a sub-agent could not be stopped: finding none is not an error.
fn stop_agents_exit_code(report: &StopReport) -> ExitCode {
    if report.has_failures() {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

/// Logs a failure to build the run context to the default log file, flushing it before returning.
/// Windows only: services have no visible stderr, so the log file is the only place the failure shows up.
/// Tracing is initialized in the last fallible step of building the context, so it isn't set at this
/// point, and stderr is lost when running as a service. Should a subscriber already be set,
/// `try_init_tracing` returns an error that is ignored and the failure goes to that subscriber.
#[cfg(target_family = "windows")]
fn log_bootstrap_failure(args: &Args, err: &impl Display) {
    let _tracer = try_init_tracing(bootstrap_failure_tracing_config(
        Command::resolve_base_paths(args).log_dir,
    ));
    error!("Failed building the run context: {err}");
}

/// Tracing config used to record startup failures that happen before the configured tracing is
/// initialized: file logging in the default log directory with default settings.
#[cfg(target_family = "windows")]
fn bootstrap_failure_tracing_config(log_dir: PathBuf) -> TracingConfig {
    TracingConfig::from_logging_path(log_dir)
        .with_logging_config(bootstrap_failure_logging_config())
}

#[cfg(target_family = "windows")]
fn bootstrap_failure_logging_config() -> LoggingConfig {
    let mut logging_config = LoggingConfig::default();
    logging_config.file.enabled = true;
    logging_config
}

/// Enables using the typical keypress (Ctrl-C) to stop the agent control process at any moment.
///
/// This means sending [ApplicationEvent::StopRequested] to the agent control event processor
/// so it can release all resources.
fn create_shutdown_signal_handler(
    publisher: EventPublisher<ApplicationEvent>,
) -> Result<(), ctrlc::Error> {
    ctrlc::set_handler(move || {
        info!("Received SIGINT (Ctrl-C). Stopping agent control");
        let _ = publisher
            .publish(ApplicationEvent::StopRequested)
            .inspect_err(|e| error!("Could not send agent control stop request: {}", e));
    })
    .inspect_err(|e| error!("Could not set signal handler: {e}"))
}

#[cfg(debug_assertions)]
/// Set path override if local_dir, remote_dir, and logs_dir flags are set
fn set_debug_dirs(base_paths: BasePaths, args: &Args) -> BasePaths {
    let mut base_paths = base_paths;

    if let Some(ref local_path) = args.local_dir {
        base_paths.local_dir = local_path.to_path_buf();
    }
    if let Some(ref remote_path) = args.remote_dir {
        base_paths.remote_dir = remote_path.to_path_buf();
    }
    if let Some(ref log_path) = args.logs_dir {
        base_paths.log_dir = log_path.to_path_buf();
    }

    base_paths
}

#[cfg(test)]
mod tests {
    use super::*;

    impl Default for StopAgentsArgs {
        fn default() -> Self {
            Self {
                timeout: Duration::from_secs(10),
            }
        }
    }

    use crate::agent_control::agent_id::AgentID;
    use crate::agent_type::runtime_config::on_host::executable::ExecId;
    use crate::instrumentation::config::logs::config::LoggingConfig;
    use crate::instrumentation::tracing_layers::file::file;
    use crate::sub_agent::config_hash::ConfigHash;
    use crate::sub_agent::on_host::process_group_tracker::GroupPrefix;
    use tracing_subscriber::layer::SubscriberExt;

    #[test]
    fn test_subcommand_display() {
        assert_eq!(SubCommand::Version.to_string(), "version");
        assert_eq!(SubCommand::Verify.to_string(), "verify");
        assert_eq!(
            SubCommand::StopAgents(StopAgentsArgs::default()).to_string(),
            "stop-agents"
        );
    }

    fn parse_stop_agents(args: &[&str]) -> Result<StopAgentsArgs, clap::Error> {
        let args = ["newrelic-agent-control", "stop-agents"]
            .into_iter()
            .chain(args.iter().copied());
        match Command::try_parse_from(args)?.subcommand {
            Some(SubCommand::StopAgents(args)) => Ok(args),
            other => panic!("expected the stop-agents subcommand, got {other:?}"),
        }
    }

    #[test]
    fn stop_agents_waits_ten_seconds_by_default() {
        assert_eq!(
            parse_stop_agents(&[]).unwrap().timeout,
            Duration::from_secs(10)
        );
    }

    #[test]
    fn stop_agents_takes_the_timeout_as_a_duration() {
        let args = parse_stop_agents(&["--timeout", "3s"]).unwrap();

        assert_eq!(args.timeout, Duration::from_secs(3));
    }

    #[test]
    fn stop_agents_rejects_a_timeout_that_is_not_a_duration() {
        assert!(parse_stop_agents(&["--timeout", "soon"]).is_err());
    }

    fn report(stopped: usize, removed: usize, failed: usize) -> StopReport {
        let prefix = || {
            GroupPrefix::new(
                &"agent-a".parse::<AgentID>().unwrap(),
                &"exec".parse::<ExecId>().unwrap(),
                &ConfigHash::test_default(),
            )
        };
        StopReport {
            stopped: (0..stopped).map(|_| prefix()).collect(),
            removed: (0..removed).map(|_| prefix()).collect(),
            failed: (0..failed)
                .map(|_| (prefix(), "failed".to_string()))
                .collect(),
        }
    }

    #[test]
    fn stop_agents_succeeds_when_it_stopped_or_found_nothing() {
        for report in [report(0, 0, 0), report(2, 0, 0), report(1, 1, 0)] {
            assert_eq!(
                format!("{:?}", stop_agents_exit_code(&report)),
                format!("{:?}", ExitCode::SUCCESS)
            );
        }
    }

    #[test]
    fn stop_agents_fails_when_any_group_failed_to_stop() {
        assert_eq!(
            format!("{:?}", stop_agents_exit_code(&report(2, 0, 1))),
            format!("{:?}", ExitCode::FAILURE)
        );
    }

    #[test]
    fn stop_agents_is_not_available_on_kubernetes() {
        let err =
            Command::run_stop_agents(Environment::K8s, &StopAgentsArgs::default()).unwrap_err();

        assert_eq!(err.to_string(), "stop-agents is only supported on-host");
    }

    #[test]
    fn terminal_log_is_lost_when_logged_after_the_tracer_is_dropped() {
        let log_dir = tempfile::tempdir().unwrap();
        let mut config = LoggingConfig::default();
        config.file.enabled = true;

        let (layer, guard) = file(&config, log_dir.path().to_path_buf())
            .unwrap()
            .expect("file logging should be enabled");
        let subscriber = tracing_subscriber::registry().with(layer);

        tracing::subscriber::with_default(subscriber, || {
            drop(guard);
            error!("terminal message that never reaches the file");
        });

        assert!(
            !all_file_contents(log_dir.path())
                .contains("terminal message that never reaches the file"),
            "log line emitted after the tracer was dropped should not have reached the file"
        );
    }

    #[cfg(target_family = "windows")]
    #[test]
    fn bootstrap_failure_tracing_config_logs_to_the_default_log_dir() {
        let log_dir = tempfile::tempdir().unwrap();
        let (layer, guard) = file(
            &bootstrap_failure_logging_config(),
            log_dir.path().to_path_buf(),
        )
        .unwrap()
        .expect("file logging should be enabled");
        let subscriber = tracing_subscriber::registry().with(layer);

        tracing::subscriber::with_default(subscriber, || {
            error!("startup failure before tracing init");
        });
        drop(guard);

        assert!(all_file_contents(log_dir.path()).contains("startup failure before tracing init"));
    }

    #[test]
    fn run_main_preserves_the_terminal_error_log_line() {
        let log_dir = tempfile::tempdir().unwrap();
        let mut config = LoggingConfig::default();
        config.file.enabled = true;

        let (layer, guard) = file(&config, log_dir.path().to_path_buf())
            .unwrap()
            .expect("file logging should be enabled");
        let subscriber = tracing_subscriber::registry().with(layer);

        let (_publisher, application_event_consumer) = pub_sub();
        let run_context = Context {
            ac_runner_context: RunnerContext {
                bootstrap_config: AgentControlConfig::default(),
                base_paths: BasePaths::default(),
                running_mode: Environment::Linux,
                application_event_consumer,
                self_replace_target: None,
                detach_sub_agents_on_stop: false,
            },
            #[cfg(target_family = "windows")]
            stop_handler: None,
        };

        tracing::subscriber::with_default(subscriber, || {
            let _ = Command::run_main(run_context, |_ctx| Err("boom".into()));
            drop(guard);
        });

        assert!(
            all_file_contents(log_dir.path())
                .contains("The agent control main process exited with an error: boom"),
            "the terminal error log line should have reached the log file"
        );
    }

    fn all_file_contents(dir: &std::path::Path) -> String {
        let mut contents = String::new();
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                contents.push_str(&all_file_contents(&path));
            } else {
                contents.push_str(&std::fs::read_to_string(&path).unwrap_or_default());
            }
        }
        contents
    }
}
