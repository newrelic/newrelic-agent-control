//! On-disk layout Agent Control reads at startup: its config, the dummy agent type and the
//! sub-agent declarations.
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

/// Agent type shared by every dummy sub-agent.
pub const AGENT_TYPE_ID: &str = "newrelic/com.newrelic.custom_agent:0.1.0";

#[derive(Debug, thiserror::Error)]
pub enum FixtureError {
    #[error("{path} already contains data, refusing to overwrite it without --force")]
    DirNotEmpty { path: PathBuf },
    #[error("io error on {path}: {source}")]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
}

/// Directories used by the release binary (the `--local-dir` flags only exist in debug builds).
#[derive(Debug, Clone)]
pub struct Paths {
    pub local: PathBuf,
    pub remote: PathBuf,
    pub logs: PathBuf,
}

impl Paths {
    pub fn system() -> Self {
        Self {
            local: "/etc/newrelic-agent-control".into(),
            remote: "/var/lib/newrelic-agent-control".into(),
            logs: "/var/log/newrelic-agent-control".into(),
        }
    }

    /// Same layout below `root`, used by the unit tests.
    #[cfg(test)]
    pub fn under(root: &Path) -> Self {
        Self {
            local: root.join("local"),
            remote: root.join("remote"),
            logs: root.join("logs"),
        }
    }

    fn all(&self) -> [&PathBuf; 3] {
        [&self.local, &self.remote, &self.logs]
    }
}

