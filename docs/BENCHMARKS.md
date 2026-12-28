# Benchmarking Agent Control

This describes the on-host benchmark harness (`test/crates/ac-bench`), how to re-run it, how to read its results, and
the baseline measured with it. It answers "what does Agent Control cost with 1 vs 50 sub-agents?" and "did this change
make applying a config slower?".

The harness runs the real release `newrelic-agent-control` binary against a fake OpAMP server (`fake-opamp-server`),
with dummy sub-agents that only sleep and report healthy, so what is measured is Agent Control and not the agents.

## Running it

Run it on a dedicated Linux machine. Agent Control is started with the release binary, which only accepts its default
system directories (`/etc/newrelic-agent-control`, `/var/lib/newrelic-agent-control`,
`/var/log/newrelic-agent-control`), and it needs root. The harness refuses to start if those directories already hold
data, unless `FORCE=1`, in which case it deletes them. It also refuses to start while another Agent Control process is
running.

Requirements: Rust toolchain with the `<arch>-unknown-linux-musl` target (and `musl-tools`), `sudo`, `make`.
Add `perf` and `inferno` (`cargo install inferno`) for CPU profiles.

```sh
make bench          # full run, about 35 minutes with the defaults
make bench-quick    # 1 and 10 sub-agents, one run each, a few minutes
```

The report is written to `bench-results/report.md`, with one JSON file per scenario and sub-agent count next to it.
Settings are environment variables, documented at the top of [`scripts/bench/run.sh`](../scripts/bench/run.sh)
(`AGENTS`, `RUNS`, `IDLE_RUNS`, `IDLE_SECS`, `CHURN_PUSHES`, `TARGET`, `OUT`, `FORCE`).

To run the harness binary directly, see `ac-bench run --help` and `ac-bench report --help`. Set `AC_BENCH_AC_LOG=<file>`
to keep the Agent Control output and `AC_BENCH_LOG_LEVEL=debug` to make it log at debug level (this changes what is
measured, use it only to investigate).

### Reference machine

The published baseline comes from one AWS EC2 `c6i.xlarge` (4 vCPU Intel Xeon Platinum 8375C, 8 GiB RAM, Ubuntu 24.04
amd64) running only the benchmark. Use a non-burstable instance type (not `t3`/`t4g`): burstable CPU credits skew CPU
numbers. Provisioning notes:

- 50 GB of extra disk is plenty for Rust builds; the root disk of a default Ubuntu image is too small.
- `sudo apt-get install -y build-essential pkg-config cmake clang musl-tools linux-tools-generic rsync`, then install Rust
  with rustup and `rustup target add x86_64-unknown-linux-musl`.
- Build on the instance (or cross-compile with `cargo zigbuild` and copy the binaries). Point `CARGO_TARGET_DIR` to the
  big disk.

## What is measured

Each scenario runs against a fresh Agent Control process, `RUNS` times, and the report shows `median (min–max)`. Times
are in milliseconds, memory in KiB.

| Scenario | Metric | Meaning |
|---|---|---|
| `launch` | `startup_ready_ms` | process spawn until `/status` answers and Fleet Control is reachable |
| | `first_healthy_ms`, `launch_all_healthy_ms` | remote config pushed until the first / all sub-agents are healthy in `/status` |
| | `first_report_healthy_ms`, `all_reports_healthy_ms` | same, as seen by the OpAMP server (the first healthy report Fleet Control would receive) |
| | `rss_idle_kib`, `rss_tree_idle_kib` | RSS of Agent Control alone / with all its child processes, after the sub-agents settled |
| | `cpu_idle_percent`, `cpu_tree_idle_percent` | CPU as a percentage of one core over the idle window, same split |
| `config-apply` | `add_agent_apply_ms` | push of an Agent Control config adding one sub-agent until it is healthy |
| | `config_apply_first_ms`, `config_apply_all_ms` | push of a new config to every running sub-agent until the first / all report it applied |
| | `config_apply_healthy_ms` | same, until all sub-agents are healthy again after restarting |
| `churn` | `churn_apply_p50_ms`, `churn_apply_max_ms` | latency of repeated valid pushes to every sub-agent |
| | `churn_rss_growth_kib`, `churn_cpu_percent` | memory growth and CPU over the whole churn |
| `invalid-config` | `invalid_config_reported_failed`, `invalid_apply_ms` | a config naming an unknown agent type is reported as failed, and how fast |
| | `agents_still_healthy`, `ac_still_running` | the invalid push did not disturb running sub-agents (1 = yes) |

