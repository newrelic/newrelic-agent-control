//! Kubernetes supervisor: applies an agent's k8s objects and runs its health, version, and GUID checkers.

use crate::agent_control::config::helmrelease_v2_type_meta;
use crate::agent_control::defaults::{
    APM_APPLICATION_ID, OPAMP_SUBAGENT_CHART_VERSION_ATTRIBUTE_KEY,
};
use crate::agent_type::runtime_config::k8s::{K8s, K8sObject};
use crate::checkers::guid::k8s::checker::{K8sGuidChecker, spawn_guid_checker};
use crate::checkers::health::health_checker::spawn_health_checker;
use crate::checkers::health::k8s::health_checker::K8sHealthChecker;
use crate::checkers::health::with_start_time::StartTime;
use crate::checkers::version::k8s::checkers::{K8sAgentVersionChecker, spawn_version_checker};
use crate::event::SubAgentInternalEvent;
use crate::event::cancellation::CancellationMessage;
use crate::event::channel::{EventConsumer, EventPublisher};
use crate::k8s::annotations::{Annotations, FLUX_RECONCILE_ANNOTATION_KEY};
use crate::k8s::client::{K8sClient, K8sObjectKey, SyncK8sClient};
use crate::k8s::labels::Labels;
use crate::k8s::utils::retain_not_null;
use crate::sub_agent::agent_renderer::{AgentRendererError, RenderedAgent};
use crate::sub_agent::identity::{AgentIdentity, ID_ATTRIBUTE_NAME};
use crate::sub_agent::supervisor::{Supervisor, SupervisorStarter};
use crate::utils::thread_context::{
    NotStartedThreadContext, StartedThreadContext, ThreadCollectionStopperError,
    ThreadCollectionStopperExt,
};
use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;
use k8s_openapi::serde_json;
use kube::{api::DynamicObject, core::TypeMeta};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use thiserror::Error;
use tracing::{debug, info, info_span, trace, warn};

const OBJECTS_SUPERVISOR_INTERVAL_SECONDS: u64 = 30;
const SUPERVISOR_THREAD_NAME: &str = "supervisor";

/// Errors produced while building, starting, applying, or stopping a Kubernetes supervisor.
#[derive(Debug, Error)]
pub enum SupervisorError {
    /// The Kubernetes client returned an error.
    #[error("the kube client returned an error: {0}")]
    K8s(#[from] crate::k8s::error::K8sError),
    /// The k8s resources could not be built from the configuration.
    #[error("building k8s resources: {0}")]
    K8sConfig(String),
    /// The incoming effective agent configuration is invalid.
    #[error("the incoming configuration has errors: {0}")]
    IncomingConfig(AgentRendererError),
    /// The previous supervisor could not be stopped before applying a new configuration.
    #[error("error stopping previous supervisor: {0}")]
    StoppingPreviousSupervisor(ThreadCollectionStopperError),
    /// The effective agent is missing its k8s runtime configuration.
    #[error("missing runtime configuration: {0}")]
    RuntimeConfig(AgentRendererError),
    /// A configured object's type is not in the supported resource list.
    #[error("unsupported Kubernetes object with api_version '{api_version}' and kind '{kind}'")]
    UnsupportedK8sObject {
        /// The unsupported object's API version.
        api_version: String,
        /// The unsupported object's kind.
        kind: String,
    },
}

/// A Kubernetes supervisor ready to be started.
#[derive(Debug, Clone)]
pub struct NotStartedSupervisorK8s<C: K8sClient = SyncK8sClient> {
    pub(super) agent_identity: AgentIdentity,
    pub(super) k8s_client: Arc<C>,
    pub(super) k8s_config: K8s,
    pub(super) interval: Duration,
}

impl<C: K8sClient> SupervisorStarter for NotStartedSupervisorK8s<C> {
    type Supervisor = StartedSupervisorK8s<C>;
    type Error = SupervisorError;

