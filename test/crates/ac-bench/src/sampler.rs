//! RSS and CPU sampling from `/proc`.
use std::time::Duration;

/// Linux exposes CPU times in `USER_HZ` ticks, fixed at 100 on every supported architecture.
pub const USER_HZ: u64 = 100;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sample {
    pub rss_kib: u64,
    pub cpu_ticks: u64,
}

/// Reads the `VmRSS:` line (in KiB) of `/proc/<pid>/status`.
pub fn parse_status_rss_kib(status: &str) -> Option<u64> {
    status
        .lines()
        .find_map(|line| line.strip_prefix("VmRSS:"))?
        .split_whitespace()
        .next()?
        .parse()
        .ok()
}

/// Sum of `utime` and `stime` (fields 14 and 15) of `/proc/<pid>/stat`.
pub fn parse_stat_cpu_ticks(stat: &str) -> Option<u64> {
    let fields = fields_after_comm(stat)?;
    let utime: u64 = fields.get(11)?.parse().ok()?;
    let stime: u64 = fields.get(12)?.parse().ok()?;
    Some(utime + stime)
}

/// Parent pid (field 4) of `/proc/<pid>/stat`.
pub fn parse_stat_ppid(stat: &str) -> Option<u32> {
    fields_after_comm(stat)?.get(1)?.parse().ok()
}

/// The `comm` field may contain spaces and parentheses, so fields are split after the last `)`.
/// Index 0 of the result is field 3 (`state`).
fn fields_after_comm(stat: &str) -> Option<Vec<&str>> {
    let (_, rest) = stat.rsplit_once(')')?;
    Some(rest.split_whitespace().collect())
}

/// `(pid, ppid)` of every process currently listed in `/proc`.
pub fn process_table() -> Vec<(u32, u32)> {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    entries
        .filter_map(|entry| {
            let pid: u32 = entry.ok()?.file_name().to_str()?.parse().ok()?;
            let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
            Some((pid, parse_stat_ppid(&stat)?))
        })
        .collect()
}

/// `root` plus every transitive child found in `(pid, ppid)` pairs.
pub fn descendants(procs: &[(u32, u32)], root: u32) -> Vec<u32> {
    let mut found = vec![root];
    let mut next = 0;
    while next < found.len() {
        let parent = found[next];
        next += 1;
        found.extend(
            procs
                .iter()
                .filter(|(_, ppid)| *ppid == parent)
                .map(|(pid, _)| *pid),
        );
    }
    found
}

/// Reads `/proc/<pid>/{status,stat}`; `None` if the process is gone.
pub fn sample_pid(pid: u32) -> Option<Sample> {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    Some(Sample {
        rss_kib: parse_status_rss_kib(&status)?,
        cpu_ticks: parse_stat_cpu_ticks(&stat)?,
    })
}

/// Sums the samples of `root_pid` and all its descendants.
pub fn sample_tree(root_pid: u32) -> Option<Sample> {
    let procs = process_table();
    // Children can exit between the scan and the read; only the root must still exist.
    let root = sample_pid(root_pid)?;
    Some(
        descendants(&procs, root_pid)
            .into_iter()
            .filter(|pid| *pid != root_pid)
            .filter_map(sample_pid)
            .fold(root, |acc, s| Sample {
                rss_kib: acc.rss_kib + s.rss_kib,
                cpu_ticks: acc.cpu_ticks + s.cpu_ticks,
            }),
    )
}

/// CPU use between two samples as a percentage of one core.
pub fn cpu_percent(start: &Sample, end: &Sample, wall: Duration) -> f64 {
    let ticks = end.cpu_ticks.saturating_sub(start.cpu_ticks) as f64;
    ticks / USER_HZ as f64 / wall.as_secs_f64() * 100.0
}

#[cfg(test)]
mod tests {
    use super::*;

    const STATUS: &str = "Name:\tac\nVmPeak:\t  200 kB\nVmRSS:\t   12345 kB\nThreads:\t4\n";

    #[test]
    fn parses_vmrss_from_status() {
        assert_eq!(parse_status_rss_kib(STATUS), Some(12345));
    }

    #[test]
    fn missing_vmrss_returns_none() {
        assert_eq!(parse_status_rss_kib("Name:\tac\n"), None);
    }

    // pid (comm) state ppid pgrp session tty tpgid flags minflt cminflt majflt cmajflt utime stime
    const STAT: &str = "42 (my (weird) name) S 7 42 42 0 -1 4194560 1 0 0 0 150 50 0 0 20 0 1 0";

    #[test]
    fn parses_cpu_ticks_with_spaces_in_comm() {
        assert_eq!(parse_stat_cpu_ticks(STAT), Some(200));
    }

    #[test]
    fn parses_ppid_with_spaces_in_comm() {
        assert_eq!(parse_stat_ppid(STAT), Some(7));
    }

    #[test]
    fn descendants_include_root_and_grandchildren() {
        let procs = [(1, 0), (10, 1), (11, 10), (12, 10), (13, 11), (99, 98)];
        let mut found = descendants(&procs, 10);
        found.sort();
        assert_eq!(found, vec![10, 11, 12, 13]);
    }

    #[test]
    fn cpu_percent_one_core_busy_is_100() {
        let a = Sample {
            rss_kib: 0,
            cpu_ticks: 0,
        };
        let b = Sample {
            rss_kib: 0,
            cpu_ticks: 100,
        };
        assert_eq!(cpu_percent(&a, &b, Duration::from_secs(1)), 100.0);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn process_table_lists_this_process_with_its_parent() {
        let table = process_table();
        let me = std::process::id();
        let parent = std::os::unix::process::parent_id();
        assert!(table.contains(&(me, parent)));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn sample_pid_of_self_returns_nonzero_rss() {
        let sample = sample_pid(std::process::id()).unwrap();
        assert!(sample.rss_kib > 0);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn sample_pid_of_missing_process_is_none() {
        assert_eq!(sample_pid(u32::MAX), None);
    }
}
