# Developing Agent Control

## Compiling and running Agent Control

As of now, Agent Control is supported on Linux (x86_64 and aarch64). The program is written in Rust, and for
multiplatform compilation we leverage [`cargo-zigbuild`](https://github.com/rust-cross/cargo-zigbuild) and musl libc.

### On-host

To compile and run locally:

1. Install the [Rust toolchain](https://www.rust-lang.org/tools/install) for your system, also add the targets you wish
   to compile for, e.g. (`rustup target add x86_64-unknown-linux-musl aarch64-unknown-linux-musl`).
2. Install Zig with one of the [supported methods](https://github.com/ziglang/zig#installation).
3. Install `cargo-zigbuild` with `cargo install --locked cargo-zigbuild`.
4. Run `cargo zigbuild --bin newrelic-agent-control --target <ARCH>-unknown-linux-musl`, where `<ARCH>` is either
   `x86_64` or `aarch64`, depending on your system.
    - On macOS, you might run into an error like the following:

      ```console
      ❯ cargo zigbuild --bin newrelic-agent-control --target aarch64-unknown-linux-musl
      [...]
        = note: some arguments are omitted. use `--verbose` to show all linker arguments
        = note: error: unable to search for static library /<SOME_PATH_TO_RLIB_FILE>.rlib: ProcessFdQuotaExceeded
      ```

      This is
      a [known](https://github.com/ziglang/zig/issues/23273) [issue](https://github.com/rust-cross/cargo-zigbuild/issues/329).
      To address it, increase the number of file descriptors for the current shell session with:

      ```sh
      ulimit -n 4096
      ```

5. `newrelic-agent-control` binary will be generated at
   `./target/<ARCH>-unknown-linux-musl/debug/newrelic-agent-control`
6. Prepare a `local_config.yaml` file in `/etc/newrelic-agent-control/local-data/agent-control`, example:

    ```yaml
    fleet_control:
      endpoint: https://opamp.service.newrelic.com/v1/opamp
      headers:
        api-key: YOUR_INGEST_KEY
    agents:
      nr-otel-collector:
        agent_type: "newrelic/com.newrelic.opentelemetry.collector:0.1.0"
    ```

7. Place values files in the folder `/etc/newrelic-agent-control/local-data/{AGENT-ID}/` where `AGENT-ID` is a key in
   the
   `agents:` list. Example:

    ```yaml
    config: |
      # the OTel collector config here
      # receivers:
      # exporters:
      # pipelines:
    ```

8. Execute the binary with the config file with `sudo ./target/<ARCH>-unknown-linux-musl/debug/newrelic-agent-control`

#### Cross-compilation for Windows

The steps below work for the `x86_64-pc-windows-msvc` target only. It is also possible to compile the project for the
`x86_64-pc-windows-gnu` target using `cargo-zigbuild`.

1. Install the [Rust toolchain](https://www.rust-lang.org/tools/install): `rustup target add x86_64-pc-windows-msvc`
2. Install [cargo-xwin](https://github.com/rust-cross/cargo-xwin) and dependencies.
   Example for macOs:

   ```bash
   ❯ brew install cmake ninja llvm
   ❯ cargo install --locked cargo-xwin
   ```

3. Compile agent-control:

   ```bash
   ❯ cargo xwin build --bin newrelic-agent-control --target x86_64-pc-windows-msvc --release
   ```

   ⚠️ This method doesn't work for building debug binaries (`--release` is required). As `cargo-xwin` doesn't provide
   `msvcrtd.lib` (the debug version of the C runtime library).

#### AC Service Windows vs Linux

On Linux, Agent Control is expected to run as a system service, managed by `systemd`.
Such service file is packaged in the `.deb` and `.rpm` installers by goreleaser and it is installed and enabled by the
`postinstall.sh` script.

On the other hand, on Windows, Agent Control is expected to run as a Windows Service that is installed using the
`install.ps1` script that takes care of registering the service and install AC.

On Windows, the account running Agent Control must hold the `SeCreatePermanentPrivilege` privilege ("Create permanent
shared objects"), which is needed to create the permanent Job Objects that track sub-agents. At startup, Agent Control
enables it in its process token and exits with an error if the token does not hold it. `NT AUTHORITY\SYSTEM` holds it by
default; any other account must be granted that user right.

The Windows Service created by `install.ps1` runs as `LocalSystem` (`NT AUTHORITY\SYSTEM`), so it already holds the
privilege. To run the binary by hand as SYSTEM, for example while developing, use an elevated PowerShell session with
[gsudo](https://github.com/gerardog/gsudo) (this is also how the CI runs the tests):

```powershell
gsudo --system .\newrelic-agent-control.exe
```

To run Agent Control as any other account, that account must be granted the privilege first. Changing user rights requires an elevated session (an administrator
account, started with "Run as administrator"):

1. Open `secpol.msc` (Local Security Policy) and go to _Local Policies_ → _User Rights Assignment_.
2. Open _Create permanent shared objects_, click _Add User or Group..._ and add the account.
3. Restart the process running Agent Control (for the Windows Service, restart the service). A token only gets the
   rights granted at the moment of logon, so processes that were already running do not pick up the change.

On domain-joined machines the same setting can be managed through Group Policy, under the same path.

The same can be done from an elevated PowerShell session with `secedit`:

```powershell
$sid = (New-Object System.Security.Principal.NTAccount("<account>")).Translate([System.Security.Principal.SecurityIdentifier]).Value
secedit /export /cfg "$env:TEMP\sec.inf" /areas USER_RIGHTS
```

Edit `sec.inf`: under `[Privilege Rights]`, append `*<sid>` to the `SeCreatePermanentPrivilege` line, or add the line if it
is missing. Entries are comma separated, and the `[Unicode]` and `[Version]` sections must be kept as exported. Keep the
accounts already listed, since `secedit /configure` replaces the whole list. Then apply it:

```powershell
secedit /configure /db "$env:TEMP\sec.sdb" /cfg "$env:TEMP\sec.inf" /areas USER_RIGHTS
```

On both Operating Systems, an `environment_variables.yaml` file is created to store environment variables that Agent
Control will use when running as a service. This file is created at installation time and it is located at the Agent
Control configuration directory.

#### Leaving sub-agents running when Agent Control stops (experimental)

When Agent Control stops (termination signal, Windows service stop or self-update restart) it terminates the processes
of its on-host sub-agents by default. The hidden `--experimental-detach-sub-agents-on-stop` flag, off by default, makes Agent Control exit without terminating them. Sub-agents that are removed or reconfigured while
Agent Control runs are always terminated.

What happens to the processes when Agent Control stops:

| Where Agent Control runs | Without the flag | With the flag |
| ----------------------------------------- | ----------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------- |
| Linux, started directly | Terminated: `SIGTERM` to the process group, then `SIGKILL` after the timeout | Left running |
| Linux, packaged `systemd` unit | Terminated by Agent Control | Left running by Agent Control, but `systemd` (`KillMode=mixed`) kills the rest of the service |
| Windows | Terminated through the Job Object | Left running in a permanent named Job Object, `Global\_nr-ac\<agent_id>_<exec_id>_<config_hash>_<pid>` |

To stop the sub-agents a previous Agent Control run left running, for example before an uninstall or when its service
is left failed, run `newrelic-agent-control stop-agents [--timeout 10s]` with Agent Control stopped: as root on Linux,
and as the account Agent Control runs as (SYSTEM) on Windows. It finds the sub-agents through their cgroup (Linux) or
permanent Job Object (Windows), so it only sees what ran with the flag. On Linux it sends `SIGTERM` to each sub-agent,
waits for the timeout and then kills it; on Windows there is no graceful step and it terminates them straight away. It
exits `0` when it stopped sub-agents and when it found none, and `1` when a sub-agent could not be stopped or the cgroups
or Job Objects are not reachable. On Linux it scans the whole cgroup hierarchy for `_nr-ac` directories, so it can run from any
cgroup, not only the one Agent Control ran in.

Limitations while this is experimental:

- On Windows a new Agent Control instance does not adopt the processes left running: when it starts an executable, it
  terminates the processes left in its Job Objects and starts new ones. Each start of an executable gets a Job Object
  of its own, named after the pid of its process, so an executable can have several. On Linux it adopts them, see the
  cgroups below.
- On Windows, a Job Object left behind keeps its name until it is removed and no handle to it is left, or the host
  reboots. Agent Control removes it when its executable is started again or its sub-agent is stopped, or when the
  sub-agent no longer declares the executable or is no longer configured, see below.
- On Windows, the flag assumes Agent Control runs as the installed service. If it is started inside a Job Object, e.g.
  by a remote shell, a scheduled task or a CI runner, an instance started later from a different one cannot open the
  Job Objects left behind: it skips them with a warning, so their processes keep running next to the new ones.
- The flag only decides what Agent Control does when it stops. It cannot prevent a service manager from killing the
  processes afterwards.
- On Linux the flag also makes Agent Control keep the processes of each executable in a cgroup of its own, named
  `<agent_id>_<exec_id>_<config_hash>_<pid>` after its main process (it fails to start if the host cannot create cgroups). The
  cgroup is removed, with everything left in it, when the executable ends, is restarted or its sub-agent is stopped,
  but not when Agent Control exits.
- At startup, Agent Control also removes what the flag left behind for agents that are no longer in the configuration
  (the cgroups on Linux, the Job Objects on Windows). When it starts the executables of a sub-agent, it removes the
  groups left for executables that sub-agent no longer declares, or created for another configuration (see the
  config hash below), whether they hold processes or not.
- When a new Agent Control instance starts an executable whose cgroup still has its main process (the member the
  cgroup is named after, still leading its own process group), it adopts that process instead of starting another: it
  is supervised and stopped like any other. It is not a child of the new instance, so its exit status is unknown and
  its exit is handled as a failure (unhealthy report and restart policy). A cgroup whose main process is gone is
  killed with whatever is left in it, and the executable is started from scratch. If several cgroups of the
  executable are left, they are all killed and the executable is started from scratch.
- The group of an executable is named `<agent_id>_<exec_id>_<config_hash>_<pid>`, where the hash is the SHA-256, in
  hexadecimal, of the values of the sub-agent (local or remote, as written, before `${nr-env:...}` and similar
  references are resolved) and the id of its agent type. Equal values give the same hash whatever their order or where
  they come from. A new Agent Control instance adopts the process of a group only if the hash is the current one. If
  the values or the agent type changed while Agent Control was stopped, it kills the groups with another hash and
  starts the executable from scratch.
- The hash covers only the values and the agent type id. An adopted process keeps the definition it was started with
  if anything else changed while Agent Control was stopped, such as an environment variable a value refers to, the
  host, a binary replaced in place under the same path or an agent type definition changed without a new version. The
  change takes effect when the process restarts.
- The hash is part of a name that other users of the host can list. Secrets the values take from references, such as
  environment variables, are not part of it. A secret written literally in the values is, and a weak one could be
  guessed offline from the hash; this is not feasible for random tokens.

### Kubernetes

We use [`minikube`](https://minikube.sigs.k8s.io/docs/) and [`tilt`](https://tilt.dev/) to launch a local cluster and
deploy the Agent Control [charts](https://github.com/newrelic/helm-charts/tree/master/charts/agent-control-bootstrap).

#### Prerequisites

- Install the [Rust toolchain](https://www.rust-lang.org/tools/install) for your system, also add the targets you wish
  to compile for, e.g. (`rustup target add x86_64-unknown-linux-musl aarch64-unknown-linux-musl`).
- Install Zig with one of the [supported methods](https://github.com/ziglang/zig#installation).
- Install `cargo-zigbuild` with `cargo install --locked cargo-zigbuild`.
- Install `minikube` for local Kubernetes cluster emulation.
- Ensure you have `tilt` installed for managing local development environments.
- Add an Agent Control values file in `local/agent-control-tilt.yml`.

Note: The `FEATURE_BRANCH` environment variable selects the branch of the
[New Relic charts](https://github.com/newrelic/helm-charts/tree/master/charts) repository used by the `Tiltfile`.

#### Steps

```sh
minikube start --driver='docker'
make tilt-up
```

On macOS, you might run into an error like the following:

```console
❯ cargo zigbuild --bin newrelic-agent-control-k8s --target aarch64-unknown-linux-musl
[...]
  = note: some arguments are omitted. use `--verbose` to show all linker arguments
  = note: error: unable to search for static library /<SOME_PATH_TO_RLIB_FILE>.rlib: ProcessFdQuotaExceeded
```

This is
a [known](https://github.com/ziglang/zig/issues/23273) [issue](https://github.com/rust-cross/cargo-zigbuild/issues/329).
To address it, increase the number of file descriptors for the current shell session with:

```sh
ulimit -n 4096
```

### Building a container image

To build the Agent Control container image locally (the same image used for the Kubernetes deployment), without
needing `minikube`/`tilt`:

```sh
make image
```

This compiles the `newrelic-agent-control-k8s` and `newrelic-agent-control-k8s-cli` binaries and builds both images,
loading them into your local docker daemon as `newrelic/newrelic-agent-control:local` and
`newrelic/newrelic-agent-control-cli:local`. `ARCH` defaults to `arm64`; on an `amd64` host, pass it explicitly, e.g.
`make image ARCH=amd64`.

Useful variables to override (see the `Makefile` for the full list): `ARCH`, `IMAGE_TAG`,
`DOCKER_IMAGE_NAME_AGENT_CONTROL[_CLI]`, `PUSH`. For example, to build only the main image with a custom tag:

```sh
make image/agent-control IMAGE_TAG=my-test
```

This same `make image/agent-control[-cli]` target is used by the CI workflows that build and publish the image, so a
local build failure here is a good early signal that the image build is broken.

## Troubleshooting

See [diagnose issues with agent control logging](https://docs.newrelic.com/docs/new-relic-control/agent-control/troubleshooting/).

### Windows: "Access is denied" under Agent Control's directories

Some older versions of Agent Control (1.18.0 to 1.20.0) could leave files under its managed directories with permissions it could no longer use, for example a sub-agent crash-looping because it cannot write its log, or a sub-agent failing to be removed.

If you find this problem, stop the Agent Control service and run from an elevated prompt to recover:

```powershell
& "C:\Program Files\New Relic\newrelic-agent-control\newrelic-agent-control-cli.exe" repair-permissions
```

By default, it repairs the Agent Control local and remote data directories. Use `--path <dir>` (repeatable) to repair other directories. Then start the service again.

### Disable Fleet Control

Users can disable remote management just by commenting its configuration out from
`/etc/newrelic-agent-control/local-data/agent-control/local_config.yaml` (on-host):

```yaml
# fleet_control:
#   endpoint: https://opamp.service.newrelic.com/v1/opamp
#   signature_validation:
#     public_key_server_url: https://publickeys.newrelic.com/r/blob-management/global/agentconfiguration/jwks.json
#   headers:
#     api-key: API_KEY_HERE
#   fleet_id: FLEET_ID_HERE
#   auth_config:
#     token_url: PLACEHOLDER
#     client_id: PLACEHOLDER
#     provider: PLACEHOLDER
#     private_key_path: PLACEHOLDER
```

Or by placing `enabled: false` under the `fleet_control` section in the Agent Control configuration values (k8s):

```yaml
# For K8s, inside the Helm values:
agent-control-deployment:
  image:
    imagePullPolicy: Always
  config:
    fleet_control:
      enabled: false
  # ...
```

### Agent Control Health

There is a service that ultimately exposes a `/status` endpoint for Agent Control itself. This service performs a series
of checks to determine the output (both in HTTP status code and message):

- Reachability of Fleet Control endpoint (if Fleet Control is enabled at all).
- Active agents and health of each one, in the same form as used by the OpAMP protocol, mentioned when
  discussing [sub-agent health](./INTEGRATING_AGENTS.md#health-status).

```json
{
  "agent_control": {
    "healthy": true
  },
  "opamp": {
    "enabled": true,
    "endpoint": "https://opamp.service.newrelic.com/v1/opamp",
    "reachable": true
  },
  "agents": {
    "nr-otel-collector": {
      "agent_id": "nr-otel-collector",
      "agent_type": "newrelic/com.newrelic.opentelemetry.collector:0.1.0",
      "healthy": true
    },
    "nr-infra-agent": {
      "agent_id": "nr-infra-agent",
      "agent_type": "newrelic/com.newrelic.infrastructure:0.1.1",
      "healthy": false,
      "last_error": "process exited with code: exit status: 1"
    }
  }
}
```

Users need to enable the local server by adding the following setting in the Agent Control configuration file:

```yaml
server:
  enabled: true
  # default values (change if needed)
  #host: "127.0.0.1"
  #port: 51200
```

For Kubernetes, the status endpoint is enabled by default. You can access this easily by performing a
Kubernetes [port-forward](https://kubernetes.io/docs/tasks/access-application-cluster/port-forward-access-application-cluster/),
using the following commands **on separate shells**:

```console
$ kubectl port-forward ac-agent-control-6558446569-rtwh4 -n newrelic 51200:51200
Forwarding from 127.0.0.1:51200 -> 51200
Forwarding from [::1]:51200 -> 51200

$ curl localhost:51200/status | jq
# ... contents will appear here formatted and highlighted
```

## Linting

Besides the Rust-specific checks (`cargo fmt`, `cargo clippy`), CI also lints GitHub Actions workflows, shell scripts and PowerShell scripts. These checks can be run locally too:

```sh
make lint/actions      # requires actionlint: https://github.com/rhysd/actionlint
make lint/shell         # requires shellcheck: https://www.shellcheck.net
make lint/powershell   # requires pwsh with the PSScriptAnalyzer module installed
```

Install `shellcheck` and `actionlint` with your package manager of choice (e.g. `brew install shellcheck actionlint`). For PowerShell, install [PowerShell](https://github.com/PowerShell/PowerShell) and then the module:

```powershell
Install-Module -Name PSScriptAnalyzer -Scope CurrentUser
```

## Testing

### General

Tests run in parallel with [cargo-nextest](https://nexte.st), which must be installed first
(`cargo install cargo-nextest --locked`). Each test runs in its own process and its output is captured and only
printed if it fails. See [`.config/nextest.toml`](../.config/nextest.toml) for the settings. Doctests are not supported
by nextest and run with `cargo test --doc`, and coverage (`make coverage`) also runs with `cargo test`.

```sh
cargo nextest run --workspace --exclude 'newrelic_agent_control' --all-targets
```

On Windows some of the tests need elevated permissions and are ignored by default but can be executed by adding:

```sh
cargo nextest run --workspace --exclude 'newrelic_agent_control' --exclude 'job-object' --all-targets --run-ignored all
```

`job-object` is excluded because its ignored tests require root, see
[Tests that require root user](#tests-that-require-root-user). The command above, without `--run-ignored`, already runs
the rest of its tests.

To print the output of every test, add `--no-capture`, which also runs tests one at a time.

We have `Makefile`s containing targets for testing. [Inspect them](../agent-control/Makefile) for more details.
Those `Makefile`s are not prepared to use `Powershell` or `cmd`. They assume bash is present in the system.
On Windows, we can use `Git Bash` for example. If it's installed, the following command will start the bash shell.

```Powershell
.'C:\Program Files\Git\bin\bash.exe'
```

### Feature `onhost`

Running tests for the agent control lib excluding root-required tests (on-host)

```sh
make -C agent-control test/onhost
```

Run tests agent control integration tests excluding root-required tests.

```sh
make -C agent-control test/onhost/integration
```

#### Tests that require root user

Running tests that require root user can be not straight-forward, as the Rust toolchain installers like `rustup` tend to
not install them globally on a system, so doing `sudo cargo` won't work. An easy way to run the root-required tests is
spinning up a container where the user is root and running them there with:

```sh
make -C agent-control test/onhost/root/integration
```

On Windows, root means `SYSTEM`: the root-required tests need `SeCreatePermanentPrivilege`, which elevated administrator
accounts do not hold. Run them with [gsudo](https://github.com/gerardog/gsudo), as the CI does. On Windows the lib also
has root-required tests, and the `job-object` crate has tests of its own that need it, ending in `_with_privilege`:

```sh
gsudo --system make -C agent-control test/onhost/root/integration test/onhost/root/lib
gsudo --system cargo nextest run -p job-object --all-targets --run-ignored only _with_privilege
```

Its `_without_privilege` tests check the opposite, so run them as an account that does not hold
`SeCreatePermanentPrivilege`, such as an administrator:

```sh
cargo nextest run -p job-object --all-targets --run-ignored only _without_privilege
```

#### Tests of detached processes that require a delegated cgroup

The tests of what happens to the processes of the sub-agents when Agent Control stops and starts again, behind the
experimental flag, are ignored, so the other targets leave them out. On Unix they need a cgroup delegated to the test
binary, as systemd owns the rest of the hierarchy, and the adoption of the processes a previous run left is implemented
for Linux only. Run them with the test binary wrapped in a delegated scope, for example:

```sh
CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER="sudo systemd-run --scope --quiet --collect -p Delegate=yes --" \
  make -C agent-control test/onhost/detached-processes/integration
```

On Windows the same target runs the tests that apply there without a runner.

### Feature `k8s`

Running basic tests, not requiring an existing Kubernetes cluster.

```sh
make -C agent-control test/k8s
```

#### Tests that require an existing Kubernetes cluster

For full integration tests using Flux:

```sh
make -C agent-control test/k8s/integration
```

For full integration tests without Flux:

```sh
make -C agent-control test/k8s/integration-without-flux
```

## Coverage

Generate coverage information easily by running the following `make` recipe from the root directory (will install
`cargo-llvm-cov` if it's not installed already):

```console
make coverage
```

By default, this will generate a report in `lcov` format on `coverage/lcov.info` that IDEs such as VSCode can read
via [certain extensions](https://marketplace.visualstudio.com/items?itemName=ryanluker.vscode-coverage-gutters). To
modify the output format and the output location, use the variables `COVERAGE_OUT_FORMAT` and `COVERAGE_OUT_FILEPATH`:

```console
COVERAGE_OUT_FORMAT=json COVERAGE_OUT_FILEPATH=jcov-info.json make coverage
```

## Profiling

### Heap Profiling

Heap profiling is supported via the [`dhat` crate](https://docs.rs/dhat/latest/dhat/) and is gated behind the
`dhat-heap` feature flag. It can be used to detect memory leaks and analyze heap allocations.

To build with heap profiling enabled, use the `release-debug` profile (which inherits from `release` but keeps debug
symbols) together with the feature flag:

```sh
cargo build -p newrelic_agent_control --profile release-debug --features dhat-heap
```

Running the resulting binary will:

- Print a short summary to `stderr` on exit.
- Write a `dhat-heap.json` file to the current working directory (or `/` when running as a `systemd` service).

Open `dhat-heap.json` in the [DHAT Viewer](https://nnethercote.github.io/dh_view/dh_view.html) to inspect the results.

### Ad-hoc Profiling

Ad-hoc profiling is also supported via `dhat` and is gated behind the `dhat-ad-hoc` feature flag. Unlike heap profiling,
it requires manually annotating the code you want to profile — no annotations are added by default at the time of
writing this. See the [`dhat` ad-hoc profiling documentation](https://docs.rs/dhat/latest/dhat/#setup-ad-hoc-profiling)
for details on how to instrument your code.

```sh
cargo build -p newrelic_agent_control --profile release-debug --features dhat-ad-hoc
```

### Heap Profiling in Kubernetes

You can run heap profiling inside a Kubernetes cluster by using pre-built container images that have the `dhat-heap`
feature compiled in. A dedicated GitHub Actions workflow (`⏯️🚀 Build dhat-heap AC image to ghcr.io`) is available to
build and push multi-arch (`linux/amd64`, `linux/arm64`) images to the GitHub Container Registry.

#### 1. Build the profiling images

Navigate to **Actions → ⏯️🚀 Build dhat-heap AC image to ghcr.io → Run workflow** and run it:

The workflow produces a new image:

- `ghcr.io/<org>/newrelic-agent-control-dev:dhat-heap-<image-tag>`

#### 2. Create a shared volume to store the report

Because the container filesystem is ephemeral, the DHAT report must be written to a persistent volume so it can be
retrieved after the pod exits. Below is an example using a `hostPath` PersistentVolume suitable for single-node
clusters (adapt the storage class for production environments).

```yaml
# dhat-pv.yaml
---
apiVersion: v1
kind: PersistentVolume
metadata:
  name: agent-control-profiles-pv
spec:
  capacity:
    storage: 1Gi
  accessModes:
    - ReadWriteOnce
  hostPath:
    path: /data/agent-control-profiles
---
apiVersion: v1
kind: PersistentVolumeClaim
metadata:
  name: agent-control-profiles-pvc
  namespace: newrelic-agent-control
spec:
  accessModes:
    - ReadWriteOnce
  resources:
    requests:
      storage: 1Gi
```

Apply it:

```sh
kubectl apply -f dhat-pv.yaml
```

#### 3. Deploy a debug pod to retrieve the report

Create a helper pod running a basic utility image so you can `kubectl exec` into it and access the shared volume.

```yaml
# dhat-debug-pod.yaml
apiVersion: v1
kind: Pod
metadata:
  name: profile-accessor
  namespace: newrelic-agent-control
spec:
  containers:
  - name: accessor
    image: alpine:latest
    command: ["sleep", "infinity"]
    volumeMounts:
    - name: profiles
      mountPath: /var/profiles
  volumes:
  - name: profiles
    persistentVolumeClaim:
      claimName: agent-control-profiles-pvc
```

```sh
kubectl apply -f dhat-debug-pod.yaml
```

#### 4. Configure the Agent Control Helm deployment

Update your `agent-control-deployment` Helm values to use the dhat-heap image and mount the shared volume.

```yaml
# dhat-helm-values.yaml
# ... other values
agentControlDeployment:
  chartValues:
    resources:
      requests:
        memory: "100Mi"
      limits:
        memory: "1Gi"
    image:
      registry: ghcr.io
      repository: newrelic/newrelic-agent-control-dev
      tag: dhat-heap-dev-1
      pullPolicy: Always
    extraEnv:
      - name: DHAT_HEAP_OUTPUT_PATH
        value: "/var/profiles/dhat-heap.json"
    extraVolumes:
      - name: profiles
        persistentVolumeClaim:
          claimName: agent-control-profiles-pvc
    extraVolumeMounts:
      - name: profiles
        mountPath: /var/profiles
    config:
      # ... remaining AC config
# ... other values
```

> **Note on memory limits:** DHAT serialises the entire heap profile into memory before writing it to disk. The memory
> limit must be high enough to accommodate this spike. `1Gi` is a reasonable starting point; you may need to increase it
> for long-running processes or workloads with heavy allocation.

Upgrade your release:

```sh
helm upgrade --install agent-control newrelic/agent-control-deployment \
  --namespace newrelic \
  --values dhat-helm-values.yaml
```

#### 5. Retrieve the results

Once Agent Control has been stopped or restarted (which triggers the DHAT profiler to write the file on `Drop`),
retrieve the report from the debug pod:

```sh
kubectl exec -n newrelic-agent-control profile-accessor -- ls -la /var/profiles
kubectl cp newrelic-agent-control/profile-accessor:/var/profiles/dhat-heap.json ./dhat-heap.json
```

Open `dhat-heap.json` in the [DHAT Viewer](https://nnethercote.github.io/dh_view/dh_view.html) to inspect the results.

#### 6. Clean up

Remove the debug pod and the PersistentVolume when you are done:

```sh
kubectl delete -f dhat-debug-pod.yaml
kubectl delete -f dhat-pv.yaml
```

## Codeql

Codeql is executed automatically in GitHub pipelines, in order to check the results locally you need to install the tool
and download rust queries:

```console
❯ brew install codeql

❯ codeql pack download codeql/rust-queries
```

Build the source-code database:

```console
❯ codeql database create codeql-db \
  --language=rust \
  --command="cargo build" \
  --source-root=. \
  --overwrite
```

Analyze:

```console
❯ codeql database analyze codeql-db \
  codeql/rust-queries:codeql-suites/rust-security-extended.qls \
  --format=sarif-latest \
  --output=results.sarif
```

Check the results

```console
❯ cat results.sarif | jq '.runs[0].results[] | {ruleId, message: .message.text, location: .locations[0].physicalLocation}'
```

## Additional information

We maintain separate directories for other documented topics under this `docs` directory and in other Markdown files
throughout the codebase. The latter will be centralized under the `docs` directory over time. Feel free to check these
documents and ask doubts or propose changes!
