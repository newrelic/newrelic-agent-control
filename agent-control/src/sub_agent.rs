//! Sub-agent lifecycle: building, running, and supervising managed agents.
//!
//! A sub-agent owns an optional OpAMP client, a supervisor (built from the effective
//! configuration), and an event loop that reacts to OpAMP remote configs and internal events.
//! This module defines the [NotStartedSubAgent]/[StartedSubAgent] traits, the [SubAgent]
//! implementation, and the platform-agnostic remote-config handling that drives the supervisor.

pub mod agent_renderer;
pub mod collection;
pub mod config_hash;
pub mod error;
pub mod health_checker;
pub mod identity;
pub mod k8s;
pub mod on_host;
pub mod remote_config_parser;
pub mod supervisor;

use crate::agent_control::defaults::default_capabilities;
use crate::agent_control::uptime_report::{UptimeReportConfig, UptimeReporter};
use crate::agent_type::definition::AgentTypeDefinition;
use crate::checkers::health::events::HealthEventPublisher;
use crate::checkers::health::health_checker::{Health, Unhealthy};
use crate::checkers::health::with_start_time::HealthWithStartTime;
use crate::event::SubAgentEvent::SubAgentStarted;
use crate::event::broadcaster::unbounded::UnboundedBroadcast;
use crate::event::cancellation::CancellationMessage;
use crate::event::channel::{EventConsumer, EventPublisher};
use crate::event::{OpAMPEvent, SubAgentEvent, SubAgentInternalEvent};
use crate::opamp::attributes::update_opamp_attributes;
use crate::opamp::operations::stop_opamp_client;
use crate::opamp::remote_config::OpampRemoteConfig;
use crate::opamp::remote_config::hash::{ConfigState, Hash};
use crate::opamp::remote_config::report::report_state;
use crate::resource_ownership::ResourceOwnership;
use crate::utils::threads::spawn_named_thread;
use crate::values::config::{Config, RemoteConfig};
use crate::values::config_repository::ConfigRepository;
use crate::values::yaml_config::YAMLConfig;
use agent_renderer::AgentRendererError;
use agent_renderer::{RenderedAgent, Renderer};
use crossbeam::channel::never;
use crossbeam::select;
use error::SubAgentStopError;
use error::{SubAgentBuilderError, SubAgentError};
use identity::AgentIdentity;
use opamp_client::StartedClient;
use remote_config_parser::RemoteConfigParser;
use std::fmt::Display;
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::SystemTime;
use supervisor::{Supervisor, SupervisorBuilder, SupervisorStarter};
use tracing::{debug, error, info, info_span, trace, warn};

/// NotStartedSubAgent exposes a run method that starts processing events and, if present, the supervisor.
pub trait NotStartedSubAgent {
    /// The running sub-agent type returned by [`run`](NotStartedSubAgent::run).
    type StartedSubAgent: StartedSubAgent;
    /// The run method (non-blocking) starts processing events and, if present, the supervisor.
    /// It returns a StartedSubAgent exposing .stop() to manage the running process.
    fn run(self) -> Self::StartedSubAgent;
}

/// StartedSubAgent exposes a way to stop a started sub agent.
pub trait StartedSubAgent {
    /// Signals the SubAgent to stop, returning a handle to wait on its completion if needed.
    fn stop(self) -> Result<SubAgentJoinHandle, SubAgentStopError>;

    /// Signals the SubAgent that Agent Control is exiting, returning a handle to wait
    /// on its completion if needed. Unlike [`Self::stop`], the sub-agent decides whether its
    /// processes are terminated or keep running.
    ///
    /// Defaults to [`Self::stop`] for sub-agents that cannot leave their workload running.
    fn on_agent_control_exit(self) -> Result<SubAgentJoinHandle, SubAgentStopError>
    where
        Self: Sized,
    {
        self.stop()
    }
}

/// A handle to a [StartedSubAgent] that has been signaled to stop, used to wait for it to
/// actually finish.
#[must_use = "dropping the handle detaches the sub-agent thread without waiting for it"]
pub struct SubAgentJoinHandle(JoinHandle<Result<(), SubAgentError>>);

impl SubAgentJoinHandle {
    /// Waits for the sub-agent thread to finish.
    pub fn join(self) -> Result<(), SubAgentStopError> {
        let runtime_join_result = self.0.join().map_err(|err| {
            let message = err
                .downcast_ref::<&str>()
                .map(|s| s.to_string())
                .or_else(|| err.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "The sub agent thread failed unexpectedly".to_string());
            SubAgentStopError::SubAgentJoinHandle(message)
        })?;
        Ok(runtime_join_result?)
    }
}

/// Builds a [NotStartedSubAgent] for a given [AgentIdentity].
pub trait SubAgentBuilder {
    /// The not-started sub-agent type produced by [`build`](SubAgentBuilder::build).
    type NotStartedSubAgent: NotStartedSubAgent;
    /// Builds a not-started sub-agent for the given agent identity.
    fn build(
        &self,
        agent_identity: &AgentIdentity,
    ) -> Result<Self::NotStartedSubAgent, SubAgentBuilderError>;
}

/// Type alias to easy references to a particular [SupervisorStarter].
type AgentSupervisorStarter<B> = <B as SupervisorBuilder>::Starter;

/// Type alias to easy references to a particular [Supervisor].
type AgentSupervisor<B> = <AgentSupervisorStarter<B> as SupervisorStarter>::Supervisor;

/// SubAgentStopper is implementing the StartedSubAgent trait.
///
/// It stores the runtime JoinHandle and a SubAgentInternalEvent publisher.
/// It's stored in the agent-control's NotStartedSubAgents collection to be able to call
/// the exposed method Stop that will publish a StopRequested event to the runtime
/// and wait on the JoinHandle for the runtime to finish.
pub struct SubAgentStopper {
    sub_agent_internal_publisher: EventPublisher<SubAgentInternalEvent>,
    runtime: JoinHandle<Result<(), SubAgentError>>,
}

/// SubAgent is implementing the NotStartedSubAgent trait so only the method run
/// can be called from the AgentControl to start the runtime and receive a StartedSubAgent
/// that can be stopped
///
/// All its methods are internal and only called from the runtime method that spawns
/// a thread listening to events and acting on them.
pub struct SubAgent<C, B, R, Y, A>
where
    C: StartedClient + Send + Sync + 'static,
    B: SupervisorBuilder + Send + Sync + 'static,
    R: RemoteConfigParser + Send + Sync + 'static,
    Y: ConfigRepository + Send + Sync + 'static,
    A: Renderer + Send + Sync + 'static,
{
    pub(super) identity: AgentIdentity,
    pub(super) maybe_opamp_client: Option<C>,
    pub(super) sub_agent_publisher: UnboundedBroadcast<SubAgentEvent>,
    pub(super) sub_agent_opamp_consumer: Option<EventConsumer<OpAMPEvent>>,
    pub(super) sub_agent_internal_consumer: EventConsumer<SubAgentInternalEvent>,
    pub(super) sub_agent_internal_publisher: EventPublisher<SubAgentInternalEvent>,
    remote_config_parser: Arc<R>,
    supervisor_builder: Arc<B>,
    config_repository: Arc<Y>,
    agent_renderer: Arc<A>,
    agent_type_definition: AgentTypeDefinition,
}

