//! Stopping the processes a previous Agent Control run left running in tracked groups.

use super::SupervisedProcess;
use crate::sub_agent::on_host::process_group_tracker::{
    GroupPrefix, ProcessGroupTracker, ProcessGroupTrackerError, TrackedProcessGroup,
};
use std::time::Duration;
use tracing::{error, info, warn};

/// What [`stop_tracked_groups`] did with each group it found.
#[derive(Debug, Default)]
pub struct StopReport {
    /// Groups whose running process was shut down.
    pub stopped: Vec<GroupPrefix>,
    /// Groups that were killed without a main process to stop gracefully: it was not running, it
    /// could not be found, or the platform cannot tell it (always the case on Windows).
    pub removed: Vec<GroupPrefix>,
    /// Groups that could not be stopped, with the reason.
    pub failed: Vec<(GroupPrefix, String)>,
}

impl StopReport {
    /// Whether there was no group to stop.
    pub fn is_empty(&self) -> bool {
        self.stopped.is_empty() && self.removed.is_empty() && self.failed.is_empty()
    }

    pub fn has_failures(&self) -> bool {
        !self.failed.is_empty()
    }
}

/// [`stop_tracked_groups`] for each of the trackers, with their reports joined. The trackers are
/// handled one after the other, and it fails as soon as one cannot list its groups.
pub fn stop_groups_of_trackers<T: ProcessGroupTracker>(
    trackers: &[T],
    timeout: Duration,
) -> Result<StopReport, ProcessGroupTrackerError> {
    let mut report = StopReport::default();
    for tracker in trackers {
        let other = stop_tracked_groups(tracker, timeout)?;
        report.stopped.extend(other.stopped);
        report.removed.extend(other.removed);
        report.failed.extend(other.failed);
    }
    Ok(report)
}

/// Stops the processes of every group the tracker finds, as Agent Control does when it stops a
/// sub-agent: a graceful signal, then a kill once `timeout` has passed. Groups without a running
/// process are only removed. A group that fails is reported and does not stop the others. It
/// fails only when the groups cannot be listed.
pub fn stop_tracked_groups<T: ProcessGroupTracker>(
    tracker: &T,
    timeout: Duration,
) -> Result<StopReport, ProcessGroupTrackerError> {
    let groups = tracker.filter_tracked_groups(|_| true)?;
    let mut report = StopReport::default();

    for group in groups {
        let prefix = group.prefix().clone();
        let agent_id = prefix.agent_id().clone();
        let exec_id = prefix.exec_id().clone();

        let adopted = match group.running_main_pid() {
            Ok(adopted) => adopted,
            Err(err) => {
                warn!(%agent_id, %exec_id, "Failed to find the running process of a group, removing it: {err}");
                None
            }
        };

        let result = match adopted {
            Some(pid) => SupervisedProcess::new(pid, &agent_id, group)
                .and_then(|process| process.shutdown(timeout))
                .map_err(|err| err.to_string())
                .and_then(|_| kill_leftover_group(tracker, &prefix))
                .map(|()| true),
            None => group
                .kill_and_remove()
                .map(|()| false)
                .map_err(|err| err.to_string()),
        };

        match result {
            Ok(true) => {
                info!(%agent_id, %exec_id, "Stopped the sub-agent process");
                report.stopped.push(prefix);
            }
            Ok(false) => {
                info!(%agent_id, %exec_id, "Killed the process group of a sub-agent without a main process to stop gracefully");
                report.removed.push(prefix);
            }
            Err(err) => {
                error!(%agent_id, %exec_id, "Failed to stop the sub-agent process: {err}");
                report.failed.push((prefix, err));
            }
        }
    }
    Ok(report)
}

