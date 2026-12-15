//! Cross-platform primitive for killing a spawned process together with any descendants it
//! spawned, not just the direct child.
use std::process::{Child, Command, ExitStatus};
#[cfg(target_family = "unix")]
use std::sync::Arc;
use std::time::{Duration, Instant};
use tracing::{debug, warn};

#[cfg(target_family = "unix")]
mod cgroup;
#[cfg(target_family = "unix")]
use cgroup::EphemeralCgroups;
#[cfg(all(target_family = "unix", test))]
pub(crate) use cgroup::PREFIX as EPHEMERAL_CGROUP_PREFIX;
#[cfg(target_family = "unix")]
use cgroup_tracker::CgroupName;
#[cfg(target_family = "windows")]
use job_object::TemporaryJobObject;

/// Error produced while spawning, attaching to, or killing a process group.
#[derive(thiserror::Error, Debug)]
#[error("{0}")]
pub struct ProcessGroupError(String);

/// Handle to the process group of a spawned child, allowing the whole tree (the child and any
/// descendants it spawned) to be killed together.
pub struct ProcessGroup {
    #[cfg(target_family = "unix")]
    unix_group: UnixGroup,
    #[cfg(target_family = "windows")]
    job_object: TemporaryJobObject,
}

/// What keeps the processes together on Unix.
#[cfg(target_family = "unix")]
enum UnixGroup {
    /// The child leads a process group, which its descendants can leave.
    Pgid(i32),
    /// The child runs in a cgroup of its own, which nothing can leave.
    Cgroup {
        cgroups: Arc<EphemeralCgroups>,
        name: CgroupName,
    },
}

/// Starts processes together with the [`ProcessGroup`] that kills their whole tree.
///
/// On Linux hosts that can create cgroups they run in one, which no descendant can leave. Anywhere
/// else they lead a process group on Unix, or run in a Job Object on Windows. The default does
/// not use cgroups.
#[derive(Debug, Clone, Default)]
pub struct ProcessGroupSpawner {
    #[cfg(target_family = "unix")]
    cgroups: Option<Arc<EphemeralCgroups>>,
}

impl ProcessGroupSpawner {
    /// Checks what this host supports. On Unix it starts a process in a cgroup to find out, so
    /// call it once and share the result.
    pub fn detect() -> Self {
        #[cfg(target_family = "unix")]
        {
            Self {
                cgroups: EphemeralCgroups::detect().map(Arc::new),
            }
        }
        #[cfg(target_family = "windows")]
        {
            Self::default()
        }
    }

    /// Spawns `command`, returning the child together with a handle that can kill its whole group.
    pub fn spawn(&self, command: Command) -> Result<(Child, ProcessGroup), ProcessGroupError> {
        #[cfg(target_family = "unix")]
        if let Some(cgroups) = &self.cgroups {
            let (child, name) = cgroups
                .spawn(command)
                .map_err(|e| ProcessGroupError(format!("failed to spawn process: {e}")))?;
            let unix_group = UnixGroup::Cgroup {
                cgroups: Arc::clone(cgroups),
                name,
            };
            return Ok((child, ProcessGroup { unix_group }));
        }
        ProcessGroup::spawn_in_new_group(command)
    }

    /// Kills and removes the cgroups of processes that a previous run left behind. It must run
    /// before Agent Control starts any. It does nothing when the host does not support cgroups,
    /// as those processes then run in process groups, which leave nothing behind.
    #[cfg(target_family = "unix")]
    pub fn remove_leftovers(&self) {
        if let Some(cgroups) = &self.cgroups {
            cgroups.remove_leftovers();
        }
    }
}

impl ProcessGroup {
    /// Spawns `command` as the leader of a new process group, returning the child together with
    /// a handle that can kill the whole group.
    #[cfg(target_family = "unix")]
    fn spawn_in_new_group(mut command: Command) -> Result<(Child, Self), ProcessGroupError> {
        use std::os::unix::process::CommandExt;
        const USE_PID_AS_PGID: i32 = 0;
        command.process_group(USE_PID_AS_PGID);
        let child = command
            .spawn()
            .map_err(|e| ProcessGroupError(format!("failed to spawn process: {e}")))?;
        // The child leads its own process group, so its pid is the pgid.
        let pgid = child.id() as i32;
        Ok((
            child,
            Self {
                unix_group: UnixGroup::Pgid(pgid),
            },
        ))
    }

