//! On-host supervisor: installs packages, launches and restarts agent executables, and runs health
//! and version checks for a single sub-agent.

use crate::agent_control::agent_id::AgentID;
use crate::agent_control::defaults::{
    OPAMP_AGENT_VERSION_ATTRIBUTE_KEY, OPAMP_PACKAGE_VERSION_ATTRIBUTE_KEY_PREFIX,
};
use crate::agent_type::runtime_config::health_config::rendered::OnHostHealthConfig;
use crate::agent_type::runtime_config::on_host::executable::ExecId;
use crate::agent_type::runtime_config::on_host::filesystem::rendered::{
    FileSystem, FileSystemEntriesError, SharedFileSystem,
};
use crate::agent_type::runtime_config::on_host::package::PackageID;
use crate::agent_type::runtime_config::on_host::rendered::RenderedPackages;
use crate::checkers::health::health_checker::{Health, HealthCheckerError, spawn_health_checker};
use crate::checkers::health::health_checker::{Healthy, Unhealthy};
use crate::checkers::health::on_host::health_checker::OnHostHealthCheckers;
use crate::checkers::health::with_start_time::{HealthWithStartTime, StartTime};
use crate::event::SubAgentInternalEvent;
use crate::event::cancellation::CancellationMessage;
use crate::event::channel::{EventConsumer, EventPublisher, pub_sub};
use crate::http::client::HttpClient;
use crate::http::config::{HttpConfig, ProxyConfig};
use crate::opamp::attributes::publish_update_attributes_event;
use crate::package::manager::{PackageData, PackageManager};
use crate::sub_agent::agent_renderer::{AgentRendererError, RenderedAgent};
use crate::sub_agent::config_hash::ConfigHash;
use crate::sub_agent::identity::AgentIdentity;
use crate::sub_agent::on_host::managed_process::spawned_process::error::CommandError;
use crate::sub_agent::on_host::managed_process::spawned_process::executable_data::ExecutableData;
use crate::sub_agent::on_host::managed_process::spawned_process::log_files::{
    SubAgentFileLoggingConfig, agent_log_dir,
};
use crate::sub_agent::on_host::managed_process::spawned_process::restart_policy::RestartPolicy;
use crate::sub_agent::on_host::managed_process::{ProcessExit, ProcessState, SupervisedProcess};
use crate::sub_agent::on_host::process_group_tracker::{
    ProcessGroupTracker, TrackedProcessGroup, kill_stale_groups,
};
use crate::sub_agent::supervisor::{Supervisor, SupervisorStarter};
use crate::utils::thread_context::{
    NotStartedThreadContext, StartedThreadContext, ThreadCollectionStopperError,
    ThreadCollectionStopperExt,
};
use fs::directory_manager::{DirectoryManager, DirectoryManagerFs};
use fs::file::LocalFile;
use opamp_client::operation::settings::AgentDescription;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};
use thiserror::Error;
use tracing::{Dispatch, debug, dispatcher, error, info, warn};

const WAIT_FOR_EXIT_TIMEOUT: Duration = Duration::from_secs(1);
const HEALTHY_DELAY: Duration = Duration::from_secs(10);

