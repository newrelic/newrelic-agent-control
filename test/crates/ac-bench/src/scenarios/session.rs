use super::{RunContext, ScenarioError};
use crate::driver::{AcProcess, poll_until, wait_status_ready};
use crate::fixture::{Paths, cleanup, ensure_clean, write_ac_config};
use fake_opamp_server::{FakeServer, InstanceID};
use std::time::{Duration, Instant};

const STARTUP_TIMEOUT: Duration = Duration::from_secs(60);

/// Removes everything written to the system directories, even when a scenario fails half way.
struct CleanupGuard(Paths);

impl Drop for CleanupGuard {
    fn drop(&mut self) {
        cleanup(&self.0);
    }
}

/// A running Agent Control connected to a fake OpAMP server. Field order is drop order: Agent
/// Control stops before the server goes away and the directories are removed.
pub struct Session {
    pub ac: AcProcess,
    pub server: FakeServer,
    _cleanup: CleanupGuard,
    pub status_port: u16,
    pub ac_instance: InstanceID,
    /// Time from spawning the process until `/status` reports Fleet Control as reachable.
    pub ready: Duration,
}

impl Session {
    /// Starts Agent Control with `local_agents` sub-agents declared in its local config.
    pub fn start(ctx: &RunContext, local_agents: usize) -> Result<Self, ScenarioError> {
        let paths = Paths::system();
        ensure_clean(&paths, ctx.force).map_err(ScenarioError::Fixture)?;
        let cleanup_guard = CleanupGuard(paths.clone());

        let server = FakeServer::start(ctx.runtime.handle());
        let status_port = free_port()?;
        write_ac_config(
            &paths,
            &server.endpoint(),
            &server.jwks_endpoint(),
            status_port,
            local_agents,
            ctx.prepared_agents,
            &ctx.poll_interval,
        )
        .map_err(ScenarioError::Fixture)?;

        let started = Instant::now();
        let ac = AcProcess::spawn(&ctx.binary).map_err(ScenarioError::Driver)?;
        wait_status_ready(status_port, STARTUP_TIMEOUT).map_err(ScenarioError::Driver)?;
        let ready = started.elapsed();

        poll_until(
            STARTUP_TIMEOUT,
            "Agent Control to register in the fake OpAMP server",
            || server.find_agent_control_instance().is_ok(),
        )
        .map_err(ScenarioError::Driver)?;
        let ac_instance = server
            .find_agent_control_instance()
            .map_err(ScenarioError::Other)?;

        Ok(Self {
            ac,
            server,
            _cleanup: cleanup_guard,
            status_port,
            ac_instance,
            ready,
        })
    }
}

fn free_port() -> Result<u16, ScenarioError> {
    std::net::TcpListener::bind("127.0.0.1:0")
        .and_then(|listener| listener.local_addr())
        .map(|addr| addr.port())
        .map_err(|e| ScenarioError::Other(format!("could not reserve a status port: {e}")))
}
