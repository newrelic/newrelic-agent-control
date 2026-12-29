//! Configuration types for Agent Control: the full [`AgentControlConfig`], its remotely-mutable
//! [`AgentControlDynamicConfig`], OCI/self-update/package settings and Kubernetes-specific options.

use super::agent_id::AgentID;
use super::http_server::config::ServerConfig;
use super::uptime_report::UptimeReportConfig;
use crate::agent_control::defaults::{
    AC_OCI_AGENT_TYPES_DEFAULT_REPOSITORY, AC_OCI_AGENT_TYPES_PUBLIC_KEY_URL,
    AC_OCI_DEFAULT_REGISTRY, AC_OCI_PACKAGE_DEFAULT_REPOSITORY, AC_OCI_PACKAGE_PUBLIC_KEY_URL,
};
use crate::agent_control::health_checker::AgentControlHealthCheckerConfig;
use crate::agent_type::runtime_config::on_host::package::rendered::{Repository, Version};
use crate::http::config::ProxyConfig;
use crate::instrumentation::config::logs::config::LoggingConfig;
use crate::opamp::auth::config::AuthConfig;
use crate::opamp::client_builder::PollInterval;
use crate::opamp::remote_config::OpampRemoteConfig;
use crate::opamp::remote_config::validators::signature::validator::SignatureValidatorConfig;
use crate::utils::retry::BackoffPolicy;
use crate::utils::sensitive_string::SensitiveString;
use crate::value_provider::ValueProvidersConfig;
use crate::values::yaml_config::YAMLConfig;
use crate::{
    agent_type::agent_type_id::AgentTypeID, instrumentation::config::InstrumentationConfig,
};
use duration_str::deserialize_duration;
use http::HeaderMap;
use kube::api::TypeMeta;
use oci_client::secrets::RegistryAuth;
use serde::{Deserialize, Deserializer, Serialize, de};
use std::collections::HashMap;
use std::fmt::Display;
use std::num::NonZeroUsize;
use std::str::FromStr;
use std::time::Duration;
use thiserror::Error;
use tracing::{info, warn};
use url::Url;
use wrapper_with_default::WrapperWithDefault;

/// AgentControlConfig represents the configuration for the agent control.
#[derive(Debug, Default, PartialEq, Clone)]
pub struct AgentControlConfig {
    /// Logging configuration.
    pub log: LoggingConfig,

    /// Identifier of the host running Agent Control.
    pub host_id: String,

    /// this is the only part of the config that can be changed with opamp.
    pub dynamic: AgentControlDynamicConfig,

    /// fleet_control contains the OpAMP client configuration
    pub fleet_control: Option<OpAMPClientConfig>,

    /// kubernetes-specific settings
    pub k8s: Option<K8sConfig>,

    /// Local status HTTP server configuration.
    pub server: ServerConfig,

    /// Proxy configuration for outbound connections.
    pub proxy: ProxyConfig,

    /// Self-instrumentation (telemetry about Agent Control itself) configuration.
    pub self_instrumentation: InstrumentationConfig,

    /// Uptime report configuration.
    pub uptime_report: UptimeReportConfig,

    /// Health-checker configuration.
    pub health_check: AgentControlHealthCheckerConfig,

    /// Configuration for every value provider that the current AgentControl instance should be able to access.
    /// `secrets_providers` is accepted as a legacy alias for backward compatibility.
    pub value_providers: Option<ValueProvidersConfig>,

    /// Contains the configuration related to host agent packages
    pub agent_packages: PackagesConfig,

    /// Contains configuration for on-host self-update mechanism
    pub self_update: SelfUpdateConfig,

    /// Oci configuration (used for AC and agents packages)
    pub oci: OciConfig,

    /// Configuration for the agent type registry remote source.
    /// Reuses the global `oci` registry/auth; see [AgentTypeConfig].
    pub agent_types: AgentTypeConfig,
}

impl<'de> Deserialize<'de> for AgentControlConfig {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        // Intermediate type with the dynamic fields inline instead of `flatten`, which would hide
        // the unknown keys from `serde_ignored`. Keep it in sync with the fields of the config.
        #[derive(Deserialize)]
        struct IntermediateAgentControlConfig {
            #[serde(default)]
            log: LoggingConfig,
            #[serde(default)]
            host_id: String,
            // Dynamic config fields
            agents: SubAgentsMap,
            #[serde(default, deserialize_with = "deserialize_version")]
            version: Option<Version>,
            #[serde(default, deserialize_with = "deserialize_chart_version")]
            chart_version: Option<String>,
            #[serde(default, deserialize_with = "deserialize_chart_version")]
            cd_chart_version: Option<String>,
            fleet_control: Option<OpAMPClientConfig>,
            #[serde(default)]
            k8s: Option<K8sConfig>,
            #[serde(default)]
            server: ServerConfig,
            #[serde(default)]
            proxy: ProxyConfig,
            #[serde(default)]
            self_instrumentation: InstrumentationConfig,
            #[serde(default)]
            uptime_report: UptimeReportConfig,
            #[serde(default)]
            health_check: AgentControlHealthCheckerConfig,
            #[serde(default, alias = "secrets_providers")]
            value_providers: Option<ValueProvidersConfig>,
            #[serde(default)]
            agent_packages: PackagesConfig,
            #[serde(default)]
            self_update: SelfUpdateConfig,
            #[serde(default)]
            oci: OciConfig,
            #[serde(default)]
            agent_types: AgentTypeConfig,
        }

        let config = IntermediateAgentControlConfig::deserialize(deserializer)?;

        Ok(AgentControlConfig {
            log: config.log,
            host_id: config.host_id,
            dynamic: AgentControlDynamicConfig {
                agents: config.agents,
                version: config.version,
                chart_version: config.chart_version,
                cd_chart_version: config.cd_chart_version,
            },
            fleet_control: config.fleet_control,
            k8s: config.k8s,
            server: config.server,
            proxy: config.proxy,
            self_instrumentation: config.self_instrumentation,
            uptime_report: config.uptime_report,
            health_check: config.health_check,
            value_providers: config.value_providers,
            agent_packages: config.agent_packages,
            self_update: config.self_update,
            oci: config.oci,
            agent_types: config.agent_types,
        })
    }
}

/// Configuration for the on-host self-update mechanism.
#[derive(Debug, Default, Deserialize, PartialEq, Clone)]
#[serde(default)]
pub struct SelfUpdateConfig {
    /// Indicates whether the self remote update mechanism is enabled or not
    pub enabled: SelfUpdateConfigEnabled,
    /// Indicates whether package signature verification is enabled or not
    pub signature_verification_enabled: SignatureVerificationEnabled,
    /// Package configuration for the self-update mechanism in on-host environments
    pub package: AgentControlPackage,
    /// how many failures we retry within a single self-update attempt, and the backoff between them
    pub download_retry: DownloadRetryConfig,
    /// When an upgrade to a given version fails, how long we wait before re-trying it (and how
    /// many consecutive failures before we escalate to a louder "capped" report). The upgrade is
    /// re-attempted indefinitely at `max_delay`, so a transient registry outage recovers on its
    /// own once it clears.
    pub upgrade_backoff: UpgradeBackoffConfig,
}

impl SelfUpdateConfig {
    /// Whether the self remote update mechanism is enabled.
    pub fn enabled(&self) -> bool {
        self.enabled.0
    }

    /// Heartbeat interval for re-driving a pending self-update (see
    /// [`crate::agent_control::version_updater::updater::VersionUpdater::retry`]). Reuses the
    /// upgrade backoff base delay
    pub fn retry_heartbeat(&self) -> Duration {
        self.upgrade_backoff
            .base_delay
            .0
            .max(Duration::from_secs(1))
    }
}

const DEFAULT_SELF_UPDATE_CONFIG_ENABLED: bool = true;
/// Whether the self-update mechanism is enabled.
#[derive(Debug, Deserialize, Clone, Copy, PartialEq, WrapperWithDefault)]
#[wrapper_default_value(DEFAULT_SELF_UPDATE_CONFIG_ENABLED)]
pub struct SelfUpdateConfigEnabled(bool);

const DEFAULT_DOWNLOAD_MAX_ATTEMPTS: usize = 3;
const DEFAULT_DOWNLOAD_BASE_DELAY: Duration = Duration::from_secs(1);
const DEFAULT_DOWNLOAD_MAX_DELAY: Duration = Duration::from_secs(30);
const DEFAULT_DOWNLOAD_JITTER: bool = true;