    fn start(
        self,
        sub_agent_internal_publisher: EventPublisher<SubAgentInternalEvent>,
    ) -> Result<Self::Supervisor, Self::Error> {
        info!("Starting k8s supervisor");
        let resources = Arc::new(self.build_dynamic_objects()?);

        let thread_contexts = [
            Some(self.start_k8s_objects_supervisor(resources.clone())),
            self.start_health_check(sub_agent_internal_publisher.clone()),
            self.start_version_checker(sub_agent_internal_publisher.clone(), resources.clone()),
            self.start_guid_checker(sub_agent_internal_publisher.clone(), resources),
        ]
        .into_iter()
        .flatten()
        .collect();
        info!("K8s supervisor started");

        // Reuse structures
        let Self {
            agent_identity,
            k8s_client,
            k8s_config,
            ..
        } = self;

        Ok(StartedSupervisorK8s {
            thread_contexts,
            k8s_client,
            sub_agent_internal_publisher,
            agent_identity,
            k8s_config,
        })
    }
}

impl<C: K8sClient> NotStartedSupervisorK8s<C> {
    /// Creates a not-started supervisor for the given agent identity, k8s client, and configuration.
    pub fn new(agent_identity: AgentIdentity, k8s_client: Arc<C>, k8s_config: K8s) -> Self {
        Self {
            agent_identity,
            k8s_client,
            k8s_config,
            interval: Duration::from_secs(OBJECTS_SUPERVISOR_INTERVAL_SECONDS),
        }
    }

    /// Builds the [DynamicObject]s for all configured k8s objects, applying default labels and annotations.
    pub fn build_dynamic_objects(&self) -> Result<Vec<DynamicObject>, SupervisorError> {
        self.k8s_config
            .objects
            .values()
            .map(|k8s_obj| self.create_dynamic_object(k8s_obj))
            .collect()
    }

    fn create_dynamic_object(&self, k8s_obj: &K8sObject) -> Result<DynamicObject, SupervisorError> {
        let types = TypeMeta {
            api_version: k8s_obj.api_version.clone(),
            kind: k8s_obj.kind.clone(),
        };

        let mut labels = Labels::new(&self.agent_identity.id);
        // Merge default labels with the ones coming from the config with default labels taking precedence.
        labels.append_extra_labels(&k8s_obj.metadata.labels);

        let annotations =
            Annotations::new_sub_agent_owned_with_type(&self.agent_identity.agent_type_id);

        let metadata = ObjectMeta {
            name: Some(k8s_obj.metadata.name.clone()),
            namespace: Some(k8s_obj.metadata.namespace.clone()),
            labels: Some(labels.get()),
            annotations: Some(annotations.get()),
            ..Default::default()
        };
        let mut k8s_obj_fields = k8s_obj.fields.clone();

        // Remove keys with null values to prevent spurious change detection.
        // When k8s resources are applied, null values are automatically removed from the stored object,
        // but the change detector would see this as a difference if we don't remove them beforehand.
        retain_not_null(&mut k8s_obj_fields);

        let data = serde_json::to_value(&k8s_obj_fields)
            .map_err(|e| SupervisorError::K8sConfig(format!("Error serializing fields: {e}")))?;

        Ok(DynamicObject {
            types: Some(types),
            metadata,
            data,
        })
    }

    fn helm_release_keys(&self) -> Vec<(String, String)> {
        let tm = helmrelease_v2_type_meta();
        self.k8s_config
            .objects
            .values()
            .filter(|obj| obj.api_version == tm.api_version && obj.kind == tm.kind)
            .map(|obj| (obj.metadata.name.clone(), obj.metadata.namespace.clone()))
            .collect()
    }