/// Errors produced while starting, applying, or stopping an on-host supervisor.
#[derive(Debug, thiserror::Error)]
pub enum SupervisorError {
    /// A package could not be installed (generic message).
    #[error("installing packages: {0}")]
    InstallPackage(String),
    /// The health checkers could not be built.
    #[error("building health checkers: {0}")]
    HealthError(#[from] HealthCheckerError),
    /// The sub-agent filesystem entries could not be written.
    #[error("failed to write sub-agent files: {0}")]
    FileSystem(FileSystemEntriesError),
    /// The sub-agent log directory could not be created.
    #[error("failed to create the log directory '{}': {source}", path.display())]
    LogDir {
        path: PathBuf,
        source: std::io::Error,
    },
    /// Package installation failed.
    #[error("package installation failed: {0}")]
    Install(InstallPackageError),
    /// The effective agent is missing its on-host runtime configuration.
    #[error("missing runtime configuration: {0}")]
    RuntimeConfig(AgentRendererError),
    /// The supervisor threads could not be stopped.
    #[error("failure stopping supervisor: {0}")]
    Stop(ThreadCollectionStopperError),
}

/// Error describing the failure to install a specific package.
#[derive(Debug, Error)]
#[error("failure installing package: '{id}': {err_msg}")]
pub struct InstallPackageError {
    id: String,
    err_msg: String,
}

/// A running on-host supervisor owning its executable, health, and version threads.
pub struct StartedSupervisorOnHost<PM, PGT>
where
    PM: PackageManager,
    PGT: ProcessGroupTracker,
{
    /// Handles to the running supervisor threads (executables and checkers).
    pub thread_contexts: Vec<StartedThreadContext>,
    /// Package manager used to (re)install agent packages.
    pub package_manager: Arc<PM>,
    /// Identity of the supervised agent.
    pub agent_identity: AgentIdentity,
    /// Publisher for internal sub-agent events.
    pub internal_publisher: EventPublisher<SubAgentInternalEvent>,
    /// Directory where executable output is logged when file logging is enabled.
    pub logging_base_path: PathBuf,
    /// The agent's filesystem.
    pub filesystem: FileSystem,
    /// Keeps the processes of each executable in a group.
    pub process_group_tracker: PGT,
    /// Whether the supervised processes must survive Agent Control exiting. Kept to build the
    /// supervisor that replaces this one when applying a new configuration.
    detach_on_stop: bool,
}

/// A running health checker and the publisher executables use to report their health to it.
struct RunningHealthChecker {
    thread: StartedThreadContext,
    health_publisher: EventPublisher<(String, HealthWithStartTime)>,
}

/// An on-host supervisor ready to be started.
pub struct NotStartedSupervisorOnHost<PM, PGT>
where
    PM: PackageManager,
    PGT: ProcessGroupTracker,
{
    pub(super) agent_identity: AgentIdentity,
    pub(super) executables: Vec<ExecutableData>,
    pub(super) file_logging_config: SubAgentFileLoggingConfig,
    pub(super) health_config: Option<OnHostHealthConfig>,
    pub(super) package_manager: Arc<PM>,
    pub(super) packages_config: RenderedPackages,
    pub(super) reported_version_package: Option<PackageID>,
    pub(super) filesystem: FileSystem,
    pub(super) shared_filesystem: SharedFileSystem,
    pub(super) process_group_tracker: PGT,
    /// Fingerprint of the configuration of the agent, part of the name of its process groups.
    pub(super) config_hash: ConfigHash,
    /// Whether the processes are left running when Agent Control exits, instead of terminated.
    pub(super) detach_on_stop: bool,
}

impl<PM, PGT> SupervisorStarter for NotStartedSupervisorOnHost<PM, PGT>
where
    PM: PackageManager,
    PGT: ProcessGroupTracker,
{
    type Supervisor = StartedSupervisorOnHost<PM, PGT>;
    type Error = SupervisorError;

    fn start(
        self,
        sub_agent_internal_publisher: EventPublisher<SubAgentInternalEvent>,
    ) -> Result<Self::Supervisor, Self::Error> {
        // `agent.version` is derived from the package *config* (`download.oci.version`).
        // Publish it before the (potentially slow / registry-contended)
        // package download so version reporting does not depend on the download finishing.
        self.check_subagent_version(sub_agent_internal_publisher.clone());

        install_packages(
            &self.package_manager,
            &self.agent_identity.id,
            &self.packages_config,
        )
        .map_err(SupervisorError::Install)?;

        self.spin_up(sub_agent_internal_publisher)
    }
}

impl<PM, PGT> Supervisor for StartedSupervisorOnHost<PM, PGT>
where
    PM: PackageManager,
    PGT: ProcessGroupTracker,
{
    type ApplyError = SupervisorError;
    type StopError = ThreadCollectionStopperError;

    fn apply(self, rendered_agent: RenderedAgent) -> Result<Self, Self::ApplyError> {
        // Get configuration from effective agent
        let onhost_config = rendered_agent
            .get_onhost_config()
            .map_err(SupervisorError::RuntimeConfig)?
            .clone();

        let Self {
            agent_identity,
            package_manager,
            internal_publisher,
            thread_contexts,
            logging_base_path,
            process_group_tracker,
            detach_on_stop,
            ..
        } = self;

        let installation_result = install_packages(
            &package_manager,
            &agent_identity.id,
            &onhost_config.packages,
        );

        thread_contexts
            .stop(CancellationMessage::ConfigChanged)
            .map_err(|err| {
                if let Err(err) = &installation_result {
                    error!(
                        "Failure stopping supervisor. Note that installation also failed: {err}",
                    );
                }
                SupervisorError::Stop(err)
            })?;

        installation_result.map_err(SupervisorError::Install)?;

        let executables = onhost_config
            .executables
            .into_iter()
            .map(|e| {
                ExecutableData::new(e.id, e.path)
                    .with_args(e.args.0)
                    .with_env(e.env.0)
                    .with_restart_policy(e.restart_policy.into())
            })
            .collect();

        let starter = NotStartedSupervisorOnHost {
            agent_identity,
            executables,
            health_config: onhost_config.health,
            packages_config: onhost_config.packages,
            reported_version_package: onhost_config.reported_version_package,
            package_manager,
            file_logging_config: SubAgentFileLoggingConfig {
                enabled: onhost_config.enable_file_logging,
                base_path: logging_base_path,
            },
            filesystem: onhost_config.filesystem,
            shared_filesystem: onhost_config.shared_filesystem,
            process_group_tracker,
            config_hash: rendered_agent.config_hash().clone(),
            detach_on_stop,
        };

        starter.check_subagent_version(internal_publisher.clone());

        let new_started_supervisor = starter.spin_up(internal_publisher)?;

        Ok(new_started_supervisor)
    }

    fn stop(self, reason: CancellationMessage) -> Result<(), ThreadCollectionStopperError> {
        self.thread_contexts.stop(reason)
    }
}

impl<PM, PGT> NotStartedSupervisorOnHost<PM, PGT>
where
    PM: PackageManager,
    PGT: ProcessGroupTracker,
{
    /// Creates the directory where the sub-agent writes its logs (`${nr-path:log_dir}`). It is only
    /// created when missing: on Windows, creating an existing directory resets its ACL to
    /// Administrators-only.
    fn create_log_dir(&self) -> Result<(), SupervisorError> {
        let path = agent_log_dir(&self.file_logging_config.base_path, &self.agent_identity.id);
        if path.is_dir() {
            return Ok(());
        }
        DirectoryManagerFs
            .create(&path)
            .map_err(|source| SupervisorError::LogDir { path, source })
    }

    /// Starts the health checker, if configured, along with the publisher executables use to
    /// feed it. The channel only exists when a checker consumes it.
    fn start_health_check(
        &self,
        sub_agent_internal_publisher: EventPublisher<SubAgentInternalEvent>,
        health_config: &Option<OnHostHealthConfig>,
    ) -> Result<Option<RunningHealthChecker>, SupervisorError> {
        let Some(health_config) = health_config else {
            debug!("No health_config: health-checker thread will not be started");
            return Ok(None);
        };

        let start_time = StartTime::now();
        let client_timeout = Duration::from(health_config.timeout);
        let http_config = HttpConfig::new(client_timeout, client_timeout, ProxyConfig::default());
        let http_client = HttpClient::new(http_config).map_err(|err| {
            HealthCheckerError::Generic(format!("could not build the http client: {err}"))
        })?;

        let (health_publisher, health_consumer) = pub_sub();
        let Some(health_checker) = OnHostHealthCheckers::try_new(
            health_consumer,
            http_client,
            &health_config.checks,
            start_time,
        )?
        else {
            debug!("No health_checker: no health-checker thread will not be started");
            return Ok(None);
        };

        let thread = spawn_health_checker(
            self.agent_identity.id.clone(),
            health_checker,
            sub_agent_internal_publisher,
            health_config.interval,
            health_config.initial_delay,
            start_time,
        );
        Ok(Some(RunningHealthChecker {
            thread,
            health_publisher,
        }))
    }

    /// Runs the agent version check (if configured), publishing detected attributes as events.
    pub fn check_subagent_version(
        &self,
        sub_agent_internal_publisher: EventPublisher<SubAgentInternalEvent>,
    ) {
        // Report the version from the OCI package selected as the agent type's version package.
        // `reported_version_package` is resolved and validated at parse time: it is `Some` and
        // present in `packages_config` whenever there is anything to report.
        let Some((package_id, package)) = self
            .reported_version_package
            .as_ref()
            .and_then(|id| self.packages_config.get_key_value(id))
        else {
            return;
        };

        let version = package.download.oci.version.to_string();
        debug!(
            agent_type=%self.agent_identity.agent_type_id,
            package_id=%package_id,
            version=%version,
            "Agent version determined from OCI package; publishing AgentAttributesUpdated event"
        );
        let mut identifying_attributes = HashMap::from([(
            OPAMP_AGENT_VERSION_ATTRIBUTE_KEY.to_string(),
            version.into(),
        )]);

        // Per-package versions as identifying attributes: `package.version.<id>`.
        self.packages_config
            .iter()
            .for_each(|(package_id, package)| {
                identifying_attributes.insert(
                    format!("{OPAMP_PACKAGE_VERSION_ATTRIBUTE_KEY_PREFIX}.{package_id}"),
                    package.download.oci.version.to_string().into(),
                );
            });

        publish_update_attributes_event(
            &sub_agent_internal_publisher,
            SubAgentInternalEvent::AgentAttributesUpdated(AgentDescription {
                identifying_attributes,
                ..Default::default()
            }),
        );
    }

    fn spin_up(
        self,
        sub_agent_internal_publisher: EventPublisher<SubAgentInternalEvent>,
    ) -> Result<StartedSupervisorOnHost<PM, PGT>, SupervisorError> {
        // Ensure all top-level non-declared files and dirs are deleted.
        if let Err(err) = self
            .filesystem
            .delete_not_declared(&LocalFile, &DirectoryManagerFs)
        {
            warn!(
                ?err,
                "filesystem: not declared entries cleanup failed on start"
            );
        }

        self.filesystem
            .write(&LocalFile, &DirectoryManagerFs)
            .map_err(SupervisorError::FileSystem)?;

        self.shared_filesystem
            .write(&LocalFile, &DirectoryManagerFs)
            .map_err(SupervisorError::FileSystem)?;

        self.create_log_dir()?;

        // Kill the groups a previous run left behind that this run will not reuse: those of
        // executables no longer declared and those started with another configuration. Nothing
        // else would reclaim them.
        if let Err(err) =
            kill_stale_groups(&self.process_group_tracker, &self.agent_identity.id, |id| {
                id.config_hash() == Some(&self.config_hash)
                    && self.executables.iter().any(|e| &e.id == id.exec_id())
            })
        {
            warn!(%err, "Failed to kill the stale process groups of the agent");
        }

        let maybe_health_checker =
            self.start_health_check(sub_agent_internal_publisher.clone(), &self.health_config)?;

        // Start one thread per executable. If a health checker is running, executables publish
        // their health to it.
        let mut thread_contexts: Vec<StartedThreadContext> = self
            .executables
            .iter()
            .map(|e| {
                // Without a health checker there is no publisher, so the executable never
                // publishes health.
                let maybe_health_publisher = maybe_health_checker
                    .as_ref()
                    .map(|hc| hc.health_publisher.clone());
                self.start_process_thread(e, maybe_health_publisher)
            })
            .collect();
        // Track the health checker thread alongside the executable ones, so that stopping or
        // reloading the supervisor stops and joins it too. Nothing to add if no checker was started.
        thread_contexts.extend(maybe_health_checker.map(|hc| hc.thread));

        Ok(StartedSupervisorOnHost {
            thread_contexts,
            package_manager: self.package_manager,
            agent_identity: self.agent_identity,
            internal_publisher: sub_agent_internal_publisher,
            logging_base_path: self.file_logging_config.base_path,
            filesystem: self.filesystem,
            process_group_tracker: self.process_group_tracker,
            detach_on_stop: self.detach_on_stop,
        })
    }

    fn start_process_thread(
        &self,
        executable_data: &ExecutableData,
        health_publisher: Option<EventPublisher<(String, HealthWithStartTime)>>,
    ) -> StartedThreadContext {
        let mut restart_policy = executable_data.restart_policy.clone();
        let exec_data = executable_data.clone();
        let agent_id = self.agent_identity.id.clone();
        let maybe_log_dir = self
            .file_logging_config
            .enabled
            .then(|| agent_log_dir(&self.file_logging_config.base_path, &agent_id));

        let process_group_tracker = self.process_group_tracker.clone();
        let dispatch = dispatcher::get_default(|d: &Dispatch| d.clone());
        let detach_on_stop = self.detach_on_stop;
        let config_hash = self.config_hash.clone();

        let callback = move |stop_consumer: EventConsumer<CancellationMessage>| {
            let _guard = dispatcher::set_default(&dispatch);

            let exec_id = exec_data.id.clone();

            let mut i = 0;
            let mut last_error: Option<String>;
            loop {
                // Check if we need to cancel the process before even getting started.
                // Otherwise, we would always execute the command at least once. This
                // might have unintended consequences. For example, modifying files in the system
                // that shouldn't have been modified.
                if stop_consumer.is_cancelled() {
                    debug!(%agent_id, %exec_id, "Supervisor stopped before starting executable");
                    break;
                }

                // It's important to create a new health handler for each process instance
                // Otherwise, the published time won't be updated.
                let health_handler = health_publisher
                    .clone()
                    .map(|hp| HealthHandler::new(exec_id.clone(), hp));

                info!(%agent_id, %exec_id, %config_hash, "Starting executable");
                let supervised_process = SupervisedProcess::start(
                    &process_group_tracker,
                    &agent_id,
                    &exec_data,
                    &config_hash,
                    maybe_log_dir.clone(),
                );
                let executable_result = supervised_process
                    .inspect_err(
                        |err| warn!(%agent_id, %exec_id, "Failed to start executable: {err}"),
                    )
                    .and_then(|supervised_process| {
                        wait_exit(
                            supervised_process,
                            &stop_consumer,
                            detach_on_stop,
                            HEALTHY_DELAY,
                            health_handler.as_ref(),
                            &agent_id,
                            &exec_data,
                        )
                    });

                match executable_result {
                    Ok(WaitOutcome::Detached) => {
                        info!(%agent_id, %exec_id, "Executable left running");
                        break;
                    }
                    Ok(WaitOutcome::Exited(exit_status)) => {
                        last_error = handle_exit(
                            &agent_id,
                            &exec_data,
                            &exit_status,
                            health_handler.as_ref(),
                        );
                    }
                    Ok(WaitOutcome::Stopped(exit_status)) => {
                        handle_exit(&agent_id, &exec_data, &exit_status, health_handler.as_ref());
                        break;
                    }
                    Err(err) => {
                        warn!(%agent_id, %exec_id, "Running executable: {err}");
                        debug!(%agent_id, %exec_id, "Error running executable, marking as unhealthy");
                        let error = format!("Error running process: {err}");
                        health_handler
                            .as_ref()
                            .inspect(|h| h.publish_unhealthy(error.clone()));
                        last_error = Some(error);
                    }
                }

                info!(%agent_id, %exec_id, "Executable not running");

                if !restart_policy.should_retry() {
                    warn!(%agent_id, %exec_id, "Restart policy exceeded, executable won't restart anymore");
                    debug!(%agent_id, %exec_id, "Restart policy exceeded, marking as unhealthy");
                    let final_message = match &last_error {
                        Some(err) => format!("Restart policy exceeded: {err}"),
                        None => "Restart policy exceeded".to_string(),
                    };
                    health_handler
                        .as_ref()
                        .inspect(|h| h.publish_unhealthy(final_message));
                    break;
                }

                i += 1;
                let restart_cancelled =
                    wait_restart(&mut restart_policy, i, &stop_consumer, &agent_id, &exec_id);
                if restart_cancelled {
                    break;
                }
            }
        };

        NotStartedThreadContext::new(executable_data.bin.clone(), callback).start()
    }
}

/// Helper to install packages when starting a new supervisor or applying new configuration.
fn install_packages<PM: PackageManager>(
    package_manager: &Arc<PM>,
    agent_id: &AgentID,
    packages: &RenderedPackages,
) -> Result<(), InstallPackageError> {
    for (id, package) in packages {
        debug!(%id, "Installing package");
        package_manager
            .install(
                agent_id,
                PackageData {
                    id: id.clone(),
                    oci: package.download.oci.clone(),
                    post_download_hook: package.post_download_hook.clone(),
                },
            )
            .map_err(|err| InstallPackageError {
                id: id.to_string(),
                err_msg: err.to_string(),
            })?;
        debug!(%id, "Package successfully installed");
    }
    Ok(())
}

/// How [`wait_exit`] finished.
enum WaitOutcome {
    /// The process exited on its own.
    Exited(ProcessExit),
    /// The wait was cancelled and the process was terminated.
    Stopped(ProcessExit),
    /// The wait was cancelled and the process was left running.
    Detached,
}

/// Waits for the command to complete or be cancelled. When cancelled, the process is terminated,
/// within the shutdown timeout of `exec_data`, unless Agent Control is exiting and
/// `detach_on_stop` is set, in which case it is left running.
fn wait_exit<G: TrackedProcessGroup>(
    supervised_process: SupervisedProcess<G>,
    stop_consumer: &EventConsumer<CancellationMessage>,
    detach_on_stop: bool,
    healthy_publish_delay: Duration,
    health_handler: Option<&HealthHandler>,
    agent_id: &AgentID,
    exec_data: &ExecutableData,
) -> Result<WaitOutcome, CommandError> {
    let exec_id = &exec_data.id;
    info!(%agent_id, %exec_id, "Waiting for executable to complete or be cancelled");
    let deadline = Instant::now() + healthy_publish_delay;
    let mut healthy_already_published = false;
    let mut process = supervised_process;

    loop {
        match process.try_wait() {
            ProcessState::Exited(exit_status) => {
                if !healthy_already_published && exit_status.success() {
                    debug!(%agent_id, %exec_id, "Informing executable as healthy after terminating successfully");
                    health_handler.inspect(|h| h.publish_healthy());
                }
                break Ok(WaitOutcome::Exited(exit_status));
            }
            ProcessState::Running(running) => {
                // Busy waiting is avoided with `cancellation_with_timeout`
                match stop_consumer.cancellation_with_timeout(WAIT_FOR_EXIT_TIMEOUT) {
                    Some(CancellationMessage::AgentControlExit) if detach_on_stop => {
                        info!(%agent_id, %exec_id, "Detaching from executable");
                        break Ok(WaitOutcome::Detached);
                    }
                    // explicitly pattern match on the available messages
                    // so we are warned if any new reasons are added
                    Some(
                        reason @ (CancellationMessage::ConfigChanged
                        | CancellationMessage::SubAgentRemoved
                        | CancellationMessage::ConfigUnavailable
                        | CancellationMessage::Disconnected
                        | CancellationMessage::AgentControlExit),
                    ) => {
                        info!(%agent_id, %exec_id, ?reason, "Stopping executable");
                        let exit_status = running.shutdown(exec_data.shutdown_timeout).inspect_err(
                            |err| error!(%agent_id, %exec_id, "Failed to terminate executable: {err}"),
                        )?;
                        info!(%agent_id, %exec_id, "Executable terminated");
                        break Ok(WaitOutcome::Stopped(exit_status));
                    }
                    None => {
                        // Publish healthy status once after the process has been running
                        // for an arbitrary long time without issues.
                        if !healthy_already_published && Instant::now() > deadline {
                            debug!(%agent_id, %exec_id, "{}", format!("Informing executable as healthy after running for {} seconds", healthy_publish_delay.as_secs()));
                            health_handler.inspect(|h| h.publish_healthy());
                            healthy_already_published = true;
                        }
                        process = running;
                    }
                }
            }
        }
    }
}

/// Waits for the restart policy backoff timeout and returns whether it was cancelled or not
fn wait_restart(
    restart_policy: &mut RestartPolicy,
    step: u32,
    stop_consumer: &EventConsumer<CancellationMessage>,
    agent_id: &AgentID,
    exec_id: &ExecId,
) -> bool {
    let max_retries = restart_policy.backoff.max_retries();
    info!(%agent_id, %exec_id, "Waiting for restart policy backoff");

    let mut cancelled = false;
    restart_policy.backoff(|duration| {
        // early exit if supervisor timeout is canceled
        if stop_consumer.is_cancelled_with_timeout(duration) {
            cancelled = true;
        }
    });

    let max_retries_str = match max_retries {
        0 => "unlimited".to_string(),
        n => n.to_string(),
    };
    if !cancelled {
        info!(%agent_id, %exec_id, "Restarting supervisor ({step}/{max_retries_str})");
    } else {
        info!(%agent_id, %exec_id, "Restarting supervisor ({step}/{max_retries_str}) was cancelled");
    }

    cancelled
}

/// Executes operations based on the exit status of the command.
/// Returns the error message published as unhealthy, if any.
fn handle_exit(
    agent_id: &AgentID,
    exec_data: &ExecutableData,
    exit_status: &ProcessExit,
    health_handler: Option<&HealthHandler>,
) -> Option<String> {
    if exit_status.success() {
        return None;
    }

    let ExecutableData {
        id: exec_id,
        bin,
        args,
        ..
    } = &exec_data;
    warn!(%agent_id, supervisor = bin, %exit_status, "Executable exited unsuccessfully");
    debug!(%agent_id, %exec_id, %exit_status, "Error executing executable, marking as unhealthy");

    let args = args.join(" ");
    let error = format!("path '{bin}' with args '{args}' failed with '{exit_status}'",);
    let status = match (exit_status, exit_status.code()) {
        (ProcessExit::Unknown, _) => "process exit status unknown".to_string(),
        (_, Some(code)) => format!("process exited with code: {code}"),
        // No exit code: killed by a signal, which `ExitStatus` displays as e.g. `signal: 9 (SIGKILL)`
        (_, None) => format!("process terminated by {exit_status}"),
    };
    health_handler.inspect(|h| h.publish_unhealthy_with_status(error.clone(), status));
    Some(error)
}

#[derive(Clone)]
struct HealthHandler {
    id: String,
    health_publisher: EventPublisher<(String, HealthWithStartTime)>,
    time: SystemTime,
}

impl HealthHandler {
    fn new(id: ExecId, health_publisher: EventPublisher<(String, HealthWithStartTime)>) -> Self {
        Self {
            id: id.into(),
            health_publisher,
            time: SystemTime::now(),
        }
    }

