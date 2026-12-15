//! Renders an [RenderedAgent] (rendered runtime configuration) from an agent identity and
//! its YAML config, resolving the agent type, variables, and dynamic values.

use crate::agent_type::agent_attributes::AgentAttributes;
use crate::agent_type::definition::VariableTree;
use crate::agent_type::error::AgentTypeError;
use crate::agent_type::registry::{AgentTypeRegistry, AgentTypeRegistryError};
use crate::agent_type::runtime_config::k8s::K8s;
use crate::agent_type::runtime_config::on_host::rendered::OnHost;
use crate::agent_type::runtime_config::{Runtime, rendered};
use crate::agent_type::templates::Templateable;
use crate::agent_type::variable::dynamic_variables::{DynamicVariables, DynamicVariablesError};
use crate::agent_type::variable::value::VariableValues;
use crate::sub_agent::config_hash::ConfigHash;
use crate::sub_agent::identity::AgentIdentity;
use crate::sub_agent::on_host::managed_process::spawned_process::log_files::agent_log_dir;
use crate::value_provider::{Registry, ValueProvider, ValueProviderType};
use crate::values::yaml_config::{YAMLConfig, YAMLConfigError};
use std::collections::HashMap;
use std::fmt::Display;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use thiserror::Error;

/// Errors produced while rendering an [RenderedAgent].
#[derive(Error, Debug)]
pub enum AgentRendererError {
    /// A generic rendering failure with a descriptive message.
    #[error("{0}")]
    Generic(String),
    /// The agent type could not be retrieved from the registry.
    #[error("retrieving agent type: {0}")]
    Registry(#[from] AgentTypeRegistryError),
    /// YAML (de)serialization failed.
    #[error("deserializing yaml: {}", .0.render_with_formatter(&serde_saphyr::UserMessageFormatter))]
    SerializationError(#[from] serde_saphyr::Error),
    /// A value could not be converted to/from JSON.
    #[error("converting value to json: {0}")]
    ValueConversionError(#[from] serde_json::Error),
    /// The agent type definition was invalid.
    #[error("rendering agent type: {0}")]
    AgentTypeError(#[from] AgentTypeError),
    /// Dynamic variables could not be loaded.
    #[error("loading dynamic variables: {0}")]
    DynamicVariablesError(#[from] DynamicVariablesError),
}

/// An agent with its identity and fully rendered runtime configuration.
#[derive(Clone, Debug, PartialEq)]
pub struct RenderedAgent {
    agent_identity: AgentIdentity,
    runtime_config: rendered::Runtime,
    config_hash: ConfigHash,
}

impl Display for RenderedAgent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.agent_identity.id.to_string())
    }
}

impl RenderedAgent {
    /// Builds the agent, with the hash of its rendered runtime.
    ///
    /// Returns an error if the runtime configuration cannot be hashed.
    pub(crate) fn try_new(
        agent_identity: AgentIdentity,
        runtime_config: rendered::Runtime,
    ) -> Result<Self, AgentRendererError> {
        let config_hash = ConfigHash::from_runtime(&runtime_config)
            .map_err(|e| AgentRendererError::Generic(format!("hashing the runtime: {e}")))?;
        Ok(Self {
            agent_identity,
            runtime_config,
            config_hash,
        })
    }

    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "used once the hash is part of the process group names"
        )
    )]
    pub(crate) fn config_hash(&self) -> &ConfigHash {
        &self.config_hash
    }

    pub(crate) fn get_onhost_config(&self) -> Result<&OnHost, AgentRendererError> {
        match &self.runtime_config.deployment {
            rendered::Deployment::Host(on_host) => Ok(on_host),
            rendered::Deployment::K8s(_) => Err(AgentRendererError::Generic(
                "missing host deployment configuration".to_string(),
            )),
        }
    }

    pub(crate) fn get_k8s_config(&self) -> Result<&K8s, AgentRendererError> {
        match &self.runtime_config.deployment {
            rendered::Deployment::K8s(k8s) => Ok(k8s),
            rendered::Deployment::Host(_) => Err(AgentRendererError::Generic(
                "missing k8s deployment configuration".to_string(),
            )),
        }
    }

    pub(crate) fn get_agent_identity(&self) -> &AgentIdentity {
        &self.agent_identity
    }
}

impl TryFrom<RenderedAgent> for K8s {
    type Error = AgentRendererError;

    fn try_from(value: RenderedAgent) -> Result<Self, Self::Error> {
        match value.runtime_config.deployment {
            rendered::Deployment::K8s(k8s) => Ok(k8s),
            rendered::Deployment::Host(_) => Err(AgentRendererError::Generic(
                "missing k8s deployment configuration".to_string(),
            )),
        }
    }
}

/// Renders an [RenderedAgent] from an agent identity and its YAML configuration.
pub trait Renderer {
    /// Renders an [RenderedAgent] from an [AgentIdentity]. The implementer is responsible for
    /// getting the AgentType and all needed values to render the Runtime config.
    fn render_agent(
        &self,
        agent_identity: &AgentIdentity,
        yaml_config: YAMLConfig,
    ) -> Result<RenderedAgent, AgentRendererError>;
}

