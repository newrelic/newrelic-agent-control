//! Builders for Kubernetes sub-agents and their supervisors.

use crate::agent_control::config::K8sConfig;
use crate::agent_control::defaults::{CLUSTER_NAME_ATTRIBUTE_KEY, OPAMP_SERVICE_VERSION};
use crate::agent_type::registry::AgentTypeRegistry;
use crate::event::SubAgentEvent;
use crate::event::broadcaster::unbounded::UnboundedBroadcast;
use crate::event::channel::pub_sub;
use crate::k8s::client::{K8sClient, SyncK8sClient};
use crate::opamp::client_builder::COMPRESSION_ENABLED;
use crate::opamp::instance_id::getter::InstanceIDGetter;
use crate::opamp::operations::sub_agent_start_settings;
use crate::sub_agent::SubAgent;
use crate::sub_agent::agent_renderer::{RenderedAgent, Renderer};
use crate::sub_agent::identity::AgentIdentity;
use crate::sub_agent::k8s::supervisor::SupervisorError;
use crate::sub_agent::remote_config_parser::RemoteConfigParser;
use crate::sub_agent::supervisor::SupervisorBuilder;
use crate::values::config_repository::ConfigRepository;
use crate::{
    opamp::client_builder::BuildOpAMPClient,
    sub_agent::k8s::supervisor::NotStartedSupervisorK8s,
    sub_agent::{SubAgentBuilder, error::SubAgentBuilderError},
};
use opamp_client::operation::settings::DescriptionValueType;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use tracing::{debug, instrument};

/// Builds [SubAgent]s configured for Kubernetes, wiring up the OpAMP client and supervisor.
pub struct K8sSubAgentBuilder<O, I, B, R, Y, A, TR>
where
    O: BuildOpAMPClient,
    I: InstanceIDGetter,
    B: SupervisorBuilder + Send + Sync + 'static,
    R: RemoteConfigParser + Send + Sync + 'static,
    Y: ConfigRepository + Send + Sync + 'static,
    A: Renderer + Send + Sync + 'static,
    TR: AgentTypeRegistry + Send + Sync + 'static,
{
    pub(crate) opamp_builder: Option<O>,
    pub(crate) instance_id_getter: I,
    pub(crate) k8s_config: K8sConfig,
    pub(crate) supervisor_builder: Arc<B>,
    pub(crate) remote_config_parser: Arc<R>,
    pub(crate) config_repository: Arc<Y>,
    pub(crate) agent_renderer: Arc<A>,
    pub(crate) agent_type_registry: Arc<TR>,
    pub(crate) sub_agent_publisher: UnboundedBroadcast<SubAgentEvent>,
}

impl<O, I, B, R, Y, A, TR> SubAgentBuilder for K8sSubAgentBuilder<O, I, B, R, Y, A, TR>
where
    O: BuildOpAMPClient + Send + Sync + 'static,
    I: InstanceIDGetter,
    B: SupervisorBuilder + Send + Sync + 'static,
    R: RemoteConfigParser + Send + Sync + 'static,
    Y: ConfigRepository + Send + Sync + 'static,
    A: Renderer + Send + Sync + 'static,
    TR: AgentTypeRegistry + Send + Sync + 'static,
{
    type NotStartedSubAgent = SubAgent<O::Client, B, R, Y, A>;

    #[instrument(skip_all, fields(id = %agent_identity.id),name = "build_agent")]
    fn build(
        &self,
        agent_identity: &AgentIdentity,
    ) -> Result<Self::NotStartedSubAgent, SubAgentBuilderError> {
        debug!("building subAgent");

        let agent_type_definition = self
            .agent_type_registry
            .get(&agent_identity.agent_type_id)?;

        let opamp_start_settings = sub_agent_start_settings(
            &self.instance_id_getter,
            agent_identity,
            HashMap::from([(
                OPAMP_SERVICE_VERSION.to_string(),
                agent_identity.agent_type_id.version().to_string().into(),
            )]),
            HashMap::from([(
                CLUSTER_NAME_ATTRIBUTE_KEY.to_string(),
                DescriptionValueType::String(self.k8s_config.cluster_name.to_string()),
            )]),
            COMPRESSION_ENABLED,
        )
        .map_err(|e| SubAgentBuilderError::OpampClientBuilderError(e.to_string()))?;

        self.sub_agent_publisher
            .broadcast(SubAgentEvent::AgentDescriptionUpdated(
                agent_identity.clone(),
                opamp_start_settings.agent_description.clone(),
            ));

        let (maybe_opamp_client, sub_agent_opamp_consumer) = self
            .opamp_builder
            .as_ref()
            .map(|builder| {
                builder
                    .build_and_start(agent_identity.clone(), opamp_start_settings)
                    .map_err(|e| SubAgentBuilderError::OpampClientBuilderError(e.to_string()))
            })
            // Transpose changes Option<Result<T, E>> to Result<Option<T>, E>, enabling the use of `?` to handle errors in this function
            .transpose()?
            .map(|(client, consumer)| (Some(client), Some(consumer)))
            .unwrap_or_default();

        Ok(SubAgent::new(
            agent_identity.clone(),
            maybe_opamp_client,
            self.supervisor_builder.clone(),
            self.sub_agent_publisher.clone(),
            sub_agent_opamp_consumer,
            pub_sub(),
            self.remote_config_parser.clone(),
            self.config_repository.clone(),
            self.agent_renderer.clone(),
            agent_type_definition,
        ))
    }
}