    pub(super) fn start_k8s_objects_supervisor(
        &self,
        resources: Arc<Vec<DynamicObject>>,
    ) -> StartedThreadContext {
        let k8s_client = self.k8s_client.clone();
        let interval = self.interval;
        let agent_id = self.agent_identity.id.clone();
        let helm_release_type_meta = helmrelease_v2_type_meta();
        let mut helm_releases = Some(self.helm_release_keys());

        let callback = move |stop_consumer: EventConsumer<CancellationMessage>| {
            loop {
                let span = info_span!(
                    "reconcile_resources",
                    { ID_ATTRIBUTE_NAME } = %agent_id
                );
                let _guard = span.enter();

                // Check and apply k8s objects
                if let Err(err) = Self::apply_resources(resources.iter(), &k8s_client) {
                    warn!("K8s resources apply failed: {err}");
                }

                // Only run on first iteration
                if let Some(releases) = helm_releases.take() {
                    Self::annotate_stalled_releases(
                        &k8s_client,
                        &helm_release_type_meta,
                        &releases,
                    );
                }

                // Check the cancellation signal
                if stop_consumer.is_cancelled_with_timeout(interval) {
                    break;
                }
            }
        };

        NotStartedThreadContext::new(SUPERVISOR_THREAD_NAME, callback).start()
    }

    /// Returns true if the live HelmRelease has a `Stalled=True` status condition.
    fn helmrelease_is_stalled(
        k8s_client: &C,
        helm_release_type_meta: &TypeMeta,
        name: &str,
        namespace: &str,
    ) -> bool {
        k8s_client
            .get_dynamic_object(helm_release_type_meta, K8sObjectKey { name, namespace })
            .ok()
            .flatten()
            .is_some_and(|hr| {
                hr.data
                    .get("status")
                    .and_then(|s| s.get("conditions"))
                    .and_then(|c| c.as_array())
                    .is_some_and(|conditions| {
                        conditions.iter().any(|c| {
                            c.get("type").and_then(|v| v.as_str()) == Some("Stalled")
                                && c.get("status").and_then(|v| v.as_str()) == Some("True")
                        })
                    })
            })
    }

    /// Patches `reconcile.fluxcd.io/requestedAt` on each stalled HelmRelease to force Flux out of
    /// its exhausted-retries state. Non-stalled releases are skipped because Flux already reacts to
    /// any resource change from apply_resources (HelmRelease spec, valuesFrom Secrets/ConfigMaps,
    /// HelmRepository); annotating them would trigger a redundant Helm upgrade.
    fn annotate_stalled_releases(
        k8s_client: &C,
        helm_release_type_meta: &TypeMeta,
        helm_releases_to_annotate: &Vec<(String, String)>,
    ) {
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs()
            .to_string();
        for (name, namespace) in helm_releases_to_annotate {
            if !Self::helmrelease_is_stalled(k8s_client, helm_release_type_meta, name, namespace) {
                debug!(name = %name, "HelmRelease is not stalled, skipping reconcile annotation");
                continue;
            }

            let patch = serde_json::json!({
                "metadata": { "annotations": { FLUX_RECONCILE_ANNOTATION_KEY: timestamp } }
            });
            _ = k8s_client.patch_dynamic_object(
                helm_release_type_meta,
                K8sObjectKey { name, namespace },
                patch,
            )
            .inspect(|_| info!(name = %name, "Annotated stalled HelmRelease to force Flux reconciliation"))
            .inspect_err(|e| warn!(name = %name, "Failed to annotate HelmRelease for reconcile: {e}"))
        }
    }

    /// Spawns the health checker thread, or returns `None` if health checks are disabled or unsupported.
    pub fn start_health_check(
        &self,
        sub_agent_internal_publisher: EventPublisher<SubAgentInternalEvent>,
    ) -> Option<StartedThreadContext> {
        let start_time = StartTime::now();

        let Some(health_config) = &self.k8s_config.health else {
            debug!("Health checks are disabled for this agent");
            return None;
        };

        let Some(k8s_health_checker) = K8sHealthChecker::from_checks_definition(
            self.k8s_client.clone(),
            &health_config.checks,
            start_time,
        ) else {
            warn!("Health checks disabled, no compatible k8s health checks are configured");
            return None;
        };

        Some(spawn_health_checker(
            self.agent_identity.id.clone(),
            k8s_health_checker,
            sub_agent_internal_publisher,
            health_config.interval,
            health_config.initial_delay,
            start_time,
        ))
    }