/// Implements [Renderer] and is responsible for:
/// - Getting [`AgentTypeDefinition`](crate::agent_type::definition::AgentTypeDefinition) from [AgentTypeRegistry]
/// - Getting Local or Remote configs from [`ConfigRepository`](crate::values::config_repository::ConfigRepository)
/// - Rendering the [`Runtime`] configuration of an Agent
///
/// Important: Rendering an Agent may mutate the state of external resources by creating
/// or removing configs when the `Runtime` is rendered.
pub struct AgentRenderer<R, S = ValueProviderType>
where
    R: AgentTypeRegistry,
    S: ValueProvider,
{
    registry: Arc<R>,
    ac_variables: VariableValues,
    value_providers: Registry<S>,
    remote_dir: PathBuf,
    log_dir: PathBuf,
}

impl<R, S> AgentRenderer<R, S>
where
    R: AgentTypeRegistry,
    S: ValueProvider,
{
    /// Creates a renderer from an agent-type registry, agent-control variables,
    /// value providers, the remote configuration directory, and the directory holding the
    /// sub-agents log directories.
    pub fn new(
        registry: Arc<R>,
        ac_variables: VariableValues,
        value_providers: Registry<S>,
        remote_dir: &Path,
        log_dir: &Path,
    ) -> Self {
        AgentRenderer {
            registry,
            ac_variables,
            value_providers,
            remote_dir: remote_dir.to_path_buf(),
            log_dir: log_dir.to_path_buf(),
        }
    }

    // Loads all dynamic variables referenced in the provided runtime and values.
    fn load_dynamic_variables(
        &self,
        runtime_config: &Runtime,
        values: YAMLConfig,
    ) -> Result<VariableValues, AgentRendererError> {
        let user_values: String = values
            .clone()
            .try_into()
            .map_err(|e: YAMLConfigError| DynamicVariablesError::YamlParseError(e.to_string()))?;
        let runtime: String = serde_json::to_string(runtime_config)
            .map_err(|e| DynamicVariablesError::YamlParseError(e.to_string()))?;

        let dynamic_variables_values = DynamicVariables::from(user_values.as_str());
        let dynamic_variables_runtime = DynamicVariables::from(runtime.as_str());

        let mut dynamic_variables: VariableValues = HashMap::new();
        dynamic_variables.extend(dynamic_variables_values.load_values(&self.value_providers)?);
        dynamic_variables.extend(dynamic_variables_runtime.load_values(&self.value_providers)?);

        Ok(dynamic_variables)
    }
}

impl<R, S> Renderer for AgentRenderer<R, S>
where
    R: AgentTypeRegistry,
    S: ValueProvider,
{
    fn render_agent(
        &self,
        agent_identity: &AgentIdentity,
        user_values: YAMLConfig,
    ) -> Result<RenderedAgent, AgentRendererError> {
        let agent_type = self.registry.get(&agent_identity.agent_type_id)?;

        let agent_attributes = AgentAttributes::try_new(
            agent_identity.id.to_owned(),
            self.remote_dir.to_path_buf(),
            agent_log_dir(&self.log_dir, &agent_identity.id),
        )
        .map_err(|e| AgentRendererError::Generic(e.to_string()))?;

        let dynamic_variables =
            self.load_dynamic_variables(&agent_type.runtime_config, user_values.clone())?;

        let (variable_tree, runtime_config) = (agent_type.variables, agent_type.runtime_config);

        // Expand user values: raw values can themselves reference other variables (e.g.
        // ${nr-env:...}, ${nr-path:...}, ${nr-vault:...}), so resolve those before using
        // the values to fill the agent type's variable tree.
        let expansion_variables = dynamic_variables
            .clone()
            .into_iter()
            .chain(agent_attributes.nr_path_variables())
            .collect();
        let expanded_user_values =
            get_expanded_user_values(variable_tree, user_values, &expansion_variables)?;

        // Join all available namespaced variables into a single lookup set of namespaced
        // variables used to template the runtime config.
        let ns_variables = expanded_user_values
            .into_iter()
            .chain(agent_attributes.nr_sub_variables())
            .chain(dynamic_variables)
            .chain(self.ac_variables.clone())
            .collect();

        let rendered_runtime_config = runtime_config.template_with(&ns_variables)?;

        RenderedAgent::try_new(agent_identity.clone(), rendered_runtime_config)
    }
}

fn get_expanded_user_values(
    variable_tree: VariableTree,
    values: YAMLConfig,
    expansion_variables: &VariableValues,
) -> Result<VariableValues, AgentTypeError> {
    // Values are expanded substituting all ${nr-env, nr-values} performing double expansions.
    // Notice that only data coming from value providers is taken into consideration (no other vars for example)
    let values_expanded = values.template_with(expansion_variables)?;

    variable_tree.resolve(values_expanded)
}

#[cfg(test)]
#[allow(missing_docs)]
pub(crate) mod tests {

    use std::collections::HashSet;

