//! Remote config scenarios: how long Agent Control takes to apply a push, how it behaves under
//! repeated pushes, and what it does with an invalid one.
use super::launch::launch_agents;
use super::opamp::{applied_hash, failed_count, sub_agent_instance};
use super::session::Session;
use super::{Metrics, RunContext, Scenario, ScenarioError, millis};
use crate::driver::{
    fetch_status, healthy_agent_ids, healthy_agent_ids_since, poll_until, sleep_unless_interrupted,
};
use crate::fixture::{agent_id, agents_yaml, sub_agent_values};
use crate::results::percentile;
use crate::sampler::{Sample, cpu_percent, sample_pid};
use fake_opamp_server::InstanceID;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const APPLY_TIMEOUT: Duration = Duration::from_secs(60);

/// Config for an agent type that does not exist, so Agent Control must refuse it.
const INVALID_AGENTS: &str =
    "agents:\n  bad-agent:\n    agent_type: \"newrelic/does.not.exist:0.0.1\"\n";

fn unix_nanos_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos() as u64)
}

/// Sub-agents with their OpAMP instance, waiting for those that have not connected yet.
fn sub_agent_instances(
    session: &Session,
    count: usize,
) -> Result<Vec<(String, InstanceID)>, ScenarioError> {
    let mut found = Vec::new();
    poll_until(
        APPLY_TIMEOUT,
        "every sub-agent to connect to the OpAMP server",
        || {
            found = (0..count)
                .filter_map(|i| {
                    let id = agent_id(i);
                    sub_agent_instance(&session.server, &id).map(|instance| (id, instance))
                })
                .collect();
            found.len() == count
        },
    )
    .map_err(ScenarioError::Driver)?;
    Ok(found)
}

/// Pushes `variant` to every sub-agent and returns the time until each one reported the new
/// config as applied (first, all), and until all are healthy again after restarting.
fn push_to_sub_agents(
    session: &mut Session,
    agents: &[(String, InstanceID)],
    variant: u64,
) -> Result<(Duration, Duration, Duration), ScenarioError> {
    // A config counts as applied when the reported hash changes: counting Applied reports would
    // also accept a repeat of the previous one (for example a full-state report after a gap).
    let before: Vec<Option<Vec<u8>>> = agents
        .iter()
        .map(|(_, instance)| applied_hash(&session.server, instance))
        .collect();
    let since = unix_nanos_now();
    let pushed = Instant::now();
    for (_, instance) in agents {
        session
            .server
            .set_config_response(instance.clone(), sub_agent_values(variant));
    }

    let server = &session.server;
    let mut first = None;
    let mut all = None;
    poll_until(
        APPLY_TIMEOUT,
        "every sub-agent to apply the new config",
        || {
            let applied = agents
                .iter()
                .zip(&before)
                .filter(|((_, instance), before)| {
                    let now = applied_hash(server, instance);
                    now.is_some() && now != **before
                })
                .count();
            if applied > 0 && first.is_none() {
                first = Some(pushed.elapsed());
            }
            if applied == agents.len() {
                all = Some(pushed.elapsed());
            }
            all.is_some()
        },
    )
    .map_err(ScenarioError::Driver)?;

    let port = session.status_port;
    poll_until(
        APPLY_TIMEOUT,
        "every sub-agent to be healthy after the new config",
        || {
            let healthy = fetch_status(port)
                .map(|s| healthy_agent_ids_since(&s, since))
                .unwrap_or_default();
            agents.iter().all(|(id, _)| healthy.contains(id))
        },
    )
    .map_err(ScenarioError::Driver)?;
    Ok((
        first.expect("set with all"),
        all.expect("set when the poll completes"),
        pushed.elapsed(),
    ))
}

/// Time to apply one remote config: adding a sub-agent (Agent Control config) and changing the
/// config of every running sub-agent.
pub struct ConfigApplyScenario {
    pub agents: usize,
}

impl Scenario for ConfigApplyScenario {
    fn name(&self) -> String {
        "config-apply".to_string()
    }

    fn sub_agents(&self) -> usize {
        self.agents
    }