/// Maximum number of download attempts within a single self-update attempt (must be non-zero).
#[derive(Debug, Deserialize, Clone, Copy, PartialEq, WrapperWithDefault)]
#[wrapper_default_value(DEFAULT_DOWNLOAD_MAX_ATTEMPTS)]
pub struct DownloadMaxAttempts(#[serde(deserialize_with = "deserialize_non_zero_usize")] usize);

/// Base delay between download retries.
#[derive(Debug, Deserialize, Clone, Copy, PartialEq, WrapperWithDefault)]
#[wrapper_default_value(DEFAULT_DOWNLOAD_BASE_DELAY)]
pub struct DownloadBaseDelay(#[serde(deserialize_with = "deserialize_duration")] Duration);

/// Maximum delay between download retries.
#[derive(Debug, Deserialize, Clone, Copy, PartialEq, WrapperWithDefault)]
#[wrapper_default_value(DEFAULT_DOWNLOAD_MAX_DELAY)]
pub struct DownloadMaxDelay(#[serde(deserialize_with = "deserialize_duration")] Duration);

/// Whether jitter is applied to download retry delays.
#[derive(Debug, Deserialize, Clone, Copy, PartialEq, WrapperWithDefault)]
#[wrapper_default_value(DEFAULT_DOWNLOAD_JITTER)]
pub struct DownloadJitter(bool);

/// Retry/backoff configuration for self-update downloads.
#[derive(Debug, Default, Deserialize, Clone, PartialEq)]
#[serde(default)]
pub struct DownloadRetryConfig {
    /// Maximum number of download attempts.
    pub max_attempts: DownloadMaxAttempts,
    /// Base delay between retries.
    pub base_delay: DownloadBaseDelay,
    /// Maximum delay between retries.
    pub max_delay: DownloadMaxDelay,
    /// Whether jitter is applied to retry delays.
    pub jitter: DownloadJitter,
}

impl From<&DownloadRetryConfig> for BackoffPolicy {
    fn from(c: &DownloadRetryConfig) -> Self {
        BackoffPolicy {
            max_attempts: NonZeroUsize::new(c.max_attempts.0)
                .expect("download max_attempts is validated non-zero at deserialization"),
            base_delay: c.base_delay.0,
            max_delay: c.max_delay.0,
            jitter: c.jitter.0,
        }
    }
}

const DEFAULT_UPGRADE_MAX_FAILURES: u32 = 5;
const DEFAULT_UPGRADE_BASE_DELAY: Duration = Duration::from_secs(30);
const DEFAULT_UPGRADE_MAX_DELAY: Duration = Duration::from_secs(600);
const DEFAULT_UPGRADE_JITTER: bool = true;

/// Number of consecutive failed upgrades before escalating to a louder "capped" report (non-zero).
#[derive(Debug, Deserialize, Clone, Copy, PartialEq, WrapperWithDefault)]
#[wrapper_default_value(DEFAULT_UPGRADE_MAX_FAILURES)]
pub struct UpgradeMaxConsecutiveFailures(
    #[serde(deserialize_with = "deserialize_non_zero_u32")] u32,
);

/// Base delay between upgrade retries.
#[derive(Debug, Deserialize, Clone, Copy, PartialEq, WrapperWithDefault)]
#[wrapper_default_value(DEFAULT_UPGRADE_BASE_DELAY)]
pub struct UpgradeBaseDelay(#[serde(deserialize_with = "deserialize_duration")] Duration);

/// Maximum delay between upgrade retries.
#[derive(Debug, Deserialize, Clone, Copy, PartialEq, WrapperWithDefault)]
#[wrapper_default_value(DEFAULT_UPGRADE_MAX_DELAY)]
pub struct UpgradeMaxDelay(#[serde(deserialize_with = "deserialize_duration")] Duration);

/// Whether jitter is applied to upgrade retry delays.
#[derive(Debug, Deserialize, Clone, Copy, PartialEq, WrapperWithDefault)]
#[wrapper_default_value(DEFAULT_UPGRADE_JITTER)]
pub struct UpgradeJitter(bool);

/// Backoff configuration for re-attempting a failed Agent Control upgrade.
#[derive(Debug, Default, Deserialize, Clone, PartialEq)]
#[serde(default)]
pub struct UpgradeBackoffConfig {
    /// Consecutive failures before escalating the report.
    pub max_consecutive_failures: UpgradeMaxConsecutiveFailures,
    /// Base delay between retries.
    pub base_delay: UpgradeBaseDelay,
    /// Maximum delay between retries.
    pub max_delay: UpgradeMaxDelay,
    /// Whether jitter is applied to retry delays.
    pub jitter: UpgradeJitter,
}

/// Deserializes a `u32` rejecting `0`, so retry/backoff attempt counts are guaranteed `>= 1`
/// (a [`NonZeroUsize`] downstream) at the config boundary rather than silently coerced later.
fn deserialize_non_zero_u32<'de, D>(deserializer: D) -> Result<u32, D::Error>
where
    D: Deserializer<'de>,
{
    use serde::de::Error;
    match u32::deserialize(deserializer)? {
        0 => Err(Error::custom("must be greater than zero")),
        v => Ok(v),
    }
}

/// Deserializes a `usize` rejecting `0`. See [`deserialize_non_zero_u32`].
fn deserialize_non_zero_usize<'de, D>(deserializer: D) -> Result<usize, D::Error>
where
    D: Deserializer<'de>,
{
    use serde::de::Error;
    match usize::deserialize(deserializer)? {
        0 => Err(Error::custom("must be greater than zero")),
        v => Ok(v),
    }
}

impl From<&UpgradeBackoffConfig> for BackoffPolicy {
    fn from(c: &UpgradeBackoffConfig) -> Self {
        BackoffPolicy {
            max_attempts: NonZeroUsize::new(c.max_consecutive_failures.0 as usize)
                .expect("max_consecutive_failures is validated non-zero at deserialization"),
            base_delay: c.base_delay.0,
            max_delay: c.max_delay.0,
            jitter: c.jitter.0,
        }
    }
}

/// Configuration related to host agent packages.
#[derive(Debug, Default, Deserialize, PartialEq, Clone)]
pub struct PackagesConfig {
    /// Indicates whether package signature verification is enabled or not
    pub signature_verification_enabled: SignatureVerificationEnabled,
}

/// OCI registry configuration shared by Agent Control and agent package pulls.
#[derive(Debug, Default, Deserialize, Clone, PartialEq)]
pub struct OciConfig {
    /// Registry host (defaults to the public registry).
    #[serde(default)]
    pub registry: Registry,
    /// Optional registry authentication.
    pub auth: Option<OciAuth>,
}

/// Error returned when a [`Registry`] string is invalid.
#[derive(thiserror::Error, Debug)]
#[error("{0}")]
pub struct InvalidRegistry(String);

/// OCI registry host (a URL or hostname).
#[derive(Debug, Deserialize, Serialize, Clone, PartialEq)]
pub struct Registry(String);

impl Default for Registry {
    fn default() -> Self {
        Registry(AC_OCI_DEFAULT_REGISTRY.to_string())
    }
}

impl Display for Registry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

impl FromStr for Registry {
    type Err = InvalidRegistry;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        if s.is_empty() {
            return Err(InvalidRegistry("registry cannot be empty".to_string()));
        }

        // Note: we are not validating the registry string since it can be a url or just a hostname, and the rules for both are quite complex.
        Ok(Registry(s.to_string()))
    }
}

/// Authentication method for an OCI registry.
#[derive(Debug, Clone, PartialEq)]
pub enum OciAuth {
    /// HTTP basic authentication.
    Basic(BasicAuth),
    /// Bearer-token authentication.
    Bearer(BearerAuth),
}

impl<'de> Deserialize<'de> for OciAuth {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct OciAuthRaw {
            basic: Option<BasicAuth>,
            bearer: Option<BearerAuth>,
        }
        let raw = OciAuthRaw::deserialize(deserializer)?;
        match (raw.basic, raw.bearer) {
            (Some(_), Some(_)) => Err(serde::de::Error::custom(
                "oci.auth: cannot specify both 'basic' and 'bearer' authentication",
            )),
            (Some(basic), None) => Ok(OciAuth::Basic(basic)),
            (None, Some(bearer)) => Ok(OciAuth::Bearer(bearer)),
            (None, None) => Err(serde::de::Error::custom(
                "oci.auth: must specify either 'basic' or 'bearer'",
            )),
        }
    }
}

/// Username/password credentials for basic OCI authentication.
#[derive(Debug, Deserialize, Default, Clone, PartialEq)]
pub struct BasicAuth {
    /// Registry username.
    pub username: String,
    /// Registry password.
    pub password: SensitiveString,
}

/// Bearer-token credentials for OCI authentication.
#[derive(Debug, Deserialize, Default, Clone, PartialEq)]
pub struct BearerAuth {
    /// Bearer token.
    pub token: SensitiveString,
}

impl From<&OciAuth> for RegistryAuth {
    fn from(auth: &OciAuth) -> Self {
        match auth {
            OciAuth::Bearer(bearer) => {
                RegistryAuth::Bearer(bearer.token.expose_secret().to_string())
            }
            OciAuth::Basic(basic) => RegistryAuth::Basic(
                basic.username.clone(),
                basic.password.expose_secret().to_string(),
            ),
        }
    }
}

const DEFAULT_SIGNATURE_VERIFICATION_ENABLED: bool = true;
/// Whether package/agent-type signature verification is enabled (defaults to `true`).
#[derive(Debug, Deserialize, Clone, Copy, PartialEq, WrapperWithDefault)]
#[wrapper_default_value(DEFAULT_SIGNATURE_VERIFICATION_ENABLED)]
pub struct SignatureVerificationEnabled(bool);

/// Configuration for the agent type registry's remote source(s).
#[derive(Debug, Default, Deserialize, PartialEq, Clone)]
#[serde(default)]
pub struct AgentTypeConfig {
    /// The default (New Relic) remote source for agent types.
    pub default_remote: DefaultAgentTypeRemote,
}

/// The default remote agent type source.
///
/// It reuses the global `oci.registry`/`oci.auth` (see [OciConfig]); it does not carry its own
/// registry or auth. It only specifies the repository to pull agent types from, whether to
/// verify their signature, and the signing key.
#[derive(Debug, Deserialize, PartialEq, Clone)]
#[serde(default)]
pub struct DefaultAgentTypeRemote {
    /// Repository (within the global OCI registry) holding the agent type definitions
    pub repository: Repository,
    /// Indicates whether agent type signature verification is enabled or not
    pub signature_verification_enabled: SignatureVerificationEnabled,
    /// Public key url (jwks) used to verify agent type signatures
    pub public_key_url: Url,
}

impl Default for DefaultAgentTypeRemote {
    fn default() -> Self {
        DefaultAgentTypeRemote {
            repository: Repository::from_str(AC_OCI_AGENT_TYPES_DEFAULT_REPOSITORY)
                .expect("valid default agent types repository"),
            signature_verification_enabled: SignatureVerificationEnabled::default(),
            public_key_url: Url::parse(AC_OCI_AGENT_TYPES_PUBLIC_KEY_URL)
                .expect("valid default agent types public key url"),
        }
    }
}

/// Renders a path without the `?` segments `serde_ignored` adds for `Option` values,
/// so it matches the keys as written in the config.
fn clean_path(path: &serde_ignored::Path) -> String {
    use serde_ignored::Path;

    fn collect(path: &Path, segments: &mut Vec<String>) {
        match path {
            Path::Root => {}
            Path::Seq { parent, index } => {
                collect(parent, segments);
                segments.push(index.to_string());
            }
            Path::Map { parent, key } => {
                collect(parent, segments);
                segments.push(key.clone());
            }
            Path::Some { parent }
            | Path::NewtypeStruct { parent }
            | Path::NewtypeVariant { parent } => collect(parent, segments),
        }
    }

    let mut segments = Vec::new();
    collect(path, &mut segments);
    segments.join(".")
}

/// Returns the paths of the fields in `value` that `T` ignores when deserializing.
/// Best effort: if the probe deserialization fails, only the paths found so far are returned.
fn ignored_fields<T: de::DeserializeOwned>(value: &YAMLConfig) -> Vec<String> {
    let mut ignored = Vec::new();
    if let Ok(json) = serde_json::to_value(value) {
        let _ = serde_ignored::deserialize::<_, _, T>(json, |path| ignored.push(clean_path(&path)));
    }
    ignored
}

/// Like [ignored_fields] for [AgentControlConfig], sorted and without duplicates.
fn ignored_local_config_fields(value: &YAMLConfig) -> Vec<String> {
    let mut ignored = ignored_fields::<AgentControlConfig>(value);
    ignored.sort();
    ignored.dedup();
    ignored
}

/// Logs a warning for every field of `value` ignored by the full [AgentControlConfig] schema.
pub fn warn_ignored_config_fields(value: &YAMLConfig, config_name: &str) {
    warn_ignored(ignored_local_config_fields(value), config_name);
}

fn warn_ignored(ignored: Vec<String>, config_name: &str) {
    for path in ignored {
        warn!(field = %path, config = config_name, "Unexpected field will be ignored");
    }
}

impl TryFrom<YAMLConfig> for AgentControlConfig {
    type Error = AgentControlConfigError;

    fn try_from(value: YAMLConfig) -> Result<Self, Self::Error> {
        let value_string = serde_saphyr::to_string(&value)
            .map_err(|e| AgentControlConfigError(format!("converting config: {e}")))?;
        serde_saphyr::from_str(&value_string)
            .map_err(|e| AgentControlConfigError(format!("deserializing config: {e}")))
    }
}

/// Error produced while parsing or merging Agent Control configuration.
#[derive(Error, Debug)]
#[error("{0}")]
pub struct AgentControlConfigError(
    /// Human-readable error description.
    pub String,
);

/// Map of sub-agent identifiers to their configuration.
pub type SubAgentsMap = HashMap<AgentID, SubAgentConfig>;

/// Key for the agents section in the configuration.
/// There is an special merge behavior for this key when processing remote configs.
const AGENTS_KEY: &str = "agents";

/// AgentControlDynamicConfig represents the dynamic part of the agentControl config.
/// The dynamic configuration can be changed remotely.
#[derive(Debug, Deserialize, Serialize, Default, PartialEq, Clone)]
pub struct AgentControlDynamicConfig {
    /// Sub-agents to supervise, keyed by their identifier.
    pub agents: SubAgentsMap,
    /// version represent the AC version that needs to be executed.
    #[serde(
        skip_serializing_if = "Option::is_none",
        default,
        deserialize_with = "deserialize_version"
    )]
    pub version: Option<Version>,
    /// chart_version represent the AC chart version that needs to be executed.
    #[serde(
        skip_serializing_if = "Option::is_none",
        default,
        deserialize_with = "deserialize_chart_version"
    )]
    pub chart_version: Option<String>,
    /// cd_chart_version represent the agent control cd chart version that needs to be executed.
    #[serde(
        skip_serializing_if = "Option::is_none",
        default,
        deserialize_with = "deserialize_chart_version"
    )]
    pub cd_chart_version: Option<String>,
}