    /// Spawns the agent version checker thread, or returns `None` if it cannot be configured.
    pub fn start_version_checker(
        &self,
        sub_agent_internal_publisher: EventPublisher<SubAgentInternalEvent>,
        resources: Arc<Vec<DynamicObject>>,
    ) -> Option<StartedThreadContext> {
        let k8s_version_checker = K8sAgentVersionChecker::checked_new(
            self.k8s_client.clone(),
            &self.agent_identity.id,
            resources,
            OPAMP_SUBAGENT_CHART_VERSION_ATTRIBUTE_KEY.to_string(),
        )?;

        Some(spawn_version_checker(
            self.agent_identity.id.to_string(),
            k8s_version_checker,
            sub_agent_internal_publisher,
            SubAgentInternalEvent::AgentAttributesUpdated,
            self.k8s_config.version.interval,
            self.k8s_config.version.initial_delay,
        ))
    }

    /// Spawns the APM GUID checker thread, or returns `None` if it cannot be configured.
    pub fn start_guid_checker(
        &self,
        sub_agent_internal_publisher: EventPublisher<SubAgentInternalEvent>,
        resources: Arc<Vec<DynamicObject>>,
    ) -> Option<StartedThreadContext> {
        let k8s_status_checker = K8sGuidChecker::new(
            self.k8s_client.clone(),
            resources,
            APM_APPLICATION_ID.to_string(),
        )
        .ok()
        .flatten()?;

        Some(spawn_guid_checker(
            self.agent_identity.id.to_string(),
            k8s_status_checker,
            sub_agent_internal_publisher,
            SubAgentInternalEvent::AgentAttributesUpdated,
            self.k8s_config.guid_checker.interval,
            self.k8s_config.guid_checker.initial_delay,
        ))
    }

    /// It applies each of the provided k8s resources to the cluster if it has changed.
    pub(super) fn apply_resources<'a>(
        resources: impl Iterator<Item = &'a DynamicObject>,
        k8s_client: &C,
    ) -> Result<(), SupervisorError> {
        debug!("Applying k8s objects if changed");
        for res in resources {
            trace!("K8s object: {:?}", res);
            k8s_client.apply_dynamic_object_if_changed(res)?;
        }
        debug!("K8s objects applied");
        Ok(())
    }
}

/// A running Kubernetes supervisor managing its reconcile and checker threads.
pub struct StartedSupervisorK8s<C: K8sClient = SyncK8sClient> {
    pub(super) thread_contexts: Vec<StartedThreadContext>,
    pub(super) agent_identity: AgentIdentity,
    pub(super) k8s_client: Arc<C>,
    pub(super) sub_agent_internal_publisher: EventPublisher<SubAgentInternalEvent>,
    pub(super) k8s_config: K8s,
}

impl<C: K8sClient> Supervisor for StartedSupervisorK8s<C> {
    type ApplyError = SupervisorError;
    type StopError = ThreadCollectionStopperError;

    fn apply(self, rendered_agent: RenderedAgent) -> Result<Self, Self::ApplyError> {
        // Retrieve config, if unchanged do nothing
        let new_k8s_config: K8s = rendered_agent
            .try_into()
            .map_err(SupervisorError::IncomingConfig)?;

        if new_k8s_config == self.k8s_config {
            // No changes, return same supervisor
            debug!(
                agent_id = %self.agent_identity.id,
                "K8s configuration unchanged, no action taken"
            );
            return Ok(self);
        }

        debug!(
            agent_id = %self.agent_identity.id,
            "Applying new configuration to K8s supervisor"
        );

        debug!(
            agent_id = %self.agent_identity.id,
            "Stopping old supervisor"
        );

        // Reuse structures
        let Self {
            thread_contexts,
            agent_identity,
            k8s_client,
            sub_agent_internal_publisher,
            ..
        } = self;

        let span = info_span!("stopping_supervisor", agent_id = %agent_identity.id);
        span.in_scope(|| thread_contexts.stop(CancellationMessage::ConfigChanged))
            .map_err(SupervisorError::StoppingPreviousSupervisor)?;

        debug!(agent_id = %agent_identity.id, "Old supervisor stopped");

        // Build a supervisor starter from the new configuration...
        let new_starter = NotStartedSupervisorK8s::new(agent_identity, k8s_client, new_k8s_config);

        // ...and start it
        debug!(agent_id = %new_starter.agent_identity.id, "Starting new supervisor");

        new_starter.start(sub_agent_internal_publisher)
    }