Two profiles are run because they answer different questions:

- **Latency profile**, OpAMP poll interval `1s`. Agent Control rejects any smaller interval (it logs
  `polling interval smaller than minimum` and uses 1s), so every push-to-effect latency includes up to one poll interval
  of waiting. Compare these numbers between versions, but do not read them as the cost of applying a config: that is
  much smaller, see the baseline analysis.
- **Idle profile**, poll interval `30s` (the production default), with a longer CPU window. Use it for memory and idle
  CPU.

Not covered: Windows, Kubernetes, Fleet Control authentication, real agent types, and large payloads (a real agent type with big config values renders
more than the dummy one).

## Profiling

[`scripts/bench/profile.sh`](../scripts/bench/profile.sh) profiles Agent Control while the `churn` scenario keeps it
busy:

```sh
scripts/bench/profile.sh perf 50   # CPU: perf-top.txt and flame.svg in bench-results/profile-perf
scripts/bench/profile.sh heap 10   # allocations (dhat): heap-top.txt and dhat-heap.json
```

dhat serialises every allocation, so a heap profile is much slower than a normal run; use fewer sub-agents.
`criterion` micro-benchmarks of the pure parsing steps live in `agent-control/benches/config_compute.rs`
(`cargo bench -p newrelic_agent_control --bench config_compute`).

## Baseline

