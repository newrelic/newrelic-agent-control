//! Process tracking with Job Objects.

use super::{GroupId, ProcessGroupTracker, ProcessGroupTrackerError, TrackedProcessGroup};
use crate::sub_agent::on_host::managed_process::ProcessId;
use job_object::{
    JobName, PermanentJobObject, TemporaryJobObject, list_job_names, resume_main_thread,
    spawn_suspended,
};
use std::cell::RefCell;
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
    /// The processes of every executable are kept in a Job Object named after its main process,
    /// so they can outlive Agent Control and be found again by name.
    Permanent,
}

impl ProcessGroupTracker for WindowsProcessGroupTracker {
    type Group = JobObjectProcessGroup;

    fn group(&self, id: &GroupId) -> Result<JobObjectProcessGroup, ProcessGroupTrackerError> {
        let job = match self {
            Self::Temporary => TemporaryJobObject::new()
                .map(Job::Temporary)
                .map_err(|err| ProcessGroupTrackerError(err.to_string()))?,
            // The jobs of previous starts of the executable, e.g. after a restart, keep their
            // names. The job of the process to start is created by the spawn, once its pid is known.
            Self::Permanent => Job::Permanent(RefCell::new(jobs_left_behind(id)?)),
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
                        let id = parse_job_name(&name).filter(&filter)?;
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
                            job: Job::Permanent(RefCell::new(vec![job])),
                            id,
                        })
                    })
                    .collect())
            }
        }
    }
}

/// Opens the jobs of the executable `id` that still exist. It fails if one cannot be opened, e.g.
/// because it was not created by this account.
fn jobs_left_behind(id: &GroupId) -> Result<Vec<PermanentJobObject>, ProcessGroupTrackerError> {
    let names = list_job_names().map_err(|err| ProcessGroupTrackerError(err.to_string()))?;
    let mut jobs = Vec::new();
    for name in names {
        if parse_job_name(&name).as_ref() != Some(id) {
            continue;
        }
        let opened = PermanentJobObject::open_with_every_access(&name)
            .map_err(|err| ProcessGroupTrackerError(err.to_string()))?;
        // `None` if it was removed after being listed.
        if let Some(job) = opened {
            jobs.push(job);
        }
    }
    Ok(jobs)
}

/// Starts `command` in a new permanent job named after its pid, see [`job_name`]. The process is
/// created suspended, so its pid is known, and only resumed once it is in the job: it runs nothing
/// outside of it. If any step fails the process is killed and the job removed.
fn spawn_in_permanent_job(
    id: &GroupId,
    mut command: Command,
) -> Result<(Child, PermanentJobObject), ProcessGroupTrackerError> {
    let mut child =
        spawn_suspended(&mut command).map_err(|err| ProcessGroupTrackerError(err.to_string()))?;
    let pid = ProcessId::from(child.id());

    let job = match new_permanent_job(id, pid) {
        Ok(job) => job,
        Err(err) => {
            kill_never_resumed(&mut child);
            return Err(err);
        }
    };

    if let Err(err) = job
        .assign_process(&child)
        .and_then(|()| resume_main_thread(&child))
    {
        kill_never_resumed(&mut child);
        if let Err(remove_err) = job.terminate_processes_and_remove(JOB_EMPTY_TIMEOUT) {
            warn!(
                %pid,
                "Failed to remove the Job Object of a process that could not join it: {remove_err}"
            );
        }
        return Err(ProcessGroupTrackerError(err.to_string()));
    }

    Ok((child, job))
}

/// Creates the job of the process `pid` of the executable `id`, see [`job_name`].
fn new_permanent_job(
    id: &GroupId,
    pid: ProcessId,
) -> Result<PermanentJobObject, ProcessGroupTrackerError> {
    let name = job_name(id, pid)?;
    PermanentJobObject::new(&name).map_err(|err| ProcessGroupTrackerError(err.to_string()))
}

/// Kills a process created suspended that could not be resumed in its job, so it never runs.
fn kill_never_resumed(child: &mut Child) {
    let pid = ProcessId::from(child.id());
    if let Err(err) = child.kill() {
        warn!(
            %pid,
            "Failed to kill a process that could not join its Job Object: {err}"
        );
    }
    if let Err(err) = child.wait() {
        warn!(
            %pid,
            "Failed to wait for a process that could not join its Job Object: {err}"
        );
    }
}

/// Name of the job of the process `pid` of the executable `id`: `<agent_id>_<exec_id>_<pid>`.
fn job_name(id: &GroupId, pid: ProcessId) -> Result<JobName, ProcessGroupTrackerError> {
    JobName::try_from(format!("{id}_{pid}"))
        .map_err(|err| ProcessGroupTrackerError(err.to_string()))
}