/// This implementation reads all configuration entries whose keys start with
/// [AGENT_CONFIG_PREFIX](crate::opamp::remote_config::AGENT_CONFIG_PREFIX) and produces
/// a single dynamic config:
/// - Merges top-level YAML keys across configs, erroring on duplicate non-`agents` keys.
/// - Applies special merge semantics for the `agents` key: combines agent maps and errors
///   on duplicate agent IDs.
/// - Preserves optional version fields like `chart_version` and `cd_chart_version`, failing
///   if multiple different configs define the same version key.
///
/// # Example
///
/// ```json
/// // Input (OpAMP config map):
/// {
///   "agentConfig-config1": "{\"agents\": {\"agent-a\": {\"agent_type\": \"foo/bar:0.0.1\"}}}",
///   "agentConfig-config2": "{\"agents\": {\"agent-b\": {\"agent_type\": \"foo/bar:0.0.1\"}}}"
/// }
///
/// // Resulting dynamic config:
/// {
///   "agents": {
///     "agent-a": {"agent_type": "foo/bar:0.0.1"},
///     "agent-b": {"agent_type": "foo/bar:0.0.1"}
///   }
/// }
/// ```
impl TryFrom<&OpampRemoteConfig> for AgentControlDynamicConfig {
    type Error = AgentControlConfigError;
    fn try_from(value: &OpampRemoteConfig) -> Result<Self, Self::Error> {
        let mut merged_agents = SubAgentsMap::new();
        let mut remaining_config = YAMLConfig::try_from(&AgentControlDynamicConfig::default())
            .map_err(|err| {
                AgentControlConfigError(format!("initializing default config: {}", err))
            })?;

        for (config_name, config_content) in value.agent_configs_iter() {
            let mut yaml_configuration =
                config_content
                    .as_str()
                    .parse::<YAMLConfig>()
                    .map_err(|err| {
                        AgentControlConfigError(format!(
                            "invalid config '{}': {}",
                            config_name, err
                        ))
                    })?;

            if let Some(agents_value) = yaml_configuration.remove_key(AGENTS_KEY) {
                merged_agents = try_append_agents(merged_agents, agents_value).map_err(|err| {
                    AgentControlConfigError(format!(
                        "appending agents from config '{}': {}",
                        config_name, err
                    ))
                })?;
            }

            remaining_config = YAMLConfig::try_append(remaining_config.clone(), yaml_configuration)
                .map_err(|err| AgentControlConfigError(format!("appending config: {err}")))?;
        }

        let remaining_config_appended = AgentControlDynamicConfig::try_from(remaining_config)
            .map_err(|err| AgentControlConfigError(format!("encoding config: {}", err)))?;

        Ok(AgentControlDynamicConfig {
            agents: merged_agents,
            ..remaining_config_appended
        })
    }
}

/// Tries to append agents from a YAML value into the agents map, erroring on duplicates.
fn try_append_agents(
    merged_agents: SubAgentsMap,
    agents_value: serde_json::Value,
) -> Result<SubAgentsMap, AgentControlConfigError> {
    let mut ignored = Vec::new();
    let sub_agents_map: SubAgentsMap = serde_ignored::deserialize(agents_value, |path| {
        ignored.push(format!("{AGENTS_KEY}.{}", clean_path(&path)))
    })
    .map_err(|err| AgentControlConfigError(format!("invalid agents: {}", err)))?;
    warn_ignored(ignored, "Agent Control dynamic config");

    let mut merged_agents = merged_agents;

    for (agent_id, agent_config) in sub_agents_map {
        if merged_agents
            .insert(agent_id.clone(), agent_config)
            .is_some()
        {
            return Err(AgentControlConfigError(format!(
                "duplicated agent: {}",
                agent_id
            )));
        }
    }

    Ok(merged_agents)
}

impl TryFrom<YAMLConfig> for AgentControlDynamicConfig {
    type Error = AgentControlConfigError;

    fn try_from(value: YAMLConfig) -> Result<Self, Self::Error> {
        warn_ignored(
            ignored_fields::<Self>(&value),
            "Agent Control dynamic config",
        );
        let value_string = serde_saphyr::to_string(&value)
            .map_err(|e| AgentControlConfigError(format!("deserializing: {e}")))?;
        serde_saphyr::from_str(&value_string)
            .map_err(|e| AgentControlConfigError(format!("serializing: {e}")))
    }
}

fn deserialize_version<'de, D>(deserializer: D) -> Result<Option<Version>, D::Error>
where
    D: Deserializer<'de>,
{
    let s: Option<String> = Option::deserialize(deserializer)?;
    match s.as_deref() {
        None | Some("") => Ok(None),
        Some(v) => Version::from_str(v)
            .map(Some)
            .map_err(|e| de::Error::custom(e.to_string())),
    }
}

fn deserialize_chart_version<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    let s: Option<String> = Option::deserialize(deserializer)?;
    match s.as_deref() {
        None | Some("") => Ok(None),
        Some(v) => Ok(Some(v.to_string())),
    }
}

/// Return elements of the first map not existing in the second map.
pub fn sub_agents_difference<'a>(
    old_sub_agents: &'a SubAgentsMap,
    new_sub_agents: &'a SubAgentsMap,
) -> impl Iterator<Item = (&'a AgentID, &'a SubAgentConfig)> {
    old_sub_agents
        .iter()
        .filter(|(agent_id, _)| !new_sub_agents.contains_key(agent_id))
}

/// Configuration of a single sub-agent.
#[derive(Debug, Deserialize, Serialize, PartialEq, Clone)]
pub struct SubAgentConfig {
    /// The agent type identifier this sub-agent is an instance of.
    #[serde(serialize_with = "AgentTypeID::serialize_fqn")]
    #[serde(deserialize_with = "AgentTypeID::deserialize_fqn")]
    pub agent_type: AgentTypeID,
}

/// Reference to a Kubernetes Secret holding authentication credentials.
#[derive(Clone, Debug, Deserialize, PartialEq, Default)]
pub struct AuthSecret {
    /// The name of the Kubernetes Secret resource.
    /// Defaults to "newrelic-agent-control-secret" if not specified.
    #[serde(default)]
    pub secret_name: String,