    fn stop(self, reason: CancellationMessage) -> Result<(), Self::StopError> {
        let span = info_span!("stopping_supervisor", agent_id = %self.agent_identity.id);
        span.in_scope(|| self.thread_contexts.stop(reason))
    }
}

#[cfg(test)]
#[allow(missing_docs)]
pub mod tests {
    use super::*;
    use crate::agent_control::agent_id::AgentID;
    use crate::agent_type::agent_type_id::AgentTypeID;
    use crate::agent_type::runtime_config::k8s::{K8s, K8sObject};
    use crate::agent_type::runtime_config::k8s::{
        K8sHealthCheckDefinition, K8sHealthConfig, K8sHealthResourceKind, K8sObjectMeta,
    };
    use crate::agent_type::runtime_config::rendered::{Deployment, Runtime};
    use crate::checkers::health::health_checker::{
        HEALTH_CHECKER_THREAD_NAME, HealthCheckInterval, InitialDelay,
    };
    use crate::event::channel::pub_sub;
    use crate::k8s::annotations::Annotations;
    use crate::k8s::client::tests::MockK8sClient;
    use crate::k8s::error::K8sError;
    use crate::k8s::labels::AGENT_ID_LABEL_KEY;
    use crate::k8s::labels::Labels;
    use crate::sub_agent::config_hash::ConfigHash;
    use crate::sub_agent::identity::AgentIdentity;
    use crate::sub_agent::supervisor::Supervisor;
    use crate::sub_agent::supervisor::SupervisorStarter;
    use crate::utils::retry::retry;
    use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;
    use kube::api::DynamicObject;
    use kube::core::TypeMeta;
    use serde_json::json;
    use std::collections::{BTreeMap, HashMap};
    use std::sync::Arc;
    use std::thread;
    use std::time::Duration;

    const TEST_API_VERSION: &str = "test/v1";
    const TEST_KIND: &str = "test";
    const TEST_NAMESPACE: &str = "default";
    const TEST_NAME: &str = "test-name";
    const TEST_AGENT_ID: &str = "k8s-test";
    const TEST_GENT_FQN: &str = "ns/test:0.1.2";

    #[test]
    fn test_build_dynamic_objects() {
        let agent_identity = AgentIdentity::from((
            AgentID::try_from("test").unwrap(),
            AgentTypeID::try_from("ns/test:0.1.2").unwrap(),
        ));

        let mock_k8s_client = MockK8sClient::default();

        let mut labels = Labels::new(&agent_identity.id);
        labels.append_extra_labels(&k8s_object().metadata.labels);
        let annotations = Annotations::new_sub_agent_owned_with_type(&agent_identity.agent_type_id);

        let expected = DynamicObject {
            types: Some(TypeMeta {
                api_version: TEST_API_VERSION.to_string(),
                kind: TEST_KIND.to_string(),
            }),
            metadata: ObjectMeta {
                name: Some(TEST_NAME.to_string()),
                namespace: Some(TEST_NAMESPACE.to_string()),
                labels: Some(labels.get()),
                annotations: Some(annotations.get()),
                ..Default::default()
            },
            data: json!({}),
        };

        let supervisor = NotStartedSupervisorK8s::new(
            agent_identity,
            Arc::new(mock_k8s_client),
            K8s {
                objects: HashMap::from([
                    ("mock_cr1".to_string(), k8s_object()),
                    ("mock_cr2".to_string(), k8s_object()),
                ]),
                ..K8s::default()
            },
        );

        let resources = supervisor.build_dynamic_objects().unwrap();
        assert_eq!(resources, vec![expected.clone(), expected]);
    }