/// Fails when any directory holds data, unless `force`, which empties them.
pub fn ensure_clean(paths: &Paths, force: bool) -> Result<(), FixtureError> {
    for dir in paths.all() {
        let has_data = match std::fs::read_dir(dir) {
            Ok(mut entries) => entries.next().is_some(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
            Err(source) => {
                return Err(FixtureError::Io {
                    path: dir.clone(),
                    source,
                });
            }
        };
        if !has_data {
            continue;
        }
        if !force {
            return Err(FixtureError::DirNotEmpty { path: dir.clone() });
        }
        std::fs::remove_dir_all(dir).map_err(|source| FixtureError::Io {
            path: dir.clone(),
            source,
        })?;
    }
    Ok(())
}

/// Removes everything the benchmark wrote.
pub fn cleanup(paths: &Paths) {
    for dir in paths.all() {
        // Best effort: the directories may not exist if AC never started.
        let _ = std::fs::remove_dir_all(dir);
    }
}

/// Id of the `index`-th dummy sub-agent.
pub fn agent_id(index: usize) -> String {
    format!("bench-agent-{index}")
}

/// Body of the `agents` map for `agent_count` sub-agents (also usable as a remote config).
pub fn agents_yaml(agent_count: usize) -> String {
    if agent_count == 0 {
        return "agents: {}\n".to_string();
    }
    let mut yaml = String::from("agents:\n");
    for index in 0..agent_count {
        let _ = writeln!(
            yaml,
            "  {}:\n    agent_type: \"{AGENT_TYPE_ID}\"",
            agent_id(index)
        );
    }
    yaml
}

/// Values for one sub-agent; each `variant` renders a different executable, forcing a restart.
pub fn sub_agent_values(variant: u64) -> String {
    format!("fake_variable: \"v{variant}\"\n")
}

/// Writes the AC config and the dummy agent type, with `agent_count` sub-agents declared locally.
/// Values files are written for the first `prepared_agents` agents, so sub-agents declared later
/// through a remote config start right away: without values Agent Control runs no supervisor.
/// `poll_interval` is how often Agent Control (and each sub-agent) polls the OpAMP server.
pub fn write_ac_config(
    paths: &Paths,
    opamp_endpoint: &str,
    jwks_endpoint: &str,
    status_port: u16,
    agent_count: usize,
    prepared_agents: usize,
    poll_interval: &str,
) -> Result<(), FixtureError> {
    let config = format!(
        r#"host_id: ac-bench
fleet_control:
  endpoint: {opamp_endpoint}
  poll_interval: {poll_interval}
  signature_validation:
    public_key_server_url: {jwks_endpoint}
server:
  enabled: true
  port: {status_port}
self_update:
  enabled: false
{log}{agents}"#,
        // Debug logs change what is measured, so they are only on when asked for.
        log = std::env::var("AC_BENCH_LOG_LEVEL")
            .map(|level| format!(
                "log:\n  level: {level}\n  format:\n    timestamp: \"%H:%M:%S%.3f\"\n"
            ))
            .unwrap_or_default(),
        agents = agents_yaml(agent_count),
    );
    write(&paths.local.join(AC_CONFIG_PATH), &config)?;
    write(&paths.local.join(AGENT_TYPE_PATH), &agent_type_yaml())?;
    for index in 0..prepared_agents.max(agent_count) {
        write(
            &paths
                .local
                .join(format!("local-data/{}/local_config.yaml", agent_id(index))),
            &sub_agent_values(0),
        )?;
    }
    Ok(())
}

const AC_CONFIG_PATH: &str = "local-data/agent-control/local_config.yaml";
const AGENT_TYPE_PATH: &str = "dynamic-agent-types/bench-agent.yaml";

/// A host agent that only sleeps and reports healthy through the process check, so the benchmark
/// measures Agent Control and not the agent.
fn agent_type_yaml() -> String {
    r#"namespace: newrelic
name: com.newrelic.custom_agent
version: 0.1.0
platform: host
operating_system: linux
protocol_version: "1.0"
variables:
  fake_variable:
    description: "changing it renders a different executable, so the sub-agent restarts"
    type: string
    required: false
    default: "default"
deployment:
  executables:
    - id: sleeper
      path: sh
      args: ["-c", "exec sleep 3600 # ${nr-var:fake_variable}"]
  health:
    interval: 60s
    initial_delay: 0s
    timeout: 15s
    checks:
      - kind: Process
"#
    .to_string()
}

fn write(path: &Path, content: &str) -> Result<(), FixtureError> {
    let io = |source| FixtureError::Io {
        path: path.to_path_buf(),
        source,
    };
    std::fs::create_dir_all(path.parent().expect("config paths have a parent")).map_err(io)?;
    std::fs::write(path, content).map_err(io)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ensure_clean_fails_when_dir_has_files_without_force() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::under(tmp.path());
        std::fs::create_dir_all(&paths.local).unwrap();
        std::fs::write(paths.local.join("x"), "data").unwrap();
        assert!(matches!(
            ensure_clean(&paths, false),
            Err(FixtureError::DirNotEmpty { .. })
        ));
    }

    #[test]
    fn ensure_clean_passes_on_missing_or_empty_dirs() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::under(tmp.path());
        std::fs::create_dir_all(&paths.remote).unwrap();
        assert!(ensure_clean(&paths, false).is_ok());
    }

    #[test]
    fn ensure_clean_with_force_empties_the_dirs() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::under(tmp.path());
        std::fs::create_dir_all(&paths.local).unwrap();
        std::fs::write(paths.local.join("x"), "data").unwrap();
        ensure_clean(&paths, true).unwrap();
        assert!(!paths.local.join("x").exists());
    }

    #[test]
    fn agents_yaml_lists_n_agents() {
        let parsed: std::collections::BTreeMap<String, serde_json::Value> =
            serde_saphyr::from_str(&agents_yaml(3)).unwrap();
        let agents = parsed["agents"].as_object().unwrap();
        assert_eq!(agents.len(), 3);
        assert_eq!(agents["bench-agent-2"]["agent_type"], AGENT_TYPE_ID);
    }

    #[test]
    fn agents_yaml_zero_agents_is_valid_empty_map() {
        let parsed: std::collections::BTreeMap<String, serde_json::Value> =
            serde_saphyr::from_str(&agents_yaml(0)).unwrap();
        assert!(parsed["agents"].as_object().unwrap().is_empty());
    }

    #[test]
    fn sub_agent_values_differ_per_variant() {
        assert_ne!(sub_agent_values(1), sub_agent_values(2));
    }

    #[test]
    fn write_ac_config_writes_config_and_agent_type() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::under(tmp.path());
        write_ac_config(
            &paths,
            "http://127.0.0.1:1/v1/opamp",
            "http://127.0.0.1:2/jwks",
            51999,
            2,
            4,
            "250ms",
        )
        .unwrap();
        let config = std::fs::read_to_string(
            paths
                .local
                .join("local-data/agent-control/local_config.yaml"),
        )
        .unwrap();
        assert!(config.contains("port: 51999"));
        assert!(config.contains("poll_interval: 250ms"));
        assert!(config.contains("bench-agent-1"));
        assert!(
            paths
                .local
                .join("dynamic-agent-types")
                .read_dir()
                .unwrap()
                .count()
                == 1
        );
    }

    #[test]
    fn write_ac_config_prepares_non_empty_values_for_agents_declared_later() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::under(tmp.path());
        write_ac_config(
            &paths,
            "http://127.0.0.1:1/v1/opamp",
            "http://127.0.0.1:2/jwks",
            51999,
            0,
            3,
            "250ms",
        )
        .unwrap();
        // An empty values file makes Agent Control skip the sub-agent's supervisor.
        for index in 0..3 {
            let values = std::fs::read_to_string(
                paths
                    .local
                    .join(format!("local-data/{}/local_config.yaml", agent_id(index))),
            )
            .unwrap();
            assert!(!values.trim().is_empty(), "agent {index} has no values");
        }
        assert!(!paths.local.join("local-data/bench-agent-3").exists());
    }
}
