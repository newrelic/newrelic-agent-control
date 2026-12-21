# Integrating with Agent Control

## Defining a sub-agent workload

AC manages a workload by reading a description of how to run, configure, manage and check the health of it, in the form of a YAML file. This file describes what we call an **agent type definition**. In some places of the codebase, we might refer to the workload created for a certain agent type as an **agent type instance**.

A set of agent type definitions is shipped built into AC, but the AC team or external teams can also add new supported agents without rebuilding AC. See [Where agent type definitions come from](#where-agent-type-definitions-come-from) for the sources AC resolves definitions from and their precedence.

Each agent type definition targets a single `(platform, operating_system)` pair. The `platform` is either `host` or `kubernetes`; `operating_system` is required when `platform: host` (`linux` or `windows`) and must not be set when `platform: kubernetes`. An agent that supports more than one such pair (for example, the Infrastructure Agent which runs on host Linux, host Windows and Kubernetes) is defined by **one YAML file per pair**, all sharing the same `namespace`, `name` and `version`. At startup, Agent Control loads only the definitions whose `platform` (and `operating_system`, when `platform: host`) match the binary it's running in.

The definition for an agent type consists on a single YAML file with three main areas defined below.

We recommend that you read the following sections, but at any time feel free to check the currently available definitions in [its dedicated docs](../agent-control/agent-type-registry/README.md) to see working examples of the explained concepts.

### Agent Type Metadata

Contains top-level fields for the name of the agent type, with a namespace, the version, and the platform this definition targets.

The version used here is not the version of your agent, but **the version of the agent type definition**. For example, at the time of writing this we may use `version: 0.1.0` for our Infrastructure Agent definition, but the version of the actual Infrastructure Agent binary that AC ends up running as sub-agent would be the most recent one (`1.60.1`).

Agent Types are versioned to ensure compatibility with a given configuration values (no breaking changes, see below). As of now, we maintain only one version per agent type and use a fixed `0.1.0` value for it because these definitions are not easily visible to FC, but FC needs to know what are the agent types and their versions to make the metadata visible on New Relic's UI. As of now **we prohibit pushing breaking changes for these definitions, and any exceptions to this need to be validated at least by both AC and FC teams**.

Separately from the agent type `version`, every definition must declare a top-level `protocol_version`. This is **not** a metadata field — it is parsed on its own and versions the **agent-type schema language itself**: the set of fields and their meaning that Agent Control knows how to parse, *including the shape of the metadata block described here*. It is decoupled from both the agent type `version` (semver) and the Agent Control release version. It is a quoted `MAJOR.MINOR` string (for example `"1.0"`); the value **must be quoted**, otherwise YAML interprets `0.1` as a float and the field is rejected.

Because it gates the rest of the document, Agent Control reads and validates `protocol_version` first, at the registry ingestion boundary, *before* the metadata and the other sections are interpreted. Each Agent Control release understands a single maximum protocol version, and the `protocol_version` is treated as a single ordered `MAJOR.MINOR` value. The compatibility rules are:

- Newer than supported (higher `major`, or same `major` with a higher `minor`): rejected. The file is newer than this Agent Control understands.
- Equal to or older than supported: accepted. Agent Control understands every protocol version up to and including the supported one.

For example, an Agent Control that supports protocol version `1.6` accepts everything up to `1.6` (including `0.9` and `1.0`..=`1.6`) and rejects anything newer (`1.7`, `2.0`, ...).

The `platform` field is required, and `operating_system` is required when `platform: host`. The supported combinations are:

- `platform: kubernetes` (no `operating_system`).
- `platform: host` with `operating_system: linux`.
- `platform: host` with `operating_system: windows`.

Any other combination (for example `platform: host` without an OS, or `platform: kubernetes` with one) is rejected at parse time.

This is an example section for the metadata fields, using the Kubernetes definition of the New Relic Infrastructure Agent.

```yaml
namespace: newrelic
name: com.newrelic.infrastructure
version: 0.1.0
protocol_version: "1.0"
platform: kubernetes
# ...
```

The Linux and Windows host variants share the same `namespace`/`name`/`version` and `platform: host`, and differ only in the `operating_system` value:

```yaml
namespace: newrelic
name: com.newrelic.infrastructure
version: 0.1.0
protocol_version: "1.0"
platform: host
operating_system: linux
# ...
```

### Agent Type Variables

This section, defined under the top-level field `variables`, enables the dynamic configuration of the workload created by AC by exposing arbitrary variables. Variables are declared as a flat tree directly under `variables` — there are no per-platform sub-keys. If an agent type supports multiple platforms, each per-platform YAML file declares its own variables independently (they may overlap or differ between platforms).

Variables can be arbitrarily grouped into common fields forming a tree, where the final leaf will determine the actual variable, its type and its allowed contents.

Defining variables is entirely optional, but if no variables are defined then no dynamic configuration will be possible for this sub-agent, AC will be only capable of adding or removing it as a workload using its deployment instructions and at most the environment variables available to AC at the time it's running (see the [deployment](#agent-type-deployment) section below).

The following is a section of the defined configuration variables for the Kubernetes definition of the New Relic Infrastructure Agent. You can read a detailed explanation below.

```yaml
variables:
  chart_values:
    description: "newrelic-infrastructure chart values"
    type: yaml
    required: false
    default: {}
  chart_version:
    description: "nri-bundle chart version"
    type: string
    required: true
  chart_name:
    description: "nri-bundle chart name"
    type: string
    required: false
    default: "nri-bundle"
  chart_repository:
    url:
      description: "chart repository url"
      type: string
      required: false
      default: "https://helm-charts.newrelic.com"
    secret_reference:
      description: "HelmRepository secret reference (secretRef)"
      type: yaml
      required: false
      default: null
```

Here, `chart_repository` is a grouping field that contains two nested variables (`url` and `secret_reference`), while `chart_values`, `chart_version` and `chart_name` are sibling top-level variables.

When referencing these variables elsewhere, as you will see in the [deployment](#agent-type-deployment) and [applying configuration](#applying-configurations) sections, you would access these nested fields using a dot (`.`), as usual for accessing fields in programming languages. For our example, we would use `chart_values`, `chart_version`, `chart_name`, `chart_repository.url` and `chart_repository.secret_reference` respectively.

The variables can theoretically be nested this way indefinitely, but for usability purposes we advise to keep this at a reasonable level.

Each variable name (i.e. every key in the tree, at every level) must match `[A-Za-z0-9_-]` and start with a letter, with a maximum length of 64 characters. In particular, `.` and `:` are not allowed: `.` is reserved for separating nesting levels (as shown above), and `:` is reserved for namespace prefixes when referencing variables (e.g. `${nr-var:variable_name}`, see [Environment variable expansion on configuration values](#environment-variable-expansion-on-configuration-values) below).

#### Variable definition

For the *leaf nodes* of the variable definitions, we currently support the following fields. Fields marked **not enforced** are accepted in the YAML but have no effect on validation or runtime behavior.

##### `description` (`String`)

A description of the variable, for documentation purposes.

##### `classification` (`String`, optional, not enforced)

Sets whether this variable accepts an agent config file as input (`config`) or multiple agent config files (`multi-config`). This is used on Fleet.

##### `deprecated` (`bool`, optional, not enforced)

Flags this variable as being phased out. It exists purely as a marker for humans reading or generating agent type definitions.

##### `type` (`String`)

The value type that is accepted for this variable. As of now, the following types are supported (using the allowed values for the field):

- `string`.
- `bool`.
- `number`: Integer or floating point are supported.
- `yaml`: An arbitrary YAML value, like an array, an object or even a scalar.
- `string_map`: A map of string keys to string values, mainly used to project a set of files into a directory (see `dir_content_from_map` below).

##### `required` (`bool`)

Specifies if providing a value for this variable is required or not. If `required` is `false`, a `default` value of its specified [type](#type-string) needs to be provided, except for `yaml` variables, where an omitted `default` becomes `null`. If `required` is `true`, then a `default` value cannot be specified.

##### `default` (optional)

A default value for this variable, for the cases where no configuration value has been passed for this variable when creating an instance for the agent type. Its value must be of the same type as the one declared for the variable.

In the case of the `yaml` variable type, is recommended to explicitly set a 'null' default value as `default: null`.

### Agent Type Deployment

This actually defines how the workload will be created and managed by AC, and it's defined under the top-level field `deployment`. The shape of `deployment` depends on the [platform](#agent-type-metadata) declared in the metadata: an on-host definition uses [on-host deployment fields](#on-host-deployment-definition) (`executables`, `filesystem`, `packages`, …), and a Kubernetes definition uses [Kubernetes deployment fields](#kubernetes-deployment-definition) (`objects`, …). Each per-platform YAML file describes a single deployment block.

The `deployment` field is required and **cannot be empty**.

#### The role of `variables`

These instructions can be dynamically *rendered* using as inputs the **values** for the [variables](#agent-type-variables) exposed above, environment variables and other internal information exposed by AC. To reference any of these contents we use a template syntax with the form `${<NAMESPACE>:<VARIABLE_REF>}`. The `NAMESPACE` section determines what the `VARIABLE_REF` section represents:

- `nr-var`: a variable exposed as in the previous section. If you defined a variable called `configs.some_toggle` then you can reference it inside the `deployment` section as `${nr-var:configs.some_toggle}`.
- `nr-env`: environment variables. So, if AC started running with an env var called `MY_ENV` defined, it can be used inside the `deployment` section with `${nr-env:MY_ENV}`.
- `nr-sub`: metadata variables related to the current workload populated automatically by AC. It exposes `agent_id` (a unique, human-friendly identifier of the current workload), `filesystem_agent_dir`, `shared_filesystem_dir`, `remote_dir` and, on-host, `packages.<package-id>.dir`.
- `nr-ac`: global metadata used by AC (see [Global metadata list](#global-metadata-list)).

Other namespaces (`nr-path`, `nr-vault`, `nr-file`, `nr-kubesec`, `nr-kubecm`, `nr-azurekv`, `nr-awssm`) are described in [VARIABLE_INTERPOLATION.md](./VARIABLE_INTERPOLATION.md).

When talking about the variables that were defined in the `variables` field for an agent type definition, that can be used as local or received as remote configuration for an agent type instance, we will often use the term configuration values or just **values**.

All of these variable references will be replaced with actual values, either provided with configuration values or their defaults if missing and the variables are not required, on a rendering stage that will create the final instructions for the deployment.

When adding these values as a user, either as a local config for AC (a file in the filesystem for on-host or a ConfigMap for Kubernetes) or as remote configs made available from FC, the format used is a YAML file with the values following the same tree-like structure defined for the variables in the agent type definition, but the *leaf nodes* being the actual values.

For examples of this with actual agent type definitions, see [kubernetes config examples](https://docs.newrelic.com/docs/new-relic-control/agent-control/configuration/#kubernetes-configuration) and [host config examples](https://docs.newrelic.com/docs/new-relic-control/agent-control/configuration/#linux-configuration) in the official New Relic documentation site.

##### Environment variable expansion on configuration values

Any AC environment variable can be referenced within local or remote configuration values using the `${nr-env:<ENVIRONMENT_VARIABLE>}` syntax. During the rendering process, AC will resolve the `ENVIRONMENT_VARIABLE` and replace the placeholder with its corresponding value.

For example, consider the following configuration snippet:

```yaml
config_agent:
  license_key: ${nr-env:LICENSE_KEY}
```

In this case, AC will look for an environment variable named `LICENSE_KEY` and substitute its value into the configuration.

It is important to note that the availability of environment variables depends on the environment where AC is running:

- **On-host installations**: AC will have access to environment variables configured at the systemd service level. Ensure that any required variables are properly defined in the service configuration.
- **Kubernetes deployments**: AC will have access to environment variables attached to the AC Pod. These variables can be defined in the Pod's manifest, typically under the `env` section.

By leveraging this mechanism, you can dynamically inject environment-specific values into your configurations, simplifying deployment and ensuring flexibility across different environments.

The following examples show the deployment block for the Linux, Windows and Kubernetes definitions of the New Relic Infrastructure Agent — each in its own per-platform YAML file.

Linux (`platform: host`, `operating_system: linux`):

```yaml
deployment:
  enable_file_logging: ${nr-var:enable_file_logging}
  health:
    interval: 5s
    initial_delay: 5s
    timeout: 5s
    checks:
      - kind: Process
      - kind: Http
        path: "/v1/status/health"
        port: ${nr-var:health_port}
  packages:
    infra-agent:
      download:
        oci:
          repository: ${nr-var:oci.repository}
          version: ${nr-var:version}
  filesystem:
    config:
      kind: dir
      entries:
        newrelic-infra.yaml:
          kind: file
          text: |
            ${nr-var:config_agent}
    logging.d:
      kind: dir_content_from_map
      source: ${nr-var:config_logging}
  executables:
    - id: newrelic-infra
      path: ${nr-sub:packages.infra-agent.dir}/newrelic-infra
      args:
        - --config
        - ${nr-sub:filesystem_agent_dir}/config/newrelic-infra.yaml
      env:
        NRIA_PLUGIN_DIR: "${nr-sub:shared_filesystem_dir}/infra-agent-ohi-configs"
        NRIA_LOGGING_CONFIGS_DIR: "${nr-sub:filesystem_agent_dir}/logging.d"
        NRIA_STATUS_SERVER_ENABLED: true
        NRIA_STATUS_SERVER_PORT: "${nr-var:health_port}"
        NR_HOST_ID: "${nr-ac:host_id}"
      restart_policy:
        backoff_strategy:
          type: fixed
          backoff_delay: ${nr-var:backoff_delay}
```

Windows (`platform: host`, `operating_system: windows`):

```yaml
deployment:
  enable_file_logging: ${nr-var:enable_file_logging}
  health:
    interval: 5s
    initial_delay: 5s
    timeout: 5s
    checks:
      - kind: Process
      - kind: Http
        path: "/v1/status/health"
        port: ${nr-var:health_port}
  packages:
    infra-agent:
      download:
        oci:
          repository: ${nr-var:oci.repository}
          version: ${nr-var:version}
  filesystem:
    config:
      kind: dir
      entries:
        newrelic-infra.yaml:
          kind: file
          text: |
            ${nr-var:config_agent}
    logging.d:
      kind: dir_content_from_map
      source: ${nr-var:config_logging}
  executables:
    - id: newrelic-infra
      path: ${nr-sub:packages.infra-agent.dir}\\newrelic-infra.exe
      args:
        - --config
        - ${nr-sub:filesystem_agent_dir}\\config\\newrelic-infra.yaml
      env:
        NRIA_PLUGIN_DIR: "${nr-sub:shared_filesystem_dir}\\infra-agent-ohi-configs"
        NRIA_LOGGING_CONFIGS_DIR: "${nr-sub:filesystem_agent_dir}\\logging.d"
        NRIA_STATUS_SERVER_ENABLED: true
        NRIA_STATUS_SERVER_PORT: "${nr-var:health_port}"
        NR_HOST_ID: "${nr-ac:host_id}"
      restart_policy:
        backoff_strategy:
          type: fixed
          backoff_delay: ${nr-var:backoff_delay}
```

Kubernetes (`platform: kubernetes`):

```yaml
deployment:
  health:
    interval: 30s
    initial_delay: 30s
    checks:
      - namespace: ${nr-ac:namespace}
        name: ${nr-sub:agent_id}
        kind: HelmReleaseWorkload
        target_namespace: ${nr-ac:namespace_agents}
  objects:
    values:
      apiVersion: v1
      kind: Secret
      metadata:
        name: values-${nr-sub:agent_id}
        namespace: ${nr-ac:namespace}
      stringData:
        values.yaml: |
          ${nr-var:chart_values}
    release:
      apiVersion: helm.toolkit.fluxcd.io/v2
      kind: HelmRelease
      metadata:
        name: ${nr-sub:agent_id}
        namespace: ${nr-ac:namespace}
      spec:
        targetNamespace: ${nr-ac:namespace_agents}
        releaseName: ${nr-sub:agent_id}
        interval: 30s
        chart:
          spec:
            chart: ${nr-var:chart_name}
            version: ${nr-var:chart_version}
        valuesFrom:
          - kind: Secret
            name: values-${nr-sub:agent_id}
            valuesKey: values.yaml
        # ... omitted for brevity
```

##### Global metadata list

We have some global metadata available both for on-host and k8s. Be aware that the metadata are different.

For **on-host**, we have:

- `host_id`: contains an identifier calculated from the retrieved information about the host, such as the hostname or cloud-related data (when available).
- `filesystem_agent_dir`: contains the absolute path to a dedicated file system directory for this sub-agent. The default value in Linux systems is `/var/lib/newrelic-agent-control/filesystem/<AGENT_ID>`. Note how the agent type definition uses this variable for content added via the `filesystem` field (see below).
- `shared_filesystem_dir`: contains the absolute path to a file system directory shared across all sub-agents. The default value in Linux systems is `/var/lib/newrelic-agent-control/shared-filesystem`. Unlike `filesystem_agent_dir`, it is **not** suffixed with the agent id. Used by the `shared_filesystem` field (see below).
- `remote_dir`: contains the absolute path to Agent Control's data directory (the parent of the `filesystem`, `shared-filesystem` and package directories). The default value in Linux systems is `/var/lib/newrelic-agent-control`. A `copy_from_file` source must resolve to a path within this directory.

For **k8s**, we have:

- `namespace`: the namespace where Agent Control and Flux will be created.
- `namespace_agents`: the namespace where sub-agents will be created. Due to a [limitation in the `k8s-agents-operator`](https://github.com/newrelic/k8s-agents-operator/blob/92c19208864f051f03f457ee04b772fca5042162/api/v1beta1/instrumentation_webhook.go#L110C27-L110C72), Instrumentation CRs are created in this namespace too.

#### On-host deployment definition

The following fields are used for configuring the on-host deployment of a sub-agent.

##### `executables`

Instructions to actually run the sub-agent process. It is composed of the following fields:

- `id`: Required. Unique identifier of the executable within the agent type. It must contain 32 characters at most, only lowercase letters, digits and dashes (`-`), start with a letter, and not be `nr-verify` or `nr-post-download-hook`, which Agent Control reserves for the processes it runs itself. AC uses it to name the Linux cgroup it keeps for the executable (experimental `--experimental-detach-sub-agents-on-stop` flag), and the rule also fits the name of a Windows Job Object. An agent type with an invalid or duplicated id is rejected when it is loaded. It is not templated: variable references are not accepted in it.
- `path`: Full path to the executable binary. A string.
- `args`: Command line arguments passed to the executable. This is an array of string.
- `env`: A key-value mapping of environment variables and their respective values. Strings.
- `restart_policy`: How the sub-agent should behave if it ends execution. If this policy limits are exceeded the sub-agent will be marked as unhealthy (see [Health status](#health-status) below) and not restarted anymore. Accepts the following fields:
  - `backoff_strategy`: Timing-related configuration for the restart, to prevent wasteful crash-loops. Accepts the following values:
    - `type`: either `fixed`, `linear` or `exponential`.
    - `backoff_delay`: Time between restarts. This is a time string in the form of `10s`, `1h`, etc.
    - `max_retries`: Maximum number of restart tries. A number.
    - `last_retry_interval`: Time interval for the back-off number of retries to maintain its number. That is, if the process spends more than this interval after the restart policy was triggered, the restart policy values like the current tries or the back-off delays will be reset.  This is a time string in the form of `10s`, `1h`, etc.

As of now, the `executables` field is array and is actually **optional**. This was intended to cover the APM agents use case for on-host, in which the agents are not processes but libraries or plugins injected to other processes, customer applications, whose lifecycle AC must not manage (see [*Agent-less* supervisors](#agent-less-supervisors) below). However, this is **not yet supported**. An agent without `executables` is accepted as valid, but AC will just spawn an internal supervisor structure for the sub-agent without actually doing anything besides checking health, if it was configured.

##### `filesystem`

Represents the file system configuration for the deployment of a host agent.
Consisting of a set of directories (map keys) which in turn contain a set of files (nested map keys)
with their respective content (map values).

The contents defined here will be written to the sub-agent's dedicated directory for filesystem
files, which can be referenced in other fields via the variable `${nr-sub:filesystem_agent_dir}`.

The files can be hardcoded, with the contents possibly containing templates, or the whole set of
files can be templated, so a directory contains an arbitrary number of files (a place to use a
`string_map` variable type). **The paths cannot be templated individually.**

Every directory and every file is declared with a `kind`, and directory trees are built recursively via an `entries:` field. A directory's contents can also be templated from a `string_map` variable using `kind: dir_content_from_map`, the map's keys become filenames and the values become file contents. File contents are plain text, so this works for any text-based file format, not just YAML.

Each key names a single entry at its own level — it must be a single path segment (a leaf), not a slash-separated sub-path. A nested directory has to be spelled out level by level with explicit `kind: dir` + `entries:` blocks; a key such as `newrelic-infra/newrelic-integrations/logging` is rejected. Declare it as:

```yaml
newrelic-infra:
  kind: dir
  entries:
    newrelic-integrations:
      kind: dir
      entries:
        logging:
          kind: dir
```

This applies to projected filenames too: the keys of a `string_map` used by `dir_content_from_map` must also be single segments.

The example below uses these variables:

```yaml
variables:
  config_agent:
    description: "Newrelic infra configuration"
    type: yaml
    required: false
    default: ""
  config_logging:
    description: "map of logging config file names to their contents"
    type: string_map
    required: false
    default: {}
```

And this `filesystem` block:

```yaml
filesystem:
  newrelic-infra.yaml:
    kind: file
    text: |
      ${nr-var:config_agent}

  config:
    kind: dir

  logging.d:
    kind: dir_content_from_map
    source: ${nr-var:config_logging}

  agent:
    kind: dir
    entries:
      data:
        kind: dir
      newrelic-infra.yaml:
        kind: file
        text: |
          ${nr-var:config_agent}
```

###### Worked examples

Given these user-supplied values:

```yaml
config_agent: |
  license_key: REDACTED
  log:
    level: info

config_logging:
  syslog.yaml: |
    logs:
      - name: syslog
        file: /var/log/syslog
```

The runtime produces the following on disk under `${nr-sub:filesystem_agent_dir}`. Each kind is shown in isolation.

**`kind: file`**: single file rendered from the templated `text:` field. It survives agent-control stop and restart.

```
newrelic-infra.yaml      ← contents from ${nr-var:config_agent}
```

**`kind: dir`**: an explicitly declared directory. With no `entries:` it's just an empty directory; with `entries:` it builds a tree, where each child is itself any of the three kinds, including another `dir`, so recursion is uniform.

```
config/                  ← empty

agent/
├── data/                ← empty
└── newrelic-infra.yaml  ← contents from ${nr-var:config_agent}
```

**`kind: dir_content_from_map`**: a directory whose entries are projected from a `string_map` variable at deploy time. Map keys become filenames; map values become file bodies.

```
logging.d/
└── syslog.yaml          ← contents from config_logging["syslog.yaml"]
```

###### Entry kinds reference

**`file`** — a single file whose bytes come from exactly one of `text` (inline content) or `copy_from_file` (a copied source file).

| Field            | Required | Default | Description                                                                                                      |
|------------------|----------|---------|------------------------------------------------------------------------------------------------------------------|
| `kind`           | yes      | —       | Must be `file`.                                                                                                  |
| `text`           | *        | —       | Inline file body. May reference `${nr-var:…}` / `${nr-sub:…}`. Mutually exclusive with `copy_from_file`.         |
| `copy_from_file` | *        | —       | Path of a source file whose bytes are copied into this entry (e.g. a binary from a package dir). Mutually exclusive with `text`. |

*Exactly one of `text` or `copy_from_file` is required. `copy_from_file` copies the source byte-for-byte, preserving its permissions (e.g. the executable bit on Unix), and its source must resolve to a path within `${nr-sub:remote_dir}`. An existing destination is replaced (the copy is staged next to it and renamed over it) rather than overwritten in place, so it can be the binary of a running process. Replacing the file does not restart that process.

**`dir`** — an explicitly declared directory. Its children, if any, live under `entries:`.

| Field        | Required | Default | Description                                                                                                                                                |
|--------------|----------|---------|------------------------------------------------------------------------------------------------------------------------------------------------------------|
| `kind`       | yes      | —       | Must be `dir`.                                                                                                                                             |
| `entries`    | no       | `{}`    | Map of child entries (any kind). Recursive. Each key must be a single path segment, not a sub-path.                                                        |

**`dir_content_from_map`** — a directory whose set of files is computed at deploy time from a `string_map` variable. The map's keys become filenames; the values become file contents.

| Field        | Required | Default | Description                                                                                                            |
|--------------|----------|---------|------------------------------------------------------------------------------------------------------------------------|
| `kind`       | yes      | —       | Must be `dir_content_from_map`.                                                                                        |
| `source`     | yes      | —       | Reference to a `string_map` variable (`${nr-var:…}`).                                                                  |

##### Filesystem entry lifecycle

Every `file` and `dir` entry survives sub-agent stop, restart, and config-apply: nothing is wiped at those points. `write` only ever overwrites the paths it declares; it never touches anything else on disk, so agent-process-created files (declared or not) are left alone.

**`dir_content_from_map` is the one exception**: instead of reconciling individual files like a `dir`, its whole directory is treated as a single unit, fully derived from its `string_map` variable. Every write deletes the directory and recreates it from the current map, rather than merging changes into what's already there. Like a `file: text` entry, its on-disk content is entirely determined by the current variable value, so unchanged variables produce the exact same files across a stop, restart, or config-apply, and a key removed from the map is gone after the next write. Unlike `file`/`dir`, though, this reconciliation is unconditional: any content that lands in the directory by other means (for example, the agent process writing into it) is wiped on every write too, not only when the map itself changes.

**On start, Agent Control reclaims top-level paths that are no longer declared at all** under the sub-agent's filesystem directory. Declared `dir`'s contents are kept.

**Removed from fleet.** When an agent is removed from the fleet config (via remote config or by being absent at AC startup after a previous deploy), its entire filesystem directory is deleted by `ResourceCleaner`, regardless of what it contains.

**Write order is deterministic.** Within a `dir` (and among top-level `filesystem`/`shared_filesystem` entries), entries are written in alphabetical order by name, and each file is fsynced before the next one starts. An entry that depends on another can rely on this by naming convention — e.g. `infra-agent-ohi-binaries` is written, and durable on disk, before `infra-agent-ohi-configs`.

##### `shared_filesystem`

Like [`filesystem`](#filesystem), but the tree is written under a directory **shared across all sub-agents** (`${nr-sub:shared_filesystem_dir}`, e.g. `/var/lib/newrelic-agent-control/shared-filesystem`) instead of the per-agent directory. It accepts the exact same schema (`kind: file | dir | dir_content_from_map`, nested `entries:`, and `copy_from_file`).

This lets one sub-agent expose files to another that Agent Control does not supervise directly. For example, an On-Host Integration (OHI) agent type can write its configuration and copy its binary into the shared location so the infrastructure agent (a separate sub-agent) can discover and run it:

```yaml
shared_filesystem:
  # OHI configuration the infrastructure agent reads.
  infra-agent-ohi-configs:
    kind: dir
    entries:
      nri-redis.yaml:
        kind: file
        text: ${nr-var:config}
  # OHI binary, copied from this agent's package dir into the shared location.
  infra-agent-ohi-binaries:
    kind: dir
    entries:
      nri-redis:
        kind: file
        copy_from_file: ${nr-sub:packages.nri-redis.dir}/nri-redis
```

> **Restarting an integration after a binary update.** Replacing a binary does not restart the integration running it. In the case of the infrastructure agent, it restarts an integration when its config file is written, and Agent Control writes every declared file on each apply, even if its content is unchanged. Entries are written in alphabetical order, so to achieve that behavior, we declare the config under a name that sorts after the binary's (e.g. `infra-agent-ohi-binaries` before `infra-agent-ohi-configs`): the config is then rewritten right after the new binary is in place.

> **Cleanup.** When a sub-agent is uninstalled, Agent Control removes the shared paths it declares: `kind: file` entries and whole `dir_content_from_map` directories. A `kind: dir` is treated as a co-owned drop-zone shared with other agents and is never removed. Files left behind by an agent that was removed while Agent Control was stopped are reclaimed at the next startup.

##### `packages`

Defines OCI packages containing the executables and data to be downloaded and installed for the sub-agent.
This is a map where keys are package identifiers and values contain package metadata and download configuration.

The value yaml look like:

```yaml
  download:
    oci:
      repository: ${nr-var:oci.repository}
      version: ${nr-var:version}
      public_key_url: https://publickeys.newrelic.com/g/agent-control-oci/global/nrinfraagent/jwks.json
```

Note that a Package version. Can be:
- A tag (`v1.0.0`)
- A digest (`@sha256:...`)
- Both tag and digest (`v1.0.0@sha256:...`), when both are specified the digest takes precedence.

`public_key_url` is an optional field, when not configured signature verifications is skipped and logged with warn level.

> [!WARNING]
> The package in the OCI repository **MUST** follow a specific [structure](./package_manager.md#package-structure).

**Post-Download Hook:**

The `post_download_hook` is an optional field that allows executing a custom script as part of installing the package. This is useful for:
- Installing system dependencies
- Compiling native code
- Performing system configuration
- Validating installation requirements
- Running setup scripts that cannot be handled through simple file extraction

The hook runs with a hardcoded timeout of 300 seconds (5 minutes) and is not configurable. If the script exits with a non-zero status code, the package installation fails and the sub-agent's executables are not started. On failure the package is **not** removed from disk; the hook is re-attempted on the next install.

> [!IMPORTANT]
> The hook runs on **every** install, not only when a new version is downloaded. If the package version is already present on disk, Agent Control skips the download, signature verification and extraction, **but it still runs the hook**. Because `install()` is invoked on every sub-agent start (i.e. every Agent Control restart) and on every config apply (as well as on version changes and rollbacks to an already-present version), the hook can run frequently. **Write hooks to be idempotent, fast and deterministic.**

```yaml
  post_download_hook:
    path: /bin/bash           # or just "bash" (searches in PATH)
    args:
      - /absolute/path/to/script.sh
      - --arg1
      - --arg2
    env:
      PACKAGE_VERSION: ${nr-var:version}
      CUSTOM_VAR: some-value
```

Fields:
- `path`: Path to the command/interpreter. Can be absolute (e.g., `/bin/bash`, `C:\Windows\System32\cmd.exe`) or relative (e.g., `bash`, `python3`, `cmd`) which will be searched in the system PATH. **Required**.
- `args`: List of arguments passed to the command. The structure depends on your use case (see examples below). Optional, defaults to an empty list.
- `env`: Optional map of environment variables passed to the script process.

The script execution environment includes:
- `PACKAGE_DIR`: Automatically set to the package installation directory
- Current working directory: Set to the package directory
- `stdout`: Captured and logged at debug level on success, and included in the warning log on failure
- `stderr`: Captured and logged on failure

> [!NOTE]
> `path` is executed as is: scripts must already be executable in the OCI package, or be invoked through an interpreter (for example `path: bash` with `args: [./install.sh]`).

**Linux Examples:**

```yaml
# Using bash from PATH with absolute script path
post_download_hook:
  path: bash
  args:
    - /opt/newrelic/install.sh
    - --check-dependencies
  env:
    AGENT_VERSION: ${nr-var:version}

# Using absolute interpreter path
post_download_hook:
  path: /usr/bin/python3
  args:
    - /opt/newrelic/setup.py
    - --install

# Using relative script path (relative to package directory)
post_download_hook:
  path: bash
  args:
    - ./install.sh
    - --verbose

# Direct binary execution without arguments
post_download_hook:
  path: /usr/bin/validate-system
  args: []
```

**Windows Examples:**

```yaml
# Using cmd.exe with /c flag
post_download_hook:
  path: cmd
  args:
    - /c
    - C:\newrelic\install.bat
    - --check-dependencies
  env:
    AGENT_VERSION: ${nr-var:version}

# Using PowerShell
post_download_hook:
  path: powershell
  args:
    - -ExecutionPolicy
    - Bypass
    - -File
    - C:\newrelic\setup.ps1

# Direct batch script execution (Windows can execute .bat/.cmd directly)
post_download_hook:
  path: C:\newrelic\install.bat
  args:
    - --verbose
```

**Complete package example:**

```yaml
    packages:
      ebpf-agent:
        download:
          oci:
            repository: ${nr-var:oci.repository}
            version: ${nr-var:version}
        post_download_hook:
          path: bash
          args:
            - ./install.sh
            - --check-dependencies
          env:
            AGENT_VERSION: ${nr-var:version}
```

**Accessing Package Contents:**

After installation, the package directory path is available via the reserved variable `${nr-sub:packages.<package-id>.dir}`, where `<package-id>` is the key used in the packages map.

**Example:**

In this example:
- A package named `infra-agent` is downloaded from an OCI registry
- The package installation directory is referenced in the executable path using `${nr-sub:packages.infra-agent.dir}`

```yaml
    packages:
      infra-agent:
        download:
          oci:
            repository: ${nr-var:oci.repository}
            version: ${nr-var:version}
    executables:
      - id: newrelic-infra
        path: ${nr-sub:packages.infra-agent.dir}\\newrelic-infra.exe
```

##### `enable_file_logging` (`bool`)

When set, this redirects the `stdout` and `stderr` of the created process to files inside AC's logging directory (see [on-host troubleshooting](https://docs.newrelic.com/docs/new-relic-control/agent-control/troubleshooting/#linux-hosts-troubleshooting) in the official public documentation). These log files will reside inside a directory dedicated to the current sub-agent, identifiable by its `agent_id`.

##### `health` (on-host)

Enables periodically checking the health of the sub-agent. See [Health status](#health-status) below for more details. Accepts the following values:

- `interval`: Periodicity of the check. A duration string. Default `60s`.
- `initial_delay`: Initial delay before the first health check is performed. A duration string. Default zero.
- `timeout`: Maximum duration an HTTP health check may run before considered failed. A duration string. Default `15s`.
- `checks`: An explicit list of health checks to run. Each entry is discriminated by a `kind:` field. If `checks` is omitted or empty, no health thread is spawned and health is not reported. The aggregate result is unhealthy as soon as any single check is unhealthy. Supported kinds:
  - `Process`: aggregates the health of the supervised executables. It surfaces launch failures (unable to spawn the binary), restart-policy exhaustion, and healthy-after-warmup transitions. Takes no parameters. Only makes sense when the agent type declares `executables`. Declaring it more than once is not allowed.
  - `Http`: queries an HTTP endpoint and derives health from its status code. Fields:
    - `host`: string, defaults to `127.0.0.1`.
    - `path`: string, defaults to `/`.
    - `port`: number, defaults to `80`.
    - `headers`: key-value pairs for authentication or other required info.
    - `healthy_status_codes`: the status codes that mean a healthy state. If not set, the 2xx range is considered healthy and everything else unhealthy.
  - `File`: reads a file and expects a specific health-payload schema. Failing to read the file, or reading a payload indicating an unhealthy state, marks the sub-agent as unhealthy. Fields:
    - `path`: string, path to the health-status file.

Example combining supervised-process health with an HTTP probe:

```yaml
health:
  interval: 30s
  initial_delay: 60s
  timeout: 5s
  checks:
    - kind: Process
    - kind: Http
      path: "/v1/status/health"
      port: ${nr-var:health_port}
```

If `health:` is omitted, or `checks` is empty, no health checking is performed and the sub-agent does not report health at all — the restart policy will still be honored, but its outcome is not surfaced as unhealthy.

#### Kubernetes namespace usage

Agent Control in Kubernetes uses two distinct namespaces for resource management:

- **Agent Control namespace (`namespace`)**: This is where Agent Control, Flux, and their supporting resources are created and managed.
- **Agents namespace (`namespace_agents`)**: This is dedicated to sub-agents and their managed resources. Ideally, Instrumentation CRs should be in the Agent Control namespace, but due to a [limitation in the `k8s-agents-operator`](https://github.com/newrelic/k8s-agents-operator/blob/92c19208864f051f03f457ee04b772fca5042162/api/v1beta1/instrumentation_webhook.go#L110C27-L110C72), they must be in the same namespace as the operator.

This separation makes it more secure. That way, agents can't use Flux or Agent Control Service Accounts with wide privileges. When defining agent types or configuring deployments, ensure that resources are created in the correct namespace. The variables `${nr-ac:namespace}` and `${nr-ac:namespace_agents}` are available for templating these values in your agent type definitions.

#### Kubernetes deployment definition

The following fields are used for configuring the Kubernetes deployment of a sub-agent.

##### `health` (Kubernetes)

The health configuration for Kubernetes. See [Health status](#health-status) below for more details. Accepts the following values:

- `interval`: Periodicity of the check. A duration string. Default to 60s.
- `initial_delay`: Initial delay before the first health check is performed. A duration string. Default to zero.
- `checks`: An optional list of Kubernetes resources to health-check. If omitted or empty, health checking is disabled for this sub-agent. Each entry accepts:
  - `name`: The name of the Kubernetes object (supports template variables).
  - `namespace`: The namespace where the object lives (supports template variables).
  - `kind`: The kind of resource to check. One of:
    - `Deployment`, `DaemonSet`, `StatefulSet`: checks the named workload directly. If the resource does not exist, the sub-agent is considered healthy (a missing workload is not treated as a failure). Health is computed considering the workload's status. Eg: desired vs. available replicas.
    - `Instrumentation`: checks a New Relic Instrumentation CR. If the resource does not exist, the health check reports an error.
    - `HelmReleaseWorkload`: checks the named HelmRelease CR **plus** the Deployment, DaemonSet, and StatefulSet workloads belonging to the release (discovered via the Flux label `helm.toolkit.fluxcd.io/name`). If the HelmRelease CR does not exist, the health check reports an error.
  - `target_namespace`: the namespace where the Helm-deployed workloads run. Defaults to `namespace`. Use this when the HelmRelease installs workloads into a different namespace than the one containing the HelmRelease CR itself.

Example for a Helm-based agent deploying workloads into a separate namespace:

```yaml
health:
  interval: 30s
  initial_delay: 30s
  checks:
    - namespace: ${nr-ac:namespace}
      name: ${nr-sub:agent_id}
      kind: HelmReleaseWorkload
      target_namespace: ${nr-ac:namespace_agents}
```

Example for an APM agent using an Instrumentation CR:

```yaml
health:
  interval: 30s
  initial_delay: 30s
  checks:
    - namespace: ${nr-ac:namespace_agents}
      name: ${nr-sub:agent_id}
      kind: Instrumentation
```

Example checking individual workload kinds explicitly:

```yaml
health:
  interval: 30s
  initial_delay: 30s
  checks:
    - namespace: ${nr-ac:namespace_agents}
      name: my-deployment
      kind: Deployment
    - namespace: ${nr-ac:namespace_agents}
      name: my-daemonset
      kind: DaemonSet
    - namespace: ${nr-ac:namespace_agents}
      name: my-statefulset
      kind: StatefulSet
```

> [!NOTE]
> In the example above the agent will be considered **unhealthy** if any of the corresponding resources is found but
> its status doesn't meet the workload criteria. This allows supporting agents with configurable workloads.

##### `objects`

Key-value pairs of the [Kubernetes Objects](https://kubernetes.io/docs/concepts/overview/working-with-objects/) to be created by this sub-agent on deployment. The key is an internal identifier of the object, while the value is the object itself which accepts the following values:

- `apiVersion`, a string.
- `kind`, a string.
- `metadata`: Accepting the following:
  - `name`, a string.
  - `namespace`, a string.
  - `labels`: key-value pair of strings representing Kubernetes labels.
- And a collection of arbitrary fields representing the actual data (e.g. the `spec`) of the object.

Most of Agent Control sub-agents currently deploy [Flux](https://fluxcd.io) CRs which end up in helm chart installation.

You can check an [existing agent type with a Kubernetes deployment](../agent-control/agent-type-registry/newrelic/kubernetes-com.newrelic.infrastructure-0.1.0.yaml) as an example. This file includes all necessary Flux CR configurations required for Agent Control to manage sub-agent deployments effectively. It serves as a comprehensive reference for understanding the integration and deployment process.

## Where agent type definitions come from

Before AC can create a sub-agent, it must resolve the agent type referenced in your config (for example `newrelic/com.newrelic.infrastructure:0.1.0`) to an actual definition. AC looks for that definition in three sources, in a fixed order of precedence. The **first source that provides a matching definition wins**, so the order is:

1. **Custom (local) definitions** — highest precedence. These are YAML files you place in AC's dynamic agent types directory (on-host: `/etc/newrelic-agent-control/dynamic-agent-types`), read from disk at startup. A custom definition whose id matches a built-in one **overrides** the built-in. If two custom files declare the same id, the one whose file name sorts last wins.

   > Custom definitions are intended for **development and testing only**, not for production use. They are a way to iterate on a definition locally before it is shipped as an embedded definition or published to a remote registry.
2. **Embedded (built-in) definitions** — the agent types shipped with AC. They are compiled into the binary, so they are always available with no network or filesystem dependency. The currently embedded definitions are listed in the [agent type registry](../agent-control/agent-type-registry/README.md).
3. **Remote definitions** — lowest precedence. If the agent type is not found locally, AC fetches it from an OCI registry.

Only definitions that target the environment of the running binary are considered: the on-host binary only sees `host` definitions matching its operating system, and the Kubernetes binary only sees `kubernetes` definitions (see [Agent Type Metadata](#agent-type-metadata)). A definition that targets a different platform is treated as not found, so the lookup falls through to the next source.

This precedence is what makes the custom directory useful for development: you can add a brand-new agent type, or iterate on and override an existing one, simply by dropping a file there — without rebuilding AC or editing the embedded registry — while still falling back to the built-in and remote sources for everything else. For a step-by-step walkthrough of adding a custom on-host agent type, see the [development guide in the agent type overview](./agent_type.md#development-custom-agent-types).

Whichever source a definition is headed for, you can check its schema (required fields, field types, and format
constraints) and semantics (every `${nr-var:X}` reference in `deployment` has a matching `variables` declaration)
beforehand, without running AC at all, using the `agent-type validate` subcommand shipped with the CLI binaries:

```sh
newrelic-agent-control-cli agent-type validate --file <path-to-file>.yaml
```

Or, without installing the binary, via the published Docker image, mounting the directory that contains the file:

```sh
docker run --rm -v "$(pwd)":/data newrelic/newrelic-agent-control-cli:latest \
  agent-type validate --file /data/<path-to-file>.yaml
```

## Applying configurations

The first time it runs, whether it's using static configs or when already running and receiving remote configuration values from FC, AC will create an internal entity called a *supervisor* for each of the declared sub-agents. Each of these supervisors have the following responsibilities:

1. Retrieve the configuration available for it, either locally or by listening for remote if FC is enabled.
2. Attempt to render the actual, effective config that the sub-agent will have.
3. If the render is successful, attempt to deploy (spawn process or create Kubernetes resources) the sub-agent using the effective config.
4. Once the sub-agent is deployed:
  - Perform regular health checks.
  - Restart it if it crashes, according to the configured restart policy (for on-host).
  - Assure that the resources match the ones defined in the agent-type (for k8s).
5. If Fleet Control is enabled, the supervisor will listen for incoming remote configs different from the one currently in use:
  - When receiving one, the supervisor will stop its workload and restart from step 1 again.
  - If an empty config is passed it means that this agent should be retired, so the supervisor will just stop its workload and exit.
6. On failure of rendering or deployment, the supervisor will be kept alive, but will report itself as unhealthy. If FC is enabled, this offers the user the possibility of pushing a new remote config, in case the sub-agent was left in a bad state due to receiving an invalid one.

Agent Control itself shares much of the behavior of a supervisor, that's how, if FC is enabled, it can receive remote configs (mainly the desired list of sub-agents) and apply them.

### A note on the *effective config*

When we mention a sub-agent's effective config, we actually mean [a concept from the OpAMP protocol](https://github.com/open-telemetry/opamp-spec/blob/main/specification.md#effectiveconfig-message). It consists on the configuration values that can be received remotely from an OpAMP server, so it does not necessarily (and often just won't) match the configuration of the workload itself. The configuration values are expected to couple with the agent type definition to render the final instructions on how to render agents. You can assume that the effective config is more for the *supervisor* than for the sub-agent itself.

Of course, these values might still contain your observability agent's own config among the rest of the values, but it should not be assumed that these values fully determine and represent the actual state of your agent's config at all times. For example, if your agent is designed in a way that can accept remote configs through other means (like over the network) that take precedence over the config it first runs with or the configs present in files it watches (as these could be rendered by the supervisor), integrating your agent with AC does not make it aware of these other configuration means, so a mismatch of what we call the *effective config* vs the *actual config of your agent* is to be expected.

The following flowchart illustrates the config application of a sub-agent via its supervisor, though it omits the health checks and its explicit reporting (along the effective config) to FC.

```mermaid
%%{ init: { 'theme': 'neutral' }}%%
flowchart TB
    classDef central fill:#00E580;
    classDef optional stroke-dasharray: 2 2

    AC@{ label: Agent Control process }
    ACC@{ shape: doc, label: "AC config values
      (local or remote)"}
    S@{ shape: procs, label: Agent Supervisor }
    C@{ shape: doc, label: "Sub-agent config values
      (local or remote)"}
    T@{ shape: doc, label: Agent type definition}
    A@{ shape: diamond, label: Render }
    G@{ shape: lean-r, label: Rendered Agent }
    P@{ label: Config assets }
    D@{ shape: diamond, label: Deploy }
    DA@{ label: Deployed Agent }
    F@{ shape: doc, label: Effective config }

    AC -->|reads or listens for| ACC
    AC -->|creates| S
    S -->|read or listen for| C
    S -->|for| T
    C & T --> A
    A -->|ok| G
    G -.->|"persists (if any)"| P
    G --> D
    G -->|has| F
    DA -.->|"reads (if any)"| P
    A & D -->|error| S
    D --> DA

    class AC central
    class C central
    class ACC central
    class T central
    class DA central
    class F central

    class P optional
```

## Health status

The health status that AC reports to FC follows the [definition of component health used by the OpAMP protocol](https://github.com/open-telemetry/opamp-spec/blob/main/specification.md#componenthealth-message). Essentially, for each sub-agent we will send the following information:

- If it is healthy or not.
- The time the sub-agent was started (as UNIX time in nanoseconds).
- The time of the last health check (as UNIX time in nanoseconds).
- A **status** message using agent-specific semantics.
- If the sub-agent is unhealthy, a human-readable error message commonly called **last error**.
- Optionally, we are capable of sending this same information for arbitrary levels of subcomponents, representing a composite, more granular health. As of now, this information won't be used by FC.

However, we don't offer the same degree of support for agent type authors to populate this information, and in some cases we provide this information internally from AC. Where complete support is offered, the author of the agent type is ultimately responsible for the contents of the health messages built (for example, ensuring the status message uses agent-specific semantics or the error message is human-friendly).

### Health for On-host

#### HTTP

Currently, HTTP support for on-host health checks is kept simple. With the host, path and port provided in the agent type definition, AC will compose a URL and the supervisor for any of these sub-agents will periodically perform an HTTP `GET` request to it. The response body of this request converted to UTF-8 will be used as the health status message.

If the status code is in the 200's (successful) or one of the configured in the list of allowed status codes the sub-agent will be reported as healthy. If the request times out or the status code is not one defined as healthy, AC will report the sub-agent as unhealthy, using `"Health check failed with HTTP response status code <CODE>"` as the last error string.

#### File

With file-based health checks, a YAML file is expected to be present at the location configured, with the following format:

```yaml
healthy: false
status: "some agent-specific message"
last_error: "some error message" # optional, for the case healthy == false
start_time_unix_nano: 1725444000
status_time_unix_nano: 1725444001
```

AC will periodically attempt to read this file and forward its contents as a health message. If `health` is `true`, but there are contents for `last_error`, the latter will be ignored and the check will be considered healthy.

The workload is responsible for keeping this file updated over time, as AC will not check that property. It will only parse and propagate the values as the health message.

The file-based health check is implemented for the New Relic APM agents, and is leveraged internally when running on Kubernetes. See [Instrumentation CR](#instrumentation-cr) and [APM](#apm) for details.

### Health on Kubernetes

The approaches followed by on-host are not trivial to implement for Kubernetes, and Kubernetes already provides built-in mechanisms to inspect the health of its resources, so AC leverages these built-ins.

Health checking for Kubernetes is driven by the `checks` entries declared in the agent type's `health` configuration (see [`health` (Kubernetes)](#health-kubernetes) above). Each check targets one resource by name, namespace, and kind, and the operations performed depend on the kind. If no `checks` are declared, health checking is disabled for the sub-agent.

The nature of all these checks is all in all very similar. It involves mostly querying the Kubernetes API server for a certain resource, looking up specific fields of its object representation (like its `status` or its `metadata`), and performing an evaluation of the values contained within them. The only difference is that the structure of the Instrumentation objects is defined by New Relic, while the remaining ones are defined by Kubernetes itself or by well-known tooling of the Kubernetes ecosystem such as Helm.

For agents that do not define Helm releases, how they work, and the Instrumentation CRD, see [*Agent-less* supervisors](#agent-less-supervisors) below.

#### Helm releases

If the agent type's deployment section for Kubernetes defined Helm releases, the health check will query different information sources and evaluate their contents with resource-specific logic. If any of these evaluations determine as unhealthy, the sub-agent will be considered unhealthy.

The sources inspected are listed below:

##### Helm Release

AC will attempt to retrieve the `status` field of the Helm release object. Inside this `status` it will retrieve a list of conditions and check if the `ready` condition exists and is true, which means healthy. If it's false, it will consider this check unhealthy and emit a message as last error.

##### StatefulSets

For [StatefulSets](https://kubernetes.io/docs/concepts/workloads/controllers/statefulset/), AC will set healthy whenever the number of replicas matches the number of ready replicas.

##### DaemonSets

With [DaemonSets](https://kubernetes.io/docs/concepts/workloads/controllers/daemonset/), the health check will evaluate if the number of pods is the desired one, if no pods are unavailable, and in the case the DaemonSet upses the rolling update strategy, if all pods are running the latest version.

##### Deployment

For [Deployments](https://kubernetes.io/docs/concepts/workloads/controllers/deployment/), AC will set healthy whenever there are no unavailable replicas and the available replicas are not fewer than the desired replicas.

#### Instrumentation CR

The Instrumentation is a custom resource defined by New Relic to represent the status of agents inside Kubernetes, mostly to enable the use case of supervising [*Agent-less* workloads](#agent-less-supervisors). Much of the information specified here will contain details specific to them and how they work on Kubernetes, mentioning components such as the Kubernetes Operator or the Sidecar. Retrieving the health information of Instrumentations is a completely custom procedure that is not strictly related to Kubernetes beyond the retrieval of the resource itself.

As of now, the health check for Instrumentations involves reading their `status` value, which should contain the following fields:

- `podsMatching` is the number of pods which match the `Instrumentation.spec.podLabelSelectors` and `Instrumentation.spec.NamespaceLabelSelectors`.
- `podsHealthy` is the number of pods which match based on `podsMatching` and `podsInjected` (see below) and the operator (see below) was able to get:
  - The correct pod IP/port.
  - A health response which had a healthy status reported via the YAML field `healthy`.
  - An HTTP status code of `200`.
- `podsInjected` is the number of pods which matched the Instrumentation based on `podsMatching` which had the health sidecar injected.
- `podsNotReady` is the number of pods which are not in a ready state (`Pod.status.phase` != `"Running"`) `podsMatching` and `podsInjected`.
- `podsOutdated` is the number of pods which match based on `podsMatching` and `podsInjected`, but where there's a mismatch between the `Instrumentation.generation` and the injected pod's annotation (to identify changes to the spec).
- `podsUnhealthy` is the number of pods which failed a health check, either because the operator couldn't get the pod's IP or port, communication issues, timeout, non-200 HTTP status, failure to decode the HTTP response, and lastly the `last_error` field in the response.
- `unhealthyPodsErrors` is a list of pods (`namespace.name/pod.name`) and either the last error from the response or the error from the operator while trying to collect health.
  - `pod` is the name of the pod.
  - `last_error` is the error string.

As of now, the logic determining if a sub-agent is the following:

- `podsNotReady` must be 0.
- `podsUnhealthy` must be 0.
- `podsHealthy` must be more than 0.
- `podsMatching` must be more than 0.
- `podsInjected` must be equal to `podsMatching`.

If unhealthy, the `last_error` field will be populated with the Instrumentation status' `unhealthyPodsErrors` field.

## *Agent-less* supervisors

If we hadn't mentioned the possibility of *agent-less* supervisors before, you might have asked yourself if all the agents that AC can support are limited to ones where an actual, stand-alone *process* (either traditional one on a server or Kubernetes-based such as a pod) is running. After all, the main example of supported agent type is the Infrastructure Agent, a separate binary that is intended to run alongside the customer business workload, but separate from them.

It turns out that there are other use cases for which New Relic Control might be useful where a process either does not exist or must not be managed by AC. [APM](https://docs.newrelic.com/docs/apm/new-relic-apm/getting-started/introduction-apm/) is one of them.

### APM

With APM, a customer instruments some existing application by plugging in a shared object, library, or some other plug-in component to the programming language runtime. For example, you could add some Java-specific command line options pointing to the New Relic Java agent's JAR file when running your Java application, so the agent is hooked into the JVM. In this case, the only process is the actual customer application, whose lifecycle must not be managed by AC as opposed to a separate observability agent.

This is why AC supports defining agent types that do not include any actual stand-alone process but otherwise have observability agent functionality, can receive remote configs and expose health information. As of now, this is mostly supported in Kubernetes only, with on-host planned for the future.

#### APM supervisors on Kubernetes

The APM use case for Kubernetes is supported by using some additional components that run in the cluster alongside AC. The main one is [Kubernetes APM auto-attach](https://docs.newrelic.com/docs/kubernetes-pixie/kubernetes-integration/installation/k8s-agent-operator/) (also known as *Kubernetes agents operator* or just the Kubernetes operator), which is defined as an agent type for AC.

Normally, the Kubernetes operator will intercept API requests for deploying pods onto nodes and, depending on the configuration specified, adds the appropriate language agent to the application via an [init container](https://kubernetes.io/docs/concepts/workloads/pods/init-containers/). This is achieved by the operator creating the Instrumentation Custom Resource Definition (CRD), so it is later possible to [create Instrumentation resources](https://docs.newrelic.com/docs/kubernetes-pixie/kubernetes-integration/installation/k8s-agent-operator/#configure-auto-instrumentation) configured to match application pods via pod label selectors. After these Instrumentation resources are created, the operator will inject the init container for the new pods matching these labels.

When used with AC, the operator will also inject a sidecar container next to each application pod. This sidecar has the role of retrieving the health status using a similar method to the file-based health check approach for on-host:

1. The language agents inside the application pods will write the health file (or files) into the file system.
2. The sidecar will read these files and expose their contents as an HTTP endpoint. If it reads many files, it will coalesce their information into a single health output.
3. The Kubernetes operator will fetch the health information from the sidecars and will update the Instrumentation CR's status with the value of this health.
4. The health inside the Instrumentation CR is read periodically by AC, as exposed above when discussing health in Kubernetes on [Instrumentation CR](#instrumentation-cr), and then reported to FC.

So, to support APM use cases with AC, we can define an agent type that specifies an Instrumentation CR appropriate for the language. Ensuring that this agent type instance is deployed alongside a single instance for the Kubernetes operator (also an agent type deployable with AC), the auto-instrumentation of applications and the health reporting will work.

As the Instrumentation CR also enables [configuring the APM agents](https://docs.newrelic.com/docs/kubernetes-pixie/kubernetes-integration/installation/k8s-agent-operator/#apm-config-parameters), pushing remote configurations from FC is also possible.

You can check our agent type definitions for the currently supported APM languages in our hardcoded [registry](../agent-control/agent-type-registry/README.md).

The following diagram reflects the flow of an APM agent being added as a remote config to a Kubernetes cluster where the Kubernetes operator is already deployed. Some of the arrows connecting entities are numbered to represent the timing.

```mermaid
%%{ init: { 'theme': 'neutral' }}%%
flowchart TB
    classDef central fill:#00E580;
    classDef optional stroke-dasharray: 2 2

    FC@{ label: Fleet Control }
    AC@{ label: Agent Control }

    KO@{ label: Kubernetes Operator agent }
    I@{ label: Instrumentation CR }

    subgraph POD [Application Pod]
      direction TB
      APM@{ label: APM Agent init container }
      UA@{ label: User application }
      S@{ label: Sidecar }
    end

    class KO central
    class I central
    class APM central
    class S central

    FC -->|1 - adds Operator config to| AC
    AC -->|2 - creates resources of| KO
    KO -->|3 - defines for all languages| I
    FC -->|4 - adds APM agent config to| AC
    AC -->|5 - adds| I
    KO -->|6 - injects| APM & S
    APM -->|injects agent| UA
    UA -->|writes health| S 
    KO -->|7 - monitors| S
    KO -->|8 - updates status| I
    AC -->|manages| KO
    AC -->|monitors health| I & KO
    AC -->|applies remote configs| I & KO
```
