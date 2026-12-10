# Changelog
All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

New changes are added as change files in `.changelog/`, not here: the release moves them into this file. See [docs/RELEASE.md](docs/RELEASE.md).

## Unreleased

## v1.29.0 - 2026-12-10

### 🛡️ Security notices
- On Windows, the installer now refuses to install when the Agent Control data directory already exists and is controlled by a user other than Administrators or SYSTEM.

### 🚀 Enhancements
- On-host: the `id` of an executable in an agent type must contain lowercase letters, digits and dashes only, start with a letter, have at most 64 characters, and not be templated. An agent type with an invalid or templated executable id is rejected when it is loaded.
- Add the `nr-gcpsm` value provider to retrieve secrets from Google Cloud Secret Manager, supporting the metadata server and service account key credentials.
- On-host (Linux): on graceful shutdown, send SIGTERM to the sub-agent's whole process group so its child processes also receive the signal.
- On-host: removed the embedded 0.1.0 agentTypes of the OHIs (nri-apache, nri-flex, nri-memcached, nri-mysql, nri-nginx, nri-postgresql and nri-redis). OHI agentTypes are now only resolved from the remote agent-type registry.
- On-host: add the `nr-path:log_dir` variable, a per-agent log directory that Agent Control creates before starting the sub-agent.

### 🐞 Bug fixes
- Log remote configuration render failures
- On-host: with `enable_file_logging` enabled, sub-agents write their stdout/stderr directly to `stdout.log` and `stderr.log` in their log directory, so output keeps being recorded if Agent Control stops.

### ⛓️ Dependencies
- Updated rust crate aws-sigv4 to 1.6.6
- Updated rust crate zip to 9.9.0
- Updated rust crate rustls-pki-types to 1.16.0
- Updated rust crate kube to 5.3.0
- Updated rust to v1.100.1
- Updated rust crate nix to 0.32.0
- Updated alpine/helm to v4.3.3
- Updated rust crate jsonwebtoken to v12
- Updated rust crate clap to 4.6.10
- Updated rust crate actix-web to 4.22.0
- Updated rust crate regex to 1.13.2
- Updated rust crate bytes to 1.12.2
- Updated rust crate ctrlc to 3.5.4
- Updated rust crate serde-saphyr to v3
- Updated rust crate toml to 1.2.3
- Updated rust crate url to 2.5.9
- Updated rust crate rstest to 0.29.1
- Updated alpine/kubectl to v1.37.3
- Updated rust crate windows-link to 0.101.0
- Updated rust crate windows to 0.101.0
- Updated rust crate windows-registry to 0.101.0
- Updated rust crate http to 1.6.0
- Updated rust crate rcgen to 0.14.12
- Updated rust crate serde_json to 1.0.157
- Updated aws-sdk-rust monorepo

## v1.28.0 - 2026-11-09

### 🚀 Enhancements
- YAML parsing is now stricter about empty maps: a null value (an empty value, `~` or `null`) where a map is expected, such as a bare `config:` in a stored remote config, is rejected instead of being treated as an empty map. Use `{}` for an empty map. Empty documents are still accepted.

### 🐞 Bug fixes
- On-host: shared filesystem cleanup no longer follows symlinks, so content outside the shared filesystem is never deleted, and dangling symlinks are removed.
- On-host: Startup failures that happen before logging is configured (e.g. an invalid `local_config.yaml`) are now written to the default Agent Control log file, so they are visible when running as a Windows service.
- On-host: OCI registry requests now go through the configured proxy regardless of the proxy URL scheme, so an `http://` proxy is no longer bypassed.
- On-host: a sub-agent killed by a signal (e.g. by the OOM killer) is now reported as terminated by that signal instead of "process exited with code: 0".

### ⛓️ Dependencies
- Updated rust crate aws-sigv4 to 1.6.4
- Updated rust crate actix-web to 4.19.0
- Updated rust crate zip to 9.4.1
- Updated rust crate aws-lc-rs to 1.19.0
- Updated rust crate encoding_rs to 0.8.44
- Updated alpine/kubectl to v1.37.2
- Updated rust crate toml to 1.2.1
- Updated rust crate kube to v5
- Updated rust crate serde-saphyr to 2.1.1
- Updated rust crate flate2 to 1.1.11
- Updated rust crate syn to 3.0.10

## v1.27.0 - 2026-10-22

