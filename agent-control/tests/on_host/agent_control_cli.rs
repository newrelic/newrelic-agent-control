//! Integration tests for newrelic-agent-control-onhost-cli

use assert_cmd::cargo::cargo_bin_cmd;
use tempfile::TempDir;

#[test]
fn test_config_generator_fleet_disabled_proxy() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("output.yaml").to_string_lossy().to_string();

    let mut cmd = cargo_bin_cmd!("newrelic-agent-control-cli");
    let args = format!(
        "generate-config 
          --fleet-disabled 
          --region us
          --proxy-url https://some.proxy.url/ 
          --proxy-ca-bundle-dir /test/bundle/dir 
          --ignore-system-proxy true 
          --output-path {path}",
    );
    cmd.args(args.split_ascii_whitespace());
    cmd.assert().success();

    let expected_yaml = format!(
        r#"
server:
  enabled: true
agents: {{}}
proxy:
  url: https://some.proxy.url/
  ca_bundle_dir: /test/bundle/dir
  ignore_system_proxy: true
{LOG_SECTION}
    "#,
    );
    let expected_value: serde_json::Value = serde_saphyr::from_str(&expected_yaml).unwrap();
    let actual_content = std::fs::read_to_string(&path).unwrap();
    let actual_value: serde_json::Value = serde_saphyr::from_str(&actual_content).unwrap();
    assert_eq!(actual_value, expected_value);
}

#[test]
fn test_config_generator_fleet_disabled_proxy_empty_fields() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("output.yaml").to_string_lossy().to_string();

    let mut cmd = cargo_bin_cmd!("newrelic-agent-control-cli");
    let args = format!(
        "generate-config 
          --fleet-disabled 
          --region us
          --proxy-url= 
          --proxy-ca-bundle-dir= 
          --proxy-ca-bundle-file= 
          --ignore-system-proxy= 
          --output-path {path}",
    );
    cmd.args(args.split_ascii_whitespace());
    cmd.assert().success();

    let expected_yaml = format!(
        r#"
server:
  enabled: true
agents: {{}}
{LOG_SECTION}
    "#,
    );
    let expected_value: serde_json::Value = serde_saphyr::from_str(&expected_yaml).unwrap();
    let actual_content = std::fs::read_to_string(&path).unwrap();
    let actual_value: serde_json::Value = serde_saphyr::from_str(&actual_content).unwrap();
    assert_eq!(actual_value, expected_value);
}

#[test]
fn test_config_generator_fleet_enabled_identity_provisioned() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("output.yaml").to_string_lossy().to_string();
    let key_path = tmp.path().join("key");
    std::fs::write(&key_path, "fake-key").unwrap();
    let key_path = key_path.to_string_lossy().to_string();

    let mut cmd = cargo_bin_cmd!("newrelic-agent-control-cli");
    let args = format!(
        "generate-config 
          --region us
          --fleet-id FLEET-ID 
          --auth-client-id CLIENT-ID 
          --auth-private-key-path {key_path} 
          --output-path {path}",
    );
    cmd.args(args.split_ascii_whitespace());
    cmd.assert().success();

    let expected_yaml = format!(
        r#"
fleet_control:
  endpoint: https://opamp.service.newrelic.com/v1/opamp
  signature_validation:
    public_key_server_url: https://publickeys.newrelic.com/r/blob-management/global/agentconfiguration/jwks.json
  fleet_id: FLEET-ID
  auth_config:
    token_url: https://system-identity-oauth.service.newrelic.com/oauth2/token
    client_id: CLIENT-ID
    provider: local
    private_key_path: {key_path}

server:
  enabled: true
agents: {{}}

{LOG_SECTION}
    "#,
    );
    let expected_value: serde_json::Value = serde_saphyr::from_str(&expected_yaml).unwrap();
    let actual_content = std::fs::read_to_string(&path).unwrap();
    let actual_value: serde_json::Value = serde_saphyr::from_str(&actual_content).unwrap();
    assert_eq!(actual_value, expected_value);
}

