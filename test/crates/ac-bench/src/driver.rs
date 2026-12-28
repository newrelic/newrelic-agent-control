//! Starts Agent Control as a child process and waits for the states the benchmarks time.
use crate::sampler::{descendants, process_table};
use serde_json::Value;
use std::collections::BTreeSet;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const POLL_INTERVAL: Duration = Duration::from_millis(20);
const TERM_GRACE: Duration = Duration::from_secs(10);

/// Set by the signal handler; every wait checks it so an interrupted run unwinds and `Drop`
/// stops Agent Control and its sub-agents, instead of the process exiting with them still running.
static INTERRUPTED: AtomicBool = AtomicBool::new(false);

pub fn interrupted() -> bool {
    INTERRUPTED.load(Ordering::SeqCst)
}

/// Sleeps for `duration`, or returns [`DriverError::Interrupted`] as soon as the run is interrupted.
pub fn sleep_unless_interrupted(duration: Duration) -> Result<(), DriverError> {
    let deadline = Instant::now() + duration;
    loop {
        if interrupted() {
            return Err(DriverError::Interrupted);
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Ok(());
        }
        std::thread::sleep(remaining.min(POLL_INTERVAL));
    }
}

/// Makes interrupts (Ctrl-C, `kill`, a closed ssh session) stop the run through [`interrupted`]
/// instead of ending the process: `Drop` then stops Agent Control and its sub-agents. Exiting from
/// the handler would leave them running, with the system directories still populated.
pub fn install_signal_handlers() {
    use nix::sys::signal::{SaFlags, SigAction, SigHandler, SigSet, Signal, sigaction};
    let action = SigAction::new(
        SigHandler::Handler(mark_interrupted),
        SaFlags::empty(),
        SigSet::empty(),
    );
    for signal in [Signal::SIGINT, Signal::SIGTERM, Signal::SIGHUP] {
        // SAFETY: the handler only stores to an atomic, which is async-signal-safe.
        let _ = unsafe { sigaction(signal, &action) };
    }
}

extern "C" fn mark_interrupted(_: i32) {
    INTERRUPTED.store(true, Ordering::SeqCst);
}

#[derive(Debug, thiserror::Error)]
pub enum DriverError {
    #[error("timed out after {timeout:?} waiting for {what}")]
    Timeout {
        timeout: Duration,
        what: &'static str,
    },
    #[error("interrupted")]
    Interrupted,
    #[error("could not start {path}: {source}")]
    Spawn {
        path: String,
        source: std::io::Error,
    },
}

/// Agent Control running in its own process group. Agent Control and its sub-agents are stopped
/// on drop even if the scenario failed half way.
pub struct AcProcess {
    child: Child,
}

impl AcProcess {
    pub fn spawn(binary: &Path) -> Result<Self, DriverError> {
        Self::spawn_command(Command::new(binary))
    }

    pub fn spawn_command(mut command: Command) -> Result<Self, DriverError> {
        let path = command.get_program().to_string_lossy().into_owned();
        let (stdout, stderr) = output_sinks();
        let child = command
            .process_group(0)
            .stdin(Stdio::null())
            .stdout(stdout)
            .stderr(stderr)
            .spawn()
            .map_err(|source| DriverError::Spawn { path, source })?;
        Ok(Self { child })
    }

    pub fn pid(&self) -> u32 {
        self.child.id()
    }
}

impl Drop for AcProcess {
    fn drop(&mut self) {
        use nix::sys::signal::{Signal, kill, killpg};
        use nix::unistd::Pid;
        let root = self.child.id();
        // Sub-agents lead their own process group, so signalling Agent Control's group does not
        // reach them. Agent Control stops them itself on SIGTERM; remember them to be sure none
        // outlives it when it does not.
        let sub_agents: Vec<u32> = descendants(&process_table(), root)
            .into_iter()
            .filter(|pid| *pid != root)
            .collect();
        let group = Pid::from_raw(root as i32);
        let _ = killpg(group, Signal::SIGTERM);
        let deadline = Instant::now() + TERM_GRACE;
        let mut exited = false;
        while Instant::now() < deadline && !exited {
            exited = matches!(self.child.try_wait(), Ok(Some(_)));
            if !exited {
                std::thread::sleep(POLL_INTERVAL);
            }
        }
        if !exited {
            let _ = killpg(group, Signal::SIGKILL);
            let _ = self.child.wait();
        }
        for pid in sub_agents {
            let _ = kill(Pid::from_raw(pid as i32), Signal::SIGKILL);
        }
    }
}