### 🚀 Enhancements
- Added AWS Secrets Manager value provider (`nr-awssm`), supporting access key credentials and EC2 instance profiles.
- Linux and Windows: Agent Control and its sub-agents now report `os.version` and `host.arch` as OpAMP attributes. Linux also reports `os.name` (the distro id, e.g. "debian").

### 🐞 Bug fixes
- On-host: sub-agents without a health check defined no longer log errors from executables publishing health into a closed channel.
- HTTP clients no longer pick up proxy settings outside the Agent Control proxy configuration and `ignore_system_proxy: true` is fully honored.
- On-host: sub-agent output containing non-UTF-8 bytes no longer stops log forwarding and terminates the sub-agent. Such lines are now logged with the invalid bytes replaced.
- Windows: a self-update that fails while staging the new binary no longer leaves Agent Control without an executable, which prevented the service from starting after the next restart.

### ⛓️ Dependencies
- Updated rust crate opamp-client to v0.3.0
- Updated rust crate toml to 1.1.8
- Updated rust crate nr-auth to v0.7.0
- Updated opentelemetry-rust monorepo to 0.33.1
- Updated rust crate syn to 3.0.9
- Updated rust crate zip to 9.0.5
- Updated rust crate serde_json to 1.0.154
- Updated rust crate aws-lc-rs to 1.18.2
- Updated rust crate schemars to 1.2.3
- Updated rust crate actix-web to 4.17.0
- Updated rust crate tokio to 1.54.0
- Updated rust crate serde-saphyr to v2
- Updated alpine/helm to v4.3.1
- Updated rust to v1.99.1
- Updated rust crate rstest to 0.28.0
- Updated rust crate httpmock to 0.9.0
- Updated aws-sdk-rust monorepo

## v1.26.0 - 2026-10-09

### 🚀 Enhancements
- Added Azure Key Vault value provider, supporting both Managed Identity and Service Principal authentication.
- Self instrumentation now gets the injected license key as header if none is set in all systems.

### 🐞 Bug fixes
- Windows: `install.ps1` now detects and removes a standalone New Relic Infrastructure Agent installation to avoid duplicate host reporting; it must be reconfigured as an Agent Control managed sub-agent afterwards if still needed.
- On-host: fixed integration restarts caused by redundant filesystem sync and full directory recreation when writing OHI config files to the shared filesystem.
- Make health-check threads initial delay cancellable, to reduce graceful shutdown idle waiting periods.
- Fixed minor logging issues: a redundant field, a duplicated log, wrong log levels, and inconsistent message casing.
- Agent Control now always re-reports its remote config status on startup, fixing a missed resend after restart when the server requests a full-state sync.
- Windows: system shutdown/reboot goes through the same service graceful stop path as a manual service stop instead of ctrl signal handling.

### ⛓️ Dependencies
- Updated rust crate encoding_rs to 0.8.42
- Updated alpine/kubectl to v1.37.1
- Updated rust crate oci-client to 0.18.0
- Updated opentelemetry-rust monorepo to 0.33.0
- Updated rust crate config to 0.15.27
- Updated rust to v1.99.0
- Updated rust crate tokio to 1.53.2
- Updated amazon-eks to v1.37
- Updated rust crate either to 1.19.0
- Updated rust crate toml to 1.1.7

## v1.25.1 - 2026-09-25

### 🐞 Bug fixes
- On-host: the OpAMP compression for the verify client is disabled so that the server can read the `execution.mode` attribute

### ⛓️ Dependencies
- Updated rust crate nr-auth to v0.6.0
- Updated rust crate config to 0.15.26
- Updated rust crate thiserror to 2.0.21

## v1.25.0 - 2026-09-18

### 🛡️ Security notices
- Update rustls

### 🚀 Enhancements
- Linux: added Debian 13 (trixie) as a supported/published platform.
- Linux: removed the legacy on-host folder migration pre-v1.2.0 from `newrelic-agent-control-cli`
- Variants support has been removed in favor of the "governance" flow server side
- Regex-based remote config validation has been removed in favor of the "governance" flow server side.

