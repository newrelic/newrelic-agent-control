//! Benchmark scenarios. Each one runs against a fresh Agent Control process.
pub mod config;
pub mod launch;
mod opamp;
pub mod session;

use crate::driver::DriverError;
use crate::fixture::FixtureError;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

/// Metric name to value; times are milliseconds unless the name says otherwise.
pub type Metrics = BTreeMap<String, f64>;

pub struct RunContext {
    pub binary: PathBuf,
    pub force: bool,
    /// Sub-agents the run may create, so their values files exist before Agent Control starts.
    pub prepared_agents: usize,
    /// OpAMP poll interval written to the AC config; bounds how fast a pushed config is noticed.
    pub poll_interval: String,
    /// Quiet period after the sub-agents are healthy, before sampling starts.
    pub settle: Duration,
    /// Length of the window used to measure idle CPU.
    pub idle_window: Duration,
    /// Hosts the fake OpAMP server; kept separate from Agent Control, which is a child process.
    pub runtime: tokio::runtime::Runtime,
}

#[derive(Debug, thiserror::Error)]
pub enum ScenarioError {
    #[error("fixture error: {0}")]
    Fixture(FixtureError),
    #[error("driver error: {0}")]
    Driver(DriverError),
    #[error("{0}")]
    Other(String),
}

pub trait Scenario {
    fn name(&self) -> String;
    fn sub_agents(&self) -> usize;
    fn run_once(&self, ctx: &RunContext) -> Result<Metrics, ScenarioError>;
}

pub fn millis(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1000.0
}