    fn run_once(&self, ctx: &RunContext) -> Result<Metrics, ScenarioError> {
        let mut session = Session::start(ctx, 0)?;
        if self.agents > 0 {
            launch_agents(&mut session, self.agents)?;
        }
        sleep_unless_interrupted(ctx.settle).map_err(ScenarioError::Driver)?;
        let mut metrics = Metrics::new();

        // Agent Control config: one more sub-agent than running.
        let pushed = Instant::now();
        session
            .server
            .set_config_response(session.ac_instance.clone(), agents_yaml(self.agents + 1));
        let port = session.status_port;
        let wanted = agent_id(self.agents);
        poll_until(APPLY_TIMEOUT, "the extra sub-agent to be healthy", || {
            fetch_status(port).is_some_and(|s| healthy_agent_ids(&s).contains(&wanted))
        })
        .map_err(ScenarioError::Driver)?;
        metrics.insert("add_agent_apply_ms".into(), millis(pushed.elapsed()));

        if self.agents > 0 {
            let agents = sub_agent_instances(&session, self.agents)?;
            let (first, all, healthy) = push_to_sub_agents(&mut session, &agents, 1)?;
            metrics.insert("config_apply_first_ms".into(), millis(first));
            metrics.insert("config_apply_all_ms".into(), millis(all));
            metrics.insert("config_apply_healthy_ms".into(), millis(healthy));
        }
        Ok(metrics)
    }
}

/// Repeated valid pushes to every sub-agent: apply latency, memory growth and CPU.
pub struct ChurnScenario {
    pub agents: usize,
    pub pushes: usize,
}

impl Scenario for ChurnScenario {
    fn name(&self) -> String {
        "churn".to_string()
    }

    fn sub_agents(&self) -> usize {
        self.agents
    }

    fn run_once(&self, ctx: &RunContext) -> Result<Metrics, ScenarioError> {
        if self.agents == 0 {
            return Err(ScenarioError::Other(
                "churn needs at least one sub-agent".into(),
            ));
        }
        let mut session = Session::start(ctx, 0)?;
        launch_agents(&mut session, self.agents)?;
        let agents = sub_agent_instances(&session, self.agents)?;
        sleep_unless_interrupted(ctx.settle).map_err(ScenarioError::Driver)?;

        let pid = session.ac.pid();
        let lost = || ScenarioError::Other("agent control exited during the churn".into());
        let start: Sample = sample_pid(pid).ok_or_else(lost)?;
        let started = Instant::now();
        let mut apply_ms = Vec::with_capacity(self.pushes);
        for variant in 1..=self.pushes as u64 {
            let (_, all, _) = push_to_sub_agents(&mut session, &agents, variant)?;
            apply_ms.push(millis(all));
        }
        let end = sample_pid(pid).ok_or_else(lost)?;

        Ok(Metrics::from([
            (
                "churn_apply_p50_ms".to_string(),
                percentile(&apply_ms, 50.0).unwrap_or(0.0),
            ),
            (
                "churn_apply_max_ms".to_string(),
                percentile(&apply_ms, 100.0).unwrap_or(0.0),
            ),
            (
                "churn_rss_growth_kib".to_string(),
                end.rss_kib as f64 - start.rss_kib as f64,
            ),
            (
                "churn_cpu_percent".to_string(),
                cpu_percent(&start, &end, started.elapsed()),
            ),
        ]))
    }
}

/// An invalid Agent Control config must be reported as failed without disturbing running agents.
pub struct InvalidConfigScenario {
    pub agents: usize,
}

impl Scenario for InvalidConfigScenario {
    fn name(&self) -> String {
        "invalid-config".to_string()
    }

    fn sub_agents(&self) -> usize {
        self.agents
    }

    fn run_once(&self, ctx: &RunContext) -> Result<Metrics, ScenarioError> {
        let mut session = Session::start(ctx, 0)?;
        if self.agents > 0 {
            launch_agents(&mut session, self.agents)?;
        }
        sleep_unless_interrupted(ctx.settle).map_err(ScenarioError::Driver)?;

        let before = failed_count(&session.server, &session.ac_instance);
        let pushed = Instant::now();
        session
            .server
            .set_config_response(session.ac_instance.clone(), INVALID_AGENTS);
        let server = &session.server;
        let instance = &session.ac_instance;
        let reported = poll_until(
            APPLY_TIMEOUT,
            "the invalid config to be reported as failed",
            || failed_count(server, instance) > before,
        );
        let reported_failed = reported.is_ok();

        let healthy = fetch_status(session.status_port)
            .map(|s| healthy_agent_ids(&s))
            .unwrap_or_default();
        let still_healthy = (0..self.agents).all(|i| healthy.contains(&agent_id(i)));
        let still_running = sample_pid(session.ac.pid()).is_some();
        let mut metrics = Metrics::from([
            (
                "invalid_config_reported_failed".to_string(),
                f64::from(u8::from(reported_failed)),
            ),
            (
                "agents_still_healthy".to_string(),
                f64::from(u8::from(still_healthy)),
            ),
            (
                "ac_still_running".to_string(),
                f64::from(u8::from(still_running)),
            ),
        ]);
        if reported_failed {
            metrics.insert("invalid_apply_ms".into(), millis(pushed.elapsed()));
        }
        Ok(metrics)
    }
}
