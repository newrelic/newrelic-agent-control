//! Process tracking with Job Objects.

use super::tracked_process::{WindowsProcessHandle, WindowsTrackedProcess};
use super::{
    GroupPrefix, ProcessGroupTracker, ProcessGroupTrackerError, ProcessId, SpawnedProcess,
    TrackedProcessGroup,
};
use job_object::{JobNamePrefix, PermanentJobObject, TemporaryJobObject, list_job_names};
use std::process::Command;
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
    type Process = WindowsTrackedProcess;

    /// The Job Object is created after the process, which runs nothing until it is in the job. The
    /// main process is opened while the `Child` still pins its pid. If it cannot be, the job is
    /// killed, so nothing keeps running unsupervised.
    fn spawn_in_new_group(
        &self,
        prefix: &GroupPrefix,
        mut command: Command,
    ) -> Result<SpawnedProcess<Self>, ProcessGroupTrackerError> {
        let (job, child) = match self {
            Self::Temporary => {
                let (job, child) = TemporaryJobObject::new_with_spawned_process(&mut command)
                    .map_err(ProcessGroupTrackerError::new)?;
                (Job::Temporary(job), child)
            }
            Self::Permanent => {
                let job_name_prefix = JobNamePrefix::try_from(prefix)?;
                let (job, child) =
                    PermanentJobObject::new_with_spawned_process(&job_name_prefix, &mut command)
                        .map_err(ProcessGroupTrackerError::new)?;
                (Job::Permanent(job), child)
            }
        };
        let group = JobObjectProcessGroup {
            job,
            prefix: prefix.clone(),
        };
        match open_main_process(child.id()) {
            Ok(main_process) => Ok(SpawnedProcess {
                process: WindowsTrackedProcess::new(group, main_process),
                child,
            }),
            Err(err) => {
                if let Err(kill_err) = group.kill_and_remove() {
                    warn!(
                        pid = child.id(),
                        "Failed to kill the process group of a process that cannot be supervised: {kill_err}"
                    );
                }
                Err(err)
            }
        }
    }

    /// The temporary Job Objects cannot be found again, so only the permanent ones are returned.
    /// Their names end with the pid of their process, so one executable can have several when the
    /// job of an earlier start could not be removed. Only the jobs whose prefix `filter` accepts
    /// are opened. A job that cannot be opened, e.g. because it was not created by this account, is
    /// skipped.
    fn filter_tracked_groups(
        &self,
        filter: impl Fn(&GroupPrefix) -> bool,
    ) -> Result<Vec<JobObjectProcessGroup>, ProcessGroupTrackerError> {
        match self {
            Self::Temporary => Ok(Vec::new()),
            Self::Permanent => {
                let names = list_job_names().map_err(ProcessGroupTrackerError::new)?;
                Ok(names
                    .into_iter()
                    .filter_map(|name| {
                        let prefix = GroupPrefix::parse(name.prefix().as_ref()).filter(&filter)?;
                        let opened = PermanentJobObject::open_with_every_access(&name);
                        let job = match opened {
                            Ok(Some(job)) => job,
                            // It was removed after being listed.
                            Ok(None) => return None,
                            Err(err) => {
                                warn!(
                                    job_name = %name,
                                    "Skipping a Job Object that cannot be opened: {err}"
                                );
                                return None;
                            }
                        };
                        Some(JobObjectProcessGroup {
                            job: Job::Permanent(job),
                            prefix,
                        })
                    })
                    .collect())
            }
        }
    }
}

impl TryFrom<&GroupPrefix> for JobNamePrefix {
    type Error = ProcessGroupTrackerError;

    fn try_from(prefix: &GroupPrefix) -> Result<Self, Self::Error> {
        JobNamePrefix::try_from(prefix.to_string()).map_err(ProcessGroupTrackerError::new)
    }
}

/// Opens the process `pid` as the main process of a group.
fn open_main_process(pid: u32) -> Result<WindowsProcessHandle, ProcessGroupTrackerError> {
    let pid = ProcessId::try_from(pid).map_err(ProcessGroupTrackerError::new)?;
    WindowsProcessHandle::open(pid).map_err(ProcessGroupTrackerError::new)
}

/// The Job Object of an executable.
pub struct JobObjectProcessGroup {
    job: Job,
    prefix: GroupPrefix,
}

/// A temporary Job Object terminates its processes when the group is dropped. A permanent one
/// leaves them running, and keeps its name so they can be found again.
enum Job {
    Temporary(TemporaryJobObject),
    Permanent(PermanentJobObject),
}

impl TrackedProcessGroup for JobObjectProcessGroup {
    fn prefix(&self) -> &GroupPrefix {
        &self.prefix
    }