### 🐞 Bug fixes
- On-host: fixed a spurious `error`-level log `"cannot forward agent control event"` emitted on every clean shutdown; the status server bridge now exits only via an explicit stop signal, closed channels are silently disabled rather than causing an exit, and publisher lifetimes are extended to keep channels open until the stop signal fires.
- Linux: `uninstall.sh` now uses `apt-get purge` instead of `apt-get remove`, preventing a dpkg state inconsistency that caused reinstallation to fail, the service could not start because the `systemd-env.conf` conffile was not recreated by the package manager.
- Windows: the uninstall script now warns instead of silently succeeding when the install or runtime-data directory cannot be removed (e.g. Windows Explorer has it open), and preserves the script itself so it can be re-run once the lock is released.
- On-host: filesystem entries under `filesystem:`/`shared_filesystem:` are now written to disk in alphabetical order and fsynced after each write, making the write order deterministic.
- On-host: self-update no longer deletes the downloaded package's binary when replacing the running binary, fixing rollback and same-version reinstall after a self-update.
- On-host: fixed a spurious `Error reading the log directory/files: No such file or directory` message printed to stderr the first time Agent Control's or a sub-agent's log directory is created.
- On-host: executable output and lifecycle logs are no longer misleadingly tagged with the `start_agent` span for the entire lifetime of agent processes and supervisors, they carry the explicit fields instead.
- On exit, the process-terminated log line (success or error) is no longer dropped from the log file: it used to be emitted after the file logger had already shut down, so it only ever reached `journalctl`/stderr.

### ⛓️ Dependencies
- Updated rust crate reqwest to 0.13.5
- Updated rust crate encoding_rs to 0.8.41
- Updated alpine/helm to v4.3.0
- Updated rust crate toml to 1.1.6
- Updated rust crate clap to 4.6.7
- Updated rust crate jsonwebtoken to 11.1.0
- Updated rust crate opamp-client to v0.1.0
- Updated rust crate cfg-if to 1.0.5
- Updated rust crate syn to 3.0.6
- Updated rust crate serde-saphyr to 1.3.0
- Updated rust crate nr-auth to v0.5.3

## v1.24.0 - 2026-09-08

### 🚀 Enhancements
- Renamed the `secrets_providers` config key to `value_providers`, the old key is kept for backwards compatibility.
- OnHost: added support for RedHat 10
- K8s: add a new `nr-kubecm` value provider to resolve variables from Kubernetes ConfigMaps.
- `chart_values.global` is still supported in agentTypes, but deprecated. You can still configure globals via `chart_values.[chart-name].global`
- Linux: added `uninstall.sh` script bundled in the package that auto-detects the package manager (apt, yum, zypper) and removes `newrelic-agent-control`.

### 🐞 Bug fixes
- On-host: the eBPF agent now writes its status log under the AC managed filesystem directory instead of `/etc/newrelic-ebpf-agent`.
- On-host: fix false "already running" startup error when a stale PID file held a PID reused by an unrelated process.
- Suppress `Health` reporting (OpAMP and status server) for sub-agents whose agent type defines no `health:` block, including on initial supervisor start failure.
- On-host: when an agent type is upgraded to a new version, stale filesystem entries declared by the old version are now removed via a diff instead of a full agent directory wipe; the sub-agent's OpAMP instance ID is preserved across version bumps.
- K8s: when a sub-agent type is upgraded to a new version, the OpAMP instance ID is now preserved across the upgrade; previously the fleet-data ConfigMap was deleted on every type change regardless of whether the agent name changed, causing a new instance ID to be generated on the next start.
- Linux: `postremove` script now correctly removes `newrelic-agent-control` directories on any uninstall (not only on `apt purge`), and targets the right paths (`/etc/newrelic-agent-control`, `/var/lib/newrelic-agent-control`, `/var/run/newrelic-infra`) instead of the old infra-agent ones.
- On-host: the service now retries indefinitely on failure (20 s delay) instead of stopping after 5 rapid restarts; applies to both the Linux systemd unit and the Windows SCM failure actions.

### ⛓️ Dependencies
- Updated rust crate nr-auth to v0.5.2
- Updated rust crate opamp-client to v0.0.42
- Updated rust crate flate2 to 1.1.10
- Updated rust crate rcgen to 0.14.10
- Updated rust crate serde-saphyr to 1.2.0
- Updated alpine/kubectl to v1.37.0
- Updated rust crate aws-lc-rs to 1.18.1
- Updated rust crate toml to 1.1.5
- Updated rust to v1.98.1
- Updated rust crate windows-link to 0.100.0
- Updated rust crate windows-registry to 0.100.0
- Updated rust crate syn to 3.0.5
- Updated rust crate crossbeam to 0.8.5
- Updated rust crate rstest to 0.27.0
- Updated rust crate encoding_rs to 0.8.40

## v1.23.0 - 2026-08-25