    /// The key within the Secret data map where the value is stored.
    /// Defaults to "api-key" if not specified.
    #[serde(default)]
    pub secret_key_name: String,
}

/// Configuration for the OpAMP (Fleet Control) client.
#[derive(PartialEq, Clone)]
pub struct OpAMPClientConfig {
    /// OpAMP server endpoint.
    pub endpoint: Url,
    /// Poll interval for the OpAMP client.
    pub poll_interval: PollInterval,
    /// Headers to be sent with the OpAMP requests.
    pub headers: HeaderMap,
    /// Authentication configuration for the OpAMP communications.
    pub auth_config: Option<AuthConfig>,
    /// Unique identifier for the fleet in which the super agent will join upon initialization.
    pub fleet_id: String,
    /// Contains the signature_validation configuration
    pub signature_validation: SignatureValidatorConfig,
}

impl std::fmt::Debug for OpAMPClientConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpAMPClientConfig")
            .field("endpoint", &self.endpoint)
            .field("poll_interval", &self.poll_interval)
            // headers could contain credentials
            .field("headers", &self.headers.keys().collect::<Vec<_>>())
            .field("auth_config", &self.auth_config)
            .field("fleet_id", &self.fleet_id)
            .field("signature_validation", &self.signature_validation)
            .finish()
    }
}

impl<'de> Deserialize<'de> for OpAMPClientConfig {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        // intermediate serialization type to validate `default` and `required` fields
        #[derive(Debug, Deserialize)]
        struct IntermediateOpAMPClientConfig {
            endpoint: Url,
            #[serde(default)]
            poll_interval: PollInterval,
            #[serde(default, with = "http_serde::header_map")]
            headers: HeaderMap,
            #[serde(default)]
            auth_config: Option<AuthConfig>,
            #[serde(default)]
            fleet_id: String,
            #[serde(default)]
            signature_validation: SignatureValidatorConfig,
        }

        let mut intermediate_spec = IntermediateOpAMPClientConfig::deserialize(deserializer)?;

        let censored_headers = intermediate_spec
            .headers
            .iter_mut()
            .map(|(header_name, header_value)| {
                let _name = header_name.to_string();
                // TODO: Find a way to properly censor these values.
                if header_name == "api-key" {
                    header_value.set_sensitive(true);
                }
                (header_name.to_owned(), header_value.to_owned())
            })
            .collect::<HeaderMap>();

        Ok(OpAMPClientConfig {
            endpoint: intermediate_spec.endpoint,
            poll_interval: intermediate_spec.poll_interval,
            headers: censored_headers,
            auth_config: intermediate_spec.auth_config,
            fleet_id: intermediate_spec.fleet_id,
            signature_validation: intermediate_spec.signature_validation,
        })
    }
}

/// K8sConfig represents the AgentControl configuration for K8s environments
#[derive(Debug, PartialEq, Clone)]
pub struct K8sConfig {
    /// cluster_name is an attribute used to identify all monitored data in a particular kubernetes cluster. Required
    pub cluster_name: String,
    /// namespace where all resources directly managed by the agent control will be created.
    pub namespace: String,
    /// namespace where all resources managed by flux will be created.
    pub namespace_agents: String,
    /// current_chart_version is the version of the chart used to deploy agent control
    /// This value is passed to the agent control via Environment Variable to avoid race conditions.
    /// If set via config, after a failed upgrade we could have the "old" pod loading the new config
    /// and reading the new chart version, while the image is still the old one.
    pub current_chart_version: String,
    /// CRs is a list of resources that AC should watch and be able to create/delete.
    pub cr_type_meta: Vec<TypeMeta>,
    /// ac_remote_update enables or disables remote update for agent-control-deployment chart
    pub ac_remote_update: bool,
    /// agent_control_deployment release name
    pub ac_release_name: Option<String>,
    /// cd_remote_update enables or disables remote update for the agent-control-cd chart
    pub cd_remote_update: bool,
    /// agent_control_cd release name. If not set and cd_enabled is true, AC expect an externally managed CD
    pub cd_release_name: Option<String>,
    /// cd_enabled indicates whether the CD utility is enabled or not.
    /// Agent control disables health checks and automatic upgrade for the CD chart when this field is set to false.
    /// However, it will still try to install any Agent configured without ensuring compatibility.
    /// This responsibility is left to the user and fleet control.
    pub cd_enabled: bool,
    /// Specifies the key name within the Kubernetes Secret
    /// used to retrieve the required secret for credentials.
    pub auth_secret: AuthSecret,
}

impl<'de> Deserialize<'de> for K8sConfig {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Debug, Deserialize)]
        struct IntermediateK8sConfig {
            cluster_name: String,
            namespace: String,
            namespace_agents: String,
            current_chart_version: Option<String>,
            cr_type_meta: Option<Vec<TypeMeta>>,
            ac_remote_update: Option<bool>,
            ac_release_name: Option<String>,
            cd_remote_update: Option<bool>,
            cd_release_name: Option<String>,
            cd_enabled: Option<bool>,
            auth_secret: Option<AuthSecret>,
        }

        let mut intermediate = IntermediateK8sConfig::deserialize(deserializer)?;

        // If the release names are set to empty strings we leverage None instead
        intermediate.cd_release_name = intermediate.cd_release_name.filter(|s| !s.is_empty());
        intermediate.ac_release_name = intermediate.ac_release_name.filter(|s| !s.is_empty());

        let cr_type_meta: Vec<TypeMeta>;
        // if cd_enabled is false, we make sure that cd_release_name is None, cd_remote_update is false
        // and cr_type_meta is set to a default value without flux and instrumentation types (since flux won't be installed) unless it its set, in that case it is honored.
        if let Some(cd_enabled) = intermediate.cd_enabled
            && !cd_enabled
        {
            info!(
                "CD is disabled, setting cd_release_name to None, cd_remote_update and ac_remote_update to false and removing flux and instrumentation types from cr_type_meta"
            );
            intermediate.cd_remote_update = Some(false);
            intermediate.ac_remote_update = Some(false);
            intermediate.cd_release_name = None;
            cr_type_meta = intermediate
                .cr_type_meta
                .unwrap_or_else(default_group_version_kinds_no_flux);
        } else {
            intermediate.cd_enabled = Some(true);
            cr_type_meta = intermediate
                .cr_type_meta
                .unwrap_or_else(default_group_version_kinds);
        }

        Ok(K8sConfig {
            cluster_name: intermediate.cluster_name,
            namespace: intermediate.namespace,
            namespace_agents: intermediate.namespace_agents,
            current_chart_version: intermediate.current_chart_version.unwrap_or_default(),
            cr_type_meta,
            ac_remote_update: intermediate.ac_remote_update.unwrap_or_default(),
            ac_release_name: intermediate.ac_release_name,
            cd_remote_update: intermediate.cd_remote_update.unwrap_or_default(),
            cd_release_name: intermediate.cd_release_name,
            cd_enabled: intermediate.cd_enabled.unwrap_or(true),
            auth_secret: intermediate.auth_secret.unwrap_or_default(),
        })
    }
}

/// Package source used by the on-host self-update mechanism.
#[derive(Debug, Deserialize, PartialEq, Clone)]
pub struct AgentControlPackage {
    /// How to download the Agent Control package.
    pub download: Download,
}
impl Default for AgentControlPackage {
    fn default() -> Self {
        AgentControlPackage {
            download: Download {
                oci: Oci {
                    repository: Repository::from_str(AC_OCI_PACKAGE_DEFAULT_REPOSITORY)
                        .expect("valid default repository"),
                    public_key_url: Url::parse(AC_OCI_PACKAGE_PUBLIC_KEY_URL)
                        .expect("valid default url"),
                },
            },
        }
    }
}

/// Download source for a package.
#[derive(Debug, Deserialize, PartialEq, Clone)]
pub struct Download {
    /// OCI download source.
    pub oci: Oci,
}

/// OCI download source (repository plus signing key).
#[derive(Debug, Deserialize, Clone, PartialEq)]
pub struct Oci {
    /// Repository name.
    pub repository: Repository,
    /// Public key url is expected to be a jwks.
    pub public_key_url: Url,
}

/// [`TypeMeta`] for a Flux `HelmRelease` (v2).
pub fn helmrelease_v2_type_meta() -> TypeMeta {
    TypeMeta {
        api_version: "helm.toolkit.fluxcd.io/v2".to_string(),
        kind: "HelmRelease".to_string(),
    }
}

/// [`TypeMeta`] for the New Relic `Instrumentation` CRD (v1beta3).
pub fn instrumentation_v1beta3_type_meta() -> TypeMeta {
    TypeMeta {
        api_version: "newrelic.com/v1beta3".to_string(),
        kind: "Instrumentation".to_string(),
    }
}

/// [`TypeMeta`] for a Flux `HelmRepository`.
pub fn helmrepository_type_meta() -> TypeMeta {
    TypeMeta {
        api_version: "source.toolkit.fluxcd.io/v1".to_string(),
        kind: "HelmRepository".to_string(),
    }
}

/// [`TypeMeta`] for a Flux `HelmChart`.
pub fn helmchart_type_meta() -> TypeMeta {
    TypeMeta {
        api_version: "source.toolkit.fluxcd.io/v1".to_string(),
        kind: "HelmChart".to_string(),
    }
}

/// [`TypeMeta`] for a Kubernetes `StatefulSet`.
pub fn statefulset_type_meta() -> TypeMeta {
    TypeMeta {
        api_version: "apps/v1".to_string(),
        kind: "StatefulSet".to_string(),
    }
}

/// [`TypeMeta`] for a Kubernetes `DaemonSet`.
pub fn daemonset_type_meta() -> TypeMeta {
    TypeMeta {
        api_version: "apps/v1".to_string(),
        kind: "DaemonSet".to_string(),
    }
}

