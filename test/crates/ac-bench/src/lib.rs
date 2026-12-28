//! Benchmark harness for the on-host Agent Control binary. It relies on Linux (`/proc`, process
//! groups and signals), so on other platforms the crate is empty.
#![cfg(unix)]

mod driver;
mod fixture;
mod report;
mod results;
mod runner;
mod sampler;
mod scenarios;

use clap::{Parser, Subcommand};
use scenarios::config::{ChurnScenario, ConfigApplyScenario, InvalidConfigScenario};
use scenarios::launch::LaunchScenario;
use scenarios::{RunContext, Scenario};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

#[derive(Parser)]
#[command(about = "Benchmarks the on-host Agent Control binary with dummy sub-agents")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Runs scenarios against a release `newrelic-agent-control`. Needs root and uses the system
    /// directories of Agent Control, so run it on a dedicated machine.
    Run(RunArgs),
    /// Renders the JSON results of a `run` directory as a markdown report on stdout.
    Report {
        /// Directory written by `run`.
        #[arg(long, default_value = "bench-results")]
        dir: PathBuf,
    },
}

#[derive(clap::Args)]
struct RunArgs {
    /// Path to the `newrelic-agent-control` binary under test.
    #[arg(long)]
    binary: PathBuf,
    /// Scenario to run: `launch`, `config-apply`, `churn`, `invalid-config` or `all`.
    #[arg(long, default_value = "launch")]
    scenario: String,
    /// Sub-agent counts to run each scenario with.
    #[arg(long, value_delimiter = ',', default_values_t = [0, 1, 5, 10])]
    agents: Vec<usize>,
    /// Repetitions per scenario and sub-agent count.
    #[arg(long, default_value_t = 5)]
    runs: usize,
    /// Directory receiving one JSON file per scenario and sub-agent count.
    #[arg(long, default_value = "bench-results")]
    out: PathBuf,
    /// OpAMP poll interval of Agent Control and its sub-agents. Agent Control rejects anything
    /// below 1s, and latency metrics include up to one interval of waiting; idle cost metrics
    /// should use the production default of 30s.
    #[arg(long, default_value = "1s")]
    poll_interval: String,
    /// Valid config pushes per run of the `churn` scenario.
    #[arg(long, default_value_t = 20)]
    churn_pushes: usize,
    /// Delete existing data in the Agent Control directories instead of refusing to start.
    #[arg(long)]
    force: bool,
    /// Seconds to wait after the sub-agents are healthy before measuring.
    #[arg(long, default_value_t = 3)]
    settle_secs: u64,
    /// Seconds of the idle CPU measurement window.
    #[arg(long, default_value_t = 30)]
    idle_secs: u64,
}

/// Entry point of the `ac-bench` binary.
pub fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();

    driver::install_signal_handlers();
    let outcome = match Cli::parse().command {
        Command::Run(args) => run(args),
        Command::Report { dir } => report(&dir),
    };
    match outcome {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            tracing::error!("Benchmark failed: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run(args: RunArgs) -> Result<(), String> {
    let scenarios = build_scenarios(&args)?;
    let ctx = RunContext {
        binary: args.binary,
        force: args.force,
        poll_interval: args.poll_interval,
        // One more than the largest run: the config-apply scenario adds a sub-agent.
        prepared_agents: args.agents.iter().max().copied().unwrap_or(0) + 1,
        settle: Duration::from_secs(args.settle_secs),
        idle_window: Duration::from_secs(args.idle_secs),
        runtime: tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .map_err(|e| format!("could not start the async runtime: {e}"))?,
    };
    let host = report::HostInfo::detect(ac_version(&ctx.binary), ctx.poll_interval.clone());
    std::fs::create_dir_all(&args.out)
        .map_err(|e| format!("could not create the output dir: {e}"))?;

    write_json(&args.out.join(HOST_FILE), &host)?;
    let mut failed = false;
    for scenario in &scenarios {
        if driver::interrupted() {
            return Err("interrupted".to_string());
        }
        let result = runner::run_scenario(scenario.as_ref(), &ctx, args.runs);
        failed |= result.metrics.is_empty();
        tracing::info!(
            scenario = result.scenario,
            sub_agents = result.sub_agents,
            metrics = result.metrics.len(),
            "Scenario finished"
        );
        let file = args
            .out
            .join(format!("{}-{}.json", result.scenario, result.sub_agents));
        write_json(&file, &result)?;
    }
    if failed {
        return Err("at least one scenario produced no successful run".to_string());
    }
    Ok(())
}

fn build_scenarios(args: &RunArgs) -> Result<Vec<Box<dyn Scenario>>, String> {
    let names: Vec<&str> = match args.scenario.as_str() {
        "all" => vec!["launch", "config-apply", "churn", "invalid-config"],
        name => vec![name],
    };
    let mut scenarios: Vec<Box<dyn Scenario>> = Vec::new();
    for name in names {
        for &agents in &args.agents {
            let scenario: Box<dyn Scenario> = match name {
                "launch" => Box::new(LaunchScenario { agents }),
                "config-apply" => Box::new(ConfigApplyScenario { agents }),
                // Churn pushes config to sub-agents, so it has nothing to do with none.
                "churn" if agents == 0 => continue,
                "churn" => Box::new(ChurnScenario {
                    agents,
                    pushes: args.churn_pushes,
                }),
                "invalid-config" => Box::new(InvalidConfigScenario { agents }),
                other => return Err(format!("unknown scenario {other}")),
            };
            scenarios.push(scenario);
        }
    }
    Ok(scenarios)
}

const HOST_FILE: &str = "host.json";

fn write_json(path: &Path, value: &impl serde::Serialize) -> Result<(), String> {
    let json = serde_json::to_string_pretty(value).map_err(|e| e.to_string())?;
    std::fs::write(path, json).map_err(|e| format!("could not write {}: {e}", path.display()))
}

/// First line printed by `newrelic-agent-control version`.
fn ac_version(binary: &Path) -> String {
    std::process::Command::new(binary)
        .arg("version")
        .output()
        .ok()
        .and_then(|output| String::from_utf8(output.stdout).ok())
        .and_then(|stdout| stdout.lines().next().map(str::to_owned))
        .unwrap_or_else(|| "unknown".to_string())
}

fn report(dir: &Path) -> Result<(), String> {
    let read = |path: &Path| {
        std::fs::read_to_string(path).map_err(|e| format!("could not read {}: {e}", path.display()))
    };
    let host: report::HostInfo =
        serde_json::from_str(&read(&dir.join(HOST_FILE))?).map_err(|e| e.to_string())?;
    let mut results: Vec<results::ScenarioResult> = Vec::new();
    let entries =
        std::fs::read_dir(dir).map_err(|e| format!("could not list {}: {e}", dir.display()))?;
    for entry in entries.flatten() {
        let path = entry.path();
        let is_result = path.extension().is_some_and(|ext| ext == "json")
            && path.file_name().is_some_and(|name| name != HOST_FILE);
        if is_result {
            results.push(
                serde_json::from_str(&read(&path)?)
                    .map_err(|e| format!("{}: {e}", path.display()))?,
            );
        }
    }
    results.sort_by(|a, b| (&a.scenario, a.sub_agents).cmp(&(&b.scenario, b.sub_agents)));
    println!("{}", report::render_markdown(&results, &host));
    Ok(())
}