    #[test]
    fn test_k8s_objects_supervisor() {
        let interval = Duration::from_millis(250);
        let agent_identity = AgentIdentity::from((
            AgentID::try_from("test").unwrap(),
            AgentTypeID::try_from("ns/test:0.1.2").unwrap(),
        ));
        let apply_issue = "some issue";

        // The first apply call is OK, the second fails
        let mut seq = mockall::Sequence::new();
        let mut mock_client = MockK8sClient::default();
        mock_client
            .expect_apply_dynamic_object_if_changed()
            .times(1)
            .returning(|_| Ok(()))
            .in_sequence(&mut seq);
        mock_client
            .expect_apply_dynamic_object_if_changed()
            .times(1)
            .returning(|_| Err(K8sError::GetDynamic(apply_issue.to_string())))
            .in_sequence(&mut seq);

        let supervisor = NotStartedSupervisorK8s {
            interval,
            agent_identity,
            k8s_client: Arc::new(mock_client),
            k8s_config: Default::default(),
        };

        let started_thread_context =
            supervisor.start_k8s_objects_supervisor(Arc::new(vec![dynamic_object()]));
        thread::sleep(Duration::from_millis(300)); // Sleep a bit more than one interval, two apply calls should be executed.
        started_thread_context.stop_blocking().unwrap()
    }

    #[test]
    fn test_supervisor_start_stop() {
        let (sub_agent_internal_publisher, _) = pub_sub();

        let config = K8s {
            objects: HashMap::from([("obj".to_string(), k8s_object())]),
            ..K8s::default()
        };

        let not_started = not_started_supervisor(config, None);
        let started = not_started
            .start(sub_agent_internal_publisher)
            .expect("supervisor started");

        started
            .stop(CancellationMessage::SubAgentRemoved)
            .expect("supervisor thread joined");
    }

    #[test]
    fn test_supervisor_start_without_health_check() {
        let (sub_agent_internal_publisher, _) = pub_sub();

        let config = K8s {
            objects: HashMap::from([("obj".to_string(), k8s_object())]),
            ..K8s::default()
        };

        let not_started = not_started_supervisor(config, None);
        let started = not_started
            .start(sub_agent_internal_publisher)
            .expect("supervisor started");

        assert!(
            !started
                .thread_contexts
                .iter()
                .any(|thread_contexts| thread_contexts.thread_name() == "k8s health checker")
        );
    }