### 🚀 Enhancements
- Add support for variables override through `variable.agentConfig` syntax in Remote Configuration keys.
- Add support for a single entry of a `string_map` variable override through `variable.agentConfig.<variable>:<map-key>` syntax in Remote Configuration keys.
- On-host infrastructure agent type (linux): expose the `nri-docker` integration configuration through a new `config_docker` variable.
- Agent type: enforce variable name format to `[A-Za-z0-9_-]` starting with a letter and maximum length of 64 characters.
- On-Host: enable self-update capability by default. Self updates are only executed when commanded by Fleet Control.

### 🐞 Bug fixes
- K8s supervisor: force a Flux reconciliation on stalled HelmReleases (e.g. after exhausting install/upgrade retries) when a new remote config arrives and restarts the sub-agent supervisor.
- On-host: report the actual last failure (launch error or non-zero exit) in the `lastErrorMessage` of the unhealthy status once the restart policy is exceeded, instead of the generic "Restart policy exceeded" message.
- On-host: persist fluent-bit's home directory (`fb.db`) across infra-agent package updates instead of storing it in the replaced package directory

### ⛓️ Dependencies
- Updated rust crate either to 1.18.0
- Updated rust to v1.98.0
- Updated rust crate actix-web to 4.15.0
- Updated alpine/kubectl to v1.36.4
- Updated rust crate syn to 3.0.4

## v1.22.0 - 2026-08-18

### 🚀 Enhancements
- On-host: enforce a 2400 MiB hard memory limit on the Agent Control process tree (AC + all child agents) via systemd `MemoryMax` on Linux.

### 🐞 Bug fixes
- Linux: prevent systemd service disable after RPM package update

### ⛓️ Dependencies
- Updated rust crate futures to 0.3.34
- Updated alpine/helm to v4.2.4
- Updated rust crate serde-saphyr to 1.1.0

## v1.21.0 - 2026-08-11

### 🚀 Enhancements
- Windows filesystem: Removed unused code and use higher-level APIs for Windows interaction.
- Reports the `com.newrelic.remoteAgentTypeRepoReachable` OpAMP custom capability when the configured Agent Type OCI repository is reachable at startup.
- On-host: added nri-flex agentType.

### 🐞 Bug fixes
- Windows: fixed files under Agent Control's managed directories being left with permissions it could not use. Managed directories now use an inheritable Administrators ACE, and Agent Control tries to repair ACEs on startup.

### ⛓️ Dependencies
- Updated rust crate http to 1.5.0
- Updated rust crate clap to 4.6.6
- Updated rust crate serde-saphyr to 1.0.1
- Updated rust crate base64 to 0.23.1
- Updated rust crate aws-lc-rs to 1.18.0
- Updated rust crate thiserror to 2.0.20
- Updated rust crate async-trait to 0.1.92
- Updated rust crate actix-web to 4.14.1
- Updated rust crate rcgen to 0.14.9

## v1.20.0 - 2026-07-29

### 🚀 Enhancements
- Kubernetes: `--release-name` is now optional on `uninstall-agent-control`; omitting it skips deleting the release's own HelmRelease/HelmRepository CRs.
- On-host: added nri-apache and nri-nginx agentTypes.
- On-host: added nri-postgresql agentType.
- On-host: added nri-mysql agentType.
- On-host: added nri-memcached Agent Type.
- Log files rotated have now 30 days of retention.
- Added `agent-type validate --file <path>` subcommand to `newrelic-agent-control-cli` and `newrelic-agent-control-k8s-cli` for schema-level validation of agent type definition files.
- Extended `agent-type validate` with semantic validation: every `${nr-var:X}` reference in `deployment` must have a matching `variables` declaration.
- Enable cache for remote Agent Type registry

### ⛓️ Dependencies
- Updated rust crate kube to 4.2.0
- Updated rust crate rustls-pki-types to 1.15.1
- Updated rust crate base64 to 0.23.0
- Updated rust crate either to 1.17.0
- Updated rust crate jsonwebtoken to v11
- Updated rust crate serial_test to v4
- Updated rust crate schemars to 1.2.2
- Updated alpine/kubectl to v1.36.3
- Updated rust crate toml to 1.1.4

## v1.19.1 - 2026-07-23

### ⛓️ Dependencies
- Updated rust crate clap to 4.6.4
- Updated rust crate tokio to 1.53.1
- Updated rust crate glob to 0.3.4
- Updated rust crate tokio-stream to 0.1.19
- Updated rust crate syn to 3.0.3