    /// Spawns `command` inside a new Job Object, returning the child together with a handle that
    /// can kill the whole group. The process is created suspended and resumed once it is in the
    /// job, so it runs nothing outside the group. If that fails, the child is killed.
    #[cfg(target_family = "windows")]
    fn spawn_in_new_group(mut command: Command) -> Result<(Child, Self), ProcessGroupError> {
        let job_object = TemporaryJobObject::new().map_err(|e| ProcessGroupError(e.to_string()))?;
        let child = job_object
            .spawn(&mut command)
            .map_err(|e| ProcessGroupError(e.to_string()))?;
        Ok((child, Self { job_object }))
    }

    /// Kills every process in the group.
    pub fn kill(self) -> Result<(), ProcessGroupError> {
        #[cfg(target_family = "unix")]
        {
            use nix::sys::signal::{Signal, killpg};
            use nix::unistd::Pid;

            match self.unix_group {
                UnixGroup::Pgid(pgid) => killpg(Pid::from_raw(pgid), Signal::SIGKILL)
                    .map_err(|e| ProcessGroupError(e.to_string())),
                UnixGroup::Cgroup { cgroups, name } => cgroups
                    .kill_and_remove(&name)
                    .map_err(|e| ProcessGroupError(e.to_string())),
            }
        }
        #[cfg(target_family = "windows")]
        {
            self.job_object
                .terminate_processes()
                .map_err(|e| ProcessGroupError(e.to_string()))
        }
    }

    /// Waits for `child` to exit, polling every `poll_interval`, and kills the whole group once it
    /// does or when `timeout` elapses, so nothing it started outlives the call. Killing the group
    /// also closes any pipe those processes hold, so reading the output of `child` afterwards
    /// cannot block on them.
    pub fn wait_with_timeout(
        self,
        child: &mut Child,
        timeout: Duration,
        poll_interval: Duration,
    ) -> Result<ExitStatus, WaitError> {
        let deadline = Instant::now() + timeout;
        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    // There is usually nothing left to kill.
                    if let Err(err) = self.kill() {
                        debug!(%err, "No process left to kill after the process exited");
                    }
                    return Ok(status);
                }
                Ok(None) if Instant::now() < deadline => std::thread::sleep(poll_interval),
                Ok(None) => {
                    if let Err(err) = self.kill() {
                        warn!(%err, "Failed to kill the process group after the timeout");
                    }
                    // Reap the child to avoid leaving a zombie.
                    let _ = child.wait();
                    return Err(WaitError::Timeout(timeout));
                }
                Err(err) => {
                    if let Err(kill_err) = self.kill() {
                        warn!(%kill_err, "Failed to kill the process group after failing to wait for it");
                    }
                    return Err(WaitError::Wait(err));
                }
            }
        }
    }
}