    use super::*;
    use crate::agent_control::agent_id::AgentID;
    use crate::agent_type::agent_type_id::AgentTypeID;
    use crate::agent_type::definition::AgentTypeDefinition;
    use crate::agent_type::registry::tests::MockAgentTypeRegistry;
    use crate::agent_type::runtime_config::on_host::executable::rendered as exec_rendered;
    use crate::agent_type::runtime_config::restart_policy::{
        BackoffDelay, BackoffLastRetryInterval, BackoffStrategyType, MaxRetries,
    };
    use crate::agent_type::variable::namespace::{Namespace, VariableName};
    use crate::agent_type::variable::value::VariableValue;
    use crate::values::yaml_config::YAMLConfig;
    use assert_matches::assert_matches;
    use fs::directory_manager::DirectoryManagerFs;
    use fs::file::LocalFile;
    use mockall::mock;
    use rstest::rstest;
    use tempfile::TempDir;

    mock! {
        pub AgentRenderer {}

        impl Renderer for AgentRenderer {
            fn render_agent(
                &self,
                agent_identity:&AgentIdentity,
                yaml_config: YAMLConfig,
            ) -> Result<RenderedAgent, AgentRendererError>;
        }
    }

    /// Error returned by [MockFixedValueProvider] when no fixed value is registered for a
    /// requested path.
    #[derive(Error, Debug)]
    #[error("no fixed value registered for {0}")]
    pub struct FixedValueError(String);

    mock! {
        pub FixedValueProvider {}

        impl ValueProvider for FixedValueProvider {
            type Error = FixedValueError;

            fn get_value(&self, path: &str) -> Result<String, FixedValueError>;
        }
    }

    /// Builds a [`Registry`] that resolves `${nr-env:...}` references to the given fixed values,
    /// without registering the real [`Env`](crate::value_provider::env::Env) provider and
    /// therefore without touching real process environment variables.
    pub fn env_value_registry_for_testing(
        values: HashMap<&'static str, &'static str>,
    ) -> Registry<MockFixedValueProvider> {
        let values: HashMap<String, String> = values
            .into_iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();

        let mut provider = MockFixedValueProvider::new();
        provider.expect_get_value().returning(move |path| {
            values
                .get(path)
                .cloned()
                .ok_or_else(|| FixedValueError(path.to_string()))
        });

        Registry::from(HashMap::from([(Namespace::EnvironmentVariable, provider)]))
    }

    impl AgentRenderer<MockAgentTypeRegistry> {
        pub fn new_for_testing(registry: MockAgentTypeRegistry) -> Self {
            Self {
                registry: Arc::new(registry),
                ac_variables: HashMap::new(),
                value_providers: Registry::default(),
                remote_dir: PathBuf::default(),
                log_dir: PathBuf::default(),
            }
        }
    }

    #[test]
    fn test_render_agent() {
        // Mocks
        let mut registry = MockAgentTypeRegistry::new();

        // Objects
        let agent_identity = AgentIdentity::from((
            AgentID::try_from("some-agent-id").unwrap(),
            AgentTypeID::try_from("ns/name:0.0.1").unwrap(),
        ));
        let agent_type_definition =
            AgentTypeDefinition::empty_with_metadata("ns/name:0.0.1".try_into().unwrap());
        let values = YAMLConfig::default();

        //Expectations
        registry.should_get(
            AgentTypeID::try_from("ns/name:0.0.1").unwrap(),
            &agent_type_definition,
        );

        let renderer = AgentRenderer::new_for_testing(registry);

        let rendered_agent = renderer.render_agent(&agent_identity, values).unwrap();

        assert_eq!(agent_identity, rendered_agent.agent_identity);
    }

    #[test]
    fn test_render_agent_error_on_registry() {
        //Mocks
        let mut registry = MockAgentTypeRegistry::new();

        // Objects
        let agent_identity = AgentIdentity::from((
            AgentID::try_from("some-agent-id").unwrap(),
            AgentTypeID::try_from("namespace/name:0.0.1").unwrap(),
        ));

        //Expectations
        registry.expect_get_not_found(AgentTypeID::try_from("namespace/name:0.0.1").unwrap());
        let renderer = AgentRenderer::new_for_testing(registry);

        let result = renderer.render_agent(&agent_identity, YAMLConfig::default());

        assert!(result.is_err());
        assert_eq!(
            "retrieving agent type: agent type namespace/name:0.0.1 not found",
            result.unwrap_err().to_string()
        );
    }

    #[test]
    fn test_with_constraints_k8s() {
        let agent_type =
            serde_saphyr::from_str::<AgentTypeDefinition>(K8S_AGENT_TYPE_DEFINITION).unwrap();

        assert!(matches!(
            agent_type.runtime_config.deployment,
            crate::agent_type::runtime_config::Deployment::K8s(_)
        ));
    }

    #[test]
    fn test_with_constraints_host_linux() {
        let agent_type =
            serde_saphyr::from_str::<AgentTypeDefinition>(HOST_LINUX_AGENT_TYPE_DEFINITION)
                .unwrap();

        assert!(matches!(
            agent_type.runtime_config.deployment,
            crate::agent_type::runtime_config::Deployment::Host(_)
        ));
    }

    const K8S_AGENT_TYPE_DEFINITION: &str = r#"
name: common
namespace: newrelic
version: 0.0.1
platform: kubernetes
variables:
  config:
    var:
      type: string
      required: true
deployment:
  objects:
    chart:
      apiVersion: some.api.version/v1
      kind: SomeKind
      metadata:
        name: ${nr-sub:agent_id}
        namespace: ${nr-ac:namespace}
      spec:
        other: ${nr-var:config.var}
"#;