impl<C, B, R, Y, A> SubAgent<C, B, R, Y, A>
where
    C: StartedClient + Send + Sync + 'static,
    B: SupervisorBuilder + Send + Sync + 'static,
    R: RemoteConfigParser + Send + Sync + 'static,
    Y: ConfigRepository + Send + Sync + 'static,
    A: Renderer + Send + Sync + 'static,
{
    /// Creates a new sub-agent.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        identity: AgentIdentity,
        maybe_opamp_client: Option<C>,
        supervisor_builder: Arc<B>,
        sub_agent_publisher: UnboundedBroadcast<SubAgentEvent>,
        sub_agent_opamp_consumer: Option<EventConsumer<OpAMPEvent>>,
        (sub_agent_internal_publisher, sub_agent_internal_consumer): (
            EventPublisher<SubAgentInternalEvent>,
            EventConsumer<SubAgentInternalEvent>,
        ),
        remote_config_parser: Arc<R>,
        config_repository: Arc<Y>,
        agent_renderer: Arc<A>,
        agent_type_definition: AgentTypeDefinition,
    ) -> Self {
        Self {
            identity,
            maybe_opamp_client,
            supervisor_builder,
            sub_agent_publisher,
            sub_agent_opamp_consumer,
            sub_agent_internal_publisher,
            sub_agent_internal_consumer,
            remote_config_parser,
            config_repository,
            agent_renderer,
            agent_type_definition,
        }
    }

    /// Attempt to build a supervisor specific for this sub-agent given an existing YAML config.
    ///
    /// This function retrieves the stored remote config hash (if any) for this sub-agent identity,
    /// though it does not cancel the operation if the hash is failed as we can still have a valid configuration (either
    /// a previous valid remote configuration or a local configuration).
    ///
    /// Any failure to render the effective agent or to build the supervisor, or failure to start the
    /// supervisor will be mark the existing hash as failed and report the error if there's an
    /// OpAMP client present in the sub-agent.
    fn init_supervisor(&self) -> Option<AgentSupervisor<B>> {
        // An earlier run of Agent Control might have data for this agent identity, so we
        // attempt to retrieve an existing remote config,
        // falling back to a local config if there's no remote config.
        // If there's no config at all, we cannot assemble a supervisor, so we just return immediately.
        let maybe_persisted_config = self
            .config_repository
            .load_remote_fallback_local(&self.identity.id, &default_capabilities())
            .inspect_err(|e| {
                warn!(error = %e, "Failed to load remote or local configuration");
            })
            .ok()
            .flatten();

        if maybe_persisted_config.is_none() {
            debug!("No configuration found for sub-agent");
            // The effective config needs to be reported with the local config that failed
            // to start the supervisor (not ideal but better than leaving the deleted remote),
            // if not FC could still consider the previous remote that has just been deleted.
            self.maybe_opamp_client.as_ref().inspect(|c| {
                let _ = c
                    .update_effective_config()
                    .inspect_err(|e| error!("Failed to update effective config: {e}"));
            });
        }

        let config = maybe_persisted_config?;

        // The error is merely shown in logs and the unhealthy message
        let rendered_agent: Result<RenderedAgent, String> = self
            .rendered_agent(config.get_yaml_config().clone())
            .map_err(|err| {
                error!("Failed to create effective agent: {err}");
                format!("effective agent cannot be rendered from YAML config: {err}")
            });

        let not_started_supervisor = rendered_agent.and_then(|rendered_agent| {
            self.supervisor_builder
                .build_supervisor(rendered_agent)
                .map_err(|err| {
                    error!("Failed to create supervisor: {err}");
                    format!("could not build the supervisor: {err}")
                })
        });

        let started_supervisor = not_started_supervisor.and_then(|stopped_supervisor| {
            // Communicate the config that we will be using
            // FIXME: only if we successfully build a supervisor?
            // What if we fail and we don't have a supervisor? Should we report?

            // During the sub-agent runtime we need to persist the configuration before updating the
            // effective_config (the callback reads from the storage) but, since the configuration
            // is already in storage because we are just starting the agent for the first time, and
            // we retrieved the information we work with in this function from the storage, we don't
            // need to perform any storing at this point, the data was already present there.
            self.maybe_opamp_client.as_ref().inspect(|c| {
                let _ = c
                    .update_effective_config()
                    .inspect_err(|err| error!("Failed to update effective config: {err}"));
            });

            stopped_supervisor
                .start(self.sub_agent_internal_publisher.clone())
                .map_err(|err| {
                    error!("Failed to start supervisor: {err}");
                    format!("could not start the supervisor: {err}")
                })
        });

        // Report the remote-config state on startup
        if let Config::RemoteConfig(remote_config) = config {
            let state = match &started_supervisor {
                Ok(_) => ConfigState::Applied,
                Err(e) => ConfigState::Failed {
                    error_message: e.to_string(),
                },
            };
            let remote_config = remote_config.with_state(state);

            self.report_and_persist_state(remote_config.state, &remote_config.hash);
        }

        started_supervisor
            .inspect_err(|err| {
                // If there was an error building or starting the initial supervisor, the sub-agent becomes un-healthy.
                // This doesn't collide with the health reported by health-checker: because the health-checker is
                // started by the supervisor.
                self.report_unhealthy_from_error(err);
            })
            .ok()
    }

    /// Spawns a thread that will listen to OpAMP and internal events.
    ///
    /// When it starts, it initializes the supervisor (if any) and start listening and handling events until
    /// [SubAgentInternalEvent::StopRequested] is received. Then, it stops the supervisor (if any) and the
    /// OpAMP client.
    pub fn runtime(self) -> JoinHandle<Result<(), SubAgentError>> {
        spawn_named_thread("Subagent runtime", move || {
            let span = info_span!("start_agent", id=%self.identity.id);
            let _span_guard = span.enter();

            let mut supervisor = self.init_supervisor();

            if supervisor.is_none() {
                debug!(
                    "No supervisor found, but the runtime will continue to run waiting for remote configs"
                );
            }

            // Stores the current health state for logging purposes.
            let mut previous_health = None;

            debug!("runtime started");
            self.sub_agent_publisher
                .broadcast(SubAgentStarted(self.identity.clone(), SystemTime::now()));

            // The below two lines are used to create a channel that never receives any message
            // if the sub_agent_opamp_consumer is None. Thus, we avoid erroring if there is no
            // publisher for OpAMP events, and we attempt to receive them, as erroring while reading
            // from this channel will break the loop and prevent the reception of sub-agent
            // internal events if OpAMP is globally disabled in the agent-control config.
            let never_receive = EventConsumer::from(never());
            let opamp_receiver = self
                .sub_agent_opamp_consumer
                .as_ref()
                .unwrap_or(&never_receive);
            // TODO: We should separate the loop for OpAMP events and internal events into two
            // different loops, which currently is not straight forward due to sharing structures
            // that need to be moved into thread closures.

            // Report uptime every 60 seconds
            let uptime_report_config = &UptimeReportConfig::default();
            let uptime_reporter = UptimeReporter::from(uptime_report_config);
            // If a uptime report is configured, we trace it for the first time here
            if uptime_report_config.enabled() {
                let _ = uptime_reporter.report();
            }

            let health_check_enabled = self.agent_type_definition.health_check_enabled();

            drop(_span_guard);

            // Count the received remote configs during execution
            let mut remote_config_count = 0;
            loop {
                select! {
                    recv(opamp_receiver.as_ref()) -> opamp_event_res => {
                        let span = info_span!("process_fleet_event", id=%self.identity.id);
                        let _span_guard = span.enter();
                        match opamp_event_res {
                            Err(e) => {
                                debug!(error = %e, select_arm = "sub_agent_opamp_consumer", "Channel closed");
                                break stop_supervisor(supervisor, CancellationMessage::Disconnected);
                            },
                            Ok(OpAMPEvent::RemoteConfigReceived(config)) => {
                                debug!(
                                    select_arm = "sub_agent_opamp_consumer",
                                    "Remote config received"
                                );
                                // This branch only makes sense with a valid OpAMP client
                                let Some(opamp_client) = &self.maybe_opamp_client else {
                                    debug!("Got remote config without OpAMP being enabled");
                                    continue;
                                };
                                // Trace the occurrence of a remote config reception
                                remote_config_count += 1;
                                trace!(monotonic_counter.remote_configs_received = remote_config_count);

                                // Refresh the supervisor according to the received config
                                supervisor = self.handle_remote_config(opamp_client, config, supervisor);
                            },
                            Ok(OpAMPEvent::Connected) | Ok(OpAMPEvent::ConnectFailed(_, _)) => {},
                        }
                    },
                    recv(&self.sub_agent_internal_consumer.as_ref()) -> sub_agent_internal_event_res => {
                        let span = info_span!("process_event", id=%self.identity.id);
                        let _span_guard = span.enter();
                        match sub_agent_internal_event_res {
                            Err(e) => {
                                debug!(error = %e, select_arm = "sub_agent_internal_consumer", "Channel closed");
                                break stop_supervisor(supervisor, CancellationMessage::Disconnected);
                            },
                            Ok(SubAgentInternalEvent::StopRequested) => {
                                debug!(select_arm = "sub_agent_internal_consumer", "StopRequested");
                                break stop_supervisor(supervisor, CancellationMessage::SubAgentRemoved);
                            },
                            Ok(SubAgentInternalEvent::AgentControlExiting) => {
                                debug!(select_arm = "sub_agent_internal_consumer", "AgentControlExiting");
                                break stop_supervisor(supervisor, CancellationMessage::AgentControlExit);
                            },
                            Ok(SubAgentInternalEvent::AgentHealthInfo(health))=>{
                                debug!(select_arm = "sub_agent_internal_consumer", ?health, "AgentHealthInfo");

                                if !health_check_enabled {
                                    debug!("Suppressing AgentHealthInfo: no health check configured");
                                    continue;
                                }

                                let health_state = Health::from(health.clone());
                                if !is_health_state_equal_to_previous_state(&previous_health, &health_state) {
                                    log_health_info(&health_state);
                                }
                                previous_health = Some(health_state);
                                let _ = self.maybe_opamp_client.as_ref().map(|c|
                                    c.set_health(health.clone().into())
                                      .inspect_err(|e| error!("Processing health message: {e}")));
                                self.sub_agent_publisher.broadcast(SubAgentEvent::new_health(self.identity.clone(), health));
                            },
                            Ok(SubAgentInternalEvent::AgentAttributesUpdated(attributes)) => {
                                debug!("Updating SubAgent attributes with: {:?}", attributes);
                                let _ = self.maybe_opamp_client.as_ref().map(|c|
                                    update_opamp_attributes(c, attributes.clone())
                                .inspect_err(|e| error!("Processing update agent attributes message: {e}")));

                                self.sub_agent_publisher.broadcast(SubAgentEvent::AgentDescriptionUpdated(self.identity.clone(), attributes));
                            }
                        }
                    }
                    recv(uptime_reporter.receiver()) -> _tick => { let _ = uptime_reporter.report(); },
                }
            }

            stop_opamp_client(self.maybe_opamp_client, &self.identity.id)
        })
    }

    /// This function handles the remote config received from OpAMP.
    fn handle_remote_config(
        &self,
        opamp_client: &C,
        config: OpampRemoteConfig,
        old_supervisor: Option<AgentSupervisor<B>>,
    ) -> Option<AgentSupervisor<B>> {
        // If hash is same as the stored and is not on status applying (processing was incomplete),
        // the previous working supervisor will keep running but the status will be reported again.
        if let Ok(Some(rc)) = self.config_repository.get_remote_config(&self.identity.id)
            && config.hash == rc.hash
            && !rc.state.is_applying()
        {
            self.report_state(rc.state, &rc.hash);
            return old_supervisor;
        }

        // If the remote hash comes failed from the pre-processing steps (performed in the OpAMP
        // client callbacks, see `process_remote_config` in `opamp::callbacks`),
        // the previous working supervisor will keep running and the hash won't be updated.
        if Self::check_and_report_config_failed(opamp_client, &config) {
            return old_supervisor;
        }

        info!(hash = config.hash.to_string(), "Applying remote config");
        self.report_state(ConfigState::Applying, &config.hash);

        // Start transforming the remote config
        // Attempt to parse/validate the remote config
        let parsed_remote_config_result = self
            .remote_config_parser
            .parse(self.identity.clone(), &config);

        match parsed_remote_config_result {
            // Some configuration correctly parsed: apply configuration or build supervisor if there was none
            Ok(Some(remote_config)) => self.apply_or_build_and_start_supervisor(
                remote_config.config.clone(),
                Some(&remote_config),
                &config.hash,
                old_supervisor,
                opamp_client,
            ),
            // No configuration --> 'reset-to-local'
            Ok(None) => self.reset_to_local_config(&config, old_supervisor, opamp_client),
            // Report error parsing configuration and keep the previous supervisor
            Err(err) => {
                warn!("Failed to parse remote configuration: {err}");
                self.report_state(
                    ConfigState::Failed {
                        error_message: err.to_string(),
                    },
                    &config.hash,
                );
                old_supervisor
            }
        }
    }

    /// Applies configuration to an existing supervisor or builds and starts a new one.
    /// - Attempts to render an effective agent from the provided YAML configuration.
    /// - If there is an existing supervisor, applies the configuration to it.
    /// - If there is no supervisor, builds and starts a new one from the effective agent.
    /// - Reports configuration state as failed to OpAMP if rendering the effective agent fails.
    fn apply_or_build_and_start_supervisor(
        &self,
        yaml_config: YAMLConfig,
        maybe_remote_config: Option<&RemoteConfig>,
        hash: &Hash,
        old_supervisor: Option<AgentSupervisor<B>>,
        opamp_client: &C,
    ) -> Option<AgentSupervisor<B>> {
        match self.rendered_agent(yaml_config) {
            Ok(rendered_agent) => {
                // Store remote config if there is any
                if let Some(remote_config) = maybe_remote_config {
                    let _ = self
                        .config_repository
                        .store_remote(
                            &self.identity.id,
                            ResourceOwnership::SubAgent(self.identity.agent_type_id.clone()),
                            remote_config,
                        )
                        .inspect_err(|err| {
                            warn!("Failed to store remote configuration: {err}");
                        });
                }

                // Apply config if there was a supervisor already
                if let Some(previous_supervisor) = old_supervisor {
                    self.apply_config_to_existing_supervisor(
                        opamp_client,
                        hash,
                        previous_supervisor,
                        rendered_agent,
                    )
                } else {
                    // Try to build a new supervisor otherwise
                    self.build_and_start_supervisor_from_rendered_agent(
                        rendered_agent,
                        hash,
                        opamp_client,
                    )
                }
            }
            Err(err) => {
                if maybe_remote_config.is_none() {
                    self.report_reset_to_broken_local(hash, opamp_client);
                    stop_supervisor(old_supervisor, CancellationMessage::ConfigUnavailable);
                    None
                } else {
                    let error_message = format!("Invalid config: {err}");
                    warn!("{error_message}");
                    self.report_state(ConfigState::Failed { error_message }, hash);
                    old_supervisor
                }
            }
        }
    }

    /// Handles the 'reset-to-local' support when there is **None** remote configuration.
    /// - It removes any previously persisted remote configuration.
    /// - It tries to load the local configuration:
    ///   - If there is any local configuration applies the configuration or builds a new supervisor if there was none
    ///   - If there is no local configuration or there are errors building the corresponding supervisor, it stops
    ///     the previous supervisor and returns None.
    fn reset_to_local_config(
        &self,
        config: &OpampRemoteConfig,
        old_supervisor: Option<AgentSupervisor<B>>,
        opamp_client: &C,
    ) -> Option<AgentSupervisor<B>> {
        let _ = self
            .config_repository
            .delete_remote(&self.identity.id)
            .inspect_err(|e| warn!("Failed to delete remote configuration: {e}"));

        let maybe_local_config = self
            .config_repository
            .load_local(&self.identity.id)
            .inspect_err(|e| warn!("Failed to load local configuration: {e}"))
            .unwrap_or_default();

        if let Some(local_config) = maybe_local_config {
            self.apply_or_build_and_start_supervisor(
                local_config.get_yaml_config().clone(),
                None,
                &config.hash,
                old_supervisor,
                opamp_client,
            )
        } else {
            self.stop_supervisor_and_report_no_config(old_supervisor, config, opamp_client)
        }
    }

    // If resetting to local config and the local config is broken, the remote configuration is
    // still reported as Applied because the remote configuration was deleted.
    fn report_reset_to_broken_local(&self, hash: &Hash, opamp_client: &C) {
        self.report_state(ConfigState::Applied, hash);
        let _ = opamp_client
            .update_effective_config()
            .inspect_err(|e| error!("Effective config update failed: {e}"));
    }

    /// Helper to build and start from an effective agent.
    /// It reports/stores the corresponding data. Remote config is only persisted if provided, `maybe_remote_config`
    ///  should be None when handling local configuration.
    fn build_and_start_supervisor_from_rendered_agent(
        &self,
        rendered_agent: RenderedAgent,
        hash: &Hash,
        opamp_client: &C,
    ) -> Option<AgentSupervisor<B>> {
        match self.supervisor_builder.build_supervisor(rendered_agent) {
            Ok(supervisor_starter) => self.start_new_supervisor_reporting_config_and_state(
                opamp_client,
                hash,
                supervisor_starter,
            ),
            Err(err) => {
                warn!("Failed to build supervisor: {err}");
                self.report_state(
                    ConfigState::Failed {
                        error_message: format!("could not build the supervisor: {err}"),
                    },
                    hash,
                );
                None
            }
        }
    }

    /// Helper to stop the supervisor and report the corresponding OpAMP changes when switching the configuration
    /// back to local and there is no supervisor to be started.
    fn stop_supervisor_and_report_no_config(
        &self,
        old_supervisor: Option<AgentSupervisor<B>>,
        config: &OpampRemoteConfig,
        opamp_client: &C,
    ) -> Option<AgentSupervisor<B>> {
        stop_supervisor(old_supervisor, CancellationMessage::ConfigUnavailable);
        // Report the config as applied
        self.report_state(ConfigState::Applied, &config.hash);
        // The effective config needs to be reported with the empty config.
        let _ = opamp_client
            .update_effective_config()
            .inspect_err(|e| error!("Effective config update failed: {e}"));
        None
    }

    /// Helper to apply a configuration represented as [RenderedAgent] to the provided supervisor.
    /// It reports configuration and state and returns the [AgentSupervisor] resulting of such apply
    /// operation.
    fn apply_config_to_existing_supervisor(
        &self,
        opamp_client: &C,
        hash: &Hash,
        supervisor: AgentSupervisor<B>,
        rendered_agent: RenderedAgent,
    ) -> Option<AgentSupervisor<B>> {
        let _ = opamp_client
            .update_effective_config()
            .inspect_err(|e| error!("Effective config update failed: {e}"));

        supervisor
            .apply(rendered_agent)
            // Report Applied and return the updated supervisor when apply is successful
            .inspect(|_| {
                self.report_and_persist_state(ConfigState::Applied, hash);
            })
            // Report Failed and return the supervisor from the corresponding error when apply fails
            .inspect_err(|err| {
                warn!("Failure applying remote configuration: {err}");
                self.report_unhealthy_from_error(err);
                let state = ConfigState::Failed {
                    error_message: err.to_string(),
                };
                self.report_and_persist_state(state, hash);
            })
            .ok()
    }

    /// Helper to stop the `old_supervisor` and start the `new_supervisor` reporting the corresponding OpAMP
    /// messages.
    fn start_new_supervisor_reporting_config_and_state(
        &self,
        opamp_client: &C,
        hash: &Hash,
        supervisor_starter: AgentSupervisorStarter<B>,
    ) -> Option<AgentSupervisor<B>> {
        let _ = opamp_client
            .update_effective_config()
            .inspect_err(|e| error!("Effective config update failed: {e}"));

        // Start the new supervisor
        supervisor_starter
            .start(self.sub_agent_internal_publisher.clone())
            // Alter the state depending on the outcome
            .inspect(|_| {
                // Report the empty remote config as applied
                self.report_and_persist_state(ConfigState::Applied, hash);
            })
            .inspect_err(|e| {
                error!("Failure starting the supervisor: {e}");
                self.report_unhealthy_from_error(e);
                let state = ConfigState::Failed {
                    error_message: e.to_string(),
                };
                self.report_and_persist_state(state, hash);
            })
            // Return it
            .ok()
    }

    // check_and_report_config_failed returns true if the config is failed and reports that state
    fn check_and_report_config_failed(opamp_client: &C, config: &OpampRemoteConfig) -> bool {
        let Some(error_message) = config.state.error_message().cloned() else {
            return false;
        };
        warn!(
            hash = %config.hash,
            "Remote configuration cannot be applied: {error_message}"
        );
        // Failed configurations are reported but not persisted.
        let _ = report_state(
            ConfigState::Failed { error_message },
            config.hash.clone(),
            opamp_client,
        );
        true
    }

    fn rendered_agent(&self, yaml_config: YAMLConfig) -> Result<RenderedAgent, AgentRendererError> {
        // Render the new agent
        self.agent_renderer
            .render_agent(&self.identity, yaml_config)
    }

    fn report_state(&self, state: ConfigState, hash: &Hash) {
        if let Some(opamp_client) = self.maybe_opamp_client.as_ref() {
            let _ = report_state(state, hash.clone(), opamp_client);
        }
    }

    fn report_and_persist_state(&self, state: ConfigState, hash: &Hash) {
        self.report_state(state.clone(), hash);
        let _ = self
            .config_repository
            .update_state(
                &self.identity.id,
                ResourceOwnership::SubAgent(self.identity.agent_type_id.clone()),
                state,
            )
            .inspect_err(|err| {
                warn!("Could not update the config state: {err}");
            });
    }

    /// Helper to report unhealthy given an error
    fn report_unhealthy_from_error(&self, err: impl Display) {
        let unhealthy =
            HealthWithStartTime::from_unhealthy(Unhealthy::new(err.to_string()), SystemTime::now());
        self.sub_agent_internal_publisher
            .publish_health_event(unhealthy);
    }
}

