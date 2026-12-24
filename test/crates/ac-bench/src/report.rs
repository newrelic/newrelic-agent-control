//! Host description and the markdown results table.
use crate::results::ScenarioResult;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HostInfo {
    pub cpu_model: String,
    pub vcpus: usize,
    pub mem_kib: u64,
    pub kernel: String,
    pub ac_version: String,
    pub poll_interval: String,
}

/// Value of the first `model name` line of `/proc/cpuinfo`.
pub fn parse_cpu_model(cpuinfo: &str) -> Option<String> {
    let line = cpuinfo
        .lines()
        .find(|line| line.starts_with("model name"))?;
    Some(line.split_once(':')?.1.trim().to_string())
}

/// `MemTotal` of `/proc/meminfo`, in KiB.
pub fn parse_mem_total_kib(meminfo: &str) -> Option<u64> {
    let line = meminfo
        .lines()
        .find_map(|line| line.strip_prefix("MemTotal:"))?;
    line.split_whitespace().next()?.parse().ok()
}

impl HostInfo {
    /// Reads `/proc`; fields that cannot be read are reported as `unknown`/0.
    pub fn detect(ac_version: String, poll_interval: String) -> Self {
        let read = |path| std::fs::read_to_string(path).unwrap_or_default();
        Self {
            cpu_model: parse_cpu_model(&read("/proc/cpuinfo")).unwrap_or_else(|| "unknown".into()),
            vcpus: std::thread::available_parallelism().map_or(0, usize::from),
            mem_kib: parse_mem_total_kib(&read("/proc/meminfo")).unwrap_or(0),
            kernel: read("/proc/sys/kernel/osrelease").trim().to_string(),
            ac_version,
            poll_interval,
        }
    }
}

/// One table per scenario: a row per metric and a column per sub-agent count, each cell
/// `median (min–max)` over the runs.
pub fn render_markdown(results: &[ScenarioResult], host: &HostInfo) -> String {
    let mut out = format!(
        "## Agent Control benchmark\n\n- Host: {} · {} vCPU · {:.1} GiB RAM · kernel {}\n- Agent Control: {} · poll interval: {}\n",
        host.cpu_model,
        host.vcpus,
        host.mem_kib as f64 / (1024.0 * 1024.0),
        host.kernel,
        host.ac_version,
        host.poll_interval,
    );

    let mut scenarios: Vec<&str> = Vec::new();
    for result in results {
        if !scenarios.contains(&result.scenario.as_str()) {
            scenarios.push(&result.scenario);
        }
    }
    for scenario in scenarios {
        let runs: Vec<&ScenarioResult> =
            results.iter().filter(|r| r.scenario == scenario).collect();
        let counts: BTreeSet<usize> = runs.iter().map(|r| r.sub_agents).collect();
        let metrics: BTreeSet<&String> = runs.iter().flat_map(|r| r.metrics.keys()).collect();

        out.push_str(&format!("\n### {scenario}\n\n| metric |"));
        for count in &counts {
            out.push_str(&format!(" {count} |"));
        }
        out.push_str("\n|---|");
        out.push_str(&"---|".repeat(counts.len()));
        out.push('\n');
        for metric in metrics {
            out.push_str(&format!("| {metric} |"));
            for count in &counts {
                let cell = runs
                    .iter()
                    .find(|r| r.sub_agents == *count)
                    .and_then(|r| r.metrics.get(metric))
                    .map_or("-".to_string(), |s| {
                        format!("{:.1} ({:.1}–{:.1})", s.median, s.min, s.max)
                    });
                out.push_str(&format!(" {cell} |"));
            }
            out.push('\n');
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::results::RunStats;
    use std::collections::BTreeMap;

    fn host() -> HostInfo {
        HostInfo {
            cpu_model: "Test CPU".into(),
            vcpus: 4,
            mem_kib: 8 * 1024 * 1024,
            kernel: "6.8.0".into(),
            ac_version: "1.2.3".into(),
            poll_interval: "100ms".into(),
        }
    }

    fn result(scenario: &str, agents: usize, metric: &str, median: f64) -> ScenarioResult {
        let stats = RunStats {
            median,
            min: median - 10.0,
            max: median + 10.0,
            runs: 5,
        };
        ScenarioResult {
            scenario: scenario.into(),
            sub_agents: agents,
            metrics: BTreeMap::from([(metric.to_string(), stats)]),
        }
    }

    #[test]
    fn parses_cpu_model_and_memory() {
        let cpuinfo = "processor\t: 0\nmodel name\t: Intel Xeon\nmodel name\t: other\n";
        assert_eq!(parse_cpu_model(cpuinfo).as_deref(), Some("Intel Xeon"));
        assert_eq!(
            parse_mem_total_kib("MemTotal:    7963 kB\nMemFree: 1 kB\n"),
            Some(7963)
        );
        assert_eq!(parse_cpu_model(""), None);
    }

    #[test]
    fn render_has_a_table_per_scenario_with_agent_columns() {
        let results = [
            result("launch", 1, "startup_ready_ms", 100.0),
            result("launch", 5, "startup_ready_ms", 120.0),
            result("churn", 5, "churn_apply_p50_ms", 50.0),
        ];
        let markdown = render_markdown(&results, &host());
        assert!(markdown.contains("### launch"), "{markdown}");
        assert!(markdown.contains("### churn"), "{markdown}");
        assert!(markdown.contains("| metric | 1 | 5 |"), "{markdown}");
        assert!(
            markdown.contains("| startup_ready_ms | 100.0 (90.0–110.0) | 120.0 (110.0–130.0) |"),
            "{markdown}"
        );
    }

    #[test]
    fn render_leaves_missing_cells_as_dash() {
        let results = [result("launch", 1, "a", 1.0), result("launch", 5, "b", 2.0)];
        let markdown = render_markdown(&results, &host());
        assert!(
            markdown.contains("| a | 1.0 (-9.0–11.0) | - |"),
            "{markdown}"
        );
        assert!(
            markdown.contains("| b | - | 2.0 (-8.0–12.0) |"),
            "{markdown}"
        );
    }

    #[test]
    fn render_lists_the_host() {
        let markdown = render_markdown(&[], &host());
        assert!(markdown.contains("Test CPU"), "{markdown}");
        assert!(markdown.contains("4 vCPU"), "{markdown}");
        assert!(markdown.contains("poll interval: 100ms"), "{markdown}");
    }
}