    const HOST_LINUX_AGENT_TYPE_DEFINITION: &str = r#"
name: common
namespace: newrelic
version: 0.0.1
platform: host
operating_system: linux
variables:
  config:
    var:
      type: string
      required: true
deployment:
  executables:
    - id: my-exec
      path: /some/path
      args:
        - ${nr-var:config.var}
"#;

    fn testing_values(yaml_values: &str) -> YAMLConfig {
        serde_saphyr::from_str(yaml_values).unwrap()
    }

    /// Builds a [MockAgentTypeRegistry] that resolves the given yaml definition and an
    /// [AgentIdentity] pointing at it, ready to be used with [AgentRenderer::render_agent].
    fn registry_for_testing(yaml_definition: &str) -> (MockAgentTypeRegistry, AgentIdentity) {
        let agent_type_definition =
            serde_saphyr::from_str::<AgentTypeDefinition>(yaml_definition).unwrap();
        let agent_type_id = agent_type_definition.metadata.id.clone();
        let agent_identity = AgentIdentity::from((
            AgentID::try_from("some-agent-id").unwrap(),
            agent_type_id.clone(),
        ));

        let mut registry = MockAgentTypeRegistry::new();
        registry.should_get(agent_type_id, &agent_type_definition);

        (registry, agent_identity)
    }

    #[test]
    fn test_render_agent_with_default_and_provided_values() {
        let (registry, agent_identity) = registry_for_testing(SIMPLE_AGENT_TYPE);
        let renderer = AgentRenderer::new_for_testing(registry);
        let values = testing_values(SIMPLE_AGENT_VALUES);

        let rendered_agent = renderer.render_agent(&agent_identity, values).unwrap();
        let on_host = rendered_agent.get_onhost_config().unwrap();

        assert_eq!(
            exec_rendered::Args(vec![
                "--config_path".to_string(),
                "/some/path/config".to_string(),
                "--foo".to_string(),
                "bar".to_string(),
            ]),
            on_host.executables.first().unwrap().args.clone()
        );
    }

    /// Renders [`HASHED_AGENT_TYPE`] with a new renderer, as every run of Agent Control does, with
    /// the given `values` and environment variables, and returns the hash of the result. The agent
    /// type needs `SOME_VARIABLE`, so it is `default` unless `env_vars` gives it another value.
    fn rendered_hash(values: &str, env_vars: &[(&str, &str)]) -> ConfigHash {
        let (registry, agent_identity) = registry_for_testing(HASHED_AGENT_TYPE);
        let mut renderer = AgentRenderer::new_for_testing(registry);
        renderer.ac_variables = [("SOME_VARIABLE", "default")]
            .iter()
            .chain(env_vars)
            .map(|(name, value)| {
                (
                    VariableName::new(Namespace::EnvironmentVariable, *name),
                    VariableValue::String(value.to_string()),
                )
            })
            .collect();
        renderer
            .render_agent(&agent_identity, testing_values(values))
            .unwrap()
            .config_hash()
            .clone()
    }

    #[test]
    fn config_hash_is_the_same_on_every_render() {
        let hashes: HashSet<String> = (0..50)
            .map(|_| rendered_hash("used: a", &[]).to_string())
            .collect();

        assert_eq!(hashes.len(), 1);
    }