    fn publish_healthy(&self) {
        self.publish_health(Healthy::new().into());
    }

    fn publish_unhealthy(&self, error: String) {
        self.publish_health(Unhealthy::new(error).into());
    }

    fn publish_unhealthy_with_status(&self, error: String, status: String) {
        self.publish_health(Unhealthy::new(error).with_status(status).into());
    }

    fn publish_health(&self, health: Health) {
        let health = HealthWithStartTime::new(health, self.time);
        if let Err(err) = self.health_publisher.publish((self.id.clone(), health)) {
            error!("Publishing health status for {}: {err}", self.id);
        }
    }
}

#[cfg(test)]
#[allow(missing_docs)]
pub mod tests {
    use super::*;
    use crate::agent_control::agent_id::AgentID;
    use crate::agent_control::agent_id::tests::UniqueAgentID;
    use crate::agent_control::defaults::STDOUT_LOG_FILE_NAME;
    use crate::agent_type::agent_attributes::AgentAttributes;
    use crate::agent_type::agent_type_id::AgentTypeID;
    use crate::agent_type::runtime_config::health_config::HealthCheckTimeout;
    use crate::agent_type::runtime_config::health_config::rendered::OnHostHealthCheckDefinition;
    use crate::agent_type::runtime_config::on_host::executable::rendered::{Args, Env, Executable};
    use crate::agent_type::runtime_config::on_host::executable::tests::exec_id;
    use crate::agent_type::runtime_config::on_host::filesystem::FileSystem as ParsedFileSystem;
    use crate::agent_type::runtime_config::on_host::package::rendered::{
        Download, Oci, Package, Repository, Version,
    };
    use crate::agent_type::runtime_config::on_host::rendered::OnHost;
    use crate::agent_type::runtime_config::rendered::{Deployment, Runtime};
    use crate::agent_type::runtime_config::restart_policy::rendered::RestartPolicyConfig;
    use crate::agent_type::templates::Templateable;
    use crate::agent_type::variable::namespace::{Namespace, VariableName};
    use crate::agent_type::variable::value::VariableValue;
    use crate::agent_type::variable::value::VariableValues;
    use crate::checkers::health::health_checker::{
        HEALTH_CHECKER_THREAD_NAME, HealthCheckInterval, InitialDelay,
    };
    use crate::event::channel::pub_sub;
    use crate::package::manager::tests::MockPackageManager;
    use crate::sub_agent::agent_renderer::RenderedAgent;
    use crate::sub_agent::config_hash::ConfigHash;
    use crate::sub_agent::on_host::managed_process::spawned_process::restart_policy::BackoffStrategy;
    use crate::sub_agent::on_host::managed_process::spawned_process::restart_policy::{
        Backoff, RestartPolicy,
    };
    use crate::sub_agent::on_host::process_group_tracker::GroupPrefix;
    use crate::sub_agent::on_host::process_group_tracker::PlatformProcessGroupTracker;
    use crate::sub_agent::on_host::process_group_tracker::tests::{
        CountingProcessGroupTracker, FailingProcessGroupTracker, TestProcessGroupTracker,
        start_test_process, test_process_group_tracker,
    };
    use crate::sub_agent::supervisor::Supervisor;
    use crate::utils::retry::retry;
    use opamp_client::operation::settings::DescriptionValueType;
    use serde::Deserialize;
    use std::collections::HashMap;
    use std::ops::Not;
    use std::str::FromStr;
    use std::{
        fs, thread,
        time::{Duration, Instant},
    };

    fn get_empty_packages() -> RenderedPackages {
        HashMap::new()
    }

    fn test_package_with_version(version: &str) -> Package {
        Package {
            download: Download {
                oci: Oci {
                    repository: Repository::from_str("newrelic/test").unwrap(),
                    version: Version::from_str(version).unwrap(),
                    public_key_url: None,
                },
            },
            post_download_hook: None,
        }
    }

    #[test]
    fn test_check_subagent_version_publishes_per_package_identifying_attributes() {
        let agent_identity = AgentIdentity::from((
            AgentID::try_from("multi-pkg-agent").unwrap(),
            AgentTypeID::try_from("ns/test:0.1.2").unwrap(),
        ));

        let packages: RenderedPackages = HashMap::from([
            ("core".to_string(), test_package_with_version("1.0.0")),
            ("plugin-b".to_string(), test_package_with_version("2.3.4")),
        ]);

        let supervisor = NotStartedSupervisorOnHost {
            config_hash: ConfigHash::test_default(),
            agent_identity,
            executables: vec![],
            health_config: None,
            packages_config: packages,
            reported_version_package: Some("core".to_string()),
            package_manager: MockPackageManager::new_arc(),
            file_logging_config: SubAgentFileLoggingConfig::disabled(),
            filesystem: FileSystem::test_empty(),
            shared_filesystem: SharedFileSystem::test_empty(),
            process_group_tracker: test_process_group_tracker(),
            detach_on_stop: false,
        };

        let (publisher, consumer) = pub_sub();
        supervisor.check_subagent_version(publisher);

        let event = consumer
            .as_ref()
            .try_recv()
            .expect("expected an AgentAttributesUpdated event");

        let SubAgentInternalEvent::AgentAttributesUpdated(desc) = event else {
            panic!("expected AgentAttributesUpdated, got {event:?}");
        };

        // Identifying: agent.version reports the lowest-id package's version ("core" → "1.0.0").
        assert_eq!(
            desc.identifying_attributes
                .get(OPAMP_AGENT_VERSION_ATTRIBUTE_KEY),
            Some(&DescriptionValueType::String("1.0.0".to_string()))
        );

        // Identifying: package.version.<id> is present for every package.
        assert_eq!(
            desc.identifying_attributes.get("package.version.core"),
            Some(&DescriptionValueType::String("1.0.0".to_string()))
        );
        assert_eq!(
            desc.identifying_attributes.get("package.version.plugin-b"),
            Some(&DescriptionValueType::String("2.3.4".to_string()))
        );
    }