/// Agent Control output is discarded unless `AC_BENCH_AC_LOG` names a file to append it to.
fn output_sinks() -> (Stdio, Stdio) {
    let file = std::env::var_os("AC_BENCH_AC_LOG").and_then(|path| {
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .ok()
    });
    match file.and_then(|f| Some((f.try_clone().ok()?, f))) {
        Some((out, err)) => (out.into(), err.into()),
        None => (Stdio::null(), Stdio::null()),
    }
}

/// Calls `check` until it returns true; returns the time it took.
pub fn poll_until(
    timeout: Duration,
    what: &'static str,
    mut check: impl FnMut() -> bool,
) -> Result<Duration, DriverError> {
    let start = Instant::now();
    loop {
        if interrupted() {
            return Err(DriverError::Interrupted);
        }
        if check() {
            return Ok(start.elapsed());
        }
        if start.elapsed() >= timeout {
            return Err(DriverError::Timeout { timeout, what });
        }
        std::thread::sleep(POLL_INTERVAL);
    }
}

/// `GET /status` of the AC status server, `None` while it is not answering.
pub fn fetch_status(port: u16) -> Option<Value> {
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(2))
        .build()
        .ok()?;
    client
        .get(format!("http://127.0.0.1:{port}/status"))
        .send()
        .ok()?
        .error_for_status()
        .ok()?
        .json()
        .ok()
}

/// AC is ready once it serves `/status` and reached Fleet Control.
pub fn is_ready(status: &Value) -> bool {
    status["fleet"]["reachable"] == Value::Bool(true)
}

/// Ids of the sub-agents `/status` reports as healthy (`health_info.healthy`, absent until the
/// first health check). Accepts the agents as a map keyed by id or as a list with an `agent_id`.
pub fn healthy_agent_ids(status: &Value) -> BTreeSet<String> {
    healthy_agents_where(status, |_| true)
}

fn healthy_agents_where(status: &Value, also: impl Fn(&Value) -> bool) -> BTreeSet<String> {
    let healthy =
        |agent: &Value| agent["health_info"]["healthy"] == Value::Bool(true) && also(agent);
    match &status["agents"] {
        Value::Object(agents) => agents
            .iter()
            .filter(|(_, agent)| healthy(agent))
            .map(|(id, _)| id.clone())
            .collect(),
        Value::Array(agents) => agents
            .iter()
            .filter(|agent| healthy(agent))
            .filter_map(|agent| agent["agent_id"].as_str().map(str::to_owned))
            .collect(),
        _ => BTreeSet::new(),
    }
}

/// Like [`healthy_agent_ids`], but only sub-agents whose health was reported after
/// `since_unix_nanos`. `/status` keeps the previous health while a sub-agent restarts, so a plain
/// healthy flag can describe the process from before the restart.
pub fn healthy_agent_ids_since(status: &Value, since_unix_nanos: u64) -> BTreeSet<String> {
    healthy_agents_where(status, |agent| {
        agent["health_info"]["status_time_unix_nano"]
            .as_u64()
            .is_some_and(|reported| reported > since_unix_nanos)
    })
}