    #[rstest]
    #[case::same_values_and_env_vars(
        "used: a", &[],
        "used: a", &[]
    )]
    #[case::different_ignored_values(
        "used: a\nunused: a", &[],
        "used: a\nunused: b", &[]
    )]
    #[case::different_ignored_env_vars(
        "used: a", &[("IGNORED", "a")],
        "used: a", &[("IGNORED", "b")]
    )]
    fn config_hash_stays_the_same(
        #[case] values: &str,
        #[case] env_vars: &[(&str, &str)],
        #[case] other_values: &str,
        #[case] other_env_vars: &[(&str, &str)],
    ) {
        assert_eq!(
            rendered_hash(values, env_vars),
            rendered_hash(other_values, other_env_vars)
        );
    }

    #[rstest]
    #[case::different_values(
        "used: a", &[],
        "used: b", &[]
    )]
    #[case::different_env_vars(
        "used: a\nunused: a", &[("SOME_VARIABLE", "x")],
        "used: a\nunused: b", &[("SOME_VARIABLE", "y")]
    )]
    fn config_hash_changes(
        #[case] values: &str,
        #[case] env_vars: &[(&str, &str)],
        #[case] other_values: &str,
        #[case] other_env_vars: &[(&str, &str)],
    ) {
        assert_ne!(
            rendered_hash(values, env_vars),
            rendered_hash(other_values, other_env_vars)
        );
    }

    #[test]
    fn test_render_agent_error_on_required_value_missing_from_empty_values() {
        let (registry, agent_identity) = registry_for_testing(SIMPLE_AGENT_TYPE);
        let renderer = AgentRenderer::new_for_testing(registry);
        let values = YAMLConfig::default();

        let result = renderer.render_agent(&agent_identity, values);

        assert_matches!(
            result.unwrap_err(),
            AgentRendererError::AgentTypeError(AgentTypeError::ValuesNotPopulated(vars)) => {
                assert_eq!(vars, vec!["config_path".to_string()])
            }
        )
    }

    #[test]
    fn test_render_agent_error_on_required_value_missing_from_provided_values() {
        let (registry, agent_identity) = registry_for_testing(SIMPLE_AGENT_TYPE);
        let renderer = AgentRenderer::new_for_testing(registry);
        let values = testing_values(SIMPLE_AGENT_VALUES_REQUIRED_MISSING);

        let result = renderer.render_agent(&agent_identity, values);

        assert_matches!(
            result.unwrap_err(),
            AgentRendererError::AgentTypeError(AgentTypeError::ValuesNotPopulated(vars)) => {
                assert_eq!(vars, vec!["config_path".to_string()])
            }
        )
    }

    #[test]
    fn test_render_agent_type_with_backoff_config() {
        let (registry, agent_identity) = registry_for_testing(AGENT_TYPE_WITH_BACKOFF);
        let renderer = AgentRenderer::new_for_testing(registry);
        let values = testing_values(BACKOFF_VALUES_YAML);

        let rendered_agent = renderer.render_agent(&agent_identity, values).unwrap();
        let on_host_deployment = rendered_agent.get_onhost_config().unwrap();

        let backoff_strategy = &on_host_deployment
            .executables
            .first()
            .unwrap()
            .restart_policy
            .backoff_strategy;
        assert_eq!(
            BackoffStrategyType::Linear,
            backoff_strategy.backoff_type.clone()
        );
        assert_eq!(
            BackoffDelay::from_secs(10),
            backoff_strategy.backoff_delay.clone()
        );
        assert_eq!(MaxRetries::from(30), backoff_strategy.max_retries.clone());
        assert_eq!(
            BackoffLastRetryInterval::from_secs(300),
            backoff_strategy.last_retry_interval.clone()
        );
    }

    #[test]
    fn test_render_agent_type_with_backoff_config_and_string_durations() {
        let (registry, agent_identity) = registry_for_testing(AGENT_TYPE_WITH_BACKOFF);
        let renderer = AgentRenderer::new_for_testing(registry);
        let values = testing_values(BACKOFF_VALUES_STRING_DURATION);

        let rendered_agent = renderer.render_agent(&agent_identity, values).unwrap();
        let on_host_deployment = rendered_agent.get_onhost_config().unwrap();
        let backoff_strategy = &on_host_deployment
            .executables
            .first()
            .unwrap()
            .restart_policy
            .backoff_strategy;
        assert_eq!(
            BackoffStrategyType::Fixed,
            backoff_strategy.backoff_type.clone()
        );
        assert_eq!(
            BackoffDelay::from_secs((10 * 60) + 30),
            backoff_strategy.backoff_delay.clone()
        );
        assert_eq!(MaxRetries::from(30), backoff_strategy.max_retries.clone());
        assert_eq!(
            BackoffLastRetryInterval::from_secs(300),
            backoff_strategy.last_retry_interval.clone()
        );
    }

    #[test]
    fn test_invalid_values_for_backoff_config() {
        // This is testing agent-type definition and values, but it is included here because it is related to
        // test_render_agent_type_with_backoff_config.
        let agent_type = AgentTypeDefinition::build_for_testing(AGENT_TYPE_WITH_BACKOFF);

        let wrong_backoff_yamls = vec![
            WRONG_RETRIES_BACKOFF_CONFIG_YAML,
            WRONG_DELAY_BACKOFF_CONFIG_YAML,
            WRONG_INTERVAL_BACKOFF_CONFIG_YAML,
            WRONG_TYPE_BACKOFF_CONFIG_YAML,
        ];

        for yaml in wrong_backoff_yamls.into_iter() {
            let values = serde_saphyr::from_str::<YAMLConfig>(yaml).unwrap();
            assert!(agent_type.variables.clone().resolve(values).is_err())
        }
    }

    #[test]
    fn test_render_k8s_config_with_yaml_variables() {
        let (registry, agent_identity) = registry_for_testing(K8S_AGENT_TYPE_YAML_VARIABLES);
        let renderer = AgentRenderer::new_for_testing(registry);
        let values = testing_values(K8S_CONFIG_YAML_VALUES);

        let expected_spec_yaml = r#"
values:
  another_key:
    nested: nested_value ${UNTOUCHED}
    nested_list:
      - item1
      - item2
      - item3_nested: value
  empty_key:
from_sub_agent: some-agent-id
text_values: "key: value\nkey2: ${UNTOUCHED}\n\n"
collision_avoided: ${config.values}-${env:agent_id}-${UNTOUCHED}
"#;
        let expected_spec_value: serde_json::Value =
            serde_saphyr::from_str(expected_spec_yaml).unwrap();

        let rendered_agent = renderer.render_agent(&agent_identity, values).unwrap();
        let k8s = rendered_agent.get_k8s_config().unwrap();
        let cr1 = k8s.objects.get("cr1").unwrap();

        assert_eq!("group/version".to_string(), cr1.api_version);
        assert_eq!("ObjectKind".to_string(), cr1.kind);

        let spec = cr1.fields.get("spec").unwrap().clone();
        assert_eq!(expected_spec_value, spec);
    }

    #[test]
    fn test_render_with_env_variables() {
        let (registry, agent_identity) =
            registry_for_testing(K8S_AGENT_TYPE_YAML_ENVIRONMENT_VARIABLES);
        let value_providers = env_value_registry_for_testing(HashMap::from([
            ("MY_VARIABLE", "my-value"),
            ("MY_VARIABLE_2", "my-value-2"),
        ]));
        let renderer = AgentRenderer::new(
            Arc::new(registry),
            HashMap::new(),
            value_providers,
            Path::new(""),
            Path::new(""),
        );
        let values = testing_values(K8S_CONFIG_YAML_VALUES);

        let expected_spec_yaml = r#"
values:
  another_key:
    nested: nested_value ${UNTOUCHED}
    nested_list:
      - item1
      - item2
      - item3_nested: value
  empty_key:
from_sub_agent: some-agent-id
substituted: my-value
collision_avoided: ${config.values}-${env:agent_id}-${UNTOUCHED}
substituted_2: my-value-2
"#;

        let expected_spec_value: serde_json::Value =
            serde_saphyr::from_str(expected_spec_yaml).unwrap();

        let rendered_agent = renderer.render_agent(&agent_identity, values).unwrap();
        let k8s = rendered_agent.get_k8s_config().unwrap();
        let cr1 = k8s.objects.get("cr1").unwrap();

        assert_eq!("group/version".to_string(), cr1.api_version);
        assert_eq!("ObjectKind".to_string(), cr1.kind);

        let spec = cr1.fields.get("spec").unwrap().clone();
        assert_eq!(expected_spec_value, spec);
    }

    #[test]
    fn test_render_agent_double_expansion_with_env_variables() {
        let (registry, agent_identity) = registry_for_testing(K8S_AGENT_TYPE_YAML_VARIABLES);
        let value_providers = env_value_registry_for_testing(HashMap::from([
            ("DOUBLE_EXPANSION", "test"),
            ("DOUBLE_EXPANSION_2", "test-2"),
        ]));
        let renderer = AgentRenderer::new(
            Arc::new(registry),
            HashMap::new(),
            value_providers,
            Path::new(""),
            Path::new(""),
        );
        let values = testing_values(
            r#"
config:
  text_values:
    key: value
    key2: ${UNTOUCHED}
  values:
    key: ${nr-env:DOUBLE_EXPANSION}
    key-2: ${nr-env:DOUBLE_EXPANSION_2}
"#,
        );

        let rendered_agent = renderer.render_agent(&agent_identity, values).unwrap();
        let k8s = rendered_agent.get_k8s_config().unwrap();
        let spec = k8s.objects.get("cr1").unwrap().fields.get("spec").unwrap();

        let expected_values: serde_json::Value = serde_saphyr::from_str(
            r#"
key: test
key-2: test-2
"#,
        )
        .unwrap();

        assert_eq!(expected_values, spec.get("values").cloned().unwrap());
    }

    #[test]
    fn test_render_with_env_variables_not_found() {
        let (registry, agent_identity) =
            registry_for_testing(K8S_AGENT_TYPE_YAML_ENVIRONMENT_VARIABLES);
        let renderer = AgentRenderer::new_for_testing(registry);
        let values = testing_values(K8S_CONFIG_YAML_VALUES);

        // No value provider is registered, so `${nr-env:MY_VARIABLE}` and
        // `${nr-env:MY_VARIABLE_2}` in the runtime config are never resolved.
        let result = renderer.render_agent(&agent_identity, values);

        assert_matches!(
            result.unwrap_err(),
            AgentRendererError::AgentTypeError(AgentTypeError::MissingTemplateKey(_))
        );
    }

    #[test]
    fn test_render_with_env_variables_are_case_sensitive() {
        let (registry, agent_identity) = registry_for_testing(
            r#"
name: k8s_agent_type
namespace: newrelic
version: 0.0.1
platform: kubernetes
variables:
  config:
    values:
      type: yaml
      required: true
    text_values:
      type: yaml
      required: true
deployment:
  objects:
    cr1:
      apiVersion: group/version
      kind: ObjectKind
      metadata:
        name: test
        namespace: test-namespace
      substituted: ${nr-env:MY_VARIABLE}
"#,
        );
        // The template references `MY_VARIABLE` (uppercase); the provider only knows the
        // lowercase path, so value loading itself fails before templating is ever reached.
        let value_providers =
            env_value_registry_for_testing(HashMap::from([("my_variable", "my-value")]));
        let renderer = AgentRenderer::new(
            Arc::new(registry),
            HashMap::new(),
            value_providers,
            Path::new(""),
            Path::new(""),
        );
        let values = testing_values(K8S_CONFIG_YAML_VALUES);

        let result = renderer.render_agent(&agent_identity, values);

        assert_matches!(
            result.unwrap_err(),
            AgentRendererError::DynamicVariablesError(_)
        );
    }

    #[test]
    fn test_render_expand_agent_control_variables() {
        let (registry, agent_identity) = registry_for_testing(
            r#"
namespace: newrelic
name: first
version: 0.1.0
platform: host
operating_system: linux
variables: {}
deployment:
  executables:
    - id: first
      path: /opt/first
      args:
        - "${nr-ac:sa-fake-var}"
"#,
        );

        let agent_control_variables = VariableValues::from([(
            VariableName::new(Namespace::AgentControl, "sa-fake-var"),
            VariableValue::String("fake_value".to_string()),
        )]);
        let renderer = AgentRenderer::new(
            Arc::new(registry),
            agent_control_variables,
            Registry::<ValueProviderType>::default(),
            Path::new(""),
            Path::new(""),
        );
        let values = testing_values("");

        let rendered_agent = renderer.render_agent(&agent_identity, values).unwrap();
        let on_host = rendered_agent.get_onhost_config().unwrap();

        assert_eq!(
            exec_rendered::Args(vec!("fake_value".to_string())),
            on_host.executables.first().unwrap().args.clone()
        );
    }

    #[test]
    fn test_render_env_in_runtime_and_all_secrets_expand_user_values() {
        let (registry, agent_identity) = registry_for_testing(
            r#"
name: k8s_agent_type
namespace: newrelic
version: 0.0.1
platform: kubernetes
variables:
  my_yaml:
    type: yaml
    required: true
deployment:
  objects:
    cr1:
      apiVersion: group/version
      kind: ObjectKind
      metadata:
        name: test
        namespace: test-namespace
      spec:
        vault_field: ${nr-vault:V_KEY}
        env_direct: ${nr-env:ENV}
        from_sub_agent: ${nr-sub:agent_id}
        values: ${nr-var:my_yaml}
"#,
        );

        let mut vault = MockFixedValueProvider::new();
        vault
            .expect_get_value()
            .returning(|_| Ok("vault-value".to_string()));
        let mut env = MockFixedValueProvider::new();
        env.expect_get_value()
            .returning(|_| Ok("env-value".to_string()));
        let mut kubesec = MockFixedValueProvider::new();
        kubesec
            .expect_get_value()
            .returning(|_| Ok("kubesec-value".to_string()));

        let value_providers = Registry::from(HashMap::from([
            (Namespace::Vault, vault),
            (Namespace::EnvironmentVariable, env),
            (Namespace::K8sSecret, kubesec),
        ]));
        let renderer = AgentRenderer::new(
            Arc::new(registry),
            HashMap::new(),
            value_providers,
            Path::new(""),
            Path::new(""),
        );

        let values = testing_values(
            r#"
my_yaml:
  vault_field: ${nr-vault:V_KEY}
  kubesec_field: ${nr-kubesec:K_KEY}
  env_field: ${nr-env:ENV}
"#,
        );

        let expected_spec_yaml = r#"
vault_field: vault-value
env_direct: env-value
from_sub_agent: some-agent-id
values:
  vault_field: vault-value
  kubesec_field: kubesec-value
  env_field: env-value
"#;
        let expected_spec: serde_json::Value = serde_saphyr::from_str(expected_spec_yaml).unwrap();

        let rendered_agent = renderer.render_agent(&agent_identity, values).unwrap();
        let k8s = rendered_agent.get_k8s_config().unwrap();
        let spec = k8s.objects.get("cr1").unwrap().fields.get("spec").unwrap();
        assert_eq!(&expected_spec, spec);
    }

    #[test]
    fn test_render_expand_user_values_with_nr_path_agent_dir() {
        let (registry, agent_identity) = registry_for_testing(
            r#"
name: first
namespace: newrelic
version: 0.1.0
platform: host
operating_system: linux
variables:
  config:
    type: string
    required: true
  extra_configs:
    type: string_map
    required: true
deployment:
  filesystem:
    extra_configs:
      kind: dir_content_from_map
      source: ${nr-var:extra_configs}
    config.toml:
      kind: file
      text: ${nr-var:config}
  executables:
    - id: first
      path: /opt/first
      args:
        - --config
        - ${nr-sub:filesystem_agent_dir}/config.toml
"#,
        );

        // A real temp dir gives an absolute, platform-native remote dir, needed so the
        // filesystem entries can actually be written and read back below.
        let tmp_dir = TempDir::new().unwrap();
        let remote_dir = tmp_dir.path().to_path_buf();
        let renderer = AgentRenderer::new(
            Arc::new(registry),
            HashMap::new(),
            Registry::<ValueProviderType>::default(),
            &remote_dir,
            Path::new(""),
        );

        let values = testing_values(
            r#"
config: |
  extra = ${nr-path:agent_dir}/extra_configs/extra.txt

extra_configs:
  extra.txt: |
    SOME CONTENT
"#,
        );

        let effective_agent = renderer.render_agent(&agent_identity, values).unwrap();
        let on_host = effective_agent.get_onhost_config().unwrap();

        // `nr-path:agent_dir` is resolved while expanding user values, so it must show up
        // already substituted in the written file contents.
        on_host
            .filesystem
            .write(&LocalFile, &DirectoryManagerFs)
            .unwrap();

        // Only `${nr-path:agent_dir}` is substituted with a native path; the rest of the
        // template (`/extra_configs/extra.txt`) is literal text, not a path join, so it keeps
        // its forward slashes on every platform. This is not an issue because there are specific
        // agent types for each platform.
        let expected_agent_dir = remote_dir.join("filesystem").join("some-agent-id");
        let config_content =
            std::fs::read_to_string(expected_agent_dir.join("config.toml")).unwrap();
        assert_eq!(
            format!(
                "extra = {}/extra_configs/extra.txt\n",
                expected_agent_dir.to_string_lossy()
            ),
            config_content
        );

        let extra_content =
            std::fs::read_to_string(expected_agent_dir.join("extra_configs").join("extra.txt"))
                .unwrap();
        assert_eq!("SOME CONTENT\n", extra_content);
    }

    // Agent Type and Values definitions

    const SIMPLE_AGENT_TYPE: &str = r#"
