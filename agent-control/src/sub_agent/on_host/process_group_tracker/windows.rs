//! Process tracking with Job Objects.

use super::{ProcessGroupTracker, ProcessGroupTrackerError, TrackedProcessGroup};
use crate::agent_control::agent_id::AgentID;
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
        _agent_id: &AgentID,
        _exec_id: &str,
    ) -> Result<JobObjectProcessGroup, ProcessGroupTrackerError> {
        TemporaryJobObject::new(self.on_close)
            .map(JobObjectProcessGroup)
            .map_err(|err| ProcessGroupTrackerError(err.to_string()))
    }
}

/// The Job Object of an executable. Its processes are killed when the group is dropped, unless it
/// was created with [`OnClose::Detach`].
pub struct JobObjectProcessGroup(TemporaryJobObject);

impl TrackedProcessGroup for JobObjectProcessGroup {
    fn spawn(&self, mut command: Command) -> Result<Child, ProcessGroupTrackerError> {
        self.0
            .spawn(&mut command)
            .map_err(|err| ProcessGroupTrackerError(err.to_string()))
    }

    fn kill(self) -> Result<(), ProcessGroupTrackerError> {
        self.0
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
    use crate::utils::retry::retry;
    use rstest::rstest;
    use std::sync::atomic::{AtomicU32, Ordering};

    /// Processes the tree has to reach before it is killed: `powershell` and two more.
    const MIN_ACTIVE_PROCESSES: u32 = 3;

    /// First marker: the `-n` count of the `ping` of a tree. `ping` sends one echo per second, so
    /// 3600 keeps it running for an hour: it only ends by being killed.
    const FIRST_MARKER: u32 = 3600;

    /// A marker no other case uses, to tell apart the processes of cases running in parallel.
    fn unique_marker() -> u32 {
        static NEXT: AtomicU32 = AtomicU32::new(FIRST_MARKER);
        NEXT.fetch_add(1, Ordering::Relaxed)
    }

    fn group(on_close: OnClose) -> JobObjectProcessGroup {
        JobObjectProcessGroupTracker::new(on_close)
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

    fn static_tree(marker: u32) -> String {
        format!(
            "Start-Process -FilePath 'cmd.exe' -ArgumentList '/C','ping -n {marker} 127.0.0.1' \
             -WindowStyle Hidden -Wait"
        )
    }

    fn spawning_tree(marker: u32) -> String {
        format!(
            "1..600 | ForEach-Object {{ \
             Start-Process -FilePath 'ping.exe' -ArgumentList '-n','{marker}','127.0.0.1' \
             -WindowStyle Hidden; Start-Sleep -Milliseconds 20 }}"
        )
    }

    /// Counts the `ping.exe` run with `-n <marker>`. The job accounting is not used, as it stops
    /// counting a process before it has exited.
    fn running_with_marker(marker: u32) -> usize {
        let output = powershell(format!(
            "(Get-CimInstance Win32_Process -Filter \"Name='ping.exe'\" | \
             Where-Object {{ $_.CommandLine -like '*-n {marker} *' }} | Measure-Object).Count"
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
        #[case] tree: fn(u32) -> String,
        #[case] rounds: usize,
    ) {
        let marker = unique_marker();
        for round in 0..rounds {
            let group = group(on_close);
            let mut root = group.spawn(powershell(tree(marker))).unwrap();
            wait_until("the tree to start", || {
                group.0.accounting().unwrap().active_processes >= MIN_ACTIVE_PROCESSES
            });

            group.kill().unwrap();
            let _ = root.wait();

            wait_until(&format!("the tree to exit in round {round}"), || {
                running_with_marker(marker) == 0
            });
        }
    }
}