    #[test]
    fn test_health_checker_thread_publishes_periodically_when_health_config_set() {
        let (sub_agent_internal_publisher, sub_agent_internal_consumer) = pub_sub();

        let config = K8s {
            health: Some(K8sHealthConfig {
                interval: HealthCheckInterval::from(Duration::from_millis(50)),
                initial_delay: InitialDelay::from(Duration::ZERO),
                checks: vec![K8sHealthCheckDefinition {
                    name: "test".to_string(),
                    namespace: "test".to_string(),
                    kind: K8sHealthResourceKind::Deployment,
                    target_namespace: None,
                }],
            }),
            ..K8s::default()
        };

        // The Deployment health checker calls list_deployment; return an empty list so each
        // health tick produces a healthy result.
        let not_started = not_started_supervisor(
            config,
            Some(|c: &mut MockK8sClient| {
                c.expect_list_deployment().returning(|_| Ok(Vec::new()));
            }),
        );

        let started = not_started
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

        // That thread must publish AgentHealthInfo events periodically.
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
    fn test_supervisor_apply() {
        let (sub_agent_internal_publisher, _) = pub_sub();

        let config = K8s {
            objects: HashMap::from([("obj".to_string(), k8s_object())]),
            ..K8s::default()
        };

        let not_started = not_started_supervisor(config.clone(), None);
        let started = SupervisorStarter::start(not_started, sub_agent_internal_publisher)
            .expect("supervisor started");

        // Apply new config
        let rendered_agent = RenderedAgent::new(
            AgentIdentity::from((
                AgentID::try_from(TEST_AGENT_ID).unwrap(),
                AgentTypeID::try_from(TEST_GENT_FQN).unwrap(),
            )),
            Runtime {
                deployment: Deployment::K8s(config),
            },
            ConfigHash::test_default(),
        );

        let Ok(started) = started.apply(rendered_agent) else {
            // We need to do this because the started supervisor does not implement `Debug`!
            // We could implement that but we'd need to also do it for the nested types which
            // might not have sensible implementations (e.g. thread contexts).
            panic!("supervisor applied");
        };
        Supervisor::stop(started, CancellationMessage::SubAgentRemoved).expect("stopped");
    }

    #[test]
    fn test_annotates_stalled_helm_releases_for_reconcile_on_config_change() {
        let (sub_agent_internal_publisher, _) = pub_sub();

        let initial_config = K8s {
            objects: HashMap::from([("obj".to_string(), k8s_object())]),
            ..K8s::default()
        };
        let new_config = K8s {
            objects: HashMap::from([("hr".to_string(), helm_release_object())]),
            ..K8s::default()
        };

        let mut mock_client = MockK8sClient::default();
        mock_client
            .expect_apply_dynamic_object_if_changed()
            .returning(|_| Ok(()));
        mock_client
            .expect_get_dynamic_object()
            .returning(|_, _| Ok(Some(Arc::new(stalled_helm_release()))));
        mock_client
            .expect_patch_dynamic_object()
            .withf(|tm, key, patch| {
                tm.api_version == "helm.toolkit.fluxcd.io/v2"
                    && tm.kind == "HelmRelease"
                    && key.name == "nr-infra"
                    && key.namespace == "newrelic"
                    && patch
                        .pointer("/metadata/annotations/reconcile.fluxcd.io~1requestedAt")
                        .and_then(|v| v.as_str())
                        .is_some_and(|v| !v.is_empty())
            })
            .times(1)
            .returning(|_, _, _| {
                Ok(DynamicObject {
                    types: None,
                    metadata: ObjectMeta::default(),
                    data: json!({}),
                })
            });

        let not_started = NotStartedSupervisorK8s::<MockK8sClient>::new(
            AgentIdentity::from((
                AgentID::try_from(TEST_AGENT_ID).unwrap(),
                AgentTypeID::try_from(TEST_GENT_FQN).unwrap(),
            )),
            Arc::new(mock_client),
            initial_config,
        );

        let started = SupervisorStarter::start(not_started, sub_agent_internal_publisher)
            .expect("supervisor started");

        let rendered_agent = RenderedAgent::new(
            AgentIdentity::from((
                AgentID::try_from(TEST_AGENT_ID).unwrap(),
                AgentTypeID::try_from(TEST_GENT_FQN).unwrap(),
            )),
            Runtime {
                deployment: Deployment::K8s(new_config),
            },
            ConfigHash::test_default(),
        );

        let Ok(started) = started.apply(rendered_agent) else {
            panic!("supervisor applied");
        };
        Supervisor::stop(started, CancellationMessage::SubAgentRemoved).expect("stopped");
    }

    #[test]
    fn test_skips_annotation_for_non_stalled_helm_releases_on_config_change() {
        let (sub_agent_internal_publisher, _) = pub_sub();

        let initial_config = K8s {
            objects: HashMap::from([("obj".to_string(), k8s_object())]),
            ..K8s::default()
        };
        let new_config = K8s {
            objects: HashMap::from([("hr".to_string(), helm_release_object())]),
            ..K8s::default()
        };

        let mut mock_client = MockK8sClient::default();
        mock_client
            .expect_apply_dynamic_object_if_changed()
            .returning(|_| Ok(()));
        // HelmRelease exists but is not stalled.
        mock_client.expect_get_dynamic_object().returning(|_, _| {
            Ok(Some(Arc::new(DynamicObject {
                types: None,
                metadata: ObjectMeta::default(),
                data: json!({"status": {"conditions": [{"type": "Ready", "status": "True"}]}}),
            })))
        });
        // patch_dynamic_object must NOT be called.
        mock_client.expect_patch_dynamic_object().times(0);

        let not_started = NotStartedSupervisorK8s::<MockK8sClient>::new(
            AgentIdentity::from((
                AgentID::try_from(TEST_AGENT_ID).unwrap(),
                AgentTypeID::try_from(TEST_GENT_FQN).unwrap(),
            )),
            Arc::new(mock_client),
            initial_config,
        );

        let started = SupervisorStarter::start(not_started, sub_agent_internal_publisher)
            .expect("supervisor started");

        let rendered_agent = RenderedAgent::new(
            AgentIdentity::from((
                AgentID::try_from(TEST_AGENT_ID).unwrap(),
                AgentTypeID::try_from(TEST_GENT_FQN).unwrap(),
            )),
            Runtime {
                deployment: Deployment::K8s(new_config),
            },
            ConfigHash::test_default(),
        );

        let Ok(started) = started.apply(rendered_agent) else {
            panic!("supervisor applied");
        };
        Supervisor::stop(started, CancellationMessage::SubAgentRemoved).expect("stopped");
    }

    fn k8s_object() -> K8sObject {
        K8sObject {
            api_version: TEST_API_VERSION.to_string(),
            kind: TEST_KIND.to_string(),
            metadata: K8sObjectMeta {
                labels: BTreeMap::from([
                    ("custom-label".to_string(), "values".to_string()),
                    (
                        AGENT_ID_LABEL_KEY.to_string(),
                        "to be overwritten".to_string(),
                    ),
                ]),
                name: TEST_NAME.to_string(),
                namespace: TEST_NAMESPACE.to_string(),
            },
            ..Default::default()
        }
    }

    fn dynamic_object() -> DynamicObject {
        DynamicObject {
            types: Some(TypeMeta {
                api_version: TEST_API_VERSION.to_string(),
                kind: TEST_KIND.to_string(),
            }),
            metadata: ObjectMeta {
                name: Some(TEST_NAME.to_string()),
                namespace: Some(TEST_NAMESPACE.to_string()),
                ..Default::default()
            },
            data: json!({}),
        }
    }

    fn helm_release_object() -> K8sObject {
        K8sObject {
            api_version: "helm.toolkit.fluxcd.io/v2".to_string(),
            kind: "HelmRelease".to_string(),
            metadata: K8sObjectMeta {
                name: "nr-infra".to_string(),
                namespace: "newrelic".to_string(),
                labels: BTreeMap::new(),
            },
            ..Default::default()
        }
    }

    fn stalled_helm_release() -> DynamicObject {
        DynamicObject {
            types: None,
            metadata: ObjectMeta::default(),
            data: json!({
                "status": {
                    "conditions": [{"type": "Stalled", "status": "True"}]
                }
            }),
        }
    }

    fn not_started_supervisor(
        config: K8s,
        additional_expectations_fn: Option<fn(&mut MockK8sClient)>,
    ) -> NotStartedSupervisorK8s<MockK8sClient> {
        let agent_identity = AgentIdentity::from((
            AgentID::try_from(TEST_AGENT_ID).unwrap(),
            AgentTypeID::try_from(TEST_GENT_FQN).unwrap(),
        ));

        let mut mock_client = MockK8sClient::default();
        mock_client
            .expect_apply_dynamic_object_if_changed()
            .returning(|_| Ok(()));
        if let Some(f) = additional_expectations_fn {
            f(&mut mock_client)
        }

        NotStartedSupervisorK8s::<MockK8sClient>::new(agent_identity, Arc::new(mock_client), config)
    }
}