namespace: newrelic
name: first
version: 0.1.0
platform: host
operating_system: linux
variables:
  config_path:
    type: string
    required: true
  config_argument:
    type: string
    required: false
    default: bar
deployment:
  executables:
    - id: first
      path: /opt/first
      args:
        - --config_path
        - ${nr-var:config_path}
        - --foo
        - ${nr-var:config_argument}
    - id: second
      path: /opt/second
      args:
      - --config_path
      - ${nr-var:config_path}
      - --foo
      - ${nr-var:config_argument}
"#;

    const SIMPLE_AGENT_VALUES: &str = r#"
config_path: /some/path/config
"#;

    const SIMPLE_AGENT_VALUES_REQUIRED_MISSING: &str = r#"
config_argument: value
"#;

    const AGENT_TYPE_WITH_BACKOFF: &str = r#"
name: nrdot
namespace: newrelic
version: 0.1.0
platform: host
operating_system: linux
variables:
  backoff:
    delay:
      type: string
      required: false
      default: 1s
    retries:
      type: number
      required: false
      default: 3
    interval:
      type: string
      required: false
      default: 30s
    type:
      type: string
      required: true
deployment:
  executables:
    - id: otelcol
      path: /just-an-example
      args:
      - -c
      - some-arg
      restart_policy:
        backoff_strategy:
          type: ${nr-var:backoff.type}
          backoff_delay: ${nr-var:backoff.delay}
          max_retries: ${nr-var:backoff.retries}
          last_retry_interval: ${nr-var:backoff.interval}