Measured on the reference machine above with Agent Control 1.29.0 (musl release build), 3 runs per cell, reported as
`median (min–max)`. Run it with `make bench`; the tables below are its `report.md`, taken **before** the changes
described under [Findings](#findings). Agent Control used a mock Fleet Control (`fake-opamp-server`) on the same host.

### Summary

| | 0 sub-agents | 1 | 10 | 50 |
|---|---|---|---|---|
| Startup to ready | 180 ms | 179 ms | 179 ms | 180 ms |
| RSS of Agent Control, idle | 17.2 MiB | 18.6 MiB | 21.7 MiB | 33.4 MiB |
| RSS with the sub-agent processes (dummy) | 17.2 MiB | 20.5 MiB | 40.9 MiB | 129.3 MiB |
| Idle CPU, poll 30s (% of one core) | 0.0 | 0.0 | 0.1 | 0.2 |
| Launch until all healthy (poll 1s) | n/a | 1.02 s | 1.11 s | 1.42 s |
| Config pushed to every sub-agent, all applied (poll 1s) | n/a | 1.99 s | 2.01 s | 2.02 s |
| CPU while repeatedly pushing configs to all sub-agents (poll 1s) | n/a | 0.3 % | 2.1 % | 10.6 % |

How to read it:

- **Startup** is constant: 180 ms until `/status` answers and Fleet Control is reachable.
- **Memory** grows by about 0.33 MiB of Agent Control RSS per sub-agent (17.2 MiB with none, 33.4 MiB with 50). The
  rest of the "with processes" row is the dummy agents themselves (`sh` plus `sleep`, about 2 MiB each), not Agent
  Control.
- **Idle CPU** is negligible with the production poll interval. With a 1s poll it is 1.2 % at 50 sub-agents: every
  sub-agent runs its own OpAMP client.
- **Launch and config-apply latencies are dominated by the OpAMP poll interval.** The floor is 1s: a push is noticed at
  the next poll, so launching one sub-agent takes one interval (1.02 s) and a config push that must reach each sub-agent
  takes about two (the report back to Fleet Control takes another). What Agent Control adds per extra sub-agent is small:
  about 8 ms (1.02 s with 1 sub-agent, 1.42 s with 50). Agent Control's own time from "Received remote config" to
  "Building Executable supervisors" was about 11 ms for one sub-agent in a debug-level log.
- **Invalid config**: in every run (all sub-agent counts) the invalid config was reported as failed within about one
  to two poll intervals, Agent Control kept running, and every sub-agent was still healthy in `/status`. `/status`
  keeps the last reported health, so this detects a sub-agent being removed, not one failing later.
- **Churn**: 10 valid pushes to every sub-agent leave Agent Control's RSS 0.2 MiB higher with 1 sub-agent and 1.6 MiB
  higher with 50. A few hundred KiB after warm-up is expected; a regression would show as a growth that scales with the
  number of pushes.

### Full tables


#### Environment

- Host: Intel(R) Xeon(R) Platinum 8375C CPU @ 2.90GHz · 4 vCPU · 7.6 GiB RAM · kernel 7.0.0-1021-aws
- Agent Control: New Relic Agent Control Version: 1.29.0, Rust Version: 1.100.1, GitCommit: unknown, Environment: linux · poll interval: 1s

##### churn

| metric | 1 | 5 | 10 | 50 |
|---|---|---|---|---|
| churn_apply_max_ms | 2007.3 (2007.3–2007.3) | 2009.9 (2009.8–2010.1) | 2012.9 (2012.6–2013.0) | 2010.2 (2005.5–2011.3) |
| churn_apply_p50_ms | 2006.8 (2006.8–2006.9) | 1990.0 (1989.9–1990.0) | 1992.0 (1991.9–1992.1) | 1998.6 (1997.4–1999.0) |
| churn_cpu_percent | 0.3 (0.2–0.3) | 1.1 (1.1–1.1) | 2.1 (2.0–2.2) | 10.6 (10.1–10.6) |
| churn_rss_growth_kib | 188.0 (184.0–192.0) | 312.0 (308.0–316.0) | 448.0 (448.0–460.0) | 1608.0 (1576.0–1632.0) |

##### config-apply

| metric | 0 | 1 | 5 | 10 | 50 |
|---|---|---|---|---|---|
| add_agent_apply_ms | 1021.7 (25.1–1023.2) | 1003.1 (999.0–1005.9) | 965.1 (959.5–976.8) | 919.9 (919.1–934.6) | 615.2 (598.0–615.7) |
| config_apply_all_ms | - | 1986.9 (1986.8–2006.7) | 2007.7 (2007.7–2007.8) | 2008.9 (2008.9–2009.1) | 2017.3 (2016.5–2018.0) |
| config_apply_first_ms | - | 1986.9 (1986.8–2006.7) | 1023.9 (1023.8–1023.9) | 1024.6 (1024.5–1024.7) | 1008.9 (1008.5–1028.5) |
| config_apply_healthy_ms | - | 1989.5 (1989.3–2009.2) | 2010.3 (2010.3–2010.3) | 2011.6 (2011.5–2011.8) | 2020.6 (2019.7–2021.2) |

##### invalid-config

| metric | 0 | 1 | 5 | 10 | 50 |
|---|---|---|---|---|---|
| ac_still_running | 1.0 (1.0–1.0) | 1.0 (1.0–1.0) | 1.0 (1.0–1.0) | 1.0 (1.0–1.0) | 1.0 (1.0–1.0) |
| agents_still_healthy | 1.0 (1.0–1.0) | 1.0 (1.0–1.0) | 1.0 (1.0–1.0) | 1.0 (1.0–1.0) | 1.0 (1.0–1.0) |
| invalid_apply_ms | 2009.3 (1006.0–2009.4) | 1989.5 (1989.4–1989.5) | 1949.3 (1949.3–1969.3) | 1909.2 (1909.2–1929.3) | 1588.8 (1588.7–1608.9) |
| invalid_config_reported_failed | 1.0 (1.0–1.0) | 1.0 (1.0–1.0) | 1.0 (1.0–1.0) | 1.0 (1.0–1.0) | 1.0 (1.0–1.0) |

##### launch

| metric | 0 | 1 | 5 | 10 | 50 |
|---|---|---|---|---|---|
| all_reports_healthy_ms | - | 2025.1 (2024.8–2025.1) | 2045.8 (2043.8–2047.8) | 2091.9 (2091.3–2096.5) | 2413.1 (2406.4–2431.2) |
| cpu_idle_percent | 0.0 (0.0–0.0) | 0.0 (0.0–0.0) | 0.2 (0.0–0.2) | 0.2 (0.2–0.4) | 1.2 (1.0–1.2) |
| cpu_tree_idle_percent | 0.0 (0.0–0.0) | 0.0 (0.0–0.0) | 0.2 (0.0–0.2) | 0.2 (0.2–0.4) | 1.2 (1.0–1.2) |
| first_healthy_ms | - | 1021.8 (1021.5–1021.9) | 1018.0 (997.0–1019.6) | 1018.0 (1017.7–1021.6) | 1022.7 (1022.1–1026.3) |
| first_report_healthy_ms | - | 2025.1 (2024.8–2025.1) | 2007.7 (2005.6–2023.7) | 2011.6 (2011.0–2016.2) | 2022.4 (2008.9–2027.3) |
| launch_all_healthy_ms | - | 1021.8 (1021.5–1021.9) | 1042.3 (1040.3–1064.5) | 1107.6 (1088.1–1112.8) | 1422.8 (1416.2–1441.0) |
| rss_idle_kib | 17576.0 (17572.0–17584.0) | 19024.0 (19016.0–19024.0) | 20472.0 (20472.0–20476.0) | 22196.0 (22164.0–22208.0) | 34188.0 (34124.0–34212.0) |
| rss_tree_idle_kib | 17576.0 (17572.0–17584.0) | 20980.0 (20980.0–20984.0) | 30296.0 (30280.0–30304.0) | 41840.0 (41792.0–41864.0) | 132424.0 (132348.0–132444.0) |
| startup_ready_ms | 180.3 (178.5–201.3) | 178.6 (178.3–179.3) | 179.5 (178.5–201.1) | 178.8 (178.5–179.4) | 179.6 (178.9–179.9) |


## Idle profile
#### Environment

- Host: Intel(R) Xeon(R) Platinum 8375C CPU @ 2.90GHz · 4 vCPU · 7.6 GiB RAM · kernel 7.0.0-1021-aws
- Agent Control: New Relic Agent Control Version: 1.29.0, Rust Version: 1.100.1, GitCommit: unknown, Environment: linux · poll interval: 30s

##### launch

| metric | 0 | 1 | 5 | 10 | 50 |
|---|---|---|---|---|---|
| all_reports_healthy_ms | - | 35011.5 (35007.6–35013.4) | 35046.4 (35045.0–35049.4) | 35091.8 (35068.6–35093.5) | 35402.9 (35395.7–65029.2) |
| cpu_idle_percent | 0.0 (0.0–0.0) | 0.0 (0.0–0.0) | 0.0 (0.0–0.0) | 0.1 (0.0–0.1) | 0.2 (0.2–0.2) |
| cpu_tree_idle_percent | 0.0 (0.0–0.0) | 0.0 (0.0–0.0) | 0.0 (0.0–0.0) | 0.1 (0.0–0.1) | 0.2 (0.2–0.2) |
| first_healthy_ms | - | 30017.2 (30011.4–30035.4) | 30027.2 (30025.7–30030.0) | 30002.4 (30002.2–30004.0) | 30014.7 (30007.2–30018.7) |
| first_report_healthy_ms | - | 35011.5 (35007.6–35013.4) | 35024.9 (35009.2–35026.3) | 35011.5 (35008.4–35013.2) | 35011.7 (34998.5–35022.8) |
| launch_all_healthy_ms | - | 30017.2 (30011.4–30035.4) | 30049.5 (30048.0–30052.5) | 30093.3 (30070.0–30095.0) | 30411.0 (30384.4–30415.4) |
| rss_idle_kib | 17600.0 (17600.0–17612.0) | 19044.0 (19020.0–19056.0) | 20560.0 (20552.0–20584.0) | 22352.0 (22284.0–22376.0) | 35032.0 (34924.0–35076.0) |
| rss_tree_idle_kib | 17600.0 (17600.0–17612.0) | 21008.0 (20984.0–21020.0) | 30368.0 (30360.0–30404.0) | 41988.0 (41924.0–42024.0) | 133224.0 (133112.0–133304.0) |
| startup_ready_ms | 181.7 (178.9–200.6) | 179.8 (179.7–202.0) | 179.0 (178.9–179.8) | 202.1 (201.1–202.1) | 200.9 (178.8–201.7) |


### Findings

Profiling the baseline under churn (50 sub-agents, 20 pushes to every sub-agent, `scripts/bench/profile.sh perf 50`
and `heap 10`) showed one dominant cost, shared by the top three hot paths:

1. **Building an HTTP client per sub-agent start loads and parses the whole system CA bundle.**
   `reqwest::ClientBuilder::build` calls `rustls_platform_verifier::Verifier::new`, which calls
   `rustls_native_certs::load_native_certs`: it reads every file under `/etc/ssl/certs` and base64-decodes each PEM.
   The `reqwest-internal` thread took **59 % of Agent Control's CPU** and `load_native_certs` alone 37 % (inclusive).
2. **Allocations from that PEM decoding.** dhat shows 228 MiB allocated in 351 K blocks for a run of 10 sub-agents and
   10 pushes; the top five allocation sites, all inside `rustls_native_certs::load_pem_certs` and the PEM reader, are
   176 MiB (**78 %**). They also dominate the bytes live at peak.
3. **Allocator and memory-copy cost of the same work**: `memcpy` (8.6 %), `base64::decode` (12 %), `pem::read` (5.5 %)
   and the musl `malloc`/`free` (about 5 %) are the next entries in the flat profile. Reading the certificate files
   adds kernel time (`do_syscall_64` 31 % inclusive).

The call sites were `OpAMPHttpClientBuilder::build` (once for Agent Control and once per sub-agent, though its
configuration never changes) and `NotStartedSupervisorOnHost::start_health_check`, which built a client for every
sub-agent start even when the only health check was `kind: Process` and no HTTP is involved. Two changes remove this:

- the OpAMP HTTP client is built once and shared (`SharedHttpClient` in `agent-control/src/opamp/http/builder.rs`);
  the shared client keeps the CA bundle it loaded until Agent Control restarts, and all OpAMP clients now use one
  connection pool;
- the health-check HTTP client is only built when a sub-agent declares an `http` health check
  (`OnHostHealthCheckers::try_new` now takes an `Option<HttpClient>`).

Measured with the same harness and machine, 3 runs per cell, medians:

| Metric (50 sub-agents) | Before | After | Change |
|---|---|---|---|
| CPU while pushing configs to all sub-agents | 10.6 % | 3.7 % | -65 % |
| RSS growth over 10 pushes | 1608 KiB | 696 KiB | -57 % |
| Launch until all healthy | 1423 ms | 1114 ms | -22 % |
| RSS of Agent Control, idle | 33.4 MiB | 24.5 MiB | -27 % |
| Config pushed to every sub-agent, all applied | 2017 ms | 2017 ms | unchanged (poll-bound) |
| Total heap allocated (10 sub-agents, 10 pushes) | 228 MiB / 351 K blocks | 37 MiB / 129 K blocks | -84 % |

At 10 sub-agents the churn CPU drops from 2.1 % to 0.8 % and idle RSS from 21.7 to 19.7 MiB. Fixing only the OpAMP client
(the first change) improved memory and launch time but left churn CPU at 10.8 %: the profile was needed to find the
health-check client, which was the larger part. `scripts/bench/compare.py <baseline-dir> <new-dir>` prints this kind of
table for any two result directories.

Not covered by the benchmark, and not fixed: when Fleet Control authentication is configured (always the case in
production), `TokenRetrieverImpl::try_build` still builds its own HTTP client, and so reloads the CA bundle, every time
an OpAMP client is built. The mock Fleet Control used here has no authentication, so that cost is neither measured nor
removed; in production the OpAMP-client change therefore saves less than the numbers above, while the health-check change
applies as measured.

After the change the remaining allocation sites are the OpAMP request buffers and the YAML parser (serde-saphyr
scanner, 1.2 MiB per allocation site).

### Limits of these numbers

- `perf` and the `/proc` CPU accounting used by `ac-bench` agreed on the baseline (5.2 s of CPU in about 47 s,
  11 %, against 10.6 %). After the change `perf` reports a much lower total than `/proc` (0.3 s against about 0.8 s of
  CPU), which is not explained. The before/after CPU comparison therefore uses the `/proc` numbers only; the `perf`
  profile is used for where the baseline time went, not for the size of the improvement.
- One machine, one run of the whole suite: the spread shown is between the 3 runs, not between instances. Latency
  results carry up to one poll interval of phase jitter (visible as the `0` column of `add_agent_apply_ms`, 25 to
  1023 ms).
- dhat slows Agent Control a lot, so the heap profile used 10 sub-agents.
- hotpath-rs was not used: `perf` and dhat attributed time and allocations to functions with no code changes, which was
  enough to name the bottleneck. `criterion` benches cover the parsing steps that can be reached from outside the crate
  (`parse_remote_config`: 6.7 µs for 1 agent and 723 µs for 200; `parse_agent_type`: 171-290 µs for the infrastructure
  and OpenTelemetry collector agent types).
