//! Process tracking with Job Objects.

use super::{GroupId, ProcessGroupTracker, ProcessGroupTrackerError, TrackedProcessGroup};
use job_object::{JobHandle, JobName, PermanentJobObject, TemporaryJobObject, list_job_names};
use std::process::{Child, Command};
use std::time::Duration;
use tracing::warn;

/// How long a kill waits for the Job Object to have no active processes.
const JOB_EMPTY_TIMEOUT: Duration = Duration::from_secs(10);

/// Tracker chosen at startup: permanent named Job Objects when the sub-agents are detached on stop,
/// temporary ones that kill their processes otherwise.
#[derive(Debug, Clone, Default)]
pub enum WindowsProcessGroupTracker {
    /// Nothing outlives Agent Control: the Job Objects terminate their processes when dropped.
    #[default]
    Temporary,
    /// The processes of every executable are kept in a named Job Object, so they can outlive Agent
    /// Control and be found again by name.
    Permanent,
}

impl ProcessGroupTracker for WindowsProcessGroupTracker {
    type Group = JobObjectProcessGroup;

    fn group(&self, id: &GroupId) -> Result<JobObjectProcessGroup, ProcessGroupTrackerError> {
        let job = match self {
            Self::Temporary => TemporaryJobObject::new()
                .map(Job::Temporary)
                .map_err(|err| ProcessGroupTrackerError(err.to_string()))?,
            Self::Permanent => {
                let name = JobName::try_from(id)?;
                // The job of a previous start of the executable keeps its name, e.g. after a restart.
                PermanentJobObject::open_or_create(&name)
                    .map(Job::Permanent)
                    .map_err(|err| ProcessGroupTrackerError(err.to_string()))?
            }
        };
        Ok(JobObjectProcessGroup {
            job,
            id: id.clone(),
        })
    }

    /// The temporary Job Objects cannot be found again, so only the permanent ones are returned.
    /// Only the jobs whose id `filter` accepts are opened. A job that cannot be opened, e.g.
    /// because it was not created by this account, is skipped.
    fn filter_tracked_groups(
        &self,
        filter: impl Fn(&GroupId) -> bool,
    ) -> Result<Vec<JobObjectProcessGroup>, ProcessGroupTrackerError> {
        match self {
            Self::Temporary => Ok(Vec::new()),
            Self::Permanent => {
                let names =
                    list_job_names().map_err(|err| ProcessGroupTrackerError(err.to_string()))?;
                Ok(names
                    .into_iter()
                    .filter_map(|name| {
                        let id = GroupId::from_name(name.as_ref()).filter(&filter)?;
                        let opened = PermanentJobObject::open_with_every_access(&name);
                        let job = match opened {
                            Ok(Some(job)) => job,
                            // It was removed after being listed.
                            Ok(None) => return None,
                            Err(err) => {
                                warn!(
                                    job_name = name.as_ref(),
                                    "Skipping a Job Object that cannot be opened: {err}"
                                );
                                return None;
                            }
                        };
                        Some(JobObjectProcessGroup {
                            job: Job::Permanent(job),
                            id,
                        })
                    })
                    .collect())
            }
        }
    }
}

impl TryFrom<&GroupId> for JobName {
    type Error = ProcessGroupTrackerError;

    fn try_from(id: &GroupId) -> Result<Self, Self::Error> {
        JobName::try_from(id.to_string()).map_err(|err| ProcessGroupTrackerError(err.to_string()))
    }
}

/// The Job Object of an executable.
pub struct JobObjectProcessGroup {
    job: Job,
    id: GroupId,
}

/// A temporary Job Object terminates its processes when the group is dropped. A permanent one
/// leaves them running, and keeps its name so they can be found again.
enum Job {
    Temporary(TemporaryJobObject),
    Permanent(PermanentJobObject),
}

impl JobObjectProcessGroup {
    fn job(&self) -> &JobHandle {
        match &self.job {
            Job::Temporary(job) => job,
            Job::Permanent(job) => job,
        }
    }
}

impl TrackedProcessGroup for JobObjectProcessGroup {
    fn id(&self) -> &GroupId {
        &self.id
    }

    fn spawn(&self, mut command: Command) -> Result<Child, ProcessGroupTrackerError> {
        self.job()
            .spawn(&mut command)
            .map_err(|err| ProcessGroupTrackerError(err.to_string()))
    }

    fn kill(self) -> Result<(), ProcessGroupTrackerError> {
        match self.job {
            Job::Temporary(temporary_job) => temporary_job
                .terminate_processes_and_wait(JOB_EMPTY_TIMEOUT)
                .map_err(|err| ProcessGroupTrackerError(err.to_string())),
            Job::Permanent(permanent_job) => permanent_job
                .terminate_processes_and_remove(JOB_EMPTY_TIMEOUT)
                .map_err(|err| ProcessGroupTrackerError(err.to_string())),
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
    use crate::agent_control::agent_id::AGENT_ID_MAX_LENGTH;
    use crate::agent_control::agent_id::AgentID;
    use crate::agent_type::runtime_config::on_host::executable::ExecId;
    use crate::utils::retry::retry;
    use job_object::JobName;
    use rstest::rstest;

    /// Processes the tree has to reach before it is killed: `powershell` and two more.
    const MIN_ACTIVE_PROCESSES: u32 = 3;

    /// The `-n` count of the `ping` of a tree. `ping` sends one echo per second, so 3600 keeps it
    /// running for an hour: it only ends by being killed.
    const PING_COUNT: u32 = 3600;

    fn group() -> JobObjectProcessGroup {
        WindowsProcessGroupTracker::Temporary
            .group(&GroupId::new(
                &AgentID::try_from("tracker-test").unwrap(),
                &ExecId::try_from("exec").unwrap(),
            ))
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

    /// The permanent group of `agent_id`. Every test uses its own agent id, so they do not meet the
    /// jobs of the other tests.
    fn permanent_group_of(agent_id: &str) -> JobObjectProcessGroup {
        WindowsProcessGroupTracker::Permanent
            .group(&GroupId::new(
                &AgentID::try_from(agent_id).unwrap(),
                &ExecId::try_from("exec").unwrap(),
            ))
            .unwrap()
    }

    fn tracked_agent_ids() -> Vec<String> {
        WindowsProcessGroupTracker::Permanent
            .filter_tracked_groups(|_| true)
            .unwrap()
            .iter()
            .map(|group| group.id().agent_id().to_string())
            .collect()
    }

    #[test]
    fn temporary_tracker_lists_no_groups() {
        let _group = group();

        assert!(
            WindowsProcessGroupTracker::Temporary
                .filter_tracked_groups(|_| true)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    #[ignore = "requires SeCreatePermanentPrivilege"]
    fn permanent_tracker_lists_the_jobs_it_created() {
        let group = permanent_group_of("gc-listed");

        let listed = tracked_agent_ids().contains(&"gc-listed".to_string());
        group.kill().unwrap();

        assert!(listed);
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

    #[rstest]
    #[case::shortest("a")]
    #[case::longest("a".repeat(ExecId::MAX_LENGTH))]
    #[case::digits_and_dashes("a0-9-z")]
    fn job_name_accepts_every_executable_id(#[case] exec_id: String) {
        let longest_agent_id =
            AgentID::try_from(format!("a{}", "b".repeat(AGENT_ID_MAX_LENGTH - 1))).unwrap();
        let exec_id = ExecId::try_from(exec_id).unwrap();

        JobName::try_from(&GroupId::new(&longest_agent_id, &exec_id)).unwrap();
    }
}