### 🐞 Bug fixes
- On-host: the infra agentType has been fixed removing nri-flex binary copy.

## v1.19.0 - 2026-07-20

### 🚀 Enhancements
- On-host and Kubernetes: when an agent's type is bumped via a live remote config update, Agent Control now reconciles both per-agent and shared filesystems, deleting paths declared by the old type that no longer appear in any active agent's declarations. Co-owned shared paths still claimed by another active agent are preserved. On Kubernetes, k8s objects annotated with the old type are garbage-collected while new-type resources are left intact.
- Adds `oci-utils` CLI to `test/crates/oci-test-utils` for pushing agent packages and agent type definitions to OCI registries from the command line (dev/test tooling; not published).
- On-host agent-type parsing now validates `reported_version_package`: it must reference a declared package, and is required when more than one package is defined. Invalid configurations are rejected at parse time with a descriptive error. This `reported_version_package` will be used to know which version to report as `agent.version`.
- Add support for `copy_from_file` for on-host "in-agent" filesystem.
- Add support for `shared_filesystem` in on-host agent types. It includes a single-owner rule: two agents claiming the same path in the shared-filesystem are invalid and reported as Failed.
- On-host self-update: skip sub-agent reconciliation when a self-update is in progress. When a single remote config both bumps the Agent Control version and changes a sub-agent's `agent_type`, the changed sub-agent is no longer recreated moments before the process restarts; the new config is stored and re-applied cleanly by the restarted process, avoiding a redundant sub-agent restart and telemetry gap.
- On-host: added support for nri-redis agentType for both Linux and Windows.
- On-host health config: replaced the flat `health.http:` / `health.file:` fields with an explicit `checks:` list. Each entry is discriminated by `kind:` (`Process`, `Http`, or `File`). The previously implicit supervised-process health check is now declared as `kind: Process`. An omitted or empty `checks:` list disables health reporting entirely.
- On-host filesystem entries (`file`/`dir`) now always survive sub-agent stop, restart, and config-apply. A stray `persistent:` key in existing agent-type YAML is ignored rather than rejected.

### 🐞 Bug fixes
- Added identifying attributes for each package specified in the agentType as `package.version.<id>`.
- RPM packages now restore `local_config.yaml` from the `.rpmsave` backup left by a prior uninstall.

### ⛓️ Dependencies
- Updated rust crate bytes to 1.12.1
- Updated rust crate regex to 1.13.1
- Updated rust to v1.97.1
- Updated alpine/helm to v4.2.3
- Updated rust crate toml to 1.1.3
- Updated rust crate syn to v3
- Updated rust crate clap to 4.6.2
- Updated rust crate tokio to 1.53.0
- Updated rust crate aws-lc-rs to 1.17.3
- Updated rust crate thiserror to 2.0.19
- Updated rust crate serde to 1.0.229
- Updated rust crate async-trait to 0.1.91
- Updated rust crate futures to 0.3.33
- Updated rust crate quote to 1.0.47
- Updated rust crate serde_json to 1.0.151

## v1.18.0 - 2026-07-06

### 🚀 Enhancements
- Adds exponential backoff + jitter retries to OCI artifact fetches via a new `BackoffPolicy` (configurable under `self_update.download_retry`), replacing the old `with_retries(usize, Duration)` API.
- add post-download script support for OCI packages.
- Hardens service restart policies on Linux and Windows (systemd rate limiting: 5 restarts max in 60s) to prevent crash-looping from saturating CPU.
- Added support for remote agent type definition retrieval from OCI registries.
- Agent type definitions now tolerate unknown fields for forward compatibility.
- On-host agents: now it is possible to avoid specifying a health check in the agent type definition, in which case the agent health will be not reported.
- On-host agents: removed command-based version checking. Agent version is now determined from OCI package metadata, eliminating the need for `deployment.version` configuration in agent type definitions.
- Replace filesystem in on-host agent-type definitions with an explicit, recursive, tagged-kind tree: every entry declares `kind: file | dir | dir_content_from_map`, and `dir` entries nest via `entries:`.
- On-host filesystem entries now accept a `persistent` flag (default `false`): ephemeral entries are deleted on sub-agent stop, persistent entries survive until the agent is removed from the fleet. Reconciliation across writes is driven by a `.ac-managed-paths.json` manifest (reserved filename — agent types must not declare it) so paths Agent Control no longer owns are deleted while sub-agent-created files are preserved.
- Include new 'shared-filesystem-dir` variable for Agent Types.
- Extend internal `fs` crate with a copy operation.
- Removed the filesystem manifest-based prune mechanism; Agent Control no longer deletes previously-declared paths that a config later drops. Agent-managed files are reclaimed only when the agent is removed from the fleet.