/// [`TypeMeta`] for a Kubernetes `Deployment`.
pub fn deployment_type_meta() -> TypeMeta {
    TypeMeta {
        api_version: "apps/v1".to_string(),
        kind: "Deployment".to_string(),
    }
}

/// [`TypeMeta`] for a Kubernetes `Secret`.
pub fn secret_type_meta() -> TypeMeta {
    TypeMeta {
        api_version: "v1".to_string(),
        kind: "Secret".to_string(),
    }
}

/// [`TypeMeta`] for a Kubernetes `ConfigMap`.
pub fn configmap_type_meta() -> TypeMeta {
    TypeMeta {
        api_version: "v1".to_string(),
        kind: "ConfigMap".to_string(),
    }
}

/// Default set of resource types Agent Control watches and garbage-collects (includes Flux types).
pub fn default_group_version_kinds() -> Vec<TypeMeta> {
    // In flux health check we are currently supporting just a single helm_release_type_meta
    // Each time we support a new version we should decide if and how to support retrieving its health
    // A dynamic object reflector will be created for each of these types, since the GC lists them.
    vec![
        // Agent Operator CRD
        instrumentation_v1beta3_type_meta(),
        secret_type_meta(),
        // This allows ConfigMaps created by sub-agents to be cleaned up by the GC.
        // AC internal ConfigMaps (e.g. fleet-data) are handled by garbage_collect_agent_control_resources.
        configmap_type_meta(),
        helmrepository_type_meta(),
        helmrelease_v2_type_meta(),
    ]
}

/// Default set of resource types when CD/Flux is disabled (excludes Flux and Instrumentation types).
pub fn default_group_version_kinds_no_flux() -> Vec<TypeMeta> {
    vec![
        secret_type_meta(),
        // This allows ConfigMaps created by sub-agents to be cleaned up by the GC.
        // AC internal ConfigMaps (e.g. fleet-data) are handled by garbage_collect_agent_control_resources.
        configmap_type_meta(),
    ]
}

#[cfg(test)]
#[allow(missing_docs)]
pub mod tests {
    use super::*;
    use crate::opamp::remote_config::hash::Hash;
    use crate::opamp::remote_config::{AGENT_CONFIG_PREFIX, ConfigurationMap, OpampRemoteConfig};
    use crate::{
        instrumentation::config::logs::{
            file_logging::{FileLoggingConfig, LogFilePath},
            format::{LoggingFormat, TimestampFormat},
        },
        sub_agent::identity::AgentIdentity,
    };
    use assert_matches::assert_matches;
    use rstest::rstest;
    use std::path::PathBuf;

    impl Default for K8sConfig {
        fn default() -> Self {
            Self {
                cluster_name: Default::default(),
                namespace: Default::default(),
                namespace_agents: Default::default(),
                current_chart_version: Default::default(),
                cr_type_meta: default_group_version_kinds(),
                ac_remote_update: Default::default(),
                ac_release_name: Default::default(),
                cd_remote_update: Default::default(),
                cd_release_name: Default::default(),
                cd_enabled: true,
                auth_secret: AuthSecret {
                    secret_name: Default::default(),
                    secret_key_name: Default::default(),
                },
            }
        }
    }

    impl FromStr for AgentControlDynamicConfig {
        type Err = AgentControlConfigError;
        fn from_str(value: &str) -> Result<Self, Self::Err> {
            serde_saphyr::from_str(value)
                .map_err(|e| AgentControlConfigError(format!("serializing: {e}")))
        }
    }

    impl Default for OpAMPClientConfig {
        fn default() -> Self {
            OpAMPClientConfig {
                fleet_id: String::default(),
                endpoint: "http://localhost".try_into().unwrap(),
                poll_interval: PollInterval::default(),
                headers: HeaderMap::default(),
                auth_config: None,
                signature_validation: Default::default(),
            }
        }
    }

    const EXAMPLE_AGENTCONTROL_CONFIG: &str = r#"
fleet_control:
  endpoint: http://localhost:8080/some/path
  headers:
    some-key: some-value
  auth_config:
    token_url: "http://fake.com/oauth2/v1/token"
    client_id: "fake"
    provider: "local"
    private_key_path: "path/to/key"
log:
  format:
    target: true
    timestamp: "%Y"
agents:
  agent-1:
    agent_type: namespace/agent_type:0.0.1
proxy:
  url: http://localhost:8080
"#;

    const EXAMPLE_AGENTCONTROL_CONFIG_NO_AGENTS: &str = r#"
fleet_control:
  endpoint: http://localhost:8080/some/path
  headers:
    some-key: some-value
"#;

    const EXAMPLE_AGENTCONTROL_CONFIG_EMPTY_AGENTS: &str = r#"
fleet_control:
  endpoint: http://localhost:8080/some/path
  headers:
    some-key: some-value
agents: {}
"#;

    const EXAMPLE_SUBAGENTS_CONFIG: &str = r#"
agents:
  agent-1:
    agent_type: namespace/agent_type:0.0.1
"#;

    const EXAMPLE_K8S_CONFIG: &str = r#"
agents:
  agent-1:
    agent_type: namespace/agent_type:0.0.1
k8s:
  namespace: default
  cluster_name: some-cluster
  namespace_agents: default
  ac_remote_update: true
  cd_remote_update: true
  auth_secret:
    secret_name: "secret-name"
    secret_key_name: "secret-key"
"#;

    const AGENTCONTROL_CONFIG_WRONG_AGENT_ID: &str = r#"
agents:
  agent/1:
    agent_type: namespace/agent_type:0.0.1
"#;

    const AGENTCONTROL_CONFIG_RESERVED_AGENT_ID: &str = r#"
agents:
  agent-control:
    agent_type: namespace/agent_type:0.0.1
"#;

    const AGENTCONTROL_BAD_FILE_LOGGING_CONFIG: &str = r#"
log:
  file:
    path: /some/path
agents: {}
"#;

    const AGENTCONTROL_FILE_LOGGING_CONFIG: &str = r#"
log:
  file:
    enabled: true
    path: /some/path
agents: {}
"#;

    const AGENTCONTROL_HOST_ID: &str = r#"
host_id: 123
agents: {}
"#;

    const AGENTCONTROL_FLEET_ID: &str = r#"
fleet_control:
  endpoint: http://localhost:8080/some/path
  fleet_id: 123
agents: {}
"#;

    const AGENTCONTROL_PROXY: &str = r#"
proxy:
  url: http://localhost:8080
agents: {}
"#;

    const AGENTCONTROL_VALUE_PROVIDERS: &str = r#"
value_providers:
  vault:
    sources: {}
agents: {}
"#;

    const AGENTCONTROL_LEGACY_SECRETS_PROVIDERS: &str = r#"
secrets_providers:
  vault:
    sources: {}
agents: {}
"#;

    #[test]
    fn test_value_providers_accepts_legacy_secrets_providers_alias() {
        let new_key = serde_saphyr::from_str::<AgentControlConfig>(AGENTCONTROL_VALUE_PROVIDERS)
            .unwrap()
            .value_providers;
        let legacy_key =
            serde_saphyr::from_str::<AgentControlConfig>(AGENTCONTROL_LEGACY_SECRETS_PROVIDERS)
                .unwrap()
                .value_providers;

        assert!(new_key.is_some());
        assert_eq!(new_key, legacy_key);
    }

    #[test]
    fn basic_parse() {
        assert!(serde_saphyr::from_str::<AgentControlConfig>(EXAMPLE_AGENTCONTROL_CONFIG).is_ok());
        assert!(
            serde_saphyr::from_str::<AgentControlDynamicConfig>(EXAMPLE_SUBAGENTS_CONFIG).is_ok()
        );
        let k8s_config = serde_saphyr::from_str::<AgentControlConfig>(EXAMPLE_K8S_CONFIG);
        assert!(k8s_config.is_ok());
        let k8s = k8s_config.unwrap().k8s.unwrap();
        assert_eq!(k8s.auth_secret.secret_name, "secret-name");
        assert_eq!(k8s.auth_secret.secret_key_name, "secret-key");
        assert!(
            serde_saphyr::from_str::<AgentControlDynamicConfig>(
                EXAMPLE_AGENTCONTROL_CONFIG_EMPTY_AGENTS
            )
            .is_ok()
        );
        assert!(
            serde_saphyr::from_str::<AgentControlConfig>(EXAMPLE_AGENTCONTROL_CONFIG_NO_AGENTS)
                .is_err()
        );
        assert!(
            serde_saphyr::from_str::<AgentControlDynamicConfig>(EXAMPLE_SUBAGENTS_CONFIG).is_ok()
        );
    }

    #[test]
    fn dynamic_config_empty_version_deserializes_as_none() {
        let config =
            serde_saphyr::from_str::<AgentControlDynamicConfig>("agents: {}\nversion: \"\"\n")
                .expect("empty version should deserialize successfully");
        assert_eq!(config.version, None);
    }

    #[test]
    fn dynamic_config_invalid_version_fails_to_deserialize() {
        let yaml = "agents: {}\nversion: \"invalid-version; rm -rf /\"\n";
        assert!(serde_saphyr::from_str::<AgentControlDynamicConfig>(yaml).is_err());
    }

    #[test]
    fn backoff_attempt_counts_reject_zero() {
        // `BackoffPolicy` requires `max_attempts >= 1` (NonZeroUsize); the boundary rejects a
        // configured `0` at deserialization rather than silently coercing it to 1.
        assert!(
            serde_saphyr::from_str::<UpgradeBackoffConfig>("max_consecutive_failures: 0").is_err()
        );
        assert!(
            serde_saphyr::from_str::<UpgradeBackoffConfig>("max_consecutive_failures: 1").is_ok()
        );
        assert!(serde_saphyr::from_str::<DownloadRetryConfig>("max_attempts: 0").is_err());
        assert!(serde_saphyr::from_str::<DownloadRetryConfig>("max_attempts: 1").is_ok());
        // Omitting the field falls back to the (non-zero) default.
        assert!(serde_saphyr::from_str::<UpgradeBackoffConfig>("{}").is_ok());
    }