/// Time until `/status` answers and reports Fleet Control as reachable.
pub fn wait_status_ready(port: u16, timeout: Duration) -> Result<Duration, DriverError> {
    poll_until(timeout, "the status endpoint to report AC ready", || {
        fetch_status(port).is_some_and(|status| is_ready(&status))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// `INTERRUPTED` is process-wide, so tests that wait or flip it must not overlap.
    static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn poll_until_stops_when_interrupted() {
        let _serial = SERIAL.lock().unwrap();
        INTERRUPTED.store(true, Ordering::SeqCst);
        let result = poll_until(Duration::from_secs(2), "never", || false);
        INTERRUPTED.store(false, Ordering::SeqCst);
        assert!(
            matches!(result, Err(DriverError::Interrupted)),
            "{result:?}"
        );
    }

    #[test]
    fn sleep_unless_interrupted_returns_early_when_interrupted() {
        let _serial = SERIAL.lock().unwrap();
        INTERRUPTED.store(true, Ordering::SeqCst);
        let started = Instant::now();
        let result = sleep_unless_interrupted(Duration::from_secs(10));
        INTERRUPTED.store(false, Ordering::SeqCst);
        assert!(
            matches!(result, Err(DriverError::Interrupted)),
            "{result:?}"
        );
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn sleep_unless_interrupted_sleeps_the_full_time_otherwise() {
        let _serial = SERIAL.lock().unwrap();
        let started = Instant::now();
        sleep_unless_interrupted(Duration::from_millis(100)).unwrap();
        assert!(started.elapsed() >= Duration::from_millis(100));
    }

    #[test]
    fn ac_process_drop_kills_sub_agents_in_their_own_session() {
        let _serial = SERIAL.lock().unwrap();
        // Sub-agents lead their own process group, so signalling Agent Control's group misses them.
        let mut agent = Command::new("sh");
        agent.args(["-c", "setsid sleep 60 & wait"]);
        let process = AcProcess::spawn_command(agent).unwrap();
        let root = process.pid();
        let mut detached = Vec::new();
        poll_until(Duration::from_secs(5), "the sub-agent to start", || {
            detached = crate::sampler::descendants(&crate::sampler::process_table(), root)
                .into_iter()
                .filter(|pid| *pid != root)
                .collect();
            !detached.is_empty()
        })
        .unwrap();
        drop(process);
        // SIGKILL is delivered and the process reaped asynchronously.
        for pid in detached {
            let gone = poll_until(Duration::from_secs(2), "the sub-agent to exit", || {
                nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid as i32), None).is_err()
            });
            assert!(gone.is_ok(), "sub-agent {pid} outlived Agent Control");
        }
    }

    #[test]
    fn wait_status_ready_times_out_when_nothing_listens() {
        let _serial = SERIAL.lock().unwrap();
        let closed_port = {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            listener.local_addr().unwrap().port()
        };
        let result = wait_status_ready(closed_port, Duration::from_millis(300));
        assert!(matches!(result, Err(DriverError::Timeout { .. })));
    }

    #[test]
    fn ac_process_drop_kills_child() {
        let mut sleeper = Command::new("sleep");
        sleeper.arg("60");
        let process = AcProcess::spawn_command(sleeper).unwrap();
        let pid = nix::unistd::Pid::from_raw(process.pid() as i32);
        drop(process);
        assert!(nix::sys::signal::kill(pid, None).is_err());
    }

    #[test]
    fn spawn_missing_binary_names_the_path() {
        let err = AcProcess::spawn(Path::new("/nonexistent/ac"))
            .err()
            .unwrap();
        assert!(err.to_string().contains("/nonexistent/ac"), "{err}");
    }

    #[test]
    fn is_ready_requires_reachable_fleet() {
        assert!(is_ready(&json!({"fleet": {"reachable": true}})));
        assert!(!is_ready(&json!({"fleet": {"reachable": false}})));
        assert!(!is_ready(&json!({})));
    }

    #[test]
    fn healthy_agent_ids_reads_map_and_list_shapes() {
        // The shape served by Agent Control nests health in `health_info`; an agent that has
        // not reported yet has no `health_info` at all.
        let map = json!({"agents": {
            "a": {"health_info": {"healthy": true}},
            "b": {"health_info": {"healthy": false}},
            "c": {},
        }});
        let list = json!({"agents": [
            {"agent_id": "a", "health_info": {"healthy": true}},
            {"agent_id": "b", "health_info": {"healthy": false}},
        ]});
        let expected: BTreeSet<String> = ["a".to_string()].into();
        assert_eq!(healthy_agent_ids(&map), expected);
        assert_eq!(healthy_agent_ids(&list), expected);
    }

    #[test]
    fn healthy_agent_ids_since_ignores_health_reported_before_the_cutoff() {
        let status = json!({"agents": {
            "fresh": {"health_info": {"healthy": true, "status_time_unix_nano": 200}},
            "stale": {"health_info": {"healthy": true, "status_time_unix_nano": 100}},
            "unhealthy": {"health_info": {"healthy": false, "status_time_unix_nano": 300}},
            "untimed": {"health_info": {"healthy": true}},
        }});
        let expected: BTreeSet<String> = ["fresh".to_string()].into();
        assert_eq!(healthy_agent_ids_since(&status, 150), expected);
    }

    #[test]
    fn healthy_agent_ids_is_empty_without_agents() {
        assert!(healthy_agent_ids(&json!({})).is_empty());
    }
}