/// Builds [NotStartedSupervisorK8s] supervisors, validating agent objects against supported types.
pub struct SupervisorBuilderK8s<C: K8sClient = SyncK8sClient> {
    pub(super) k8s_client: Arc<C>,
    pub(super) k8s_config: K8sConfig,
}

impl<C: K8sClient> SupervisorBuilderK8s<C> {
    /// Creates a supervisor builder from a k8s client and configuration.
    pub fn new(k8s_client: Arc<C>, k8s_config: K8sConfig) -> Self {
        Self {
            k8s_client,
            k8s_config,
        }
    }
}

impl<C: K8sClient> SupervisorBuilder for SupervisorBuilderK8s<C> {
    type Starter = NotStartedSupervisorK8s<C>;
    type Error = SupervisorError;

    fn build_supervisor(
        &self,
        rendered_agent: RenderedAgent,
    ) -> Result<Self::Starter, Self::Error> {
        let agent_identity = rendered_agent.get_agent_identity();
        debug!("Building supervisors {}", agent_identity,);

        let k8s_objects = rendered_agent
            .get_k8s_config()
            .map_err(SupervisorError::RuntimeConfig)?;

        // Validate Kubernetes objects against the list of supported resources.
        let supported_set: HashSet<(&str, &str)> = self
            .k8s_config
            .cr_type_meta
            .iter()
            .map(|tm| (tm.api_version.as_str(), tm.kind.as_str()))
            .collect();

        for k8s_obj in k8s_objects.objects.values() {
            let obj_key = (k8s_obj.api_version.as_str(), k8s_obj.kind.as_str());
            if !supported_set.contains(&obj_key) {
                return Err(SupervisorError::UnsupportedK8sObject {
                    api_version: k8s_obj.api_version.to_string(),
                    kind: k8s_obj.kind.to_string(),
                });
            }
        }

        Ok(NotStartedSupervisorK8s::new(
            agent_identity.clone(),
            self.k8s_client.clone(),
            k8s_objects.clone(),
        ))
    }
}

#[cfg(test)]
#[allow(missing_docs)]
pub mod tests {
    use super::*;
    use crate::agent_control::agent_id::AgentID;
    use crate::sub_agent::config_hash::ConfigHash;

    use crate::agent_control::defaults::{
        PARENT_AGENT_ID_ATTRIBUTE_KEY, default_capabilities, default_custom_capabilities,
    };
    use crate::agent_type::agent_type_id::AgentTypeID;
    use crate::agent_type::definition::AgentTypeDefinition;
    use crate::agent_type::registry::tests::MockAgentTypeRegistry;
    use crate::agent_type::runtime_config::k8s::{K8s, K8sObject};
    use crate::agent_type::runtime_config::rendered::{Deployment, Runtime};
    use crate::opamp::client_builder::OpAMPClientBuilderError;
    use crate::opamp::client_builder::tests::MockStartedOpAMPClient;
    use crate::opamp::http::builder::HttpClientBuilderError;
    use crate::opamp::instance_id::InstanceID;
    use crate::opamp::instance_id::getter::tests::MockInstanceIDGetter;
    use crate::opamp::operations::agent_description;
    use crate::sub_agent::agent_renderer::tests::MockAgentRenderer;
    use crate::sub_agent::remote_config_parser::tests::MockRemoteConfigParser;
    use crate::sub_agent::supervisor::tests::MockSupervisorStarter;
    use crate::sub_agent::supervisor::tests::{MockSupervisor, MockSupervisorBuilder};
    use crate::values::config_repository::tests::MockConfigRepository;
    use crate::{
        k8s::client::tests::MockK8sClient, opamp::client_builder::tests::MockOpAMPClientBuilder,
    };
    use assert_matches::assert_matches;
    use mockall::predicate;
    use opamp_client::operation::settings::StartSettings;
    use std::collections::HashMap;