fn is_health_state_equal_to_previous_state(
    previous_state: &Option<Health>,
    current_state: &Health,
) -> bool {
    match (previous_state, current_state) {
        (Some(Health::Healthy(_)), Health::Healthy(_)) => true,
        (Some(prev), current) => prev == current,
        _ => false,
    }
}

fn log_health_info(health: &Health) {
    match health {
        // From unhealthy (or initial) to healthy
        Health::Healthy(_) => {
            info!("Agent is healthy");
        }
        // Every time health is unhealthy
        Health::Unhealthy(unhealthy) => {
            warn!(
                status = unhealthy.status(),
                last_error = unhealthy.last_error(),
                "Agent is unhealthy"
            );
        }
    }
}

impl StartedSubAgent for SubAgentStopper {
    fn stop(self) -> Result<SubAgentJoinHandle, SubAgentStopError> {
        self.sub_agent_internal_publisher
            .publish(SubAgentInternalEvent::StopRequested)?;
        Ok(SubAgentJoinHandle(self.runtime))
    }

    fn on_agent_control_exit(self) -> Result<SubAgentJoinHandle, SubAgentStopError> {
        self.sub_agent_internal_publisher
            .publish(SubAgentInternalEvent::AgentControlExiting)?;
        Ok(SubAgentJoinHandle(self.runtime))
    }
}