#[test]
fn test_config_generator_environment_variables() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("config.yaml").to_string_lossy().to_string();
    let env_vars_path = tmp.path().join("env.yaml").to_string_lossy().to_string();

    let mut cmd = cargo_bin_cmd!("newrelic-agent-control-cli");
    let args = format!(
        "generate-config 
          --fleet-disabled 
          --region us 
          --output-path {path}
          --env-vars-file-path {env_vars_path} 
          --newrelic-license-key fake_license",
    );
    cmd.args(args.split_ascii_whitespace());
    cmd.assert().success();

    let expected_value: serde_json::Value = serde_saphyr::from_str(
        r#"
OTEL_EXPORTER_OTLP_ENDPOINT: https://otlp.nr-data.net:4317/
NEW_RELIC_LICENSE_KEY: fake_license
    "#,
    )
    .unwrap();
    let actual_content = std::fs::read_to_string(&env_vars_path).unwrap();
    let actual_value: serde_json::Value = serde_saphyr::from_str(&actual_content).unwrap();
    assert_eq!(actual_value, expected_value);
}

/// Returns a local address nothing listens on, to use as a proxy that refuses every connection.
fn closed_proxy_url() -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    drop(listener);
    url
}

#[test]
fn test_check_connectivity_unreachable_endpoints() {
    let mut cmd = cargo_bin_cmd!("newrelic-agent-control-cli");
    cmd.args(["check-connectivity", "--region", "us", "--proxy-url"])
        .arg(closed_proxy_url());

    cmd.assert()
        .code(75)
        .stderr(predicates::str::contains("opamp.service.newrelic.com"))
        .stderr(predicates::str::contains("publickeys.newrelic.com"))
        .stderr(predicates::str::contains(
            "system-identity-oauth.service.newrelic.com",
        ))
        .stderr(predicates::str::contains("the connection was refused"))
        .stderr(predicates::str::contains("3 of 3 endpoints"));
}

#[test]
fn test_check_connectivity_with_identity_creation_endpoint() {
    let mut cmd = cargo_bin_cmd!("newrelic-agent-control-cli");
    cmd.args([
        "check-connectivity",
        "--region",
        "eu",
        "--check-identity-creation",
        "--proxy-url",
    ])
    .arg(closed_proxy_url());

    cmd.assert()
        .code(75)
        .stderr(predicates::str::contains("api.eu.newrelic.com"))
        .stderr(predicates::str::contains("4 of 4 endpoints"));
}

#[test]
fn test_check_connectivity_uses_the_proxy_from_the_environment() {
    let mut cmd = cargo_bin_cmd!("newrelic-agent-control-cli");
    cmd.args(["check-connectivity", "--region", "us"])
        .env("HTTPS_PROXY", closed_proxy_url())
        .env_remove("HTTP_PROXY");

    cmd.assert()
        .code(75)
        .stderr(predicates::str::contains("the connection was refused"));
}

#[test]
fn test_check_connectivity_invalid_proxy_url() {
    let mut cmd = cargo_bin_cmd!("newrelic-agent-control-cli");
    cmd.args([
        "check-connectivity",
        "--region",
        "us",
        "--proxy-url",
        "https::/invalid",
    ]);

    cmd.assert()
        .code(1)
        .stderr(predicates::str::contains("invalid proxy configuration"));
}

#[cfg(target_family = "windows")]
const LOG_SECTION: &str = r#"
log:
  file:
    enabled: true
"#;

#[cfg(target_family = "unix")]
const LOG_SECTION: &str = "";

/// A file left with an empty DACL (denying everyone, as versions 1.18.0 to 1.20.0 could) is
/// unusable until `repair-permissions` re-stamps it.
#[cfg(target_family = "windows")]
#[test]
#[ignore = "requires root"]
fn test_repair_permissions_heals_empty_dacl_as_root() {
    use std::process::Command;

    let tmp = TempDir::new().unwrap();
    let managed_dir = tmp.path().join("managed");
    std::fs::create_dir(&managed_dir).unwrap();
    let file = managed_dir.join("newrelic-infra.log");
    std::fs::write(&file, b"heartbeat").unwrap();

    // Removing inheritance without keeping the inherited entries leaves an empty DACL.
    let status = Command::new("icacls")
        .arg(&file)
        .args(["/inheritance:r"])
        .status()
        .unwrap();
    assert!(status.success());
    assert!(
        std::fs::OpenOptions::new().write(true).open(&file).is_err(),
        "an empty DACL must deny access"
    );

    let mut cmd = cargo_bin_cmd!("newrelic-agent-control-cli");
    cmd.arg("repair-permissions")
        .arg("--path")
        .arg(&managed_dir);
    cmd.assert().success();

    assert!(
        std::fs::OpenOptions::new().write(true).open(&file).is_ok(),
        "the repaired file must be writable again"
    );
}
