use newrelic_agent_control::agent_control::agent_id::AgentID;
use newrelic_agent_control::agent_control::defaults::DYNAMIC_AGENT_TYPES_DIR;
use newrelic_agent_control::agent_control::run::on_host::AGENT_CONTROL_MODE_ON_HOST;
use newrelic_agent_control::agent_type::agent_type_id::AgentTypeID;
use newrelic_agent_control::agent_type::registry::local::LocalRegistry;
use newrelic_agent_control::sub_agent::agent_renderer::{AgentRenderer, Renderer};
use newrelic_agent_control::sub_agent::config_hash::ConfigHash;
use newrelic_agent_control::sub_agent::identity::AgentIdentity;
use newrelic_agent_control::value_provider::Registry;
use newrelic_agent_control::values::yaml_config::YAMLConfig;
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

/// Returns the name of the current test by reading the test thread's name.
///
/// The Rust test harness names each test's thread after its full module path
/// (e.g. `on_host::scenarios::ac_self_update::test_agent_control_self_update_with_oci_registry`).
/// This gives a stable, unique-per-test identifier that is safe to use when
/// concurrent tests need to distinguish their own artifacts from one another.
pub(crate) fn current_test_id() -> String {
    std::thread::current()
        .name()
        .expect("thread name is expected to avoid collisions")
        .to_string()
}

/// An agent id that no other test is using, so tests that create resources named after the agent
/// (like cgroups) can run in parallel. It is built from the time at which it is created, so it is
/// also different on every run.
pub(crate) fn unique_agent_id() -> String {
    let nanoseconds = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("the system time is after the Unix epoch")
        .as_nanos();
    format!("t{nanoseconds:x}")
}

/// The hash Agent Control puts in the name of the process groups of the agent `agent_id`, of the
/// agent type `agent_type_id` written in `local_dir`, that runs with the local config `values`.
///
/// It renders the agent without variables from Agent Control or from value providers, so it is the
/// hash Agent Control computes only for agent types that do not use the host id, `nr-env` or the
/// directories it provides.
pub(crate) fn expected_config_hash(
    local_dir: &std::path::Path,
    agent_id: &str,
    agent_type_id: &str,
    values: &str,
) -> ConfigHash {
    let registry = LocalRegistry::new(
        AGENT_CONTROL_MODE_ON_HOST,
        local_dir.join(DYNAMIC_AGENT_TYPES_DIR),
    );
    let renderer = AgentRenderer::<LocalRegistry>::new(
        Arc::new(registry),
        HashMap::new(),
        Registry::default(),
        Path::new(""),
        Path::new(""),
    );
    let identity = AgentIdentity::from((
        AgentID::try_from(agent_id).unwrap(),
        AgentTypeID::try_from(agent_type_id).unwrap(),
    ));
    renderer
        .render_agent(&identity, YAMLConfig::try_from(values).unwrap())
        .unwrap()
        .config_hash()
        .clone()
}