    #[test]
    fn basic_parse_with_windows_crlf() {
        [
            EXAMPLE_AGENTCONTROL_CONFIG,
            EXAMPLE_SUBAGENTS_CONFIG,
            EXAMPLE_K8S_CONFIG,
        ]
        .into_iter()
        .for_each(|cfg_lf| {
            let cfg_crlf = cfg_lf.replace("\n", "\r\n");
            let from_lf: AgentControlConfig = serde_saphyr::from_str(cfg_lf).unwrap();
            let from_crlf: AgentControlConfig = serde_saphyr::from_str(&cfg_crlf).unwrap();
            assert_eq!(from_lf, from_crlf);
        });
    }

    #[test]
    fn parse_ignores_legacy_agent_type_var_constraints() {
        // Configs from before `agent_type_var_constraints` was removed must still deserialize
        // without erroring so upgrades don't crashloop AC on a stale on-disk config.
        let legacy_yaml = r#"
fleet_control:
    endpoint: "https://opamp.example.com/v1"
    auth_config:
        token_url: "https://token.example.com"
        client_id: "id"
        provider: "local"
        private_key_path: "/path/to/key"
agent_type_var_constraints:
    variants:
        my_variable_variants: ["a", "b"]
agents: {}
"#;

        let parsed: AgentControlConfig =
            serde_saphyr::from_str(legacy_yaml).expect("legacy config should still parse");

        // Sanity-check that the rest of the config still made it in.
        assert!(parsed.fleet_control.is_some());
        assert!(parsed.dynamic.agents.is_empty());
    }

    #[test]
    fn parse_with_wrong_agent_id() {
        let actual =
            serde_saphyr::from_str::<AgentControlConfig>(AGENTCONTROL_CONFIG_WRONG_AGENT_ID);
        assert!(actual.is_err());
        assert!(actual
            .unwrap_err()
            .to_string()
            .contains("AgentID must contain 32 characters at most, contain lowercase alphanumeric characters or dashes only, start with alphabetic, and end with alphanumeric"))
    }

    #[test]
    fn parse_with_reserved_agent_id() {
        let actual =
            serde_saphyr::from_str::<AgentControlConfig>(AGENTCONTROL_CONFIG_RESERVED_AGENT_ID);
        assert!(actual.is_err());
        assert!(
            actual
                .unwrap_err()
                .to_string()
                .contains("AgentID 'agent-control' is reserved")
        )
    }

    #[test]
    fn test_logging_config() {
        let default_config =
            serde_saphyr::from_str::<AgentControlConfig>(EXAMPLE_AGENTCONTROL_CONFIG_EMPTY_AGENTS);
        assert!(default_config.is_ok());
        let custom_config =
            serde_saphyr::from_str::<AgentControlConfig>(EXAMPLE_AGENTCONTROL_CONFIG);
        assert!(custom_config.is_ok());
        assert_eq!(default_config.unwrap().log, LoggingConfig::default());
        assert_eq!(
            custom_config.unwrap().log,
            LoggingConfig {
                format: LoggingFormat {
                    target: true,
                    timestamp: TimestampFormat("%Y".to_string()),
                    ansi_colors: false,
                    formatter: Default::default(),
                },
                ..Default::default()
            }
        );
    }

    #[test]
    fn log_path_but_not_enabled_should_error() {
        let config =
            serde_saphyr::from_str::<AgentControlConfig>(AGENTCONTROL_BAD_FILE_LOGGING_CONFIG);
        assert!(config.is_err());
        assert!(
            config
                .unwrap_err()
                .to_string()
                .contains("missing field `enabled`")
        );
    }

    #[test]
    fn good_file_logging_config() {
        let config = serde_saphyr::from_str::<AgentControlConfig>(AGENTCONTROL_FILE_LOGGING_CONFIG);
        assert!(config.is_ok());
        assert_eq!(
            config.unwrap().log.file,
            FileLoggingConfig {
                enabled: true,
                path: Some(LogFilePath::try_from(PathBuf::from("/some/path")).unwrap()),
            }
        );
    }

    #[test]
    fn host_id_config() {
        let config = serde_saphyr::from_str::<AgentControlConfig>(AGENTCONTROL_HOST_ID).unwrap();
        assert_eq!(config.host_id, "123");
    }

    #[test]
    fn fleet_id_config() {
        let config = serde_saphyr::from_str::<AgentControlConfig>(AGENTCONTROL_FLEET_ID).unwrap();
        assert_eq!(config.fleet_control.unwrap().fleet_id, "123");
    }

    #[test]
    fn test_ac_k8s_required_config_only() {
        let config_input = r#"
agents: {}
k8s:
  namespace: some-namespace
  namespace_agents: some-namespace-agents
  cluster_name: some-cluster
"#;

        let config = serde_saphyr::from_str::<AgentControlConfig>(config_input).unwrap();

        let k8s = config.k8s.unwrap();

        assert_eq!(k8s.namespace_agents, "some-namespace-agents");
        assert_eq!(k8s.cluster_name, "some-cluster");
        assert_eq!(k8s.namespace, "some-namespace");
    }

    #[test]
    fn test_ac_k8s_fail_when_missing_required_field() {
        let missing_namespace = r#"
agents: {}
k8s:
  # missing namespace
  cluster_name: some-cluster
"#;
        assert!(
            serde_saphyr::from_str::<AgentControlConfig>(missing_namespace)
                .unwrap_err()
                .to_string()
                .contains("missing field `namespace`")
        );

        let missing_cluster_name = r#"
agents: {}
k8s:
  namespace: some
  # missing cluster_name
"#;
        assert!(
            serde_saphyr::from_str::<AgentControlConfig>(missing_cluster_name)
                .unwrap_err()
                .to_string()
                .contains("missing field `cluster_name`")
        );
    }

    #[test]
    fn k8s_all_config() {
        let config_input = r#"
agents: {}
k8s:
  namespace: some-namespace
  namespace_agents: some-namespace-agents
  cluster_name: some-cluster
  cr_type_meta:
    - apiVersion: "custom.io/v1"
      kind: "CustomKind"
"#;

        let config = serde_saphyr::from_str::<AgentControlConfig>(config_input).unwrap();

        let custom_type_meta = TypeMeta {
            api_version: "custom.io/v1".to_string(),
            kind: "CustomKind".to_string(),
        };

        let k8s = config.k8s.unwrap();

        assert_eq!(k8s.cr_type_meta, vec![custom_type_meta]);
        assert_eq!(k8s.namespace, "some-namespace");
        assert_eq!(k8s.cluster_name, "some-cluster");
    }

    #[test]
    fn test_proxy_config() {
        let config = serde_saphyr::from_str::<AgentControlConfig>(AGENTCONTROL_PROXY).unwrap();
        assert_eq!(
            config.proxy.url_as_string(),
            "http://localhost:8080/".to_string()
        )
    }

    #[test]
    fn test_default_package_compiles() {
        let _ = AgentControlPackage::default();
    }

    #[test]
    fn self_update_partial_config_uses_defaults_for_missing_fields() {
        let config_input = r#"
agents: {}
self_update:
  enabled: true
"#;
        let config = serde_saphyr::from_str::<AgentControlConfig>(config_input).unwrap();

        assert_eq!(
            config.self_update.signature_verification_enabled,
            SignatureVerificationEnabled::default()
        );
        assert_eq!(config.self_update.package, AgentControlPackage::default());
    }

    #[rstest]
    #[case::empty_strings("", "", None, None)]
    #[case::non_empty_strings("my-ac-release", "my-cd-release", Some("my-ac-release".to_string()), Some("my-cd-release".to_string()))]
    fn test_release_names_deserialization(
        #[case] ac_release_name: &str,
        #[case] cd_release_name: &str,
        #[case] expected_ac_release_name: Option<String>,
        #[case] expected_cd_release_name: Option<String>,
    ) {
        let config_input = format!(
            r#"
agents: {{}}
k8s:
  namespace: some-namespace
  namespace_agents: some-namespace-agents
  cluster_name: some-cluster
  ac_release_name: "{}"
  cd_release_name: "{}"
"#,
            ac_release_name, cd_release_name
        );

        let config = serde_saphyr::from_str::<AgentControlConfig>(&config_input).unwrap();
        let k8s = config.k8s.unwrap();

        assert_eq!(k8s.ac_release_name, expected_ac_release_name);
        assert_eq!(k8s.cd_release_name, expected_cd_release_name);
    }

    #[test]
    fn test_cd_disabled_clears_cd_fields() {
        let config_input = r#"
agents: {}
k8s:
  namespace: some-namespace
  namespace_agents: some-namespace-agents
  cluster_name: some-cluster
  cd_enabled: false
  cd_release_name: "will-be-cleared"
  cd_remote_update: true
  ac_remote_update: true
"#;

        let config = serde_saphyr::from_str::<AgentControlConfig>(config_input).unwrap();
        let k8s = config.k8s.unwrap();

        assert!(!k8s.cd_enabled);
        assert_eq!(k8s.cd_release_name, None);
        assert!(!k8s.cd_remote_update);
        assert!(!k8s.ac_remote_update);
        assert!(
            !k8s.cr_type_meta
                .iter()
                .any(|o| o.kind == "HelmRelease" || o.kind == "Instrumentation")
        );
    }

    ////////////////////////////////////////////////////////////////////////////////////
    // Tests for sub_agents_difference function
    ////////////////////////////////////////////////////////////////////////////////////

    #[test]
    fn test_sub_agent_removal_diff_no_removal() {
        let old_sub_agents = helper_get_agent_list();

        let new_sub_agents = old_sub_agents.clone();

        let diff: Vec<_> = sub_agents_difference(&old_sub_agents, &new_sub_agents).collect();

        assert!(diff.is_empty());
    }