    const TEST_CLUSTER_NAME: &str = "cluster_name";
    const TEST_AGENT_ID: &str = "k8s-test";

    #[test]
    fn test_k8s_agent_build_success() {
        let agent_identity = AgentIdentity::from((
            TEST_AGENT_ID.parse::<AgentID>().unwrap(),
            "newrelic/com.newrelic.infrastructure:0.0.2"
                .parse::<AgentTypeID>()
                .unwrap(),
        ));

        let (opamp_builder, instance_id_getter) =
            k8s_agent_get_common_mocks(agent_identity.clone(), false);

        let k8s_config = K8sConfig {
            cluster_name: TEST_CLUSTER_NAME.to_string(),
            cr_type_meta: K8sConfig::default().cr_type_meta,
            ..Default::default()
        };

        let supervisor_assembler =
            MockSupervisorBuilder::<MockSupervisorStarter<MockSupervisor>>::new();
        let remote_config_parser = MockRemoteConfigParser::new();

        let agent_renderer = MockAgentRenderer::new();

        let mut agent_type_registry = MockAgentTypeRegistry::new();
        agent_type_registry.should_get(
            agent_identity.agent_type_id.clone(),
            &AgentTypeDefinition::empty_with_metadata(agent_identity.agent_type_id.clone()),
        );

        let builder = K8sSubAgentBuilder {
            opamp_builder: Some(opamp_builder),
            instance_id_getter,
            k8s_config,
            supervisor_builder: Arc::new(supervisor_assembler),
            remote_config_parser: Arc::new(remote_config_parser),
            config_repository: Arc::new(MockConfigRepository::new()),
            agent_renderer: Arc::new(agent_renderer),
            agent_type_registry: Arc::new(agent_type_registry),
            sub_agent_publisher: UnboundedBroadcast::default(),
        };

        builder.build(&agent_identity).unwrap();
    }

    #[test]
    fn test_k8s_agent_error_building_opamp() {
        let agent_identity = AgentIdentity::from((
            TEST_AGENT_ID.parse::<AgentID>().unwrap(),
            "newrelic/com.newrelic.infrastructure:0.0.2"
                .parse::<AgentTypeID>()
                .unwrap(),
        ));

        let (opamp_builder, instance_id_getter) =
            k8s_agent_get_common_mocks(agent_identity.clone(), true);

        let k8s_config = K8sConfig {
            cluster_name: TEST_CLUSTER_NAME.to_string(),
            cr_type_meta: K8sConfig::default().cr_type_meta,
            ..Default::default()
        };

        let supervisor_assembler =
            MockSupervisorBuilder::<MockSupervisorStarter<MockSupervisor>>::new();
        let remote_config_parser = MockRemoteConfigParser::new();

        let agent_renderer = MockAgentRenderer::new();

        let mut agent_type_registry = MockAgentTypeRegistry::new();
        agent_type_registry.should_get(
            agent_identity.agent_type_id.clone(),
            &AgentTypeDefinition::empty_with_metadata(agent_identity.agent_type_id.clone()),
        );

        let builder = K8sSubAgentBuilder {
            opamp_builder: Some(opamp_builder),
            instance_id_getter,
            k8s_config,
            supervisor_builder: Arc::new(supervisor_assembler),
            remote_config_parser: Arc::new(remote_config_parser),
            config_repository: Arc::new(MockConfigRepository::new()),
            agent_renderer: Arc::new(agent_renderer),
            agent_type_registry: Arc::new(agent_type_registry),
            sub_agent_publisher: UnboundedBroadcast::default(),
        };

        let result = builder.build(&agent_identity);
        assert_matches!(
            result.err().expect("Expected error"),
            SubAgentBuilderError::OpampClientBuilderError(_)
        );
    }