### 🐞 Bug fixes
- On-host self-update: an empty `version: ""` pushed from Fleet Control now behaves the same as an absent `version` field (no-op, no update attempted). Previously it silently triggered a pull of the `:latest` OCI tag.

### ⛓️ Dependencies
- Updated rust crate config to 0.15.25
- Updated rust crate syn to 2.0.118
- Updated alpine/helm to v4.2.2
- Updated rust crate bytes to 1.12.0
- Updated rust crate serde-saphyr to 0.0.29
- Updated rust crate actix-web to 4.14.0
- Updated rust crate quote to 1.0.46
- Updated kubernetes crates (major)
- Updated rust crate opentelemetry-semantic-conventions to 0.32.1
- Updated rust crate mockall to 0.15.0
- Updated rust to v1.96.1
- Updated rust crate aws-lc-rs to 1.17.1
- Updated rust crate rustls-pki-types to 1.15.0
- Updated rust crate opamp-client to v0.0.41

## v1.17.0 - 2026-06-16

### 🚀 Enhancements
- Added support for JP endpoints.
- Agent type definitions changed: flat per-platform schema (one YAML per `(platform, operating_system)` pair), a new top-level `protocol_version` field (quoted `MAJOR.MINOR`, validated at registry ingestion), and stricter `name`/`namespace` validation (no `-`) and `version` (plain `Major.Minor.Patch` semver). FQNs and configuration values are unchanged, so this is **not a breaking change** for end users; internal authors of custom definitions must migrate — see [docs/INTEGRATING_AGENTS.md](docs/INTEGRATING_AGENTS.md).

### 🐞 Bug fixes
- Validate version coming from remote.

### ⛓️ Dependencies
- Updated rust crate chrono to 0.4.45
- Updated amazon-eks to v1.36
- Updated rust crate http to 1.4.2
- Updated rust crate regex to 1.12.4
- Updated alpine/kubectl to v1.36.2
- Updated alpine/helm to v4.2.1
- Updated rust crate opamp-client to v0.0.40
- Updated rust crate nr-auth to v0.5.1

## v1.16.1 - 2026-06-04

### 🐞 Bug fixes
- the agentType for the PCG config should be called pipeline_control_gateway_config_mode

## v1.16.0 - 2026-06-02

### 🚀 Enhancements
- Add support for Ubuntu 26.

### ⛓️ Dependencies
- Updated rust crate serial_test to 3.5.0

## v1.15.2 - 2026-05-29

### 🐞 Bug fixes
- Add DaemonSet health-check in pipeline-control-gateway-config Agent Type
- pcg_config: revert agentType config

### ⛓️ Dependencies
- Updated rust crate opentelemetry_sdk to 0.32.1
- Updated rust crate serde-saphyr to 0.0.27
- Updated rust to v1.96.0

## v1.15.1 - 2026-05-26

### 🐞 Bug fixes
- On-host: clean the OpAMP instance id and remote config of an agent when it is removed, matching the k8s behavior (previously these files were left orphaned under `fleet-data/`).
- self-instrumentation: dropped the internal traces exporter support for self-instrumentation.
- pcg_config: the agentType variable structure should assume the same file structure
- cd_enabled: when cd_enabled is false, we should set ac_remote_update to false as well

### ⛓️ Dependencies
- Updated rust crate oci-client to 0.17.0
- Updated rust crate either to 1.16.0
- Updated rust crate serde_json to 1.0.150
- Updated rust crate http to 1.4.1
- Updated rust crate reqwest to 0.13.4

## v1.15.0 - 2026-05-19

### 🚀 Enhancements
- bumping opamp-rs to fix custom_capabilities

### ⛓️ Dependencies
- Updated rust crate aws-lc-rs to 1.17.0
- Updated rust crate config to 0.15.23
- Updated alpine/helm to v4.2.0
- Updated rust crate opamp-client to v0.0.39
- Updated alpine/kubectl to v1.36.1
- Updated rust crate tar to 0.4.46

## 1.14.1 - 2026-05-13

### 🚀 Enhancements
- We should check cd_enabled not remote update

## 1.14.0 - 2026-05-08

### 🚀 Enhancements
- OCI registry authentication configurable via config
- Adds support for Fluxless mode
