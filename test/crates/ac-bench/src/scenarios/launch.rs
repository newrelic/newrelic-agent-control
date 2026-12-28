use super::session::Session;
use super::{Metrics, RunContext, Scenario, ScenarioError, millis};
use crate::driver::{
    DriverError, fetch_status, healthy_agent_ids, poll_until, sleep_unless_interrupted,
};
use crate::fixture::{agent_id, agents_yaml};
use crate::sampler::{Sample, cpu_percent, sample_pid, sample_tree};
use std::time::{Duration, Instant};

const LAUNCH_TIMEOUT: Duration = Duration::from_secs(120);

/// Startup, time to launch N sub-agents pushed through a remote config, and idle RSS and CPU.
pub struct LaunchScenario {
    pub agents: usize,
}

impl Scenario for LaunchScenario {
    fn name(&self) -> String {
        "launch".to_string()
    }

    fn sub_agents(&self) -> usize {
        self.agents
    }

    fn run_once(&self, ctx: &RunContext) -> Result<Metrics, ScenarioError> {
        let mut session = Session::start(ctx, 0)?;
        let mut metrics = Metrics::new();
        metrics.insert("startup_ready_ms".into(), millis(session.ready));

        if self.agents > 0 {
            metrics.extend(launch_agents(&mut session, self.agents)?);
        }

        sleep_unless_interrupted(ctx.settle).map_err(ScenarioError::Driver)?;
        metrics.extend(measure_idle(&session, ctx.idle_window)?);
        Ok(metrics)
    }
}

/// Pushes a remote config declaring `count` sub-agents and times it until they are all healthy,
/// as seen by the AC status endpoint and by the OpAMP reports received by the server.
pub fn launch_agents(session: &mut Session, count: usize) -> Result<Metrics, ScenarioError> {
    let ids: Vec<String> = (0..count).map(agent_id).collect();
    let pushed = Instant::now();
    session
        .server
        .set_config_response(session.ac_instance.clone(), agents_yaml(count));

    let server = &session.server;
    let port = session.status_port;
    let mut first_healthy = None;
    let mut all_healthy = None;
    let mut first_report = None;
    let mut all_reports = None;
    poll_until(LAUNCH_TIMEOUT, "all sub-agents to be healthy", || {
        if all_healthy.is_none() {
            let healthy = fetch_status(port)
                .map(|s| healthy_agent_ids(&s))
                .unwrap_or_default();
            let healthy_count = ids.iter().filter(|id| healthy.contains(*id)).count();
            if healthy_count > 0 && first_healthy.is_none() {
                first_healthy = Some(pushed.elapsed());
            }
            if healthy_count == count {
                all_healthy = Some(pushed.elapsed());
            }
        }
        if all_reports.is_none() {
            let reported = ids.iter().filter(|id| reported_healthy(server, id)).count();
            if reported > 0 && first_report.is_none() {
                first_report = Some(pushed.elapsed());
            }
            if reported == count {
                all_reports = Some(pushed.elapsed());
            }
        }
        all_healthy.is_some() && all_reports.is_some()
    })
    .map_err(ScenarioError::Driver)?;

    let elapsed = |value: Option<Duration>| millis(value.expect("set before the poll completes"));
    Ok(Metrics::from([
        ("first_healthy_ms".to_string(), elapsed(first_healthy)),
        ("launch_all_healthy_ms".to_string(), elapsed(all_healthy)),
        ("first_report_healthy_ms".to_string(), elapsed(first_report)),
        ("all_reports_healthy_ms".to_string(), elapsed(all_reports)),
    ]))
}

fn reported_healthy(server: &fake_opamp_server::FakeServer, agent: &str) -> bool {
    server
        .find_agents_with_identifying_attr("supervisor.key", agent)
        .into_iter()
        .next()
        .and_then(|instance| server.get_health_status(instance))
        .is_some_and(|health| health.healthy)
}

/// RSS of Agent Control alone and with its sub-agent processes, plus CPU over `window`.
fn measure_idle(session: &Session, window: Duration) -> Result<Metrics, ScenarioError> {
    let pid = session.ac.pid();
    let exited = || {
        ScenarioError::Driver(DriverError::Timeout {
            timeout: window,
            what: "Agent Control to keep running during the idle window",
        })
    };
    let (ac_start, tree_start) = both(pid).ok_or_else(exited)?;
    let started = Instant::now();
    sleep_unless_interrupted(window).map_err(ScenarioError::Driver)?;
    let (ac_end, tree_end) = both(pid).ok_or_else(exited)?;
    let wall = started.elapsed();

    Ok(Metrics::from([
        ("rss_idle_kib".to_string(), ac_end.rss_kib as f64),
        ("rss_tree_idle_kib".to_string(), tree_end.rss_kib as f64),
        (
            "cpu_idle_percent".to_string(),
            cpu_percent(&ac_start, &ac_end, wall),
        ),
        (
            "cpu_tree_idle_percent".to_string(),
            cpu_percent(&tree_start, &tree_end, wall),
        ),
    ]))
}

fn both(pid: u32) -> Option<(Sample, Sample)> {
    Some((sample_pid(pid)?, sample_tree(pid)?))
}