/// The executable of a job named by [`job_name`]. `None` if the name is not one of ours: it must
/// end in `_<pid>`, with the pid in the only form [`ProcessId`] parses.
fn parse_job_name(job_name: &JobName) -> Option<GroupId> {
    // A name holds no `\`, so it is what follows the last one of the path of the job.
    let (_, name) = job_name.as_ref().rsplit_once('\\')?;
    let (executable_name, pid) = name.rsplit_once('_')?;
    pid.parse::<ProcessId>().ok()?;
    GroupId::from_name(executable_name)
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
    /// The jobs of the executable left by previous starts, and the one of the process spawned in
    /// the group. Each is named after its process.
    Permanent(RefCell<Vec<PermanentJobObject>>),
}

impl TrackedProcessGroup for JobObjectProcessGroup {
    fn id(&self) -> &GroupId {
        &self.id
    }

    fn spawn(&self, mut command: Command) -> Result<Child, ProcessGroupTrackerError> {
        match &self.job {
            Job::Temporary(temporary_job) => temporary_job
                .spawn(&mut command)
                .map_err(|err| ProcessGroupTrackerError(err.to_string())),
            Job::Permanent(jobs) => {
                let (child, job) = spawn_in_permanent_job(&self.id, command)?;
                jobs.borrow_mut().push(job);
                Ok(child)
            }
        }
    }

    fn kill(self) -> Result<(), ProcessGroupTrackerError> {
        match self.job {
            Job::Temporary(temporary_job) => temporary_job
                .terminate_processes_and_wait(JOB_EMPTY_TIMEOUT)
                .map_err(|err| ProcessGroupTrackerError(err.to_string())),
            Job::Permanent(jobs) => {
                for permanent_job in jobs.into_inner() {
                    permanent_job
                        .terminate_processes_and_remove(JOB_EMPTY_TIMEOUT)
                        .map_err(|err| ProcessGroupTrackerError(err.to_string()))?;
                }
                Ok(())
            }
        }
    }

    fn try_adopt(&self) -> Result<Option<ProcessId>, ProcessGroupTrackerError> {
        Ok(None)
    }

    fn is_leader(&self, _pid: ProcessId) -> Result<bool, ProcessGroupTrackerError> {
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
    use job_object::JobHandle;
    use rstest::rstest;

    /// Processes the tree has to reach before it is killed: `powershell` and two more.
    const MIN_ACTIVE_PROCESSES: u32 = 3;

    /// The `-n` count of the `ping` of a tree. `ping` sends one echo per second, so 3600 keeps it
    /// running for an hour: it only ends by being killed.
    const PING_COUNT: u32 = 3600;

    impl JobObjectProcessGroup {
        fn temporary_job(&self) -> &JobHandle {
            match &self.job {
                Job::Temporary(job) => job,
                Job::Permanent(_) => panic!("the group is not temporary"),
            }
        }
    }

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
        let mut root = group.spawn(powershell(static_tree())).unwrap();

        let listed = tracked_agent_ids().contains(&"gc-listed".to_string());
        group.kill().unwrap();
        let _ = root.wait();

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
                group.temporary_job().accounting().unwrap().active_processes >= MIN_ACTIVE_PROCESSES
            });

            let pids = group.temporary_job().process_ids().unwrap();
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
    fn job_name_accepts_every_executable_id_and_pid(#[case] exec_id: String) {
        let longest_agent_id =
            AgentID::try_from(format!("a{}", "b".repeat(AGENT_ID_MAX_LENGTH - 1))).unwrap();
        let id = GroupId::new(&longest_agent_id, &ExecId::try_from(exec_id).unwrap());

        let name = job_name(&id, ProcessId::from(u32::MAX)).unwrap();

        assert_eq!(parse_job_name(&name), Some(id));
    }

    #[rstest]
    #[case::with_pid("agent-a_exec-1_1234", Some(("agent-a", "exec-1")))]
    #[case::missing_pid("agent-a_exec-1", None)]
    // Every form `ProcessId` rejects is rejected the same way, see its tests.
    #[case::invalid_pid("agent-a_exec-1_07", None)]
    #[case::extra_part("agent-a_exec-1_1_2", None)]
    #[case::pid_without_executable("agent-a_1234", None)]
    #[case::unrelated("unrelated", None)]
    fn parses_the_job_names_of_executables(
        #[case] name: &str,
        #[case] expected: Option<(&str, &str)>,
    ) {
        let expected = expected.map(|(agent_id, exec_id)| {
            GroupId::new(
                &AgentID::try_from(agent_id).unwrap(),
                &ExecId::try_from(exec_id).unwrap(),
            )
        });

        assert_eq!(parse_job_name(&JobName::try_from(name).unwrap()), expected);
    }
}