/// Error produced by [`ProcessGroup::wait_with_timeout`].
#[derive(thiserror::Error, Debug)]
pub enum WaitError {
    /// The process did not exit within the timeout. Its group was killed.
    #[error("timed out after {0:?}")]
    Timeout(Duration),
    /// The status of the process could not be read. Its group was killed.
    #[error("waiting for the process: {0}")]
    Wait(#[source] std::io::Error),
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::utils::retry::retry;
    use std::fs;
    use std::time::Duration;
    use tempfile::TempDir;

    #[test]
    #[cfg(target_family = "unix")]
    fn test_process_group_kills_process_tree() {
        let temp_dir = TempDir::new().unwrap();
        let grandchild_pid_file = temp_dir.path().join("grandchild.pid");

        // spawns bash as the child; that bash script then forks (echo $$ > ...; sleep 15) & as a background subshell.
        let mut command = Command::new("bash");
        command.arg("-c").arg(format!(
            "(echo $$ > {}; sleep 15) & wait",
            grandchild_pid_file.display()
        ));

        let (mut child, process_group) = ProcessGroupSpawner::default()
            .spawn(command)
            .expect("failed to spawn process group");

        let grandchild_pid: i32 = retry(50, Duration::from_millis(100), || {
            fs::read_to_string(&grandchild_pid_file)
                .ok()
                .and_then(|content| content.trim().parse().ok())
                .ok_or("grandchild pid file not written yet")
        })
        .expect("grandchild never wrote its pid file");

        process_group.kill().expect("failed to kill process group");
        let _ = child.wait();

        retry(50, Duration::from_millis(100), || {
            if is_process_running(grandchild_pid) {
                Err("grandchild still running")
            } else {
                Ok::<(), &str>(())
            }
        })
        .expect("grandchild was not killed");
    }

    #[cfg(target_family = "unix")]
    fn is_process_running(pid: i32) -> bool {
        use nix::sys::signal::kill;
        use nix::unistd::Pid;

        kill(Pid::from_raw(pid), None).is_ok()
    }

    #[test]
    #[cfg(target_family = "windows")]
    fn test_process_group_kills_process_tree() {
        let temp_dir = TempDir::new().unwrap();
        let grandchild_pid_file = temp_dir.path().join("grandchild.pid");

        // spawns powershell as the child; that script starts "cmd /C timeout /T 15" as a grandchild
        // process (Windows adds it to the same Job Object automatically), writes its pid to a file,
        // then waits on it.
        let mut command = Command::new("powershell");
        command
            .args(["-NoProfile", "-NonInteractive", "-Command"])
            .arg(format!(
                "$p = Start-Process -FilePath 'cmd.exe' -ArgumentList '/C','timeout /T 15' -PassThru; \
                 $p.Id | Out-File -FilePath '{}' -Encoding ascii; \
                 Wait-Process -Id $p.Id",
                grandchild_pid_file.display()
            ));

        let (mut child, process_group) = ProcessGroupSpawner::default()
            .spawn(command)
            .expect("failed to spawn process group");

        let grandchild_pid: u32 = retry(50, Duration::from_millis(200), || {
            fs::read_to_string(&grandchild_pid_file)
                .ok()
                .and_then(|content| content.trim().parse().ok())
                .ok_or("grandchild pid file not written yet")
        })
        .expect("grandchild never wrote its pid file");

        process_group.kill().expect("failed to kill process group");
        let _ = child.wait();

        retry(50, Duration::from_millis(100), || {
            if is_process_running(grandchild_pid) {
                Err("grandchild still running")
            } else {
                Ok::<(), &str>(())
            }
        })
        .expect("grandchild was not killed");
    }

    #[test]
    #[cfg(target_family = "windows")]
    fn test_dropping_the_process_group_kills_descendants_after_the_child_exited() {
        let temp_dir = TempDir::new().unwrap();
        let grandchild_pid_file = temp_dir.path().join("grandchild.pid");

        // The child starts a long-lived grandchild without waiting on it and exits successfully,
        // like a hook that leaves a background process behind.
        let mut command = Command::new("powershell");
        command
            .args(["-NoProfile", "-NonInteractive", "-Command"])
            .arg(format!(
                "$p = Start-Process -FilePath 'cmd.exe' -ArgumentList '/C','timeout /T 60' -PassThru; \
                 $p.Id | Out-File -FilePath '{}' -Encoding ascii",
                grandchild_pid_file.display()
            ));

        let (mut child, process_group) = ProcessGroupSpawner::default()
            .spawn(command)
            .expect("failed to spawn process group");
        assert!(child.wait().unwrap().success());

        let grandchild_pid: u32 = retry(50, Duration::from_millis(200), || {
            fs::read_to_string(&grandchild_pid_file)
                .ok()
                .and_then(|content| content.trim().parse().ok())
                .ok_or("grandchild pid file not written yet")
        })
        .expect("grandchild never wrote its pid file");
        assert!(is_process_running(grandchild_pid));

        drop(process_group);

        retry(50, Duration::from_millis(100), || {
            if is_process_running(grandchild_pid) {
                Err("grandchild still running")
            } else {
                Ok::<(), &str>(())
            }
        })
        .expect("grandchild survived the drop of the process group");
    }

    #[cfg(target_family = "windows")]
    fn is_process_running(pid: u32) -> bool {
        use windows::Win32::Foundation::{CloseHandle, STILL_ACTIVE};
        use windows::Win32::System::Threading::{
            GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
        };

        unsafe {
            let Ok(handle) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
                return false;
            };

            let mut exit_code = 0u32;
            let running = GetExitCodeProcess(handle, &mut exit_code).is_ok()
                && exit_code == STILL_ACTIVE.0 as u32;
            let _ = CloseHandle(handle);
            running
        }
    }
}