    #[derive(Clone, Deserialize)]
    struct TextExecutableData {
        id: ExecId,
        path: String,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default)]
        env: HashMap<String, String>,
    }

    impl From<TextExecutableData> for ExecutableData {
        fn from(text_exec_data: TextExecutableData) -> Self {
            ExecutableData::new(text_exec_data.id, text_exec_data.path)
                .with_args(text_exec_data.args)
                .with_env(text_exec_data.env)
        }
    }

    fn build_test_exec_data(json_str: &str) -> ExecutableData {
        serde_json::from_str::<TextExecutableData>(json_str)
            .expect("Test input should be deserializable to an ExecutableData")
            .into()
    }

    /// Blocks until `path` exists, so tests only act once the executable is running.
    fn wait_for_file(path: &std::path::Path) {
        retry(50, Duration::from_millis(100), || {
            path.exists().then_some(()).ok_or("the file doesn't exist")
        })
        .expect("the executable should have started");
    }

    #[test]
    fn test_supervisor_reports_unhealthy_and_stops_promptly_when_executable_fails_to_spawn() {
        // Well below the 5s backoff, so waiting for the restart would be caught.
        const MAX_STOP_DURATION: Duration = Duration::from_secs(3);

        // Long backoff: the executable thread is waiting to restart when `stop` is called.
        let backoff = Backoff::default()
            .with_initial_delay(Duration::from_secs(5))
            .with_max_retries(1);
        let executable_data = vec![
            build_test_exec_data(r#"{"id":"wrong-command","path":"wrong-command"}"#)
                .with_restart_policy(RestartPolicy::new(BackoffStrategy::Fixed(backoff))),
        ];
        let health_config = OnHostHealthConfig {
            interval: HealthCheckInterval::from(Duration::from_millis(50)),
            initial_delay: InitialDelay::from(Duration::ZERO),
            timeout: HealthCheckTimeout::from(Duration::from_secs(1)),
            checks: vec![OnHostHealthCheckDefinition::Process],
        };

        let agent_identity = AgentIdentity::from((
            AgentID::try_from("spawn-failure-agent").unwrap(),
            AgentTypeID::try_from("ns/test:0.1.2").unwrap(),
        ));
        let supervisor = NotStartedSupervisorOnHost {
            config_hash: ConfigHash::test_default(),
            agent_identity,
            executables: executable_data,
            health_config: Some(health_config),
            packages_config: get_empty_packages(),
            reported_version_package: None,
            package_manager: MockPackageManager::new_arc(),
            file_logging_config: SubAgentFileLoggingConfig::disabled(),
            filesystem: FileSystem::test_empty(),
            shared_filesystem: SharedFileSystem::test_empty(),
            process_group_tracker: test_process_group_tracker(),
            detach_on_stop: false,
        };

        let (sub_agent_internal_publisher, sub_agent_internal_consumer) = pub_sub();
        let started_supervisor = supervisor
            .start(sub_agent_internal_publisher)
            .expect("failed to start");

        retry(30, Duration::from_millis(100), || {
            while let Ok(event) = sub_agent_internal_consumer.as_ref().try_recv() {
                if let SubAgentInternalEvent::AgentHealthInfo(health) = event
                    && !health.is_healthy()
                    && health
                        .last_error()
                        .is_some_and(|e| e.contains("wrong-command"))
                {
                    return Ok(());
                }
            }
            Err(())
        })
        .expect("expected an unhealthy event for the executable that failed to spawn");

        let start = Instant::now();
        started_supervisor
            .stop(CancellationMessage::SubAgentRemoved)
            .expect("failed to stop");
        let duration = start.elapsed();

        assert!(
            duration < MAX_STOP_DURATION,
            "stopping the supervisor took too much time: {duration:?}"
        );
    }

    // Unix only: it relies on SIGTERM, and Windows has no graceful termination signal. See
    // `test_supervisor_stop_kills_running_executable` for the Windows counterpart.
    #[cfg(target_family = "unix")]
    #[test]
    fn test_supervisor_stop_terminates_running_executable_gracefully() {
        // Well below the executable's shutdown timeout, so a forced kill would be caught.
        const MAX_STOP_DURATION: Duration = Duration::from_secs(5);

        let dir = tempfile::tempdir().unwrap();
        let ready = dir.path().join("ready");
        let got_sigterm = dir.path().join("got-sigterm");

        // The marker is only written if the process receives SIGTERM and exits on its own.
        let script = format!(
            r#"trap 'echo done > "{}"; exit 0' TERM; echo ready > "{}"; while :; do sleep 0.05; done"#,
            got_sigterm.display(),
            ready.display(),
        );
        let executable_data = vec![
            ExecutableData::new(exec_id("graceful"), "sh".to_string())
                .with_args(vec!["-c".to_string(), script]),
        ];

        let agent_identity = AgentIdentity::from((
            AgentID::try_from("graceful-stop-agent").unwrap(),
            AgentTypeID::try_from("ns/test:0.1.2").unwrap(),
        ));
        let supervisor = NotStartedSupervisorOnHost {
            config_hash: ConfigHash::test_default(),
            agent_identity,
            executables: executable_data,
            health_config: None,
            packages_config: get_empty_packages(),
            reported_version_package: None,
            package_manager: MockPackageManager::new_arc(),
            file_logging_config: SubAgentFileLoggingConfig::disabled(),
            filesystem: FileSystem::test_empty(),
            shared_filesystem: SharedFileSystem::test_empty(),
            process_group_tracker: test_process_group_tracker(),
            detach_on_stop: false,
        };

        let (sub_agent_internal_publisher, _sub_agent_internal_consumer) = pub_sub();
        let started_supervisor = supervisor
            .start(sub_agent_internal_publisher)
            .expect("failed to start");

        // Stop only once the trap is installed.
        wait_for_file(&ready);

        let start = Instant::now();
        started_supervisor
            .stop(CancellationMessage::SubAgentRemoved)
            .expect("failed to stop");
        let duration = start.elapsed();

        assert!(
            duration < MAX_STOP_DURATION,
            "stopping the supervisor took too much time: {duration:?}"
        );
        assert!(
            got_sigterm.exists(),
            "the executable should have been terminated gracefully with SIGTERM"
        );
    }

    /// Unix unit tests cannot create cgroups, so only Windows builds the tracker as in production.
    fn test_platform_tracker(detach_on_stop: bool) -> PlatformProcessGroupTracker {
        cfg_select! {
            target_family = "windows" => {
                crate::sub_agent::on_host::process_group_tracker::platform_process_group_tracker(
                    detach_on_stop,
                )
                .unwrap()
            }
            target_family = "unix" => {
                let _ = detach_on_stop;
                PlatformProcessGroupTracker::default()
            }
        }
    }

    /// Starts a supervisor running a script that writes `finished` after a second, and notifies it of the exit
    /// once the script is running. Returns the `finished` path.
    fn exit_while_running(detach_on_stop: bool, dir: &tempfile::TempDir) -> std::path::PathBuf {
        let ready = dir.path().join("ready");
        let finished = dir.path().join("finished");

        let (bin, args) = cfg_select! {
            target_family = "unix" => (
                "sh",
                vec![
                    "-c".to_string(),
                    format!(
                        r#"echo ready > "{}"; sleep 1; echo done > "{}""#,
                        ready.display(),
                        finished.display(),
                    ),
                ],
            ),
            // Each token is a separate arg so `cmd` parses the redirections and `&` itself.
            target_family = "windows" => (
                "cmd",
                [
                    "/C",
                    "echo",
                    "ready",
                    ">",
                    ready.to_str().unwrap(),
                    "&",
                    "ping",
                    "-n",
                    "2",
                    "127.0.0.1",
                    ">",
                    "nul",
                    "&",
                    "echo",
                    "done",
                    ">",
                    finished.to_str().unwrap(),
                ]
                .map(String::from)
                .to_vec(),
            ),
        };
        let executable_data =
            vec![ExecutableData::new(exec_id("exiting"), bin.to_string()).with_args(args)];

        let agent_identity = AgentIdentity::from((
            AgentID::try_from("exit-agent").unwrap(),
            AgentTypeID::try_from("ns/test:0.1.2").unwrap(),
        ));
        // The tracker is built as in production, so on Windows the Job Object only kills its
        // processes on close when Agent Control is not detaching.
        let supervisor = NotStartedSupervisorOnHost {
            config_hash: ConfigHash::test_default(),
            agent_identity,
            executables: executable_data,
            health_config: None,
            packages_config: get_empty_packages(),
            reported_version_package: None,
            package_manager: MockPackageManager::new_arc(),
            file_logging_config: SubAgentFileLoggingConfig::disabled(),
            filesystem: FileSystem::test_empty(),
            shared_filesystem: SharedFileSystem::test_empty(),
            process_group_tracker: test_platform_tracker(detach_on_stop),
            detach_on_stop,
        };

        let (sub_agent_internal_publisher, _sub_agent_internal_consumer) = pub_sub();
        let started_supervisor = supervisor
            .start(sub_agent_internal_publisher)
            .expect("failed to start");

        wait_for_file(&ready);
        started_supervisor
            .stop(CancellationMessage::AgentControlExit)
            .expect("failed to notify the exit");
        finished
    }

    #[cfg(target_family = "unix")]
    #[test]
    fn test_supervisor_exit_leaves_executable_running_when_detaching() {
        assert_exit_leaves_executable_running_when_detaching();
    }

    // Detaching puts the executable in a permanent Job Object, which needs
    // `SeCreatePermanentPrivilege`. Agent Control enables it at startup, which this test bypasses,
    // so the test enables it itself.
    #[cfg(target_family = "windows")]
    #[test]
    #[ignore = "requires SeCreatePermanentPrivilege"]
    fn test_supervisor_exit_leaves_executable_running_when_detaching_as_root() {
        job_object::enable_privilege(job_object::SE_CREATE_PERMANENT_PRIVILEGE)
            .expect("run the test as an account holding SeCreatePermanentPrivilege, e.g. SYSTEM");
        assert_exit_leaves_executable_running_when_detaching();
    }

    fn assert_exit_leaves_executable_running_when_detaching() {
        let dir = tempfile::tempdir().unwrap();

        let finished = exit_while_running(true, &dir);

        assert!(
            !finished.exists(),
            "the supervisor should not wait for the executable"
        );
        // Only written if the process was left running.
        wait_for_file(&finished);
    }

    #[test]
    fn test_supervisor_exit_stops_executable_by_default() {
        let dir = tempfile::tempdir().unwrap();

        let finished = exit_while_running(false, &dir);

        // Longer than the script takes to finish on its own.
        retry(50, Duration::from_millis(100), || {
            finished
                .exists()
                .not()
                .then_some(())
                .ok_or("the file exists")
        })
        .expect("the executable should have been stopped");
    }

    // Windows has no graceful signal: the process tree is killed through its Job Object.
    #[cfg(target_family = "windows")]
    #[test]
    fn test_supervisor_stop_kills_running_executable() {
        // Well below the 10s the executable would run on its own.
        const MAX_STOP_DURATION: Duration = Duration::from_secs(5);

        let dir = tempfile::tempdir().unwrap();
        let ready = dir.path().join("ready");

        // Each token is a separate arg so `cmd` parses the redirections and `&` itself.
        let args = [
            "/C",
            "echo",
            "ready",
            ">",
            ready.to_str().unwrap(),
            "&",
            "ping",
            "-n",
            "11",
            "127.0.0.1",
            ">",
            "nul",
        ]
        .map(String::from)
        .to_vec();
        let executable_data =
            vec![ExecutableData::new(exec_id("long-running"), "cmd".to_string()).with_args(args)];

        let agent_identity = AgentIdentity::from((
            AgentID::try_from("kill-stop-agent").unwrap(),
            AgentTypeID::try_from("ns/test:0.1.2").unwrap(),
        ));
        let supervisor = NotStartedSupervisorOnHost {
            config_hash: ConfigHash::test_default(),
            agent_identity,
            executables: executable_data,
            health_config: None,
            packages_config: get_empty_packages(),
            reported_version_package: None,
            package_manager: MockPackageManager::new_arc(),
            file_logging_config: SubAgentFileLoggingConfig::disabled(),
            filesystem: FileSystem::test_empty(),
            shared_filesystem: SharedFileSystem::test_empty(),
            process_group_tracker: test_process_group_tracker(),
            detach_on_stop: false,
        };

        let (sub_agent_internal_publisher, _sub_agent_internal_consumer) = pub_sub();
        let started_supervisor = supervisor
            .start(sub_agent_internal_publisher)
            .expect("failed to start");

        wait_for_file(&ready);

        let start = Instant::now();
        started_supervisor
            .stop(CancellationMessage::SubAgentRemoved)
            .expect("failed to stop");
        let duration = start.elapsed();

        assert!(
            duration < MAX_STOP_DURATION,
            "stopping the supervisor took too much time: {duration:?}"
        );
    }

    #[test]
    fn test_supervisor_without_executables_expect_no_errors() {
        let executables = vec![];

        let agent_identity = AgentIdentity::from((
            "wrong-command".to_owned().try_into().unwrap(),
            AgentTypeID::try_from("ns/test:0.1.2").unwrap(),
        ));

        let agent = NotStartedSupervisorOnHost {
            config_hash: ConfigHash::test_default(),
            agent_identity,
            executables,
            health_config: None,
            packages_config: get_empty_packages(),
            reported_version_package: None,
            package_manager: MockPackageManager::new_arc(),
            file_logging_config: SubAgentFileLoggingConfig::disabled(),
            filesystem: FileSystem::test_empty(),
            shared_filesystem: SharedFileSystem::test_empty(),
            process_group_tracker: test_process_group_tracker(),
            detach_on_stop: false,
        };

        let (sub_agent_internal_publisher, _sub_agent_internal_consumer) = pub_sub();
        let agent = agent.start(sub_agent_internal_publisher).expect("no error");

        for thread_context in agent.thread_contexts {
            if thread_context.thread_name() == HEALTH_CHECKER_THREAD_NAME {
                let _ = thread_context.stop(CancellationMessage::SubAgentRemoved);
            } else {
                while !thread_context.is_thread_finished() {
                    thread::sleep(Duration::from_millis(15));
                }
            }
        }
    }

    #[test]
    fn test_start_deletes_undeclared_entries() {
        let tmp_dir = tempfile::TempDir::new().unwrap();
        let yaml = r#"
declared.txt:
  kind: file
  text: d
declared-dir:
  kind: dir
"#;
        let variables = VariableValues::from_iter(vec![(
            VariableName::new(
                Namespace::SubAgent,
                AgentAttributes::NR_SUB_FILESYSTEM_AGENT_DIR,
            ),
            VariableValue::String(tmp_dir.path().to_string_lossy().into_owned()),
        )]);
        let filesystem = serde_saphyr::from_str::<ParsedFileSystem>(yaml)
            .unwrap()
            .template_with(&variables)
            .unwrap();

        // Simulate a leftover file from a previous agent-type version that no longer declares it.
        let undeclared_path = tmp_dir.path().join("undeclared.txt");
        fs::write(&undeclared_path, "stale").unwrap();

        // Content nested inside a declared dir is never pruned, no matter how deep, since
        // delete_not_declared only reclaims top-level undeclared paths.
        let nested_path = tmp_dir
            .path()
            .join("declared-dir")
            .join("some-sub-dir")
            .join("some-file.txt");
        fs::create_dir_all(nested_path.parent().unwrap()).unwrap();
        fs::write(&nested_path, "nested").unwrap();

        let agent_identity = AgentIdentity::from((
            "start-test-agent".to_owned().try_into().unwrap(),
            AgentTypeID::try_from("ns/test:0.1.2").unwrap(),
        ));
        let supervisor = NotStartedSupervisorOnHost {
            config_hash: ConfigHash::test_default(),
            agent_identity,
            executables: vec![],
            health_config: None,
            packages_config: get_empty_packages(),
            reported_version_package: None,
            package_manager: MockPackageManager::new_arc(),
            file_logging_config: SubAgentFileLoggingConfig::disabled(),
            filesystem,
            shared_filesystem: SharedFileSystem::test_empty(),
            process_group_tracker: test_process_group_tracker(),
            detach_on_stop: false,
        };

        let (publisher, _consumer) = pub_sub();
        let started = supervisor.start(publisher).expect("start");

        assert!(
            !undeclared_path.exists(),
            "start should have removed the undeclared top-level file"
        );
        assert!(
            tmp_dir.path().join("declared.txt").exists(),
            "start should have written the declared file"
        );
        assert!(
            nested_path.exists(),
            "content nested inside a declared dir must survive, declared or not"
        );

        let _ = started.stop(CancellationMessage::SubAgentRemoved);
    }

    #[test]
    fn test_supervisor_retries_and_exits_on_wrong_command() {
        let backoff = Backoff::default()
            .with_initial_delay(Duration::new(0, 100))
            .with_max_retries(3)
            .with_last_retry_interval(Duration::new(30, 0));

        let executables = vec![
            build_test_exec_data(r#"{"id":"wrong-command","path":"wrong-command","args":["x"]}"#)
                .with_restart_policy(RestartPolicy::new(BackoffStrategy::Fixed(backoff))),
        ];

        let agent_identity = AgentIdentity::from((
            "wrong-command".to_owned().try_into().unwrap(),
            AgentTypeID::try_from("ns/test:0.1.2").unwrap(),
        ));

        let agent = NotStartedSupervisorOnHost {
            config_hash: ConfigHash::test_default(),
            agent_identity,
            executables,
            health_config: None,
            packages_config: get_empty_packages(),
            reported_version_package: None,
            package_manager: MockPackageManager::new_arc(),
            file_logging_config: SubAgentFileLoggingConfig::disabled(),
            filesystem: FileSystem::test_empty(),
            shared_filesystem: SharedFileSystem::test_empty(),
            process_group_tracker: test_process_group_tracker(),
            detach_on_stop: false,
        };

        let (sub_agent_internal_publisher, _sub_agent_internal_consumer) = pub_sub();
        let agent = agent.start(sub_agent_internal_publisher).expect("no error");

        for thread_context in agent.thread_contexts {
            if thread_context.thread_name() == HEALTH_CHECKER_THREAD_NAME {
                let _ = thread_context.stop(CancellationMessage::SubAgentRemoved);
            } else {
                while !thread_context.is_thread_finished() {
                    thread::sleep(Duration::from_millis(15));
                }
            }
        }
    }

    #[test]
    fn test_supervisor_one_wrong_command_one_correct_command() {
        let backoff = Backoff::default()
            .with_initial_delay(Duration::new(0, 100))
            .with_max_retries(3)
            .with_last_retry_interval(Duration::new(30, 0));

        let executables = vec![
            build_test_exec_data(r#"{"id":"wrong-command","path":"wrong-command","args":["x"]}"#)
                .with_restart_policy(RestartPolicy::new(BackoffStrategy::Fixed(backoff.clone()))),
            #[cfg(target_family = "unix")]
            build_test_exec_data(r#"{"id":"echo","path":"echo","args":["NR-command"]}"#)
                .with_restart_policy(RestartPolicy::new(BackoffStrategy::Fixed(backoff))),
            #[cfg(target_family = "windows")]
            build_test_exec_data(r#"{"id":"cmd","path":"cmd","args":["/C","echo","NR-command"]}"#)
                .with_restart_policy(RestartPolicy::new(BackoffStrategy::Fixed(backoff))),
        ];

        let agent_id = UniqueAgentID::build();
        let agent_identity = AgentIdentity::from((
            agent_id.clone().into(),
            AgentTypeID::try_from("ns/test:0.1.2").unwrap(),
        ));
        let logging_dir = tempfile::tempdir().unwrap();
        let stdout_log =
            agent_log_dir(logging_dir.path(), &agent_identity.id).join(STDOUT_LOG_FILE_NAME);

        let agent = NotStartedSupervisorOnHost {
            config_hash: ConfigHash::test_default(),
            agent_identity,
            executables,
            health_config: None,
            packages_config: get_empty_packages(),
            reported_version_package: None,
            package_manager: MockPackageManager::new_arc(),
            file_logging_config: SubAgentFileLoggingConfig {
                enabled: true,
                base_path: logging_dir.path().to_path_buf(),
            },
            filesystem: FileSystem::test_empty(),
            shared_filesystem: SharedFileSystem::test_empty(),
            process_group_tracker: test_process_group_tracker(),
            detach_on_stop: false,
        };

        let (sub_agent_internal_publisher, _sub_agent_internal_consumer) = pub_sub();
        let agent = agent.start(sub_agent_internal_publisher).expect("no error");

        for thread_context in agent.thread_contexts {
            if thread_context.thread_name() == HEALTH_CHECKER_THREAD_NAME {
                let _ = thread_context.stop(CancellationMessage::SubAgentRemoved);
            } else {
                while !thread_context.is_thread_finished() {
                    thread::sleep(Duration::from_millis(15));
                }
            }
        }

        let stdout = fs::read_to_string(&stdout_log).expect("stdout log should exist");
        assert!(stdout.contains("NR-command"), "unexpected stdout: {stdout}");
    }

    #[test]
    fn test_supervisor_does_not_spawn_an_executable_without_group() {
        let backoff = Backoff::default()
            .with_initial_delay(Duration::new(0, 100))
            .with_max_retries(1)
            .with_last_retry_interval(Duration::new(30, 0));
        let agent_identity = AgentIdentity::from((
            UniqueAgentID::build().into(),
            AgentTypeID::try_from("ns/test:0.1.2").unwrap(),
        ));
        let logging_dir = tempfile::tempdir().unwrap();
        let stdout_log =
            agent_log_dir(logging_dir.path(), &agent_identity.id).join(STDOUT_LOG_FILE_NAME);
        let executables = vec![
            build_test_exec_data(r#"{"id":"no-group","path":"echo","args":["NR-no-group"]}"#)
                .with_restart_policy(RestartPolicy::new(BackoffStrategy::Fixed(backoff))),
        ];

        let health_config = OnHostHealthConfig {
            interval: HealthCheckInterval::from(Duration::from_millis(50)),
            initial_delay: InitialDelay::from(Duration::ZERO),
            timeout: HealthCheckTimeout::from(Duration::from_secs(1)),
            checks: vec![OnHostHealthCheckDefinition::Process],
        };
        let agent = NotStartedSupervisorOnHost {
            config_hash: ConfigHash::test_default(),
            agent_identity,
            executables,
            health_config: Some(health_config),
            packages_config: get_empty_packages(),
            reported_version_package: None,
            package_manager: MockPackageManager::new_arc(),
            file_logging_config: SubAgentFileLoggingConfig {
                enabled: true,
                base_path: logging_dir.path().to_path_buf(),
            },
            filesystem: FileSystem::test_empty(),
            shared_filesystem: SharedFileSystem::test_empty(),
            process_group_tracker: FailingProcessGroupTracker,
            detach_on_stop: false,
        };

        let (sub_agent_internal_publisher, sub_agent_internal_consumer) = pub_sub();
        let agent = agent.start(sub_agent_internal_publisher).expect("no error");

        // A failing group is reported as a failing spawn.
        retry(30, Duration::from_millis(100), || {
            while let Ok(event) = sub_agent_internal_consumer.as_ref().try_recv() {
                if let SubAgentInternalEvent::AgentHealthInfo(health) = event
                    && !health.is_healthy()
                    && health
                        .last_error()
                        .is_some_and(|error| error.contains("invalid name"))
                {
                    return Ok(());
                }
            }
            Err(())
        })
        .expect("expected an unhealthy event");
        agent
            .stop(CancellationMessage::SubAgentRemoved)
            .expect("failed to stop");

        // The log file is opened before the spawn, so only its content shows the executable ran.
        let stdout = fs::read_to_string(&stdout_log).unwrap_or_default();
        assert!(
            !stdout.contains("NR-no-group"),
            "the executable was spawned without a group"
        );
    }

    #[test]
    fn test_supervisor_restart_policy_early_exit() {
        let timer = Instant::now();

        // set a fixed backoff of 10 seconds
        let backoff = Backoff::default()
            .with_initial_delay(Duration::from_secs(10))
            .with_max_retries(3)
            .with_last_retry_interval(Duration::new(30, 0));

        let executables = vec![
            build_test_exec_data(r#"{"id":"wrong-command","path":"wrong-command","args":["x"]}"#)
                .with_restart_policy(RestartPolicy::new(BackoffStrategy::Fixed(backoff))),
        ];

        let agent_identity = AgentIdentity::from((
            "wrong-command".to_owned().try_into().unwrap(),
            AgentTypeID::try_from("ns/test:0.1.2").unwrap(),
        ));

        let agent = NotStartedSupervisorOnHost {
            config_hash: ConfigHash::test_default(),
            agent_identity,
            executables,
            health_config: None,
            packages_config: get_empty_packages(),
            reported_version_package: None,
            package_manager: MockPackageManager::new_arc(),
            file_logging_config: SubAgentFileLoggingConfig::disabled(),
            filesystem: FileSystem::test_empty(),
            shared_filesystem: SharedFileSystem::test_empty(),
            process_group_tracker: test_process_group_tracker(),
            detach_on_stop: false,
        };

        let (sub_agent_internal_publisher, _sub_agent_internal_consumer) = pub_sub();
        let agent = agent
            .start(sub_agent_internal_publisher)
            .expect("failed start");

        thread::sleep(Duration::from_secs(2));
        agent
            .stop(CancellationMessage::SubAgentRemoved)
            .expect("failed stop");

        assert!(timer.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn test_supervisor_fixed_backoff_retry_3_times() {
        let backoff = Backoff::default()
            .with_initial_delay(Duration::new(0, 100))
            .with_max_retries(3)
            .with_last_retry_interval(Duration::new(30, 0));

        // Each launch appends a line, so the line count is the number of launches.
        let dir = tempfile::tempdir().unwrap();
        let launches = dir.path().join("launches");
        #[cfg(target_family = "unix")]
        let (bin, args) = (
            "sh",
            vec![
                "-c".to_string(),
                format!(r#"echo run >> "{}""#, launches.display()),
            ],
        );
        // Separate args so `cmd` parses the redirection itself.
        #[cfg(target_family = "windows")]
        let (bin, args) = (
            "cmd",
            ["/C", "echo", "run", ">>", launches.to_str().unwrap()]
                .map(String::from)
                .to_vec(),
        );
        let executables = vec![
            ExecutableData::new(exec_id("counter"), bin.to_string())
                .with_args(args)
                .with_restart_policy(RestartPolicy::new(BackoffStrategy::Fixed(backoff))),
        ];

        let agent_identity = AgentIdentity::from((
            AgentID::try_from("retry-agent").unwrap(),
            AgentTypeID::try_from("ns/test:0.1.2").unwrap(),
        ));

        let agent = NotStartedSupervisorOnHost {
            config_hash: ConfigHash::test_default(),
            agent_identity,
            executables,
            health_config: None,
            packages_config: get_empty_packages(),
            reported_version_package: None,
            package_manager: MockPackageManager::new_arc(),
            file_logging_config: SubAgentFileLoggingConfig::disabled(),
            filesystem: FileSystem::test_empty(),
            shared_filesystem: SharedFileSystem::test_empty(),
            process_group_tracker: test_process_group_tracker(),
            detach_on_stop: false,
        };

        let (sub_agent_internal_publisher, _sub_agent_internal_consumer) = pub_sub();
        let agent = agent.start(sub_agent_internal_publisher).expect("no error");

        for thread_context in agent.thread_contexts {
            if thread_context.thread_name() == HEALTH_CHECKER_THREAD_NAME {
                let _ = thread_context.stop(CancellationMessage::SubAgentRemoved);
            } else {
                while !thread_context.is_thread_finished() {
                    thread::sleep(Duration::from_millis(15));
                }
            }
        }

        let count = fs::read_to_string(&launches).unwrap().lines().count();
        assert_eq!(
            count, 4,
            "Expected 1 initial launch and 3 restarts, got {count} launches"
        );
    }

    // Healthy is only published on a successful exit, once per launch.
    #[test]
    fn test_supervisor_health_events_on_breaking_backoff_publishes_healthy_per_launch() {
        const RETRIES: usize = 3;
        let backoff = Backoff::default()
            .with_initial_delay(Duration::new(0, 100))
            .with_max_retries(RETRIES)
            .with_last_retry_interval(Duration::new(30, 0));

        let exec_id = "echo-process";

        let executables = vec![
            #[cfg(target_family = "unix")]
            build_test_exec_data(r#"{"id":"echo-process","path":"echo","args":[]}"#)
                .with_restart_policy(RestartPolicy::new(BackoffStrategy::Fixed(backoff))),
            #[cfg(target_family = "windows")]
            build_test_exec_data(r#"{"id":"echo-process","path":"cmd","args":["/C","echo",""]}"#)
                .with_restart_policy(RestartPolicy::new(BackoffStrategy::Fixed(backoff))),
        ];

        let agent_identity = AgentIdentity::from((
            exec_id.to_owned().try_into().unwrap(),
            AgentTypeID::try_from("ns/test:0.1.2").unwrap(),
        ));

        let agent = NotStartedSupervisorOnHost {
            config_hash: ConfigHash::test_default(),
            agent_identity,
            executables,
            health_config: None,
            packages_config: get_empty_packages(),
            reported_version_package: None,
            package_manager: MockPackageManager::new_arc(),
            file_logging_config: SubAgentFileLoggingConfig::disabled(),
            filesystem: FileSystem::test_empty(),
            shared_filesystem: SharedFileSystem::test_empty(),
            process_group_tracker: test_process_group_tracker(),
            detach_on_stop: false,
        };

        let (health_publisher, health_consumer) = pub_sub();

        let executables_clone = agent.executables.clone();

        let executable_thread_contexts = executables_clone
            .iter()
            .map(|e| agent.start_process_thread(e, Some(health_publisher.clone())));

        for thread_context in executable_thread_contexts {
            while !thread_context.is_thread_finished() {
                thread::sleep(Duration::from_millis(15));
            }
        }

        let mut events: Vec<Health> = health_consumer
            .as_ref()
            .try_iter()
            .map(|event| event.1.into())
            .collect();

        let Some(Health::Unhealthy(unhealthy)) = events.pop() else {
            panic!("expected the final health event to be Unhealthy");
        };
        assert_eq!(unhealthy.last_error(), "Restart policy exceeded");

        // 1 initial launch plus the retries.
        assert_eq!(events.len(), RETRIES + 1, "unexpected events: {events:?}");
        assert!(
            events.iter().all(|e| matches!(e, Health::Healthy(_))),
            "expected only Healthy events before the last one: {events:?}"
        );
    }

    #[test]
    fn test_supervisor_health_events_on_breaking_backoff_reports_last_error() {
        let backoff = Backoff::default()
            .with_initial_delay(Duration::new(0, 100))
            .with_max_retries(2)
            .with_last_retry_interval(Duration::new(30, 0));

        let exec_id = "failing-process";

        let executables = vec![
            #[cfg(target_family = "unix")]
            build_test_exec_data(r#"{"id":"failing-process","path":"false","args":[]}"#)
                .with_restart_policy(RestartPolicy::new(BackoffStrategy::Fixed(backoff))),
            #[cfg(target_family = "windows")]
            build_test_exec_data(
                r#"{"id":"failing-process","path":"cmd","args":["/C","exit","1"]}"#,
            )
            .with_restart_policy(RestartPolicy::new(BackoffStrategy::Fixed(backoff))),
        ];

        let agent_identity = AgentIdentity::from((
            exec_id.to_owned().try_into().unwrap(),
            AgentTypeID::try_from("ns/test:0.1.2").unwrap(),
        ));

        let agent = NotStartedSupervisorOnHost {
            config_hash: ConfigHash::test_default(),
            agent_identity,
            executables,
            health_config: None,
            packages_config: get_empty_packages(),
            reported_version_package: None,
            package_manager: MockPackageManager::new_arc(),
            file_logging_config: SubAgentFileLoggingConfig::disabled(),
            filesystem: FileSystem::test_empty(),
            shared_filesystem: SharedFileSystem::test_empty(),
            process_group_tracker: test_process_group_tracker(),
            detach_on_stop: false,
        };

        let (health_publisher, health_consumer) = pub_sub();

        let executables_clone = agent.executables.clone();

        let executable_thread_contexts = executables_clone
            .iter()
            .map(|e| agent.start_process_thread(e, Some(health_publisher.clone())));

        for thread_context in executable_thread_contexts {
            while !thread_context.is_thread_finished() {
                thread::sleep(Duration::from_millis(15));
            }
        }

        let last_event = health_consumer
            .as_ref()
            .try_iter()
            .last()
            .expect("expected at least one health event");

        let Health::Unhealthy(unhealthy) = last_event.1.into() else {
            panic!("expected the final health event to be Unhealthy");
        };

        // The final unhealthy message must carry the actual failure, not just the
        // generic "Restart policy exceeded" placeholder.
        assert!(
            unhealthy
                .last_error()
                .starts_with("Restart policy exceeded: "),
            "unexpected last_error: {}",
            unhealthy.last_error()
        );
        assert!(
            unhealthy.last_error().contains("failed with"),
            "unexpected last_error: {}",
            unhealthy.last_error()
        );
    }

    #[test]
    fn test_wait_exit_stops_the_executable_when_the_cancellation_channel_disconnects() {
        let exec_data = cfg_select! {
            target_family = "unix" => ExecutableData::new(exec_id("sleep"), "sleep".to_owned())
                .with_args(vec!["30".to_owned()]),
            target_family = "windows" => ExecutableData::new(exec_id("ping"), "ping".to_owned())
                .with_args(vec!["-n".to_owned(), "30".to_owned(), "127.0.0.1".to_owned()]),
        };
        let agent_id = AgentID::AgentControl;
        let command = start_test_process(agent_id.clone(), &exec_data, None).unwrap();

        // The owner of the thread goes away without sending any message.
        let (stop_publisher, stop_consumer) = pub_sub::<CancellationMessage>();
        drop(stop_publisher);

        // Even detaching from the executables on exit, a disconnection is not an exit request.
        let outcome = wait_exit(
            command,
            &stop_consumer,
            true,
            Duration::ZERO,
            None,
            &agent_id,
            &exec_data,
        );

        assert!(
            matches!(outcome, Ok(WaitOutcome::Stopped(_))),
            "the executable should have been stopped, not left running"
        );
    }

    #[test]
    fn test_wait_on_exit_publish_healthy_once() {
        #[cfg(target_family = "unix")]
        let exec_data = ExecutableData::new(exec_id("sleep"), "sleep".to_owned())
            .with_args(vec!["3".to_owned()]);
        #[cfg(target_family = "windows")]
        let exec_data = ExecutableData::new(exec_id("sleep"), "timeout".to_owned())
            .with_args(vec!["/T".to_owned(), "3".to_owned(), "/NOBREAK".to_owned()]);

        let agent_id = AgentID::AgentControl;
        let command = start_test_process(agent_id.clone(), &exec_data, None).unwrap();

        let (health_publisher, health_consumer) = pub_sub();
        let health_handler = HealthHandler::new(exec_data.id.clone(), health_publisher);

        let (_stop_publisher, stop_consumer) = pub_sub::<CancellationMessage>();
        let _ = wait_exit(
            command,
            &stop_consumer,
            false,
            Duration::ZERO,
            Some(&health_handler),
            &agent_id,
            &exec_data,
        );

        let start_time = SystemTime::now();
        let expected_ordered_events = vec![(
            "sleep".to_owned(),
            HealthWithStartTime::new(Healthy::new().into(), start_time),
        )];

        let actual_ordered_events = health_consumer
            .as_ref()
            .try_iter()
            .map(|event| {
                (
                    event.0.clone(),
                    HealthWithStartTime::new(event.1.into(), start_time),
                )
            })
            .collect::<Vec<_>>();

        assert_eq!(actual_ordered_events, expected_ordered_events);
    }

    // Unix only: on Windows an `ExitStatus` always carries an exit code, so the
    // "terminated by signal" branch of `handle_exit` can't be reached.
    #[cfg(target_family = "unix")]
    #[test]
    fn test_handle_exit_reports_signal_of_killed_process() {
        use std::os::unix::process::ExitStatusExt;
        use std::process::ExitStatus;

        let exec_data = ExecutableData::new(exec_id("sleep"), "sleep".to_owned());
        let (health_publisher, health_consumer) = pub_sub();
        let health_handler = HealthHandler::new(exec_data.id.clone(), health_publisher);
        // Raw wait status 9: terminated by SIGKILL, e.g. by the OOM killer, so there is no exit code
        let exit_status = ProcessExit::Status(ExitStatus::from_raw(9));

        handle_exit(
            &AgentID::AgentControl,
            &exec_data,
            &exit_status,
            Some(&health_handler),
        );

        let (_, health) = health_consumer.as_ref().try_recv().unwrap();
        let health: Health = health.into();
        assert!(!health.is_healthy());
        assert_eq!(health.status(), "process terminated by signal: 9 (SIGKILL)");
    }

    #[test]
    fn test_handle_exit_treats_an_unknown_exit_as_a_failure() {
        let exec_data = ExecutableData::new(exec_id("sleep"), "sleep".to_owned());
        let (health_publisher, health_consumer) = pub_sub();
        let health_handler = HealthHandler::new(exec_data.id.clone(), health_publisher);

        let last_error = handle_exit(
            &AgentID::AgentControl,
            &exec_data,
            &ProcessExit::Unknown,
            Some(&health_handler),
        );

        assert!(last_error.unwrap().contains("unknown exit status"));
        let (_, health) = health_consumer.as_ref().try_recv().unwrap();
        let health: Health = health.into();
        assert!(!health.is_healthy());
        assert_eq!(health.status(), "process exit status unknown");
    }

    fn build_supervisor_without_health(
        exec: ExecutableData,
    ) -> NotStartedSupervisorOnHost<MockPackageManager, TestProcessGroupTracker> {
        NotStartedSupervisorOnHost {
            config_hash: ConfigHash::test_default(),
            agent_identity: AgentIdentity::from((
                "echo-process".to_owned().try_into().unwrap(),
                AgentTypeID::try_from("ns/test:0.1.2").unwrap(),
            )),
            executables: vec![exec],
            health_config: None,
            packages_config: get_empty_packages(),
            reported_version_package: None,
            package_manager: MockPackageManager::new_arc(),
            file_logging_config: SubAgentFileLoggingConfig::disabled(),
            filesystem: FileSystem::test_empty(),
            shared_filesystem: SharedFileSystem::test_empty(),
            process_group_tracker: test_process_group_tracker(),
            detach_on_stop: false,
        }
    }

    #[test]
    fn test_no_health_config_creates_no_health_checker_nor_publisher() {
        let agent = build_supervisor_without_health(ExecutableData::new(
            exec_id("echo-process"),
            "echo".to_owned(),
        ));
        let (sub_agent_internal_publisher, _consumer) = pub_sub();

        let maybe_health_checker = agent
            .start_health_check(sub_agent_internal_publisher, &None)
            .unwrap();

        assert!(maybe_health_checker.is_none());
    }

    #[test]
    fn test_executables_without_health_config_run_without_health_checker_thread() {
        #[cfg(target_family = "unix")]
        let exec = build_test_exec_data(r#"{"id":"echo-process","path":"echo","args":[]}"#);
        #[cfg(target_family = "windows")]
        let exec =
            build_test_exec_data(r#"{"id":"echo-process","path":"cmd","args":["/C","echo",""]}"#);
        let agent = build_supervisor_without_health(exec);
        let (sub_agent_internal_publisher, _consumer) = pub_sub();

        let supervisor = agent.spin_up(sub_agent_internal_publisher).unwrap();

        // Only the executable thread runs.
        assert_eq!(supervisor.thread_contexts.len(), 1);
        supervisor
            .stop(CancellationMessage::SubAgentRemoved)
            .unwrap();
    }

    #[test]
    fn test_wait_on_exit_no_publish() {
        #[cfg(target_family = "unix")]
        let exec_data = ExecutableData::new(exec_id("ls"), "ls".to_owned())
            .with_args(vec!["non-existent-path".to_owned()]);
        #[cfg(target_family = "windows")]
        let exec_data = ExecutableData::new(exec_id("cmd"), "cmd".to_owned()).with_args(vec![
            "/C".to_owned(),
            "dir".to_owned(),
            "non-existent-path".to_owned(),
        ]);

        let agent_id = AgentID::AgentControl;
        let command = start_test_process(agent_id.clone(), &exec_data, None).unwrap();

        let (health_publisher, health_consumer) = pub_sub();
        let health_handler = HealthHandler::new(exec_data.id.clone(), health_publisher);

        let (_stop_publisher, stop_consumer) = pub_sub::<CancellationMessage>();
        let _ = wait_exit(
            command,
            &stop_consumer,
            false,
            Duration::from_secs(10),
            Some(&health_handler),
            &agent_id,
            &exec_data,
        );

        assert!(health_consumer.as_ref().is_empty())
    }

    #[test]
    fn test_supervisor_reloading_keeps_file_logging() {
        let dir = tempfile::tempdir().unwrap();
        let logging_path = dir.path().to_path_buf();

        let echo_cmd = if cfg!(windows) { "cmd" } else { "echo" };
        let unique_str_1 = "run1_unique_string";
        let args_1 = if cfg!(windows) {
            vec![
                "/C".to_string(),
                "echo".to_string(),
                unique_str_1.to_string(),
            ]
        } else {
            vec![unique_str_1.to_string()]
        };

        let exec_data_1 = ExecutableData {
            id: exec_id("echo-agent"),
            bin: echo_cmd.to_string(),
            args: args_1,
            env: HashMap::new(),
            shutdown_timeout: Duration::from_secs(5),
            restart_policy: RestartPolicy::default(),
        };

        let agent_identity = AgentIdentity::from((
            AgentID::try_from("test-agent".to_string()).unwrap(),
            AgentTypeID::try_from("ns/test:0.1.2").unwrap(),
        ));

        let supervisor = NotStartedSupervisorOnHost {
            config_hash: ConfigHash::test_default(),
            agent_identity: agent_identity.clone(),
            executables: vec![exec_data_1],
            health_config: None,
            packages_config: get_empty_packages(),
            reported_version_package: None,
            package_manager: Arc::new(MockPackageManager::new()),
            file_logging_config: SubAgentFileLoggingConfig {
                enabled: true,
                base_path: logging_path.clone(),
            },
            filesystem: FileSystem::test_empty(),
            shared_filesystem: SharedFileSystem::test_empty(),
            process_group_tracker: test_process_group_tracker(),
            detach_on_stop: false,
        };

        let (pub_internal, _sub_internal) = pub_sub();
        let started_supervisor = supervisor
            .spin_up(pub_internal.clone())
            .expect("failed to start");

        // Wait a bit for the process to run and write logs
        std::thread::sleep(Duration::from_secs(2));

        let unique_str_2 = "run2_unique_string";
        let args_2 = if cfg!(windows) {
            vec![
                "/C".to_string(),
                "echo".to_string(),
                unique_str_2.to_string(),
            ]
        } else {
            vec![unique_str_2.to_string()]
        };

        let executable_rendered = Executable {
            id: exec_id("echo-agent"),
            path: echo_cmd.to_string(),
            args: Args(args_2),
            env: Env(HashMap::new()),
            restart_policy: RestartPolicyConfig::default(),
        };

        let on_host_config = OnHost {
            executables: vec![executable_rendered],
            enable_file_logging: true,
            health: None,
            filesystem: FileSystem::test_empty(),
            shared_filesystem: SharedFileSystem::test_empty(),
            packages: get_empty_packages(),
            reported_version_package: None,
        };

        let runtime = Runtime {
            deployment: Deployment::Host(on_host_config.clone()),
        };

        let rendered_agent =
            RenderedAgent::new(agent_identity.clone(), runtime, ConfigHash::test_default());

        let started_supervisor = started_supervisor
            .apply(rendered_agent)
            .expect("failed to apply");

        // Wait a bit for the process to run and write logs
        std::thread::sleep(Duration::from_secs(2));

        started_supervisor
            .stop(CancellationMessage::SubAgentRemoved)
            .expect("failed to stop");

        // Verify logs
        let agent_logs_dir = logging_path.join(agent_identity.id.to_string());
        assert!(
            agent_logs_dir.exists(),
            "Log directory {:?} does not exist",
            agent_logs_dir
        );

        let all_contents = fs::read_dir(agent_logs_dir)
            .expect("should find logs dir")
            .map(|entry| entry.expect("entry").path())
            .filter(|p| {
                // The `echo` commands should write to stdout, so we look for these files only.
                p.file_name()
                    .is_some_and(|n| n.to_string_lossy().ends_with(STDOUT_LOG_FILE_NAME))
            })
            .map(|p| fs::read_to_string(p).unwrap_or_default())
            // we just merge all contents
            .collect::<Vec<_>>()
            .join("\n");

        assert!(
            all_contents.contains(unique_str_1),
            "First run log not found (pre-apply)"
        );

        assert!(
            all_contents.contains(unique_str_2),
            "Second run log not found (post-apply)"
        );
    }

    fn build_supervisor_with_logging_path(
        logging_path: PathBuf,
    ) -> NotStartedSupervisorOnHost<MockPackageManager, TestProcessGroupTracker> {
        let agent_identity = AgentIdentity::from((
            AgentID::try_from("test-agent".to_string()).unwrap(),
            AgentTypeID::try_from("ns/test:0.1.2").unwrap(),
        ));
        NotStartedSupervisorOnHost {
            config_hash: ConfigHash::test_default(),
            agent_identity,
            executables: vec![],
            health_config: None,
            packages_config: get_empty_packages(),
            reported_version_package: None,
            package_manager: Arc::new(MockPackageManager::new()),
            file_logging_config: SubAgentFileLoggingConfig {
                enabled: false,
                base_path: logging_path,
            },
            filesystem: FileSystem::test_empty(),
            shared_filesystem: SharedFileSystem::test_empty(),
            process_group_tracker: test_process_group_tracker(),
            detach_on_stop: false,
        }
    }

    #[test]
    fn test_spin_up_kills_only_the_groups_of_executables_the_agent_no_longer_declares() {
        let dir = tempfile::tempdir().unwrap();
        let agent_id = AgentID::try_from("test-agent".to_string()).unwrap();
        let other_agent_id = AgentID::try_from("other-agent".to_string()).unwrap();
        let declared = ExecId::try_from("declared").unwrap();
        let removed = ExecId::try_from("removed").unwrap();
        let config_hash = ConfigHash::test_default();
        let tracker = CountingProcessGroupTracker::tracking_groups(vec![
            GroupPrefix::new(&agent_id, &declared, &config_hash),
            GroupPrefix::new(&agent_id, &removed, &config_hash),
            GroupPrefix::new(&other_agent_id, &removed, &config_hash),
        ]);
        let supervisor = NotStartedSupervisorOnHost {
            config_hash: ConfigHash::test_default(),
            agent_identity: AgentIdentity::from((
                agent_id.clone(),
                AgentTypeID::try_from("ns/test:0.1.2").unwrap(),
            )),
            executables: vec![ExecutableData::new(declared, "does-not-exist".to_string())],
            health_config: None,
            packages_config: get_empty_packages(),
            reported_version_package: None,
            package_manager: Arc::new(MockPackageManager::new()),
            file_logging_config: SubAgentFileLoggingConfig {
                enabled: false,
                base_path: dir.path().to_path_buf(),
            },
            filesystem: FileSystem::test_empty(),
            shared_filesystem: SharedFileSystem::test_empty(),
            process_group_tracker: tracker.clone(),
            detach_on_stop: false,
        };

        let (pub_internal, _sub_internal) = pub_sub();
        let started = supervisor.spin_up(pub_internal).expect("failed to start");
        started
            .stop(CancellationMessage::SubAgentRemoved)
            .expect("failed to stop");

        // The declared executable kills its own group when it starts, which is not what is checked
        // here. The group of the removed executable goes, the one of the other agent stays.
        let killed = tracker.killed_groups();
        assert!(
            killed.contains(&GroupPrefix::new(&agent_id, &removed, &config_hash)),
            "{killed:?}"
        );
        assert!(
            !killed.contains(&GroupPrefix::new(&other_agent_id, &removed, &config_hash)),
            "the group of another agent was killed: {killed:?}"
        );
    }

    #[test]
    fn test_spin_up_creates_log_dir() {
        let dir = tempfile::tempdir().unwrap();

        let (pub_internal, _sub_internal) = pub_sub();
        let started = build_supervisor_with_logging_path(dir.path().to_path_buf())
            .spin_up(pub_internal)
            .expect("failed to start");
        started
            .stop(CancellationMessage::SubAgentRemoved)
            .expect("failed to stop");

        assert!(dir.path().join("test-agent").is_dir());
    }

    #[test]
    fn test_spin_up_keeps_existing_log_dir_content() {
        let dir = tempfile::tempdir().unwrap();
        let log_dir = dir.path().join("test-agent");
        std::fs::create_dir(&log_dir).unwrap();

        let log_file = log_dir.join("agent.log");
        std::fs::write(&log_file, "log").unwrap();

        let (pub_internal, _sub_internal) = pub_sub();
        let started = build_supervisor_with_logging_path(dir.path().to_path_buf())
            .spin_up(pub_internal)
            .expect("failed to start");
        started
            .stop(CancellationMessage::SubAgentRemoved)
            .expect("failed to stop");

        assert_eq!(std::fs::read_to_string(log_file).unwrap(), "log");
    }

    #[test]
    fn test_spin_up_fails_if_log_dir_cannot_be_created() {
        let dir = tempfile::tempdir().unwrap();
        // A file where the logging base directory should be makes the creation fail.
        let base_path = dir.path().join("not-a-dir");
        std::fs::write(&base_path, "").unwrap();

        let (pub_internal, _sub_internal) = pub_sub();
        let result = build_supervisor_with_logging_path(base_path).spin_up(pub_internal);

        assert!(matches!(result, Err(SupervisorError::LogDir { .. })));
    }

    #[test]
    fn test_supervisor_reloading_enables_file_logging() {
        let dir = tempfile::tempdir().unwrap();
        let logging_path = dir.path().to_path_buf();

        let echo_cmd = if cfg!(windows) { "cmd" } else { "echo" };
        let unique_str_1 = "run1_unique_string";
        let args_1 = if cfg!(windows) {
            vec![
                "/C".to_string(),
                "echo".to_string(),
                unique_str_1.to_string(),
            ]
        } else {
            vec![unique_str_1.to_string()]
        };

        let exec_data_1 = ExecutableData {
            id: exec_id("echo-agent"),
            bin: echo_cmd.to_string(),
            args: args_1,
            env: HashMap::new(),
            shutdown_timeout: Duration::from_secs(5),
            restart_policy: RestartPolicy::default(),
        };

        let agent_identity = AgentIdentity::from((
            AgentID::try_from("test-agent".to_string()).unwrap(),
            AgentTypeID::try_from("ns/test:0.1.2").unwrap(),
        ));

        // Start with logging DISABLED
        let supervisor = NotStartedSupervisorOnHost {
            config_hash: ConfigHash::test_default(),
            agent_identity: agent_identity.clone(),
            executables: vec![exec_data_1],
            health_config: None,
            packages_config: get_empty_packages(),
            reported_version_package: None,
            package_manager: Arc::new(MockPackageManager::new()),
            file_logging_config: SubAgentFileLoggingConfig {
                enabled: false,
                base_path: logging_path.clone(),
            },
            filesystem: FileSystem::test_empty(),
            shared_filesystem: SharedFileSystem::test_empty(),
            process_group_tracker: test_process_group_tracker(),
            detach_on_stop: false,
        };

        let (pub_internal, _sub_internal) = pub_sub();
        let started_supervisor = supervisor
            .spin_up(pub_internal.clone())
            .expect("failed to start");

        std::thread::sleep(Duration::from_secs(2));

        let unique_str_2 = "run2_unique_string";
        let args_2 = if cfg!(windows) {
            vec![
                "/C".to_string(),
                "echo".to_string(),
                unique_str_2.to_string(),
            ]
        } else {
            vec![unique_str_2.to_string()]
        };

        let executable_rendered = Executable {
            id: exec_id("echo-agent"),
            path: echo_cmd.to_string(),
            args: Args(args_2),
            env: Env(HashMap::new()),
            restart_policy: RestartPolicyConfig::default(),
        };

        // ENABLING file logging on reload
        let on_host_config = OnHost {
            executables: vec![executable_rendered],
            enable_file_logging: true,
            health: None,
            filesystem: FileSystem::test_empty(),
            shared_filesystem: SharedFileSystem::test_empty(),
            packages: get_empty_packages(),
            reported_version_package: None,
        };

        let runtime = Runtime {
            deployment: Deployment::Host(on_host_config.clone()),
        };

        let rendered_agent =
            RenderedAgent::new(agent_identity.clone(), runtime, ConfigHash::test_default());

        let started_supervisor = started_supervisor
            .apply(rendered_agent)
            .expect("failed to apply");

        std::thread::sleep(Duration::from_secs(2));

        started_supervisor
            .stop(CancellationMessage::SubAgentRemoved)
            .expect("failed to stop");

        let agent_logs_dir = logging_path.join(agent_identity.id.to_string());
        assert!(
            agent_logs_dir.exists(),
            "Log directory {:?} should exist",
            agent_logs_dir
        );

        let all_contents = fs::read_dir(agent_logs_dir)
            .expect("should find logs dir")
            .map(|entry| entry.expect("entry").path())
            .filter(|p| {
                // The `echo` commands should write to stdout, so we look for these files only.
                p.file_name()
                    .is_some_and(|n| n.to_string_lossy().ends_with(STDOUT_LOG_FILE_NAME))
            })
            .map(|p| fs::read_to_string(p).unwrap_or_default())
            // we just merge all contents
            .collect::<Vec<_>>()
            .join("\n");

        assert!(
            !all_contents.contains(unique_str_1),
            "First run log SHOULD NOT be found (it was disabled)"
        );

        assert!(
            all_contents.contains(unique_str_2),
            "Second run log SHOULD be found (it was enabled)"
        );
    }

    #[test]
    fn test_supervisor_reloading_disables_file_logging() {
        let dir = tempfile::tempdir().unwrap();
        let logging_path = dir.path().to_path_buf();

        let echo_cmd = if cfg!(windows) { "cmd" } else { "echo" };
        let unique_str_1 = "run1_unique_string";
        let args_1 = if cfg!(windows) {
            vec![
                "/C".to_string(),
                "echo".to_string(),
                unique_str_1.to_string(),
            ]
        } else {
            vec![unique_str_1.to_string()]
        };

        let exec_data_1 = ExecutableData {
            id: exec_id("echo-agent"),
            bin: echo_cmd.to_string(),
            args: args_1,
            env: HashMap::new(),
            shutdown_timeout: Duration::from_secs(5),
            restart_policy: RestartPolicy::default(),
        };

        let agent_identity = AgentIdentity::from((
            AgentID::try_from("test-agent".to_string()).unwrap(),
            AgentTypeID::try_from("ns/test:0.1.2").unwrap(),
        ));

        // Start with logging ENABLED
        let supervisor = NotStartedSupervisorOnHost {
            config_hash: ConfigHash::test_default(),
            agent_identity: agent_identity.clone(),
            executables: vec![exec_data_1],
            health_config: None,
            packages_config: get_empty_packages(),
            reported_version_package: None,
            package_manager: Arc::new(MockPackageManager::new()),
            file_logging_config: SubAgentFileLoggingConfig {
                enabled: true,
                base_path: logging_path.clone(),
            },
            filesystem: FileSystem::test_empty(),
            shared_filesystem: SharedFileSystem::test_empty(),
            process_group_tracker: test_process_group_tracker(),
            detach_on_stop: false,
        };

        let (pub_internal, _sub_internal) = pub_sub();
        let started_supervisor = supervisor
            .spin_up(pub_internal.clone())
            .expect("failed to start");

        std::thread::sleep(Duration::from_secs(2));

        let unique_str_2 = "run2_unique_string";
        let args_2 = if cfg!(windows) {
            vec![
                "/C".to_string(),
                "echo".to_string(),
                unique_str_2.to_string(),
            ]
        } else {
            vec![unique_str_2.to_string()]
        };

        let executable_rendered = Executable {
            id: exec_id("echo-agent"),
            path: echo_cmd.to_string(),
            args: Args(args_2),
            env: Env(HashMap::new()),
            restart_policy: RestartPolicyConfig::default(),
        };

        // DISABLING file logging on reload
        let on_host_config = OnHost {
            executables: vec![executable_rendered],
            enable_file_logging: false,
            health: None,
            filesystem: FileSystem::test_empty(),
            shared_filesystem: SharedFileSystem::test_empty(),
            packages: get_empty_packages(),
            reported_version_package: None,
        };

        let runtime = Runtime {
            deployment: Deployment::Host(on_host_config.clone()),
        };

        let rendered_agent =
            RenderedAgent::new(agent_identity.clone(), runtime, ConfigHash::test_default());

        let started_supervisor = started_supervisor
            .apply(rendered_agent)
            .expect("failed to apply");

        std::thread::sleep(Duration::from_secs(2));

        started_supervisor
            .stop(CancellationMessage::SubAgentRemoved)
            .expect("failed to stop");

        let agent_logs_dir = logging_path.join(agent_identity.id.to_string());
        assert!(
            agent_logs_dir.exists(),
            "Log directory {:?} should exist (from first run)",
            agent_logs_dir
        );

        let all_contents = fs::read_dir(agent_logs_dir)
            .expect("should find logs dir")
            .map(|entry| entry.expect("entry").path())
            .filter(|p| {
                // The `echo` commands should write to stdout, so we look for these files only.
                p.file_name()
                    .is_some_and(|n| n.to_string_lossy().ends_with(STDOUT_LOG_FILE_NAME))
            })
            .map(|p| fs::read_to_string(p).unwrap_or_default())
            // we just merge all contents to handle the corner case of multiple log files
            // e.g. hourly log rotation while the test is running
            .collect::<Vec<_>>()
            .join("\n");

        assert!(
            all_contents.contains(unique_str_1),
            "First run log SHOULD be found (it was enabled)"
        );

        assert!(
            !all_contents.contains(unique_str_2),
            "Second run log SHOULD NOT be found (it was disabled)"
        );
    }

    #[test]
    fn test_health_checker_thread_publishes_periodically_when_health_config_set() {
        use crate::agent_type::runtime_config::health_config::rendered::OnHostHealthCheckDefinition;

        let health_config = OnHostHealthConfig {
            interval: HealthCheckInterval::from(Duration::from_millis(50)),
            initial_delay: InitialDelay::from(Duration::ZERO),
            timeout: HealthCheckTimeout::from(Duration::from_secs(1)),
            checks: vec![OnHostHealthCheckDefinition::Process],
        };

        let agent_identity = AgentIdentity::from((
            AgentID::try_from("health-agent").unwrap(),
            AgentTypeID::try_from("ns/test:0.1.2").unwrap(),
        ));

        let supervisor = NotStartedSupervisorOnHost {
            config_hash: ConfigHash::test_default(),
            agent_identity,
            executables: vec![],
            health_config: Some(health_config),
            packages_config: get_empty_packages(),
            reported_version_package: None,
            package_manager: MockPackageManager::new_arc(),
            file_logging_config: SubAgentFileLoggingConfig::disabled(),
            filesystem: FileSystem::test_empty(),
            shared_filesystem: SharedFileSystem::test_empty(),
            process_group_tracker: test_process_group_tracker(),
            detach_on_stop: false,
        };

        let (sub_agent_internal_publisher, sub_agent_internal_consumer) = pub_sub();
        let started = supervisor
            .start(sub_agent_internal_publisher)
            .expect("supervisor should start");

        // A health-checker thread must have been spawned.
        assert!(
            started
                .thread_contexts
                .iter()
                .any(|ctx| ctx.thread_name() == HEALTH_CHECKER_THREAD_NAME),
            "expected a '{HEALTH_CHECKER_THREAD_NAME}' thread"
        );

        // The health-checker thread must publish AgentHealthInfo events periodically.
        let mut received = 0;
        retry(30, Duration::from_millis(100), || {
            while let Ok(event) = sub_agent_internal_consumer.as_ref().try_recv() {
                if matches!(event, SubAgentInternalEvent::AgentHealthInfo(_)) {
                    received += 1;
                }
            }
            if received >= 2 { Ok(()) } else { Err(()) }
        })
        .expect("expected at least 2 AgentHealthInfo events from the health thread");

        started
            .stop(CancellationMessage::SubAgentRemoved)
            .expect("supervisor should stop");
    }

    #[test]
    fn test_supervisor_reloading_keeps_file_logging_disabled() {
        let dir = tempfile::tempdir().unwrap();
        let logging_path = dir.path().to_path_buf();

        let echo_cmd = if cfg!(windows) { "cmd" } else { "echo" };
        let unique_str_1 = "run1_unique_string";
        let args_1 = if cfg!(windows) {
            vec![
                "/C".to_string(),
                "echo".to_string(),
                unique_str_1.to_string(),
            ]
        } else {
            vec![unique_str_1.to_string()]
        };

        let exec_data_1 = ExecutableData {
            id: exec_id("echo-agent"),
            bin: echo_cmd.to_string(),
            args: args_1,
            env: HashMap::new(),
            shutdown_timeout: Duration::from_secs(5),
            restart_policy: RestartPolicy::default(),
        };

        let agent_identity = AgentIdentity::from((
            AgentID::try_from("test-agent".to_string()).unwrap(),
            AgentTypeID::try_from("ns/test:0.1.2").unwrap(),
        ));

        // Start with logging DISABLED
        let supervisor = NotStartedSupervisorOnHost {
            config_hash: ConfigHash::test_default(),
            agent_identity: agent_identity.clone(),
            executables: vec![exec_data_1],
            health_config: None,
            packages_config: get_empty_packages(),
            reported_version_package: None,
            package_manager: Arc::new(MockPackageManager::new()),
            file_logging_config: SubAgentFileLoggingConfig::disabled(),
            filesystem: FileSystem::test_empty(),
            shared_filesystem: SharedFileSystem::test_empty(),
            process_group_tracker: test_process_group_tracker(),
            detach_on_stop: false,
        };

        let (pub_internal, _sub_internal) = pub_sub();
        let started_supervisor = supervisor
            .spin_up(pub_internal.clone())
            .expect("failed to start");

        std::thread::sleep(Duration::from_secs(2));

        let unique_str_2 = "run2_unique_string";
        let args_2 = if cfg!(windows) {
            vec![
                "/C".to_string(),
                "echo".to_string(),
                unique_str_2.to_string(),
            ]
        } else {
            vec![unique_str_2.to_string()]
        };

        let executable_rendered = Executable {
            id: exec_id("echo-agent"),
            path: echo_cmd.to_string(),
            args: Args(args_2),
            env: Env(HashMap::new()),
            restart_policy: RestartPolicyConfig::default(),
        };

        // KEEP logging DISABLED on reload
        let on_host_config = OnHost {
            executables: vec![executable_rendered],
            enable_file_logging: false,
            health: None,
            filesystem: FileSystem::test_empty(),
            shared_filesystem: SharedFileSystem::test_empty(),
            packages: get_empty_packages(),
            reported_version_package: None,
        };

        let runtime = Runtime {
            deployment: Deployment::Host(on_host_config.clone()),
        };

        let rendered_agent =
            RenderedAgent::new(agent_identity.clone(), runtime, ConfigHash::test_default());

        let started_supervisor = started_supervisor
            .apply(rendered_agent)
            .expect("failed to apply");

        std::thread::sleep(Duration::from_secs(2));

        started_supervisor
            .stop(CancellationMessage::SubAgentRemoved)
            .expect("failed to stop");

        let agent_logs_dir = logging_path.join(agent_identity.id.to_string());
        assert!(
            !agent_logs_dir.exists(),
            "Log directory {:?} should NOT exist",
            agent_logs_dir
        );
    }
}