/// Stops the supervisor if present for the given reason, logging any error returned while stopping.
fn stop_supervisor<S>(maybe_started_supervisor: Option<S>, reason: CancellationMessage)
where
    S: Supervisor,
{
    if let Some(s) = maybe_started_supervisor {
        let _ = s.stop(reason).inspect_err(|err| {
            error!(%err,"Error stopping supervisor");
        });
    }
}

impl<C, B, R, Y, A> NotStartedSubAgent for SubAgent<C, B, R, Y, A>
where
    C: StartedClient + Send + Sync + 'static,
    B: SupervisorBuilder + Send + Sync + 'static,
    R: RemoteConfigParser + Send + Sync + 'static,
    Y: ConfigRepository + Send + Sync + 'static,
    A: Renderer + Send + Sync + 'static,
{
    type StartedSubAgent = SubAgentStopper;

    fn run(self) -> Self::StartedSubAgent {
        let sub_agent_internal_publisher = self.sub_agent_internal_publisher.clone();
        let runtime_handle = self.runtime();

        SubAgentStopper {
            sub_agent_internal_publisher,
            runtime: runtime_handle,
        }
    }
}

#[cfg(test)]
#[allow(missing_docs)]
pub mod tests {
    use super::super::sub_agent::agent_renderer::AgentRenderer;
    use super::super::sub_agent::remote_config_parser::AgentRemoteConfigParser;
    use super::super::sub_agent::supervisor::tests::{
        MockSupervisor, MockSupervisorBuilder, MockSupervisorStarter, TestingSupervisorError,
    };
    use super::*;
    use crate::agent_control::agent_id::AgentID;
    use crate::agent_control::run::on_host::AGENT_CONTROL_MODE_ON_HOST;
    use crate::agent_type::definition::AgentTypeDefinition;
    use crate::agent_type::registry::Registry;
    use crate::checkers::health::health_checker::{Healthy, Unhealthy};
    use crate::event::channel::pub_sub;
    use crate::opamp::client_builder::tests::MockStartedOpAMPClient;
    use crate::opamp::remote_config::hash::Hash;
    use crate::opamp::remote_config::validators::tests::MockRemoteConfigValidator;
    use crate::opamp::remote_config::{AGENT_CONFIG_PREFIX, ConfigurationMap, OpampRemoteConfig};
    use crate::value_provider::ValueProviders;
    use crate::values::config::RemoteConfig;
    use crate::values::config_repository::tests::InMemoryConfigRepository;
    use assert_matches::assert_matches;
    use mockall::{mock, predicate};
    use opamp_client::opamp::proto::{RemoteConfigStatus, RemoteConfigStatuses};
    use opamp_client::operation::capabilities::Capabilities;
    use rstest::*;
    use std::collections::HashMap;
    use std::ops::Deref;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::thread;
    use tracing_test::traced_test;

    type TestSubAgent = SubAgent<
        MockStartedOpAMPClient,
        MockSupervisorBuilder<MockSupervisorStarter<MockSupervisor>>,
        AgentRemoteConfigParser<MockRemoteConfigValidator, Registry>,
        InMemoryConfigRepository,
        AgentRenderer<Registry>,
    >;

    mock! {
        pub StartedSubAgent {}

        impl StartedSubAgent for StartedSubAgent {
            fn stop(self) -> Result<SubAgentJoinHandle, SubAgentStopError>;

            fn on_agent_control_exit(self) -> Result<SubAgentJoinHandle, SubAgentStopError>;
        }
    }

    impl MockStartedSubAgent {
        pub fn should_stop(&mut self) {
            self.expect_stop()
                .once()
                .return_once(|| Ok(SubAgentJoinHandle(thread::spawn(|| Ok(())))));
        }

        pub fn should_exit(&mut self) {
            self.expect_on_agent_control_exit()
                .once()
                .return_once(|| Ok(SubAgentJoinHandle(thread::spawn(|| Ok(())))));
        }
    }

    mock! {
        pub NotStartedSubAgent {}

        impl NotStartedSubAgent for NotStartedSubAgent {
            type StartedSubAgent = MockStartedSubAgent;

            fn run(self) -> <Self as NotStartedSubAgent>::StartedSubAgent;
        }
    }

    impl MockNotStartedSubAgent {
        pub fn should_run(&mut self, started_sub_agent: MockStartedSubAgent) {
            self.expect_run().return_once(move || started_sub_agent);
        }
    }

    mock! {
        pub SubAgentBuilder {}

        impl SubAgentBuilder for SubAgentBuilder {
            type NotStartedSubAgent = MockNotStartedSubAgent;

            fn build(
                &self,
                agent_identity: &AgentIdentity,
            ) -> Result<<Self as SubAgentBuilder>::NotStartedSubAgent,  SubAgentBuilderError>;
        }
    }

    impl MockSubAgentBuilder {}

