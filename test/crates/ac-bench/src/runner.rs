//! Repeats a scenario and folds the runs into a [`ScenarioResult`].
use crate::driver::interrupted;
use crate::results::{RunStats, ScenarioResult};
use crate::scenarios::{Metrics, RunContext, Scenario};
use std::collections::BTreeMap;

/// Groups the value of each metric across runs and summarises it.
pub fn aggregate(runs: &[Metrics]) -> BTreeMap<String, RunStats> {
    let mut samples: BTreeMap<&str, Vec<f64>> = BTreeMap::new();
    for (name, value) in runs.iter().flatten() {
        samples.entry(name).or_default().push(*value);
    }
    samples
        .into_iter()
        .filter_map(|(name, values)| Some((name.to_string(), RunStats::from_samples(&values)?)))
        .collect()
}

/// Runs `scenario` `runs` times. Failed runs are logged and left out; the result still carries
/// the runs that worked.
pub fn run_scenario(scenario: &dyn Scenario, ctx: &RunContext, runs: usize) -> ScenarioResult {
    let mut successful = Vec::new();
    for run in 1..=runs {
        if interrupted() {
            break;
        }
        match scenario.run_once(ctx) {
            Ok(metrics) => successful.push(metrics),
            Err(error) => tracing::error!(
                scenario = scenario.name(),
                sub_agents = scenario.sub_agents(),
                run,
                "Scenario run failed: {error}"
            ),
        }
    }
    ScenarioResult {
        scenario: scenario.name(),
        sub_agents: scenario.sub_agents(),
        metrics: aggregate(&successful),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn metrics(pairs: &[(&str, f64)]) -> Metrics {
        pairs.iter().map(|(k, v)| (k.to_string(), *v)).collect()
    }

    #[test]
    fn aggregate_groups_samples_by_metric() {
        let runs = [
            metrics(&[("a", 1.0), ("b", 10.0)]),
            metrics(&[("a", 3.0), ("b", 20.0)]),
        ];
        let stats = aggregate(&runs);
        assert_eq!(stats["a"].median, 2.0);
        assert_eq!(stats["b"].max, 20.0);
        assert_eq!(stats["a"].runs, 2);
    }

    #[test]
    fn aggregate_of_no_runs_is_empty() {
        assert!(aggregate(&[]).is_empty());
    }

    #[test]
    fn aggregate_counts_only_runs_that_reported_the_metric() {
        let runs = [metrics(&[("a", 1.0)]), metrics(&[("b", 5.0)])];
        assert_eq!(aggregate(&runs)["a"].runs, 1);
    }
}
