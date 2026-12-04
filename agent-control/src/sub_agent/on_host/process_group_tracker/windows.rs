//! Process tracking with Job Objects.

use super::{ProcessGroupTracker, ProcessGroupTrackerError, TrackedProcessGroup};
use crate::agent_control::agent_id::AgentID;
use crate::agent_type::runtime_config::on_host::executable::ExecId;
use job_object::{OnClose, TemporaryJobObject};
use std::process::{Child, Command};
use std::time::Duration;

/// How long a kill waits for the Job Object to have no active processes.
const JOB_EMPTY_TIMEOUT: Duration = Duration::from_secs(10);

/// Keeps the processes of every executable in a Job Object of its own.
#[derive(Debug, Clone)]
pub struct JobObjectProcessGroupTracker {
    on_close: OnClose,
}

impl JobObjectProcessGroupTracker {
    /// Creates a tracker whose Job Objects terminate or leave running their processes, according
    /// to `on_close`, when they are dropped, or when Agent Control exits without dropping them.
    pub fn new(on_close: OnClose) -> Self {
        Self { on_close }
    }
}

impl ProcessGroupTracker for JobObjectProcessGroupTracker {
    type Group = JobObjectProcessGroup;

    fn group(
        &self,
        agent_id: &AgentID,
        _exec_id: &ExecId,
    ) -> Result<JobObjectProcessGroup, ProcessGroupTrackerError> {
        TemporaryJobObject::new(self.on_close)
            .map(|job_object| JobObjectProcessGroup {
                job_object,
                agent_id: agent_id.clone(),
            })
            .map_err(|err| ProcessGroupTrackerError(err.to_string()))
    }

    /// The anonymous Job Objects cannot be found again, so there are none to return.
    fn tracked_groups(&self) -> Result<Vec<JobObjectProcessGroup>, ProcessGroupTrackerError> {
        Ok(Vec::new())
    }
}

/// The Job Object of an executable. Its processes are killed when the group is dropped, unless it
/// was created with [`OnClose::Detach`].
pub struct JobObjectProcessGroup {
    job_object: TemporaryJobObject,
    agent_id: AgentID,
}

impl TrackedProcessGroup for JobObjectProcessGroup {
    fn agent_id(&self) -> &AgentID {
        &self.agent_id
    }

    fn spawn(&self, mut command: Command) -> Result<Child, ProcessGroupTrackerError> {
        self.job_object
            .spawn(&mut command)
            .map_err(|err| ProcessGroupTrackerError(err.to_string()))
    }

    fn kill(self) -> Result<(), ProcessGroupTrackerError> {
        self.job_object
            .terminate_processes_and_wait(JOB_EMPTY_TIMEOUT)
            .map_err(|err| ProcessGroupTrackerError(err.to_string()))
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
    use crate::agent_control::agent_id::AGENT_ID_MAX_LENGTH;
    use crate::utils::retry::retry;
    use job_object::JobName;
    use rstest::rstest;

    /// Processes the tree has to reach before it is killed: `powershell` and two more.
    const MIN_ACTIVE_PROCESSES: u32 = 3;

    /// The `-n` count of the `ping` of a tree. `ping` sends one echo per second, so 3600 keeps it
    /// running for an hour: it only ends by being killed.
    const PING_COUNT: u32 = 3600;

    fn group(on_close: OnClose) -> JobObjectProcessGroup {
        JobObjectProcessGroupTracker::new(on_close)
            .group(
                &AgentID::try_from("tracker-test").unwrap(),
                &ExecId::try_from("exec").unwrap(),
            )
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
    #[case::tree(OnClose::Kill, static_tree, 1)]
    // Detach only affects dropping the group, so `kill` still terminates the whole tree.
    #[case::tree_detaching_on_close(OnClose::Detach, static_tree, 1)]
    #[case::tree_that_keeps_spawning(OnClose::Kill, spawning_tree, 10)]
    fn kill_leaves_no_process_of_the_tree(
        #[case] on_close: OnClose,
        #[case] tree: fn() -> String,
        #[case] rounds: usize,
    ) {
        for round in 0..rounds {
            let group = group(on_close);
            let mut root = group.spawn(powershell(tree())).unwrap();
            wait_until("the tree to start", || {
                group.job_object.accounting().unwrap().active_processes >= MIN_ACTIVE_PROCESSES
            });

            let pids = group.job_object.process_ids().unwrap();
            group.kill().unwrap();
            let _ = root.wait();

            wait_until(&format!("the tree to exit in round {round}"), || {
                existing(&pids) == 0
            });
        }
    }

    #[rstest]
    #[case::shortest("a")]
    #[case::longest("a".repeat(ExecId::MAX_LENGTH))]
    #[case::digits_and_dashes("a0-9-z")]
    fn job_name_accepts_every_executable_id(#[case] exec_id: String) {
        let longest_agent_id =
            AgentID::try_from(format!("a{}", "b".repeat(AGENT_ID_MAX_LENGTH - 1))).unwrap();
        let exec_id = ExecId::try_from(exec_id).unwrap();

        JobName::try_from(format!("{longest_agent_id}_{exec_id}")).unwrap();
    }
}
