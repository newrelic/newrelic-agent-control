//! Process tracking with Job Objects.

use super::{ProcessGroupTracker, ProcessGroupTrackerError, TrackedProcessGroup};
use crate::agent_control::agent_id::AgentID;
use job_object::{JobHandle, JobName, OnClose, PermanentJobObject, TemporaryJobObject};
use std::process::{Child, Command};
use std::time::Duration;

/// How long a kill waits for the Job Object to have no active processes.
const JOB_EMPTY_TIMEOUT: Duration = Duration::from_secs(10);

/// Keeps the processes of every executable in a Job Object of its own.
#[derive(Debug, Clone)]
pub struct JobObjectProcessGroupTracker {
    detach_on_stop: bool,
}

impl JobObjectProcessGroupTracker {
    /// Creates a tracker whose Job Objects terminate their processes when they are dropped, or,
    /// with `detach_on_stop`, leave them running in permanent named Job Objects that can be found
    /// again by name.
    pub fn new(detach_on_stop: bool) -> Self {
        Self { detach_on_stop }
    }
}

impl ProcessGroupTracker for JobObjectProcessGroupTracker {
    type Group = JobObjectProcessGroup;

    fn group(
        &self,
        agent_id: &AgentID,
        exec_id: &str,
    ) -> Result<JobObjectProcessGroup, ProcessGroupTrackerError> {
        if self.detach_on_stop {
            // Agent ids contain no `_`, so the agent can be told apart from the executable.
            let name = JobName::try_from(format!("{agent_id}_{exec_id}"))
                .map_err(|err| ProcessGroupTrackerError(err.to_string()))?;
            // The job of a previous start of the executable keeps its name, e.g. after a restart.
            PermanentJobObject::open_or_create(&name)
                .map(JobObjectProcessGroup::Permanent)
                .map_err(|err| ProcessGroupTrackerError(err.to_string()))
        } else {
            TemporaryJobObject::new(OnClose::Kill)
                .map(JobObjectProcessGroup::Temporary)
                .map_err(|err| ProcessGroupTrackerError(err.to_string()))
        }
    }
}

/// The Job Object of an executable. A temporary one terminates its processes when the group is
/// dropped. A permanent one leaves them running, and keeps its name so they can be found again.
pub enum JobObjectProcessGroup {
    Temporary(TemporaryJobObject),
    Permanent(PermanentJobObject),
}

impl JobObjectProcessGroup {
    fn job(&self) -> &JobHandle {
        match self {
            Self::Temporary(job) => job,
            Self::Permanent(job) => job,
        }
    }
}

impl TrackedProcessGroup for JobObjectProcessGroup {
    fn spawn(&self, mut command: Command) -> Result<Child, ProcessGroupTrackerError> {
        self.job()
            .spawn(&mut command)
            .map_err(|err| ProcessGroupTrackerError(err.to_string()))
    }

    fn kill(self) -> Result<(), ProcessGroupTrackerError> {
        match self {
            Self::Temporary(job) => job
                .terminate_processes_and_wait(JOB_EMPTY_TIMEOUT)
                .map_err(|err| ProcessGroupTrackerError(err.to_string())),
            Self::Permanent(job) => {
                job.terminate_processes_and_wait(JOB_EMPTY_TIMEOUT)
                    .map_err(|err| ProcessGroupTrackerError(err.to_string()))?;
                job.terminate_processes_and_remove()
                    .map_err(|err| ProcessGroupTrackerError(err.to_string()))
            }
        }
    }

    fn try_adopt(&self) -> Result<Option<u32>, ProcessGroupTrackerError> {
        Ok(None)
    }

    fn is_leader(&self, _pid: u32) -> Result<bool, ProcessGroupTrackerError> {
        Err(ProcessGroupTrackerError(
            "leader is not supported by Job Objects".to_string(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::utils::retry::retry;
    use rstest::rstest;

    /// Processes the tree has to reach before it is killed: `powershell` and two more.
    const MIN_ACTIVE_PROCESSES: u32 = 3;

    /// The `-n` count of the `ping` of a tree. `ping` sends one echo per second, so 3600 keeps it
    /// running for an hour: it only ends by being killed.
    const PING_COUNT: u32 = 3600;

    fn group() -> JobObjectProcessGroup {
        JobObjectProcessGroupTracker::new(false)
            .group(&AgentID::try_from("tracker-test").unwrap(), "exec")
            .unwrap()
    }

    fn powershell(script: String) -> Command {
        let mut command = Command::new("powershell");
        command
            .args(["-NoProfile", "-NonInteractive", "-Command"])
            .arg(script);
        command
    }

    fn static_tree() -> String {
        format!(
            "Start-Process -FilePath 'cmd.exe' -ArgumentList '/C','ping -n {PING_COUNT} 127.0.0.1' \
             -WindowStyle Hidden -Wait"
        )
    }

    fn spawning_tree() -> String {
        format!(
            "1..600 | ForEach-Object {{ \
             Start-Process -FilePath 'ping.exe' -ArgumentList '-n','{PING_COUNT}','127.0.0.1' \
             -WindowStyle Hidden; Start-Sleep -Milliseconds 20 }}"
        )
    }

    /// Counts the processes with these ids that still exist. The job accounting is not used, as
    /// it stops counting a process before it has exited.
    fn existing(pids: &[u32]) -> usize {
        let ids = pids
            .iter()
            .map(u32::to_string)
            .collect::<Vec<_>>()
            .join(",");
        let output = powershell(format!(
            "(Get-Process -Id {ids} -ErrorAction SilentlyContinue | Measure-Object).Count"
        ))
        .output()
        .expect("failed to query the running processes");
        String::from_utf8_lossy(&output.stdout)
            .trim()
            .parse()
            .expect("the process count is not a number")
    }

    fn wait_until(what: &str, mut condition: impl FnMut() -> bool) {
        retry(100, Duration::from_millis(100), || {
            condition().then_some(()).ok_or(())
        })
        .unwrap_or_else(|_| panic!("timed out waiting for {what}"));
    }

    #[rstest]
    #[case::tree(static_tree, 1)]
    #[case::tree_that_keeps_spawning(spawning_tree, 10)]
    fn kill_leaves_no_process_of_the_tree(#[case] tree: fn() -> String, #[case] rounds: usize) {
        for round in 0..rounds {
            let group = group();
            let mut root = group.spawn(powershell(tree())).unwrap();
            wait_until("the tree to start", || {
                group.job().accounting().unwrap().active_processes >= MIN_ACTIVE_PROCESSES
            });

            let pids = group.job().process_ids().unwrap();
            group.kill().unwrap();
            let _ = root.wait();

            wait_until(&format!("the tree to exit in round {round}"), || {
                existing(&pids) == 0
            });
        }
    }
}