    #[test]
    fn supervisor_build_ok() {
        let agent_identity = AgentIdentity::from((
            TEST_AGENT_ID.parse::<AgentID>().unwrap(),
            "newrelic/com.newrelic.infrastructure:0.0.2"
                .parse::<AgentTypeID>()
                .unwrap(),
        ));

        let rendered_agent = RenderedAgent::new(
            agent_identity,
            Runtime {
                deployment: Deployment::K8s(k8s_sample_runtime_config(true)),
            },
            ConfigHash::test_default(),
        );

        let supervisor_builder = testing_supervisor_builder();

        supervisor_builder.build_supervisor(rendered_agent).unwrap();
    }

    #[test]
    fn supervisor_build_fails_for_invalid_k8s_object_kind() {
        let agent_identity = AgentIdentity::from((
            TEST_AGENT_ID.parse::<AgentID>().unwrap(),
            "newrelic/com.newrelic.infrastructure:0.0.2"
                .parse::<AgentTypeID>()
                .unwrap(),
        ));

        let rendered_agent = RenderedAgent::new(
            agent_identity,
            Runtime {
                deployment: Deployment::K8s(k8s_sample_runtime_config(false)),
            },
            ConfigHash::test_default(),
        );

        let supervisor_builder = testing_supervisor_builder();

        let result = supervisor_builder.build_supervisor(rendered_agent);
        assert_matches!(
            result,
            Err(SupervisorError::UnsupportedK8sObject {
                api_version: _,
                kind: _
            })
        );
    }

    pub fn k8s_sample_runtime_config(valid_kind: bool) -> K8s {
        let kind = if valid_kind {
            "HelmRelease".to_string()
        } else {
            "UnsupportedKind".to_string()
        };

        let k8s_object = K8sObject {
            api_version: "helm.toolkit.fluxcd.io/v2".to_string(),
            kind,
            ..Default::default()
        };

        let mut objects = HashMap::new();
        objects.insert("sample_object".to_string(), k8s_object);
        K8s {
            objects,
            ..K8s::default()
        }
    }

    pub fn k8s_agent_get_common_mocks(
        agent_identity: AgentIdentity,
        opamp_builder_fails: bool,
    ) -> (MockOpAMPClientBuilder, MockInstanceIDGetter) {
        let instance_id: InstanceID =
            serde_saphyr::from_str("018FCA0670A879689D04fABDDE189B8C").unwrap();

        // opamp builder mock
        let started_client = MockStartedOpAMPClient::new();

        let mut opamp_builder = MockOpAMPClientBuilder::new();

        let agent_description = agent_description(
            &agent_identity,
            HashMap::from([(
                OPAMP_SERVICE_VERSION.to_string(),
                agent_identity.agent_type_id.version().to_string().into(),
            )]),
            HashMap::from([
                (
                    CLUSTER_NAME_ATTRIBUTE_KEY.to_string(),
                    DescriptionValueType::String(TEST_CLUSTER_NAME.to_string()),
                ),
                (
                    PARENT_AGENT_ID_ATTRIBUTE_KEY.to_string(),
                    DescriptionValueType::Bytes(instance_id.clone().into()),
                ),
            ]),
        );

        let start_settings = StartSettings {
            instance_uid: instance_id.clone().into(),
            capabilities: default_capabilities(),
            custom_capabilities: Some(default_custom_capabilities().into()),
            agent_description,
            enable_compression: COMPRESSION_ENABLED,
        };

        if opamp_builder_fails {
            opamp_builder
                .expect_build_and_start()
                .with(
                    predicate::eq(agent_identity.clone()),
                    predicate::eq(start_settings),
                )
                .return_once(move |_, _| {
                    Err(OpAMPClientBuilderError::HttpClientBuilderError(
                        HttpClientBuilderError::BuildingError("error".into()),
                    ))
                });
        } else {
            opamp_builder.should_build_and_start(
                agent_identity.clone(),
                start_settings,
                started_client,
            );
        }

        // instance id getter mock
        let mut instance_id_getter = MockInstanceIDGetter::new();
        instance_id_getter.should_get(&agent_identity.id, instance_id.clone());
        instance_id_getter.should_get(&AgentID::AgentControl, instance_id);

        (opamp_builder, instance_id_getter)
    }

    fn testing_supervisor_builder() -> SupervisorBuilderK8s<MockK8sClient> {
        let mock_client = MockK8sClient::default();

        let k8s_config = K8sConfig {
            cluster_name: TEST_CLUSTER_NAME.to_string(),
            cr_type_meta: K8sConfig::default().cr_type_meta,
            ..Default::default()
        };
        SupervisorBuilderK8s::new(Arc::new(mock_client), k8s_config)
    }
}