    #[test]
    fn test_sub_agent_removal_diff_with_removal() {
        let old_sub_agents = helper_get_agent_list();
        let agent_id_to_remove = "infra-agent".parse::<AgentID>().unwrap();
        let mut new_sub_agents = old_sub_agents.clone();
        new_sub_agents.remove(&agent_id_to_remove);

        let diff: Vec<_> = sub_agents_difference(&old_sub_agents, &new_sub_agents).collect();

        assert_eq!(diff.len(), 1);
        assert_eq!(diff.first().unwrap().0, &agent_id_to_remove);
    }

    #[test]
    fn test_sub_agent_removal_diff_empty_new_agents() {
        let old_sub_agents = helper_get_agent_list();

        let new_sub_agents = HashMap::new();

        let diff: Vec<_> = sub_agents_difference(&old_sub_agents, &new_sub_agents).collect();

        assert_eq!(diff.len(), 2);
        assert!(
            diff.contains(&(
                &"infra-agent".parse::<AgentID>().unwrap(),
                &SubAgentConfig {
                    agent_type: "newrelic/com.newrelic.infrastructure:0.0.1"
                        .parse::<AgentTypeID>()
                        .unwrap(),
                },
            ))
        );
        assert!(
            diff.contains(&(
                &"nrdot".parse::<AgentID>().unwrap(),
                &SubAgentConfig {
                    agent_type: "newrelic/com.newrelic.opentelemetry.collector:0.0.1"
                        .parse::<AgentTypeID>()
                        .unwrap(),
                },
            ))
        );
    }

    #[test]
    fn test_sub_agent_removal_diff_empty_old_agents() {
        let old_sub_agents = HashMap::new();

        let new_sub_agents = helper_get_agent_list();

        let diff: Vec<_> = sub_agents_difference(&old_sub_agents, &new_sub_agents).collect();

        assert!(diff.is_empty());
    }

    ////////////////////////////////////////////////////////////////////////////////////
    // Tests for TryFrom<OpampRemoteConfig> for AgentControlDynamicConfig
    ////////////////////////////////////////////////////////////////////////////////////