    #[rstest]
    #[case::healthy_states_same_status(Some(healthy("status")), healthy("status"))]
    #[case::healthy_states_different_status(Some(healthy("status a")), healthy("status b"))]
    #[case::unhealthy_states_with_same_content(
        Some(unhealthy("status", "error")),
        unhealthy("status", "error")
    )]
    fn test_health_state_is_equal_to_previous_state(
        #[case] previous_state: Option<Health>,
        #[case] current_state: Health,
    ) {
        assert!(is_health_state_equal_to_previous_state(
            &previous_state,
            &current_state
        ));
    }

    #[rstest]
    #[case::first_state_is_healthy(None, healthy("status"))]
    #[case::first_state_is_unhealthy(None, unhealthy("status", "error"))]
    #[case::healthy_and_unhealthy(Some(healthy("status")), unhealthy("status", "error"))]
    #[case::unhealthy_and_healthy(Some(unhealthy("status", "error")), healthy("status"))]
    #[case::two_unhealthy_states_with_different_status(
        Some(unhealthy("status a", "error")),
        unhealthy("status b", "error")
    )]
    #[case::two_unhealthy_states_with_different_errors(
        Some(unhealthy("status", "error a")),
        unhealthy("status", "error b")
    )]
    fn test_health_state_is_different_to_previous_state(
        #[case] previous_state: Option<Health>,
        #[case] current_state: Health,
    ) {
        assert!(!is_health_state_equal_to_previous_state(
            &previous_state,
            &current_state
        ));
    }

    fn healthy(status: &str) -> Health {
        Health::Healthy(Healthy::new().with_status(status.to_string()))
    }

    fn unhealthy(status: &str, error: &str) -> Health {
        Health::Unhealthy(Unhealthy::new(error.to_string()).with_status(status.to_string()))
    }

    /// Helpers for testing the config scenarios which some of the data their produce are related to each other.
    struct TestAgent;
    impl TestAgent {
        fn identity() -> AgentIdentity {
            AgentIdentity::default()
        }

        fn id() -> AgentID {
            AgentIdentity::default().id
        }

        fn agent_type_definition() -> AgentTypeDefinition {
            serde_saphyr::from_str(
                format!(
                    r#"
name: default
namespace: default
version: 0.0.1
platform: host
operating_system: {AGENT_CONTROL_MODE_ON_HOST}
variables:
  var:
    type: string
    required: false
    default: ""
deployment:
  executables:
    - id: exec
      path: ${{nr-var:var}}
"#
                )
                .as_str(),
            )
            .unwrap()
        }

        fn agent_type_definition_with_required_var() -> AgentTypeDefinition {
            serde_saphyr::from_str(
                format!(
                    r#"
name: default
namespace: default
version: 0.0.1
platform: host
operating_system: {AGENT_CONTROL_MODE_ON_HOST}
variables:
  var:
    type: string
    required: true
deployment:
  executables:
    - id: exec
      path: ${{nr-var:var}}
"#
                )
                .as_str(),
            )
            .unwrap()
        }

        fn hash() -> Hash {
            Hash::from("hash")
        }

        fn status_applied() -> RemoteConfigStatus {
            RemoteConfigStatus {
                status: RemoteConfigStatuses::Applied as i32,
                last_remote_config_hash: Self::hash().to_string().into_bytes(),
                ..Default::default()
            }
        }

        fn status_applying() -> RemoteConfigStatus {
            RemoteConfigStatus {
                status: RemoteConfigStatuses::Applying as i32,
                last_remote_config_hash: Self::hash().to_string().into_bytes(),
                ..Default::default()
            }
        }

        fn status_failed() -> RemoteConfigStatus {
            RemoteConfigStatus {
                status: RemoteConfigStatuses::Failed as i32,
                last_remote_config_hash: Self::hash().to_string().into_bytes(),
                error_message: "could not build the supervisor: no configuration found".into(),
            }
        }

        fn status_apply_failed_config_error(err: &str) -> RemoteConfigStatus {
            RemoteConfigStatus {
                status: RemoteConfigStatuses::Failed as i32,
                last_remote_config_hash: Self::hash().to_string().into_bytes(),
                error_message: err.to_string(),
            }
        }

        /// It is invalid because 'var' is expected as a string but we set a bool
        fn invalid_config_yaml() -> YAMLConfig {
            r#"{"var": true}"#.try_into().unwrap()
        }

        fn valid_config_yaml() -> YAMLConfig {
            "var: valid".try_into().unwrap()
        }

        fn valid_config_value() -> String {
            "valid".to_string()
        }

        fn valid_remote_config() -> OpampRemoteConfig {
            OpampRemoteConfig::new(
                Self::id(),
                Self::hash(),
                ConfigState::Applying,
                ConfigurationMap::new(HashMap::from([(
                    AGENT_CONFIG_PREFIX.to_string(),
                    Self::valid_config_yaml().try_into().unwrap(),
                )])),
            )
        }

        /// The effective agent cannot be rendered
        fn invalid_remote_config() -> OpampRemoteConfig {
            OpampRemoteConfig::new(
                Self::id(),
                Self::hash(),
                ConfigState::Applying,
                ConfigurationMap::new(HashMap::from([(
                    AGENT_CONFIG_PREFIX.to_string(),
                    Self::invalid_config_yaml().try_into().unwrap(),
                )])),
            )
        }

        fn reset_remote_config() -> OpampRemoteConfig {
            OpampRemoteConfig::new(
                Self::id(),
                Self::hash(),
                ConfigState::Applying,
                ConfigurationMap::new(HashMap::from([(
                    AGENT_CONFIG_PREFIX.to_string(),
                    // Reset signal
                    "".to_string(),
                )])),
            )
        }

        fn failed_remote_config() -> OpampRemoteConfig {
            OpampRemoteConfig::new(
                Self::id(),
                Hash::from("failed hash"),
                ConfigState::Failed {
                    error_message: "error_message".to_string(),
                },
                ConfigurationMap::new(HashMap::from([(
                    AGENT_CONFIG_PREFIX.to_string(),
                    "broken config:".to_string(),
                )])),
            )
        }
    }

    fn test_sub_agent(
        opamp_client: Option<MockStartedOpAMPClient>,
        supervisor_builder: MockSupervisorBuilder<MockSupervisorStarter<MockSupervisor>>,
        config_repository: Arc<InMemoryConfigRepository>,
    ) -> TestSubAgent {
        let (sub_agent_internal_publisher, sub_agent_internal_consumer) = pub_sub();
        // The publisher is dropped when this function returns, so the runtime of the sub-agent
        // finds the OpAMP channel closed. `test_closed_opamp_channel_stops_the_supervisor` relies
        // on it: keeping the publisher alive would make that test wait forever.
        let (_sub_agent_opamp_publisher, sub_agent_opamp_consumer) = pub_sub();

        let agent_type_registry: Arc<Registry> =
            Arc::new(TestAgent::agent_type_definition().into());

        let agent_renderer = Arc::new(AgentRenderer::new(
            agent_type_registry.clone(),
            HashMap::new(),
            ValueProviders::default(),
            PathBuf::default().as_path(),
            PathBuf::default().as_path(),
        ));

        let mut validator = MockRemoteConfigValidator::new();
        validator.expect_validate().returning(|_, _| Ok(()));

        SubAgent::new(
            TestAgent::identity(),
            opamp_client,
            Arc::new(supervisor_builder),
            UnboundedBroadcast::default(),
            Some(sub_agent_opamp_consumer),
            (sub_agent_internal_publisher, sub_agent_internal_consumer),
            Arc::new(
                AgentRemoteConfigParser::<MockRemoteConfigValidator, Registry>::new(
                    Arc::new(validator),
                    agent_type_registry,
                ),
            ),
            config_repository,
            agent_renderer,
            TestAgent::agent_type_definition(),
        )
    }

    fn expect_supervisor_apply() -> MockSupervisor {
        let mut supervisor = MockSupervisor::new();
        supervisor
            .expect_apply()
            .with(predicate::always()) // TODO: check if we can do some assertion on effective_config
            .once()
            .return_once(|_| Ok(MockSupervisor::new()));
        supervisor
    }

    fn expect_supervisor_apply_failure(err_reason: &str) -> MockSupervisor {
        let err_reason = err_reason.to_string();
        let mut supervisor = MockSupervisor::new();
        supervisor
            .expect_apply()
            .with(predicate::always()) // TODO: check if we can do some assertion on effective_config
            .once()
            .return_once(move |_| Err(TestingSupervisorError(err_reason.to_string())));
        supervisor
    }

    fn expect_supervisor_shut_down() -> MockSupervisor {
        let mut supervisor = MockSupervisor::new();
        supervisor.should_stop();
        supervisor
    }

    fn expect_supervisor_does_not_stop() -> MockSupervisor {
        let mut supervisor = MockSupervisor::new();
        supervisor.expect_stop().never();
        supervisor
    }

    fn expect_fail_to_build_supervisor()
    -> MockSupervisorBuilder<MockSupervisorStarter<MockSupervisor>> {
        let mut supervisor_builder = MockSupervisorBuilder::new();
        supervisor_builder
            .expect_build_supervisor()
            .once()
            .return_once(|_| Err(TestingSupervisorError("no configuration found".to_string())));
        supervisor_builder
    }

    fn expect_build_supervisor_but_fail_to_start()
    -> MockSupervisorBuilder<MockSupervisorStarter<MockSupervisor>> {
        let mut supervisor_builder = MockSupervisorBuilder::new();
        let mut stopped_supervisor = MockSupervisorStarter::new();
        stopped_supervisor
            .expect_start()
            .once()
            .returning(|_| Err(TestingSupervisorError("start failed".to_string())));
        supervisor_builder
            .expect_build_supervisor()
            .once()
            .return_once(|_| Ok(stopped_supervisor));
        supervisor_builder
    }

    fn expect_supervisor_do_not_build()
    -> MockSupervisorBuilder<MockSupervisorStarter<MockSupervisor>> {
        let mut supervisor_builder = MockSupervisorBuilder::new();
        supervisor_builder.expect_build_supervisor().never();
        supervisor_builder
    }

    fn expect_build_supervisor_with(
        expected_config_value: String,
    ) -> MockSupervisorBuilder<MockSupervisorStarter<MockSupervisor>> {
        let mut supervisor_builder = MockSupervisorBuilder::new();
        let started_supervisor = MockSupervisor::new();
        let mut stopped_supervisor = MockSupervisorStarter::new();
        stopped_supervisor.should_start(started_supervisor);
        supervisor_builder
            .expect_build_supervisor()
            .once()
            .withf(move |rendered_agent| {
                rendered_agent
                    .get_onhost_config()
                    .unwrap()
                    .executables
                    .first()
                    .unwrap()
                    .path
                    .clone()
                    .eq(&expected_config_value.clone())
            })
            .return_once(|_| Ok(stopped_supervisor));
        supervisor_builder
    }

    fn test_mocks() -> (Arc<InMemoryConfigRepository>, MockStartedOpAMPClient) {
        let config_repository = Arc::new(InMemoryConfigRepository::default());
        let opamp_client = MockStartedOpAMPClient::new();
        (config_repository, opamp_client)
    }

    #[test]
    fn test_gracefully_stop_empty_sub_agent() {
        let (config_repository, _opamp_client) = test_mocks();

        let supervisor_builder = expect_supervisor_do_not_build();

        let (sub_agent_internal_publisher, sub_agent_internal_consumer) = pub_sub();

        let agent_type_registry: Arc<Registry> =
            Arc::new(Registry::from(TestAgent::agent_type_definition()));

        let agent_renderer = Arc::new(AgentRenderer::new(
            agent_type_registry.clone(),
            HashMap::new(),
            ValueProviders::default(),
            PathBuf::default().as_path(),
            PathBuf::default().as_path(),
        ));

        let sub_agent = SubAgent::new(
            TestAgent::identity(),
            None::<MockStartedOpAMPClient>,
            Arc::new(supervisor_builder),
            UnboundedBroadcast::default(),
            None,
            (sub_agent_internal_publisher, sub_agent_internal_consumer),
            Arc::new(
                AgentRemoteConfigParser::<MockRemoteConfigValidator, Registry>::new(
                    Arc::new(MockRemoteConfigValidator::default()),
                    agent_type_registry,
                ),
            ),
            config_repository,
            agent_renderer,
            TestAgent::agent_type_definition(),
        );

        sub_agent.run().stop().unwrap().join().unwrap();
    }

    #[test]
    fn test_on_agent_control_exit_empty_sub_agent() {
        let (config_repository, _opamp_client) = test_mocks();

        let supervisor_builder = expect_supervisor_do_not_build();

        let (sub_agent_internal_publisher, sub_agent_internal_consumer) = pub_sub();

        let agent_type_registry: Arc<Registry> =
            Arc::new(Registry::from(TestAgent::agent_type_definition()));

        let agent_renderer = Arc::new(AgentRenderer::new(
            agent_type_registry.clone(),
            HashMap::new(),
            ValueProviders::default(),
            PathBuf::default().as_path(),
            PathBuf::default().as_path(),
        ));

        let sub_agent = SubAgent::new(
            TestAgent::identity(),
            None::<MockStartedOpAMPClient>,
            Arc::new(supervisor_builder),
            UnboundedBroadcast::default(),
            None,
            (sub_agent_internal_publisher, sub_agent_internal_consumer),
            Arc::new(
                AgentRemoteConfigParser::<MockRemoteConfigValidator, Registry>::new(
                    Arc::new(MockRemoteConfigValidator::default()),
                    agent_type_registry,
                ),
            ),
            config_repository,
            agent_renderer,
            TestAgent::agent_type_definition(),
        );

        sub_agent
            .run()
            .on_agent_control_exit()
            .unwrap()
            .join()
            .unwrap();
    }

    #[test]
    fn test_closed_opamp_channel_stops_the_supervisor() {
        let config_repository = Arc::new(InMemoryConfigRepository::default());
        config_repository
            .store_remote(
                &TestAgent::id(),
                ResourceOwnership::SubAgent(
                    TestAgent::agent_type_definition().agent_type_id().clone(),
                ),
                &RemoteConfig {
                    config: TestAgent::valid_config_yaml(),
                    hash: TestAgent::hash(),
                    state: ConfigState::Applied,
                },
            )
            .unwrap();

        let mut started_supervisor = MockSupervisor::new();
        started_supervisor.should_stop();
        let mut supervisor_starter = MockSupervisorStarter::new();
        supervisor_starter.should_start(started_supervisor);
        let mut supervisor_builder = MockSupervisorBuilder::new();
        supervisor_builder
            .expect_build_supervisor()
            .once()
            .return_once(|_| Ok(supervisor_starter));

        // `test_sub_agent` drops the OpAMP publisher, so the runtime finds the channel closed and
        // ends on its own, without a stop or exit request.
        let sub_agent = test_sub_agent(None, supervisor_builder, config_repository).run();

        SubAgentJoinHandle(sub_agent.runtime).join().unwrap();
    }

    #[test]
    fn test_stop_supervisor_forwards_the_reason() {
        let mut supervisor = MockSupervisor::new();
        supervisor
            .expect_stop()
            .with(mockall::predicate::eq(
                CancellationMessage::AgentControlExit,
            ))
            .once()
            .return_once(|_| Ok(()));
        stop_supervisor(Some(supervisor), CancellationMessage::AgentControlExit);

        // Nothing to stop is a no-op.
        stop_supervisor(None::<MockSupervisor>, CancellationMessage::SubAgentRemoved);
    }

    #[test]
    fn test_remote_config_applying_but_failed_to_apply() {
        let (config_repository, mut opamp_client) = test_mocks();

        let supervisor_builder = MockSupervisorBuilder::new();

        let apply_fail_reason = "some error applying";

        opamp_client.should_update_effective_config(1);
        opamp_client.should_set_remote_config_status_seq(vec![
            TestAgent::status_applying(),
            TestAgent::status_apply_failed_config_error(apply_fail_reason),
        ]);

        let sub_agent = test_sub_agent(
            Some(opamp_client),
            supervisor_builder,
            config_repository.clone(),
        );

        let old_supervisor = Some(expect_supervisor_apply_failure(apply_fail_reason));

        let new_supervisor = sub_agent.handle_remote_config(
            sub_agent.maybe_opamp_client.as_ref().unwrap(),
            TestAgent::valid_remote_config(),
            old_supervisor,
        );

        assert_remote_config(
            config_repository.as_ref(),
            &TestAgent::id(),
            |remote_config| {
                assert_eq!(
                    remote_config.hash.to_string(),
                    TestAgent::hash().to_string()
                );
                assert!(matches!(remote_config.state, ConfigState::Failed { .. }));
            },
        );

        assert!(new_supervisor.is_none());
    }

    #[test]
    fn test_remote_config_applying_to_applied() {
        let (config_repository, mut opamp_client) = test_mocks();

        let supervisor_builder = MockSupervisorBuilder::new();
        opamp_client.should_update_effective_config(1);
        opamp_client.should_set_remote_config_status_seq(vec![
            TestAgent::status_applying(),
            TestAgent::status_applied(),
        ]);

        let sub_agent = test_sub_agent(
            Some(opamp_client),
            supervisor_builder,
            config_repository.clone(),
        );

        let old_supervisor = Some(expect_supervisor_apply());

        let new_supervisor = sub_agent.handle_remote_config(
            sub_agent.maybe_opamp_client.as_ref().unwrap(),
            TestAgent::valid_remote_config(),
            old_supervisor,
        );

        assert_remote_config(
            config_repository.deref(),
            &TestAgent::id(),
            |remote_config| {
                assert_eq!(
                    remote_config.hash.to_string(),
                    TestAgent::hash().to_string()
                );
                assert!(remote_config.state.is_applied());
            },
        );

        assert_eq!(
            config_repository
                .load_remote(&TestAgent::id(), &Capabilities::default())
                .unwrap()
                .unwrap()
                .get_yaml_config()
                .clone(),
            TestAgent::valid_config_yaml()
        );

        assert!(new_supervisor.is_some());
    }

    #[test]
    fn test_remote_config_applying_to_applied_with_no_previous_supervisor() {
        let (config_repository, mut opamp_client) = test_mocks();

        let supervisor_builder = expect_build_supervisor_with(TestAgent::valid_config_value());
        opamp_client.should_update_effective_config(1);
        opamp_client.should_set_remote_config_status_seq(vec![
            TestAgent::status_applying(),
            TestAgent::status_applied(),
        ]);

        let sub_agent = test_sub_agent(
            Some(opamp_client),
            supervisor_builder,
            config_repository.clone(),
        );

        let new_supervisor = sub_agent.handle_remote_config(
            sub_agent.maybe_opamp_client.as_ref().unwrap(),
            TestAgent::valid_remote_config(),
            None,
        );

        assert_remote_config(
            config_repository.deref(),
            &TestAgent::id(),
            |remote_config| {
                assert_eq!(
                    remote_config.hash.to_string(),
                    TestAgent::hash().to_string()
                );
                assert!(remote_config.state.is_applied());
            },
        );

        assert_eq!(
            config_repository
                .load_remote(&TestAgent::id(), &Capabilities::default())
                .unwrap()
                .unwrap()
                .get_yaml_config()
                .clone(),
            TestAgent::valid_config_yaml()
        );

        assert!(new_supervisor.is_some());
    }

    #[test]
    fn test_remote_config_applying_but_failed_to_start_with_no_previous_supervisor() {
        let (config_repository, mut opamp_client) = test_mocks();

        let supervisor_builder = expect_build_supervisor_but_fail_to_start();

        opamp_client.should_update_effective_config(1);
        opamp_client.should_set_remote_config_status_seq(vec![
            TestAgent::status_applying(),
            TestAgent::status_apply_failed_config_error("start failed"),
        ]);

        let sub_agent = test_sub_agent(
            Some(opamp_client),
            supervisor_builder,
            config_repository.clone(),
        );

        let new_supervisor = sub_agent.handle_remote_config(
            sub_agent.maybe_opamp_client.as_ref().unwrap(),
            TestAgent::valid_remote_config(),
            None,
        );

        assert_remote_config(
            config_repository.as_ref(),
            &TestAgent::id(),
            |remote_config| {
                assert_eq!(
                    remote_config.hash.to_string(),
                    TestAgent::hash().to_string()
                );
                assert!(matches!(remote_config.state, ConfigState::Failed { .. }));
            },
        );

        // The config should be stored even though start failed
        assert_eq!(
            config_repository
                .load_remote(&TestAgent::id(), &Capabilities::default())
                .unwrap()
                .unwrap()
                .get_yaml_config()
                .clone(),
            TestAgent::valid_config_yaml()
        );

        assert!(new_supervisor.is_none());
    }

    #[test]
    #[traced_test]
    fn test_remote_config_applying_to_failed() {
        let (config_repository, mut opamp_client) = test_mocks();

        let supervisor_builder = MockSupervisorBuilder::new();
        opamp_client.should_set_remote_config_status_matching_seq(vec![
            TestAgent::status_applying(),
            TestAgent::status_failed(),
        ]);

        let sub_agent = test_sub_agent(
            Some(opamp_client),
            supervisor_builder,
            config_repository.clone(),
        );

        let old_supervisor = Some(expect_supervisor_does_not_stop());

        let new_supervisor = sub_agent.handle_remote_config(
            sub_agent.maybe_opamp_client.as_ref().unwrap(),
            TestAgent::invalid_remote_config(),
            old_supervisor,
        );

        // The hash should not be persisted since it was detected as failed
        let remote_config = config_repository
            .get_remote_config(&TestAgent::id())
            .unwrap();
        assert!(remote_config.is_none());

        // Yaml config doesn't change
        config_repository.assert_no_config_for_agent(&TestAgent::id());

        assert!(new_supervisor.is_some());
        assert!(logs_contain("Invalid config: "));
    }

    #[test]
    fn test_remote_config_failed_to_failed() {
        let (config_repository, mut opamp_client) = test_mocks();

        let supervisor_builder = expect_supervisor_do_not_build();
        opamp_client.should_set_remote_config_status(RemoteConfigStatus {
            status: RemoteConfigStatuses::Failed as i32,
            last_remote_config_hash: TestAgent::failed_remote_config()
                .hash
                .to_string()
                .into_bytes(),
            error_message: TestAgent::failed_remote_config()
                .state
                .error_message()
                .cloned()
                .unwrap(),
        });

        let sub_agent = test_sub_agent(
            Some(opamp_client),
            supervisor_builder,
            config_repository.clone(),
        );

        let old_supervisor = Some(expect_supervisor_does_not_stop());

        let new_supervisor = sub_agent.handle_remote_config(
            sub_agent.maybe_opamp_client.as_ref().unwrap(),
            TestAgent::failed_remote_config(),
            old_supervisor,
        );

        // The hash should not be persisted since it was detected as failed
        let remote_config = config_repository
            .get_remote_config(&TestAgent::id())
            .unwrap();
        assert!(remote_config.is_none());

        // Yaml config doesn't change
        config_repository.assert_no_config_for_agent(&TestAgent::id());

        assert!(new_supervisor.is_some());
    }

    #[test]
    fn test_remote_config_reset_to_local_with_no_previous_supervisor() {
        let (config_repository, mut opamp_client) = test_mocks();

        config_repository
            .store_local(&TestAgent::id(), &TestAgent::valid_config_yaml())
            .unwrap();
        let old_remote_config = RemoteConfig {
            config: "var: some old remote".try_into().unwrap(),
            hash: Hash::from("a-hash"),
            state: ConfigState::Applied,
        };
        config_repository
            .store_remote(
                &TestAgent::id(),
                ResourceOwnership::SubAgent(
                    TestAgent::agent_type_definition().agent_type_id().clone(),
                ),
                &old_remote_config,
            )
            .unwrap();

        let supervisor_builder = expect_build_supervisor_with(TestAgent::valid_config_value());
        opamp_client.should_update_effective_config(1);
        opamp_client.should_set_remote_config_status_seq(vec![
            TestAgent::status_applying(),
            TestAgent::status_applied(),
        ]);

        let sub_agent = test_sub_agent(
            Some(opamp_client),
            supervisor_builder,
            config_repository.clone(),
        );

        let new_supervisor = sub_agent.handle_remote_config(
            sub_agent.maybe_opamp_client.as_ref().unwrap(),
            TestAgent::reset_remote_config(),
            None,
        );

        // Now config is deleted so no hash exists.
        let remote_config = config_repository
            .get_remote_config(&TestAgent::id())
            .unwrap();
        assert!(remote_config.is_none());

        assert!(
            config_repository
                .load_remote(&TestAgent::id(), &Capabilities::default())
                .unwrap()
                .is_none()
        );

        assert!(new_supervisor.is_some());
    }

    #[test]
    fn test_remote_config_reset_to_local() {
        let (config_repository, mut opamp_client) = test_mocks();

        config_repository
            .store_local(&TestAgent::id(), &TestAgent::valid_config_yaml())
            .unwrap();
        let old_remote_config = RemoteConfig {
            config: "var: some old remote".try_into().unwrap(),
            hash: Hash::from("a-hash"),
            state: ConfigState::Applied,
        };
        config_repository
            .store_remote(
                &TestAgent::id(),
                ResourceOwnership::SubAgent(
                    TestAgent::agent_type_definition().agent_type_id().clone(),
                ),
                &old_remote_config,
            )
            .unwrap();

        let supervisor_builder = MockSupervisorBuilder::new();
        opamp_client.should_update_effective_config(1);
        opamp_client.should_set_remote_config_status_seq(vec![
            TestAgent::status_applying(),
            TestAgent::status_applied(),
        ]);

        let sub_agent = test_sub_agent(
            Some(opamp_client),
            supervisor_builder,
            config_repository.clone(),
        );

        let old_supervisor = Some(expect_supervisor_apply());

        let new_supervisor = sub_agent.handle_remote_config(
            sub_agent.maybe_opamp_client.as_ref().unwrap(),
            TestAgent::reset_remote_config(),
            old_supervisor,
        );

        // Now config is deleted so no hash exists.
        let remote_config = config_repository
            .get_remote_config(&TestAgent::id())
            .unwrap();
        assert!(remote_config.is_none());

        assert!(
            config_repository
                .load_remote(&TestAgent::id(), &Capabilities::default())
                .unwrap()
                .is_none()
        );

        assert!(new_supervisor.is_some());
    }

    #[test]
    fn test_remote_config_reset_to_empty_local() {
        let (config_repository, mut opamp_client) = test_mocks();

        let remote_config = RemoteConfig {
            config: TestAgent::valid_config_yaml(),
            hash: Hash::from("a-hash"),
            state: ConfigState::Applying,
        };
        config_repository
            .store_remote(
                &TestAgent::id(),
                ResourceOwnership::SubAgent(
                    TestAgent::agent_type_definition().agent_type_id().clone(),
                ),
                &remote_config,
            )
            .unwrap();

        let supervisor_builder = expect_supervisor_do_not_build();
        opamp_client.should_update_effective_config(1);
        opamp_client.should_set_remote_config_status_seq(vec![
            TestAgent::status_applying(),
            TestAgent::status_applied(),
        ]);

        let sub_agent = test_sub_agent(
            Some(opamp_client),
            supervisor_builder,
            config_repository.clone(),
        );

        let old_supervisor = Some(expect_supervisor_shut_down());

        let new_supervisor = sub_agent.handle_remote_config(
            sub_agent.maybe_opamp_client.as_ref().unwrap(),
            TestAgent::reset_remote_config(),
            old_supervisor,
        );

        let remote_config = config_repository
            .get_remote_config(&TestAgent::id())
            .unwrap();
        assert!(remote_config.is_none());

        assert!(
            config_repository
                .load_remote(&TestAgent::id(), &Capabilities::default())
                .unwrap()
                .is_none()
        );

        assert!(new_supervisor.is_none());
    }

    #[test]
    fn test_remote_config_reset_to_broken_local() {
        let (config_repository, mut opamp_client) = test_mocks();

        config_repository
            .store_local(&TestAgent::id(), &TestAgent::invalid_config_yaml())
            .unwrap();
        let old_remote_config = RemoteConfig {
            config: "var: value".try_into().unwrap(),
            hash: Hash::from("a-hash"),
            state: ConfigState::Applied,
        };
        config_repository
            .store_remote(
                &TestAgent::id(),
                ResourceOwnership::SubAgent(
                    TestAgent::agent_type_definition().agent_type_id().clone(),
                ),
                &old_remote_config,
            )
            .unwrap();

        let supervisor_builder = MockSupervisorBuilder::new();
        opamp_client.should_update_effective_config(1);
        opamp_client.should_set_remote_config_status_matching_seq(vec![
            TestAgent::status_applying(),
            TestAgent::status_applied(),
        ]);

        let sub_agent = test_sub_agent(
            Some(opamp_client),
            supervisor_builder,
            config_repository.clone(),
        );

        let old_supervisor = Some(expect_supervisor_shut_down());

        let new_supervisor = sub_agent.handle_remote_config(
            sub_agent.maybe_opamp_client.as_ref().unwrap(),
            TestAgent::reset_remote_config(),
            old_supervisor,
        );

        // Now config is deleted so no hash exists.
        let remote_config = config_repository
            .get_remote_config(&TestAgent::id())
            .unwrap();
        assert!(remote_config.is_none());

        assert!(
            config_repository
                .load_remote(&TestAgent::id(), &Capabilities::default())
                .unwrap()
                .is_none()
        );

        assert!(new_supervisor.is_none()); // The old supervisor is kept as local config was invalid
    }

    #[test]
    fn test_remote_config_hash_already_stored_applying_to_applied() {
        // Given a remote_config with the same hash as the stored one that is applying, it should
        // do all normal steps.
        let (config_repository, mut opamp_client) = test_mocks();
        opamp_client.should_update_effective_config(1);

        let old_remote_config = RemoteConfig {
            config: "var: some old remote".try_into().unwrap(),
            hash: TestAgent::hash(),
            state: ConfigState::Applying,
        };
        config_repository
            .store_remote(
                &TestAgent::id(),
                ResourceOwnership::SubAgent(
                    TestAgent::agent_type_definition().agent_type_id().clone(),
                ),
                &old_remote_config,
            )
            .unwrap();

        let supervisor_builder = MockSupervisorBuilder::new();
        opamp_client.should_set_remote_config_status_seq(vec![
            TestAgent::status_applying(),
            TestAgent::status_applied(),
        ]);

        let sub_agent = test_sub_agent(
            Some(opamp_client),
            supervisor_builder,
            config_repository.clone(),
        );

        let old_supervisor = Some(expect_supervisor_apply());

        let new_supervisor = sub_agent.handle_remote_config(
            sub_agent.maybe_opamp_client.as_ref().unwrap(),
            TestAgent::valid_remote_config(),
            old_supervisor,
        );

        assert_remote_config(
            config_repository.deref(),
            &TestAgent::id(),
            |remote_config| {
                assert_eq!(
                    remote_config.hash.to_string(),
                    TestAgent::hash().to_string()
                );
                assert!(remote_config.state.is_applied());
            },
        );

        assert!(new_supervisor.is_some());
    }

    #[test]
    fn test_remote_config_hash_already_stored_only_report_applied() {
        // Given a remote_config with the same hash as the stored one that is applied, it should
        // keep old_supervisor and reply it again as applied.
        let (config_repository, mut opamp_client) = test_mocks();

        let old_remote_config = RemoteConfig {
            config: "var: some old remote".try_into().unwrap(),
            hash: TestAgent::hash(),
            state: ConfigState::Applied,
        };

        config_repository
            .store_remote(
                &TestAgent::id(),
                ResourceOwnership::SubAgent(
                    TestAgent::agent_type_definition().agent_type_id().clone(),
                ),
                &old_remote_config,
            )
            .unwrap();

        let supervisor_builder = expect_supervisor_do_not_build();
        opamp_client.should_set_remote_config_status_seq(vec![TestAgent::status_applied()]);

        let sub_agent = test_sub_agent(
            Some(opamp_client),
            supervisor_builder,
            config_repository.clone(),
        );

        let old_supervisor = Some(expect_supervisor_does_not_stop());

        let new_supervisor = sub_agent.handle_remote_config(
            sub_agent.maybe_opamp_client.as_ref().unwrap(),
            TestAgent::valid_remote_config(),
            old_supervisor,
        );

        assert_remote_config(
            config_repository.deref(),
            &TestAgent::id(),
            |remote_config| {
                assert_eq!(
                    remote_config.hash.to_string(),
                    TestAgent::hash().to_string()
                );
                assert!(remote_config.state.is_applied());
            },
        );

        assert!(new_supervisor.is_some());
    }

    #[test]
    fn test_bootstrap_empty_config() {
        let (config_repository, mut opamp_client) = test_mocks();
        opamp_client.should_update_effective_config(1);

        let supervisor_builder = expect_supervisor_do_not_build();

        let supervisor = test_sub_agent(Some(opamp_client), supervisor_builder, config_repository)
            .init_supervisor();

        assert!(supervisor.is_none());
    }

    #[test]
    fn test_bootstrap_local_config() {
        let (config_repository, mut opamp_client) = test_mocks();

        config_repository
            .store_local(&TestAgent::id(), &TestAgent::valid_config_yaml())
            .unwrap();

        let supervisor_builder = expect_build_supervisor_with(TestAgent::valid_config_value());

        opamp_client.should_update_effective_config(1);

        let supervisor = test_sub_agent(Some(opamp_client), supervisor_builder, config_repository)
            .init_supervisor();

        assert!(supervisor.is_some())
    }

    #[test]
    fn test_bootstrap_fail_to_render_agent_from_local_config() {
        let (config_repository, opamp_client) = test_mocks();

        let config = YAMLConfig::try_from("{}").unwrap(); // missing mandatory value
        config_repository
            .store_local(&TestAgent::id(), &config)
            .unwrap();

        let supervisor_builder = expect_supervisor_do_not_build();

        let mut sub_agent =
            test_sub_agent(Some(opamp_client), supervisor_builder, config_repository);
        // customize the agent_renderer in order to use a different agent type
        sub_agent.agent_renderer = Arc::new(AgentRenderer::new(
            Arc::new(TestAgent::agent_type_definition_with_required_var().into()),
            HashMap::new(),
            ValueProviders::default(),
            PathBuf::default().as_path(),
            PathBuf::default().as_path(),
        ));

        let supervisor = sub_agent.init_supervisor();

        assert!(supervisor.is_none());

        // Check that unhealthy event is published
        assert_eq!(sub_agent.sub_agent_internal_consumer.as_ref().len(), 1);
        let event = sub_agent
            .sub_agent_internal_consumer
            .as_ref()
            .recv()
            .unwrap();
        assert_matches!(event, SubAgentInternalEvent::AgentHealthInfo(health) => {
            assert!(health.last_error().unwrap().contains("var")); // The missing var name
        });
    }

    #[test]
    fn test_bootstrap_remote_config_applied_to_applied() {
        let (config_repository, mut opamp_client) = test_mocks();

        let remote_config = RemoteConfig {
            config: TestAgent::valid_config_yaml(),
            hash: TestAgent::hash(),
            state: ConfigState::Applied,
        };
        config_repository
            .store_remote(
                &TestAgent::id(),
                ResourceOwnership::SubAgent(
                    TestAgent::agent_type_definition().agent_type_id().clone(),
                ),
                &remote_config,
            )
            .unwrap();

        let supervisor_builder = expect_build_supervisor_with(TestAgent::valid_config_value());

        opamp_client.should_update_effective_config(1);
        opamp_client.should_set_remote_config_status(TestAgent::status_applied());

        let supervisor = test_sub_agent(
            Some(opamp_client),
            supervisor_builder,
            config_repository.clone(),
        )
        .init_supervisor();

        assert!(supervisor.is_some());

        assert_remote_config(
            config_repository.deref(),
            &TestAgent::id(),
            |remote_config| assert!(remote_config.state.is_applied()),
        );
    }

    #[test]
    fn test_bootstrap_remote_config_applying_to_applied() {
        let (config_repository, mut opamp_client) = test_mocks();

        let remote_config = RemoteConfig {
            config: TestAgent::valid_config_yaml(),
            hash: TestAgent::hash(),
            state: ConfigState::Applying,
        };
        config_repository
            .store_remote(
                &TestAgent::id(),
                ResourceOwnership::SubAgent(
                    TestAgent::agent_type_definition().agent_type_id().clone(),
                ),
                &remote_config,
            )
            .unwrap();

        let supervisor_builder = expect_build_supervisor_with(TestAgent::valid_config_value());

        opamp_client.should_update_effective_config(1);
        opamp_client.should_set_remote_config_status(TestAgent::status_applied());

        let supervisor = test_sub_agent(
            Some(opamp_client),
            supervisor_builder,
            config_repository.clone(),
        )
        .init_supervisor();

        assert!(supervisor.is_some());

        assert_remote_config(
            config_repository.deref(),
            &TestAgent::id(),
            |remote_config| assert!(remote_config.state.is_applied()),
        );
    }
    #[test]
    fn test_bootstrap_remote_config_applying_to_failed() {
        let (config_repository, mut opamp_client) = test_mocks();

        let remote_config = RemoteConfig {
            config: TestAgent::valid_config_yaml(),
            hash: TestAgent::hash(),
            state: ConfigState::Applying,
        };
        config_repository
            .store_remote(
                &TestAgent::id(),
                ResourceOwnership::SubAgent(
                    TestAgent::agent_type_definition().agent_type_id().clone(),
                ),
                &remote_config,
            )
            .unwrap();

        let supervisor_builder = expect_fail_to_build_supervisor();

        opamp_client.should_set_remote_config_status(TestAgent::status_failed());

        let supervisor = test_sub_agent(
            Some(opamp_client),
            supervisor_builder,
            config_repository.clone(),
        )
        .init_supervisor();

        assert!(supervisor.is_none());

        assert_remote_config(
            config_repository.deref(),
            &TestAgent::id(),
            |remote_config| assert!(remote_config.state.is_failed()),
        );
    }
    #[test]
    fn test_bootstrap_stored_remote_config_failed_to_applied() {
        let (config_repository, mut opamp_client) = test_mocks();

        // A remote_config was marked as failed on a previous run, but this run's supervisor
        // is built successfully from that same config: init_supervisor always re-evaluates and
        // reports/persists the outcome of the current run, so the state moves to applied rather
        // than keeping the stale failed status.
        let hash = TestAgent::hash();
        let state = ConfigState::Failed {
            error_message: "some failure".to_string(),
        };
        let input_remote_config = RemoteConfig {
            config: "var: valid".try_into().unwrap(),
            hash,
            state,
        };
        config_repository
            .store_remote(
                &TestAgent::id(),
                ResourceOwnership::SubAgent(
                    TestAgent::agent_type_definition().agent_type_id().clone(),
                ),
                &input_remote_config,
            )
            .unwrap();

        let supervisor_builder = expect_build_supervisor_with(TestAgent::valid_config_value());

        opamp_client.should_update_effective_config(1);
        opamp_client.should_set_remote_config_status(TestAgent::status_applied());

        let supervisor = test_sub_agent(
            Some(opamp_client),
            supervisor_builder,
            config_repository.clone(),
        )
        .init_supervisor();

        assert!(supervisor.is_some());

        assert_remote_config(
            config_repository.deref(),
            &TestAgent::id(),
            |remote_config| assert!(remote_config.state.is_applied()),
        );
    }

    // Helpers

    fn assert_remote_config(
        config_repository: &impl ConfigRepository,
        agent_id: &AgentID,
        assertion: impl FnOnce(&RemoteConfig),
    ) {
        let remote_config = config_repository
            .get_remote_config(agent_id)
            .expect("assert_remote_config: error on `get_remote_config")
            .expect("assert_remote_config: remote config not found");

        assertion(&remote_config);
    }
}
