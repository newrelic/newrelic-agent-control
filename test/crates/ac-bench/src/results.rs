//! Result model shared by every scenario and the report writer.
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Summary of one metric across the repeated runs of a scenario.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunStats {
    pub median: f64,
    pub min: f64,
    pub max: f64,
    pub runs: usize,
}

impl RunStats {
    /// Returns `None` when there are no samples.
    pub fn from_samples(samples: &[f64]) -> Option<RunStats> {
        if samples.is_empty() {
            return None;
        }
        let mut sorted = samples.to_vec();
        sorted.sort_by(f64::total_cmp);
        let mid = sorted.len() / 2;
        let median = if sorted.len() % 2 == 1 {
            sorted[mid]
        } else {
            (sorted[mid - 1] + sorted[mid]) / 2.0
        };
        Some(RunStats {
            median,
            min: sorted[0],
            max: sorted[sorted.len() - 1],
            runs: sorted.len(),
        })
    }
}

/// Nearest-rank percentile (`p` in 0..=100); `None` when there are no values.
pub fn percentile(values: &[f64], p: f64) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    let rank = ((p / 100.0) * sorted.len() as f64).ceil().max(1.0) as usize;
    Some(sorted[rank.min(sorted.len()) - 1])
}

/// All metrics of one scenario at one sub-agent count.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScenarioResult {
    pub scenario: String,
    pub sub_agents: usize,
    pub metrics: BTreeMap<String, RunStats>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn median_of_odd_count_is_middle() {
        assert_eq!(
            RunStats::from_samples(&[3.0, 1.0, 2.0]).unwrap().median,
            2.0
        );
    }

    #[test]
    fn median_of_even_count_is_mean_of_middle_two() {
        assert_eq!(
            RunStats::from_samples(&[4.0, 1.0, 3.0, 2.0])
                .unwrap()
                .median,
            2.5
        );
    }

    #[test]
    fn empty_samples_returns_none() {
        assert_eq!(RunStats::from_samples(&[]), None);
    }

    #[test]
    fn percentile_uses_nearest_rank() {
        let values = [5.0, 1.0, 4.0, 2.0, 3.0];
        assert_eq!(percentile(&values, 50.0), Some(3.0));
        assert_eq!(percentile(&values, 100.0), Some(5.0));
        assert_eq!(percentile(&values, 1.0), Some(1.0));
    }

    #[test]
    fn percentile_of_nothing_is_none() {
        assert_eq!(percentile(&[], 50.0), None);
    }

    #[test]
    fn min_max_and_runs_are_reported() {
        let stats = RunStats::from_samples(&[5.0, 1.0, 9.0]).unwrap();
        assert_eq!((stats.min, stats.max, stats.runs), (1.0, 9.0, 3));
    }
}