    #[rstest]
    #[case::single_config_multiple_agents(
        r#"{"config1": "{\"agents\": {\"agent-a\": {\"agent_type\": \"foo/bar:0.0.1\"}, \"agent-b\": {\"agent_type\": \"foo/bar:0.0.1\"}}}"}"#,
        r#"{"agents": {"agent-a": {"agent_type": "foo/bar:0.0.1"}, "agent-b": {"agent_type": "foo/bar:0.0.1"}}}"#
    )]
    #[case::multiple_configs_different_agents(
        r#"{"config1": "{\"agents\": {\"agent-a\": {\"agent_type\": \"foo/bar:0.0.1\"}}}", "config2": "{\"agents\": {\"agent-b\": {\"agent_type\": \"foo/bar:0.0.1\"}}}"}"#,
        r#"{"agents": {"agent-a": {"agent_type": "foo/bar:0.0.1"}, "agent-b": {"agent_type": "foo/bar:0.0.1"}}}"#
    )]
    #[case::config_with_both_versions(
        r#"{"config1": "{\"agents\": {\"agent-a\": {\"agent_type\": \"foo/bar:0.0.1\"}}, \"chart_version\": \"1\", \"cd_chart_version\": \"2\"}"}"#,
        r#"{"agents": {"agent-a": {"agent_type": "foo/bar:0.0.1"}}, "chart_version": "1", "cd_chart_version": "2"}"#
    )]
    #[case::multiple_configs_split_versions(
        r#"{"config1": "{\"agents\": {\"agent-a\": {\"agent_type\": \"foo/bar:0.0.1\"}}, \"chart_version\": \"1\"}", "config2": "{\"agents\": {\"agent-b\": {\"agent_type\": \"foo/bar:0.0.1\"}}, \"cd_chart_version\": \"2\"}"}"#,
        r#"{"agents": {"agent-a": {"agent_type": "foo/bar:0.0.1"}, "agent-b": {"agent_type": "foo/bar:0.0.1"}}, "chart_version": "1", "cd_chart_version": "2"}"#
    )]
    #[case::config_with_versions_and_another_with_agent(
        r#"{"config1": "{\"agents\": {}, \"chart_version\": \"1\", \"cd_chart_version\": \"2\"}", "config2": "{\"agents\": {\"agent-b\": {\"agent_type\": \"foo/bar:0.0.1\"}}}"}"#,
        r#"{"agents": {"agent-b": {"agent_type": "foo/bar:0.0.1"}}, "chart_version": "1", "cd_chart_version": "2"}"#
    )]
    #[case::empty_agents(r#"{"config1": "{\"agents\": {}}"}"#, r#"{"agents": {}}"#)]
    fn test_opamp_remote_config_to_dynamic_config_success(
        #[case] config_json: &str,
        #[case] expected_json: &str,
    ) {
        let map: HashMap<String, String> =
            serde_json::from_str::<HashMap<String, String>>(config_json)
                .unwrap()
                .into_iter()
                .map(|(k, v)| (format!("{}-{}", AGENT_CONFIG_PREFIX, k), v))
                .collect();
        let config_map = ConfigurationMap::new(map);

        let opamp_config = OpampRemoteConfig::new(
            "test-agent".parse::<AgentID>().unwrap(),
            Hash::default(),
            crate::opamp::remote_config::hash::ConfigState::Applying,
            config_map,
        );

        let result = AgentControlDynamicConfig::try_from(&opamp_config);

        assert!(
            result.is_ok(),
            "Expected success but got error: {:?}",
            result.err()
        );
        let config = result.unwrap();

        let expected: AgentControlDynamicConfig = serde_json::from_str(expected_json).unwrap();
        assert_eq!(config, expected);
    }

    #[test]
    fn test_opamp_remote_config_ignores_non_agent_config_entries() {
        let mut map = HashMap::new();
        // Valid agent config entries
        map.insert(
            format!("{}-config1", AGENT_CONFIG_PREFIX),
            r#"{"agents": {"agent-a": {"agent_type": "foo/bar:0.0.1"}}}"#.to_string(),
        );
        // Invalid entries (not starting with AGENT_CONFIG_PREFIX)
        map.insert(
            "some-other-prefix-config2".to_string(),
            r#"{"agents": {"agent-b": {"agent_type": "foo/bar:0.0.1"}}}"#.to_string(),
        );

        let config_map = ConfigurationMap::new(map);

        let opamp_config = OpampRemoteConfig::new(
            "test-agent".parse::<AgentID>().unwrap(),
            Hash::default(),
            crate::opamp::remote_config::hash::ConfigState::Applying,
            config_map,
        );

        let result = AgentControlDynamicConfig::try_from(&opamp_config);

        assert!(
            result.is_ok(),
            "Expected success but got error: {:?}",
            result.err()
        );
        let config = result.unwrap();

        // Only agent-a should be present, agent-b and agent-c should be ignored
        assert_eq!(config.agents.len(), 1);
        assert!(
            config
                .agents
                .contains_key(&"agent-a".parse::<AgentID>().unwrap())
        );
        assert!(
            !config
                .agents
                .contains_key(&"agent-b".parse::<AgentID>().unwrap())
        );
    }

    #[rstest]
    #[case::duplicate_agent_id(
        r#"{"config1": "{\"agents\": {\"agent-a\": {\"agent_type\": \"foo/bar:0.0.1\"}}}", "config2": "{\"agents\": {\"agent-a\": {\"agent_type\": \"foo/bar:0.0.1\"}}}"}"#
    )]
    #[case::duplicate_chart_version(
        r#"{"config1": "{\"agents\": {\"agent-a\": {\"agent_type\": \"foo/bar:0.0.1\"}}, \"chart_version\": \"1\"}", "config2": "{\"agents\": {\"agent-b\": {\"agent_type\": \"foo/bar:0.0.1\"}}, \"chart_version\": \"2\"}"}"#
    )]
    #[case::duplicate_cd_chart_version(
        r#"{"config1": "{\"agents\": {\"agent-a\": {\"agent_type\": \"foo/bar:0.0.1\"}}, \"cd_chart_version\": \"1\"}", "config2": "{\"agents\": {\"agent-b\": {\"agent_type\": \"foo/bar:0.0.1\"}}, \"cd_chart_version\": \"2\"}"}"#
    )]
    fn test_opamp_remote_config_to_dynamic_config_error(#[case] config_json: &str) {
        let map: HashMap<String, String> =
            serde_json::from_str::<HashMap<String, String>>(config_json)
                .unwrap()
                .into_iter()
                .map(|(k, v)| (format!("{}-{}", AGENT_CONFIG_PREFIX, k), v))
                .collect();
        let config_map = ConfigurationMap::new(map);

        let opamp_config = OpampRemoteConfig::new(
            "test-agent".parse::<AgentID>().unwrap(),
            Hash::default(),
            crate::opamp::remote_config::hash::ConfigState::Applying,
            config_map,
        );

        let result = AgentControlDynamicConfig::try_from(&opamp_config);
        assert_matches!(result, Err(AgentControlConfigError(_)));
    }

    #[test]
    fn test_deserialize_oci_config() {
        let config_input = r#"agents: {}"#;
        let config = serde_saphyr::from_str::<AgentControlConfig>(config_input).unwrap();
        assert_eq!("docker.io".to_string(), config.oci.registry.0);

        let config_input = r#"
agents: {}
oci:
  auth:
    bearer:
      token: "token"
"#;
        let config = serde_saphyr::from_str::<AgentControlConfig>(config_input).unwrap();
        assert_eq!("docker.io".to_string(), config.oci.registry.0);

        let config_input = r#"
agents: {}
oci:
  registry: "custom-registry.io"
"#;
        let config = serde_saphyr::from_str::<AgentControlConfig>(config_input).unwrap();
        assert_eq!("custom-registry.io".to_string(), config.oci.registry.0);
    }

    #[test]
    fn test_agent_type_registry_default_values() {
        let default_remote = DefaultAgentTypeRemote::default();
        assert_eq!(
            AC_OCI_AGENT_TYPES_DEFAULT_REPOSITORY,
            default_remote.repository.to_string()
        );
        assert!(default_remote.signature_verification_enabled.0);
        assert_eq!(
            AC_OCI_AGENT_TYPES_PUBLIC_KEY_URL,
            default_remote.public_key_url.as_str()
        );
    }

    #[test]
    fn test_agent_types_default_when_block_or_subfields_omitted() {
        let expected = AgentTypeConfig::default();
        for config_input in [
            "agents: {}",                                     // agent_types omitted entirely
            "agents: {}\nagent_types: {}",                    // empty agent_types block
            "agents: {}\nagent_types:\n  default_remote: {}", // empty default_remote block
        ] {
            let config = serde_saphyr::from_str::<AgentControlConfig>(config_input).unwrap();
            assert_eq!(expected, config.agent_types);
        }
    }

    #[test]
    fn test_agent_types_partial_override_keeps_defaults() {
        let config_input = r#"
agents: {}
agent_types:
  default_remote:
    repository: myorg/my-agent-types
"#;
        let config = serde_saphyr::from_str::<AgentControlConfig>(config_input).unwrap();
        let default_remote = config.agent_types.default_remote;
        // Overridden field.
        assert_eq!(
            "myorg/my-agent-types",
            default_remote.repository.to_string()
        );
        // Untouched fields stay at default.
        assert!(default_remote.signature_verification_enabled.0);
        assert_eq!(
            AC_OCI_AGENT_TYPES_PUBLIC_KEY_URL,
            default_remote.public_key_url.as_str()
        );
    }

    #[test]
    fn test_agent_types_full_override() {
        let config_input = r#"
agents: {}
agent_types:
  default_remote:
    repository: myorg/my-agent-types
    signature_verification_enabled: false
    public_key_url: https://example.com/jwks.json
"#;
        let config = serde_saphyr::from_str::<AgentControlConfig>(config_input).unwrap();
        let default_remote = config.agent_types.default_remote;
        assert_eq!(
            "myorg/my-agent-types",
            default_remote.repository.to_string()
        );
        assert!(!default_remote.signature_verification_enabled.0);
        assert_eq!(
            "https://example.com/jwks.json",
            default_remote.public_key_url.as_str()
        );
    }

    #[test]
    fn test_agent_types_tolerates_unknown_future_fields() {
        // A `custom_remotes` sibling is not implemented yet; an older binary must still parse a
        // config that includes it (forward compatibility), populating the known `default_remote`.
        let config_input = r#"
agents: {}
agent_types:
  default_remote:
    repository: myorg/my-agent-types
  custom_remotes:
    - namespaces: [fake_company]
      repository: agent-control-agent-types
"#;
        let config = serde_saphyr::from_str::<AgentControlConfig>(config_input).unwrap();
        assert_eq!(
            "myorg/my-agent-types",
            config.agent_types.default_remote.repository.to_string()
        );
    }

    ////////////////////////////////////////////////////////////////////////////////////
    // Test helpers
    ////////////////////////////////////////////////////////////////////////////////////

    pub fn infra_identity() -> AgentIdentity {
        let id = "infra-agent".parse::<AgentID>().unwrap();
        let agent_type_id = "newrelic/com.newrelic.infrastructure:0.0.1"
            .parse::<AgentTypeID>()
            .unwrap();
        AgentIdentity { id, agent_type_id }
    }

    fn infra() -> HashMap<AgentID, SubAgentConfig> {
        let identity = infra_identity();
        HashMap::from([(
            identity.id,
            SubAgentConfig {
                agent_type: identity.agent_type_id,
            },
        )])
    }

    pub fn nrdot_identity() -> AgentIdentity {
        let id = "nrdot".parse::<AgentID>().unwrap();
        let agent_type_id = "newrelic/com.newrelic.opentelemetry.collector:0.0.1"
            .parse::<AgentTypeID>()
            .unwrap();
        AgentIdentity { id, agent_type_id }
    }

    fn nrdot() -> HashMap<AgentID, SubAgentConfig> {
        let identity = nrdot_identity();
        HashMap::from([(
            identity.id,
            SubAgentConfig {
                agent_type: identity.agent_type_id,
            },
        )])
    }

    pub fn helper_get_agent_list() -> HashMap<AgentID, SubAgentConfig> {
        let mut agents = HashMap::new();
        agents.extend(infra());
        agents.extend(nrdot());
        agents
    }

    #[rstest]
    #[case::basic_when_set(
        OciAuth::Basic(BasicAuth { username: "user".to_string(), password: "pass".into() }),
        RegistryAuth::Basic("user".to_string(), "pass".to_string())
    )]
    #[case::bearer_when_set(
        OciAuth::Bearer(BearerAuth { token: "my-token".into() }),
        RegistryAuth::Bearer("my-token".to_string())
    )]
    fn test_oci_auth_into_registry_auth(#[case] auth: OciAuth, #[case] expected: RegistryAuth) {
        assert_eq!(RegistryAuth::from(&auth), expected);
    }

    #[test]
    fn test_oci_auth_rejects_empty() {
        let result = serde_saphyr::from_str::<OciAuth>("{}");
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("must specify either 'basic' or 'bearer'")
        );
    }

    #[test]
    fn test_oci_auth_rejects_both_basic_and_bearer() {
        let yaml = "basic:\n  username: user\n  password: pass\nbearer:\n  token: my-token";
        let result = serde_saphyr::from_str::<OciAuth>(yaml);
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("cannot specify both")
        );
    }

    fn yaml_config(yaml: &str) -> YAMLConfig {
        yaml.parse::<YAMLConfig>().unwrap()
    }

    #[rstest]
    #[case::k8s(EXAMPLE_K8S_CONFIG)]
    #[case::subagents(EXAMPLE_SUBAGENTS_CONFIG)]
    #[case::legacy_alias("agents: {}\nsecrets_providers: {}\n")]
    #[case::shipped_default(include_str!("../../../build/package/config.yaml"))]
    fn test_no_ignored_fields(#[case] yaml: &str) {
        assert!(ignored_local_config_fields(&yaml_config(yaml)).is_empty());
    }

    #[rstest]
    #[case::top_level("unknown_top: 1", "unknown_top")]
    #[case::key_with_question_mark("'a.?b': 1", "a.?b")]
    #[case::agent(
        "agents:\n  a1:\n    agent_type: ns/t:0.0.1\n    typo: 1",
        "agents.a1.typo"
    )]
    #[case::log("log: {zz: 1}", "log.zz")]
    #[case::server("server: {zz: 1}", "server.zz")]
    #[case::proxy("proxy: {zz: 1}", "proxy.zz")]
    #[case::self_instrumentation("self_instrumentation: {zz: 1}", "self_instrumentation.zz")]
    #[case::uptime_report("uptime_report: {zz: 1}", "uptime_report.zz")]
    #[case::health_check("health_check: {zz: 1}", "health_check.zz")]
    #[case::agent_packages("agent_packages: {zz: 1}", "agent_packages.zz")]
    #[case::self_update("self_update: {zz: 1}", "self_update.zz")]
    #[case::oci("oci: {zz: 1}", "oci.zz")]
    #[case::agent_types("agent_types: {zz: 1}", "agent_types.zz")]
    #[case::value_providers("value_providers: {zz: 1}", "value_providers.zz")]
    #[case::fleet_control("fleet_control: {endpoint: 'https://a.b', zz: 1}", "fleet_control.zz")]
    #[case::fleet_control_signature(
        "fleet_control: {endpoint: 'https://a.b', signature_validation: {zz: 1}}",
        "fleet_control.signature_validation.zz"
    )]
    #[case::k8s(
        "k8s: {namespace: d, cluster_name: c, namespace_agents: d, zz: 1}",
        "k8s.zz"
    )]
    #[case::k8s_auth_secret(
        "k8s: {namespace: d, cluster_name: c, namespace_agents: d, auth_secret: {secret_name: a, secret_key_name: b, zz: 1}}",
        "k8s.auth_secret.zz"
    )]
    fn test_ignored_local_fields(#[case] extra: &str, #[case] expected: &str) {
        // `agents` is required, so it is always present.
        let yaml = if extra.starts_with("agents:") {
            extra.to_string()
        } else {
            format!("agents: {{}}\n{extra}\n")
        };
        assert_eq!(
            ignored_local_config_fields(&yaml_config(&yaml)),
            vec![expected.to_string()]
        );
    }

    #[test]
    #[tracing_test::traced_test]
    fn test_dynamic_try_from_warns_on_ignored_fields() {
        let cfg = yaml_config(
            "agents:\n  a1:\n    agent_type: ns/t:0.0.1\n    typo: 1\nunknown_top: 1\n",
        );
        AgentControlDynamicConfig::try_from(cfg).unwrap();
        assert!(logs_contain("agents.a1.typo"));
        assert!(logs_contain("unknown_top"));
    }

    #[test]
    #[tracing_test::traced_test]
    fn test_remote_config_warns_on_ignored_agent_fields() {
        let remote = OpampRemoteConfig::new(
            "test-agent".parse::<AgentID>().unwrap(),
            Hash::default(),
            crate::opamp::remote_config::hash::ConfigState::Applying,
            ConfigurationMap::new(HashMap::from([(
                format!("{AGENT_CONFIG_PREFIX}-c"),
                "agents:\n  agent-1:\n    agent_type: ns/t:0.0.1\n    typo: 1\n".to_string(),
            )])),
        );
        AgentControlDynamicConfig::try_from(&remote).unwrap();
        assert!(logs_contain("agents.agent-1.typo"));
    }
}