    fn kill_and_remove(self) -> Result<(), ProcessGroupTrackerError> {
        match self.job {
            Job::Temporary(temporary_job) => temporary_job
                .terminate_processes_and_wait(JOB_EMPTY_TIMEOUT)
                .map_err(ProcessGroupTrackerError::new),
            Job::Permanent(permanent_job) => permanent_job
                .terminate_processes_and_remove(JOB_EMPTY_TIMEOUT)
                .map_err(ProcessGroupTrackerError::new),
        }
    }

    /// The main process, the one the job is named after, while it is still in the job. A process
    /// of the job that got the same pid after the main one exited is taken for it. Temporary jobs
    /// cannot be found again, so there is never one left to adopt.
    fn running_main_pid(&self) -> Result<Option<ProcessId>, ProcessGroupTrackerError> {
        match &self.job {
            Job::Temporary(_) => Ok(None),
            Job::Permanent(job) => {
                let pid = ProcessId::try_from(job.pid()).map_err(ProcessGroupTrackerError::new)?;
                let members = job.process_ids().map_err(ProcessGroupTrackerError::new)?;
                Ok(members.contains(&u32::from(pid)).then_some(pid))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_control::agent_id::AGENT_ID_MAX_LENGTH;
    use crate::agent_control::agent_id::AgentID;
    use crate::agent_type::runtime_config::on_host::executable::ExecId;
    use crate::sub_agent::on_host::process_group_tracker::TrackedProcess;
    use crate::utils::retry::retry;
    use job_object::JobHandle;
    use rstest::rstest;
    use std::os::windows::process::CommandExt;

    impl JobObjectProcessGroup {
        fn job(&self) -> &JobHandle {
            match &self.job {
                Job::Temporary(job) => job,
                Job::Permanent(job) => job,
            }
        }
    }

    /// Processes the tree has to reach before it is killed: `powershell` and two more.
    const MIN_ACTIVE_PROCESSES: u32 = 3;

    /// The `-n` count of the `ping` of a tree. `ping` sends one echo per second, so 3600 keeps it
    /// running for an hour: it only ends by being killed.
    const PING_COUNT: u32 = 3600;

    fn group_prefix() -> GroupPrefix {
        GroupPrefix::new(
            &AgentID::try_from("tracker-test").unwrap(),
            &ExecId::try_from("exec").unwrap(),
        )
    }

    fn exit_0() -> Command {
        let mut command = Command::new("cmd");
        command.raw_arg("/C exit 0");
        command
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

    fn tracked_agent_ids() -> Vec<String> {
        WindowsProcessGroupTracker::Permanent
            .filter_tracked_groups(|_| true)
            .unwrap()
            .iter()
            .map(|group| group.prefix().agent_id().to_string())
            .collect()
    }

    #[test]
    fn temporary_tracker_lists_no_groups() {
        let SpawnedProcess {
            process: _process,
            mut child,
        } = WindowsProcessGroupTracker::Temporary
            .spawn_in_new_group(&group_prefix(), exit_0())
            .unwrap();
        child.wait().unwrap();

        assert!(
            WindowsProcessGroupTracker::Temporary
                .filter_tracked_groups(|_| true)
                .unwrap()
                .is_empty()
        );
    }

    #[rstest]
    #[case::tree(static_tree, 1)]
    #[case::tree_that_keeps_spawning(spawning_tree, 10)]
    fn kill_leaves_no_process_of_the_tree(#[case] tree: fn() -> String, #[case] rounds: usize) {
        for round in 0..rounds {
            let SpawnedProcess {
                process,
                child: mut root,
            } = WindowsProcessGroupTracker::Temporary
                .spawn_in_new_group(&group_prefix(), powershell(tree()))
                .unwrap();
            wait_until("the tree to start", || {
                process.group.job().accounting().unwrap().active_processes >= MIN_ACTIVE_PROCESSES
            });

            let pids = process.group.job().process_ids().unwrap();
            process.stop(Duration::ZERO).unwrap();
            let _ = root.wait();

            wait_until(&format!("the tree to exit in round {round}"), || {
                existing(&pids) == 0
            });
        }
    }

    #[test]
    fn spawning_a_missing_program_fails() {
        let result = WindowsProcessGroupTracker::Temporary.spawn_in_new_group(
            &group_prefix(),
            Command::new("a-program-that-does-not-exist"),
        );

        assert!(result.is_err());
    }

    #[test]
    #[ignore = "requires SeCreatePermanentPrivilege"]
    fn permanent_tracker_lists_the_job_it_spawned_into_as_root() {
        enable_create_permanent_privilege();
        let prefix = permanent_prefix("gc-spawned");
        let SpawnedProcess { process, mut child } = WindowsProcessGroupTracker::Permanent
            .spawn_in_new_group(&prefix, exit_0())
            .unwrap();
        child.wait().unwrap();
        let listed = tracked_agent_ids().contains(&prefix.agent_id().to_string());
        process.stop(Duration::ZERO).unwrap();

        assert!(listed);
    }

    fn enable_create_permanent_privilege() {
        job_object::enable_privilege(job_object::SE_CREATE_PERMANENT_PRIVILEGE)
            .expect("run the test as an account holding SeCreatePermanentPrivilege, e.g. SYSTEM");
    }

    /// Permanent jobs are shared by the whole host and outlive a failed run, so each test names its
    /// own after `agent_id` and the id of the test process.
    fn permanent_prefix(agent_id: &str) -> GroupPrefix {
        GroupPrefix::new(
            &AgentID::try_from(format!("{agent_id}-{}", std::process::id())).unwrap(),
            &ExecId::try_from("exec").unwrap(),
        )
    }

    /// The group of `prefix` as the next Agent Control run finds it, by the name of its job.
    fn find_permanent_group(prefix: &GroupPrefix) -> JobObjectProcessGroup {
        let mut groups = WindowsProcessGroupTracker::Permanent
            .filter_tracked_groups(|tracked| tracked == prefix)
            .unwrap();
        assert_eq!(groups.len(), 1, "expected a single group of {prefix}");
        groups.remove(0)
    }

    fn long_running() -> Command {
        let mut command = Command::new("ping");
        command.args(["-n", &PING_COUNT.to_string(), "127.0.0.1"]);
        command
    }

    #[test]
    #[ignore = "requires SeCreatePermanentPrivilege"]
    fn permanent_group_adopts_its_running_process_as_root() {
        enable_create_permanent_privilege();
        let prefix = permanent_prefix("adopt-running");
        let SpawnedProcess {
            process: spawned,
            mut child,
        } = WindowsProcessGroupTracker::Permanent
            .spawn_in_new_group(&prefix, long_running())
            .unwrap();
        // The run that spawned it exits, leaving the job behind.
        drop(spawned);

        let group = find_permanent_group(&prefix);
        let adopted = group.running_main_pid().unwrap();
        group.kill_and_remove().unwrap();
        let _ = child.wait();

        assert_eq!(adopted, Some(ProcessId::try_from(child.id()).unwrap()));
    }

    #[test]
    #[ignore = "requires SeCreatePermanentPrivilege"]
    fn permanent_group_does_not_adopt_a_descendant_left_by_its_process_as_root() {
        enable_create_permanent_privilege();
        let prefix = permanent_prefix("adopt-descendant");
        let leave_a_descendant = format!(
            "Start-Process -FilePath 'ping.exe' -ArgumentList '-n','{PING_COUNT}','127.0.0.1' \
             -WindowStyle Hidden"
        );
        let SpawnedProcess {
            process: spawned,
            child: mut root,
        } = WindowsProcessGroupTracker::Permanent
            .spawn_in_new_group(&prefix, powershell(leave_a_descendant))
            .unwrap();
        root.wait().unwrap();
        // A process that exited is still listed in its job for a moment after a wait on it returns.
        wait_until("the root to leave its job", || {
            !spawned
                .group
                .job()
                .process_ids()
                .unwrap()
                .contains(&root.id())
        });
        // `Start-Process` returns once the descendant is created, so it is in the job by now.
        assert!(!spawned.group.job().process_ids().unwrap().is_empty());
        drop(spawned);

        let group = find_permanent_group(&prefix);
        let adopted = group.running_main_pid().unwrap();
        group.kill_and_remove().unwrap();

        assert_eq!(adopted, None);
    }

    #[rstest]
    #[case::shortest("a")]
    #[case::longest("a".repeat(ExecId::MAX_LENGTH))]
    #[case::digits_and_dashes("a0-9-z")]
    fn job_name_prefix_accepts_every_executable_id(#[case] exec_id: String) {
        let longest_agent_id =
            AgentID::try_from(format!("a{}", "b".repeat(AGENT_ID_MAX_LENGTH - 1))).unwrap();
        let exec_id = ExecId::try_from(exec_id).unwrap();
        let prefix = GroupPrefix::new(&longest_agent_id, &exec_id);

        let job_name_prefix = JobNamePrefix::try_from(&prefix).unwrap();

        assert_eq!(GroupPrefix::parse(job_name_prefix.as_ref()), Some(prefix));
    }
}