"#;

    const BACKOFF_VALUES_YAML: &str = r#"
backoff:
  delay: 10s
  retries: 30
  interval: 300s
  type: linear
"#;

    const BACKOFF_VALUES_STRING_DURATION: &str = r#"
backoff:
  delay: 10m + 30s
  retries: 30
  interval: 5m
  type: fixed
"#;

    const WRONG_RETRIES_BACKOFF_CONFIG_YAML: &str = r#"
backoff:
  delay: 10
  retries: -30
  interval: 300
  type: linear
"#;

    const WRONG_DELAY_BACKOFF_CONFIG_YAML: &str = r#"
backoff:
  delay: -10
  retries: 30
  interval: 300
  type: linear
"#;
    const WRONG_INTERVAL_BACKOFF_CONFIG_YAML: &str = r#"
backoff:
  delay: 10
  retries: 30
  interval: -300
  type: linear
"#;

    const WRONG_TYPE_BACKOFF_CONFIG_YAML: &str = r#"
backoff:
  delay: 10
  retries: 30
  interval: -300
  type: fafafa
"#;

    const HASHED_AGENT_TYPE: &str = r#"
namespace: newrelic
name: hashed
version: 0.1.0
platform: host
operating_system: linux
variables:
  used:
    type: string
    required: true
  unused:
    type: string
    required: false
    default: none