/// `shutdown` only logs a failure to kill the group once the process is gone, and descendants that
/// left the process group can still be in it: the group must not outlive the command.
fn kill_leftover_group<T: ProcessGroupTracker>(
    tracker: &T,
    prefix: &GroupPrefix,
) -> Result<(), String> {
    let leftovers = tracker
        .filter_tracked_groups(|candidate| candidate == prefix)
        .map_err(|err| err.to_string())?;
    for group in leftovers {
        group.kill_and_remove().map_err(|err| err.to_string())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_control::agent_id::AgentID;
    use crate::agent_type::runtime_config::on_host::executable::ExecId;
    use crate::sub_agent::config_hash::ConfigHash;
    #[cfg(target_family = "windows")]
    use crate::sub_agent::on_host::process_group_tracker::platform_process_group_tracker;
    #[cfg(target_family = "unix")]
    use crate::sub_agent::on_host::process_group_tracker::tests::TestMainProcess;
    use crate::sub_agent::on_host::process_group_tracker::tests::{
        CountingProcessGroup, CountingProcessGroupTracker, tracker_error,
    };
    use crate::sub_agent::on_host::process_group_tracker::{
        GroupPrefix, ProcessGroupTracker, ProcessGroupTrackerError,
    };
    use std::process::Command;
    use std::time::Duration;
    #[cfg(target_family = "unix")]
    use std::time::Instant;

    const TIMEOUT: Duration = Duration::from_millis(300);

    fn group(agent_id: &str) -> GroupPrefix {
        GroupPrefix::new(
            &agent_id.parse::<AgentID>().unwrap(),
            &"exec".parse::<ExecId>().unwrap(),
            &ConfigHash::test_default(),
        )
    }

    /// Starts `script` as the leader of a process group of its own, as Agent Control starts the
    /// executables, and reaps it in the background so an exited process does not stay a zombie.
    #[cfg(target_family = "unix")]
    fn spawn_in_own_group(script: &str) -> u32 {
        use std::os::unix::process::CommandExt;
        let mut child = Command::new("sh")
            .args(["-c", script])
            .process_group(0)
            .spawn()
            .unwrap();
        let pid = child.id();
        std::thread::spawn(move || {
            let _ = child.wait();
        });
        pid
    }

    // Passing None as the signal, we are creating a probe that watches the outcome
    // of the real kill from outside.
    #[cfg(target_family = "unix")]
    fn process_exists(pid: u32) -> bool {
        nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid as i32), None).is_ok()
    }

    #[cfg(target_family = "unix")]
    fn wait_until_gone(pid: u32) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while process_exists(pid) {
            assert!(Instant::now() < deadline, "process {pid} is still running");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[cfg(target_family = "unix")]
    #[test]
    fn stops_the_running_process_of_a_group() {
        let pid = spawn_in_own_group("exec sleep 30");
        let tracker = CountingProcessGroupTracker::adopting(
            vec![group("agent-a")],
            TestMainProcess::RunsWhileExists(pid),
        );

        let report = stop_tracked_groups(&tracker, TIMEOUT).unwrap();

        assert_eq!(report.stopped.len(), 1);
        assert!(report.removed.is_empty());
        assert!(!report.has_failures());
        wait_until_gone(pid);
    }

    #[cfg(target_family = "windows")]
    #[test]
    #[ignore = "requires SeCreatePermanentPrivilege"]
    fn kills_the_permanent_job_object_of_a_sub_agent_as_root() {
        job_object::enable_privilege(job_object::SE_CREATE_PERMANENT_PRIVILEGE)
            .expect("run the test as an account holding SeCreatePermanentPrivilege, e.g. SYSTEM");
        let tracker = platform_process_group_tracker(true).unwrap();
        let prefix = group("stop-agents-test");
        let mut command = Command::new("powershell");
        command.args(["-NoProfile", "-Command", "Start-Sleep -Seconds 60"]);
        let (group, mut child) = tracker.spawn_in_new_group(&prefix, command).unwrap();

        let report = stop_tracked_groups(&tracker, TIMEOUT).unwrap();

        let _ = child.wait();
        // The Job Object name stays while a handle to it is open.
        drop(group);
        // Other tests of the host can have jobs of their own, and Job Objects cannot adopt: the
        // group is killed whole.
        let killed = |report: &StopReport| report.removed.contains(&prefix);
        assert!(killed(&report));
        assert!(report.failed.is_empty());
        let second = stop_tracked_groups(&tracker, TIMEOUT).unwrap();
        assert!(!killed(&second));
    }

    #[test]
    fn removes_a_group_without_a_running_process() {
        let tracker = CountingProcessGroupTracker::tracking_groups(vec![group("agent-a")]);

        let report = stop_tracked_groups(&tracker, TIMEOUT).unwrap();

        assert_eq!(report.removed.len(), 1);
        assert!(report.stopped.is_empty());
        assert_eq!(tracker.kills(), 1);
    }

    #[test]
    fn removes_a_group_that_fails_to_adopt() {
        let tracker = CountingProcessGroupTracker::with_failing_adoption(group("agent-a"));

        let report = stop_tracked_groups(&tracker, TIMEOUT).unwrap();

        assert_eq!(report.removed.len(), 1);
        assert!(!report.has_failures());
        assert_eq!(tracker.kills(), 1);
    }

    #[test]
    fn reports_a_group_that_fails_to_stop_and_keeps_going() {
        let tracker =
            CountingProcessGroupTracker::tracking_groups(vec![group("agent-a"), group("agent-b")]);
        tracker.fail_kills();

        let report = stop_tracked_groups(&tracker, TIMEOUT).unwrap();

        assert_eq!(report.failed.len(), 2);
        assert!(report.has_failures());
        assert_eq!(tracker.kills(), 2);
    }

    #[cfg(target_family = "unix")]
    #[test]
    fn kills_a_process_that_ignores_sigterm_after_the_timeout() {
        // The signal must not arrive before the trap is set, so the script says when it is.
        let ready_dir = tempfile::tempdir().unwrap();
        let ready = ready_dir.path().join("ready");
        let pid = spawn_in_own_group(&format!(
            r#"trap "" TERM; touch {}; while :; do sleep 1; done"#,
            ready.display()
        ));
        let deadline = Instant::now() + Duration::from_secs(5);
        while !ready.exists() {
            assert!(Instant::now() < deadline, "the script did not start");
            std::thread::sleep(Duration::from_millis(10));
        }
        let tracker = CountingProcessGroupTracker::adopting(
            vec![group("agent-a")],
            TestMainProcess::RunsWhileExists(pid),
        );
        let started = Instant::now();

        let report = stop_tracked_groups(&tracker, TIMEOUT).unwrap();

        assert_eq!(report.stopped.len(), 1);
        assert!(
            started.elapsed() >= TIMEOUT,
            "it did not wait for the timeout"
        );
        wait_until_gone(pid);
    }

    #[cfg(target_family = "unix")]
    #[test]
    fn reports_a_group_that_is_still_there_after_its_process_stopped() {
        let pid = spawn_in_own_group("exec sleep 30");
        let tracker = CountingProcessGroupTracker::adopting(
            vec![group("agent-a")],
            TestMainProcess::RunsWhileExists(pid),
        );
        tracker.fail_kills();

        let report = stop_tracked_groups(&tracker, TIMEOUT).unwrap();

        assert_eq!(report.failed.len(), 1);
        assert!(report.stopped.is_empty());
        wait_until_gone(pid);
    }

    #[test]
    fn reports_nothing_when_no_group_is_tracked() {
        let report = stop_tracked_groups(&CountingProcessGroupTracker::default(), TIMEOUT).unwrap();

        assert!(report.is_empty());
        assert!(!report.has_failures());
    }

    #[test]
    fn stops_the_groups_of_every_tracker() {
        let trackers = [
            CountingProcessGroupTracker::tracking_groups(vec![group("agent-a")]),
            CountingProcessGroupTracker::default(),
            CountingProcessGroupTracker::tracking_groups(vec![group("agent-b"), group("agent-c")]),
        ];

        let report = stop_groups_of_trackers(&trackers, TIMEOUT).unwrap();

        assert_eq!(report.removed.len(), 3);
        assert_eq!(trackers.iter().map(|t| t.kills()).sum::<usize>(), 3);
    }

    #[test]
    fn reports_nothing_when_there_is_no_tracker() {
        let trackers: [CountingProcessGroupTracker; 0] = [];

        assert!(
            stop_groups_of_trackers(&trackers, TIMEOUT)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn fails_when_the_groups_of_a_tracker_cannot_be_listed() {
        assert!(stop_groups_of_trackers(&[ListingFails], TIMEOUT).is_err());
    }

    #[derive(Clone)]
    struct ListingFails;

    impl ProcessGroupTracker for ListingFails {
        type Group = CountingProcessGroup;

        fn spawn_in_new_group(
            &self,
            _prefix: &GroupPrefix,
            _command: Command,
        ) -> Result<(CountingProcessGroup, std::process::Child), ProcessGroupTrackerError> {
            Err(tracker_error("not used"))
        }

        fn filter_tracked_groups(
            &self,
            _filter: impl Fn(&GroupPrefix) -> bool,
        ) -> Result<Vec<CountingProcessGroup>, ProcessGroupTrackerError> {
            Err(tracker_error("listing failed"))
        }
    }

    #[test]
    fn fails_when_listing_the_groups_fails() {
        assert!(stop_tracked_groups(&ListingFails, TIMEOUT).is_err());
    }
}