deployment:
  filesystem:
    some.yaml:
      kind: file
      text: other
  executables:
    - id: first
      path: /opt/first
      args:
        - ${nr-var:used}
      env:
        FIRST: ${nr-var:used}-1
        SECOND: ${nr-var:used}-2
        THIRD: ${nr-var:used}-3
        env_field: "${nr-env:SOME_VARIABLE}"
"#;

    const K8S_AGENT_TYPE_YAML_VARIABLES: &str = r#"
name: k8s_agent_type
namespace: newrelic
version: 0.0.1
platform: kubernetes
variables:
  config:
    values:
      type: yaml
      required: true
    text_values:
      type: yaml
      required: true
deployment:
  objects:
    cr1:
      apiVersion: group/version
      kind: ObjectKind
      metadata:
        name: test
        namespace: test-namespace
      spec:
        values: ${nr-var:config.values}
        from_sub_agent: ${nr-sub:agent_id}
        text_values: |
          ${nr-var:config.text_values}
        collision_avoided: ${config.values}-${env:agent_id}-${UNTOUCHED}
"#;

    const K8S_AGENT_TYPE_YAML_ENVIRONMENT_VARIABLES: &str = r#"
name: k8s_agent_type
namespace: newrelic
version: 0.0.1
platform: kubernetes
variables:
  config:
    values:
      type: yaml
      required: true
    text_values:
      type: yaml
      required: true
deployment:
  objects:
    cr1:
      apiVersion: group/version
      kind: ObjectKind
      metadata:
        name: test
        namespace: test-namespace
      spec:
        values: ${nr-var:config.values}
        from_sub_agent: ${nr-sub:agent_id}
        substituted: ${nr-env:MY_VARIABLE}
        collision_avoided: ${config.values}-${env:agent_id}-${UNTOUCHED}
        substituted_2: ${nr-env:MY_VARIABLE_2}
"#;

    const K8S_CONFIG_YAML_VALUES: &str = r#"
config:
  text_values:
    key: value
    key2: ${UNTOUCHED}
  values:
    another_key:
      nested: nested_value ${UNTOUCHED}
      nested_list:
        - item1
        - item2
        - item3_nested: value
    empty_key:"#;
}
