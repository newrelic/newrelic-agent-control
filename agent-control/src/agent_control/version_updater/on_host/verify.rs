//! Dry-run verification of a downloaded Agent Control binary before self-replacing.

#[cfg(debug_assertions)]
use crate::command::{LOCAL_DIR_ENV_VAR, REMOTE_DIR_ENV_VAR};
use serde::{Deserialize, Serialize};
use std::io::Read;
use std::path::Path;
#[cfg(debug_assertions)]
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};
use thiserror::Error;
use tracing::{debug, error};
use wrapper_with_default::WrapperWithDefault;

use crate::agent_control::agent_id::AgentID;
use crate::agent_type::runtime_config::on_host::executable::ExecId;
use crate::sub_agent::on_host::managed_process::short_lived::ShortLivedProcess;
use crate::sub_agent::on_host::managed_process::{ProcessExit, ProcessState};
use crate::sub_agent::on_host::process_group_tracker::{
    GroupId, PlatformProcessGroupTracker, TrackedProcessGroup,
};

// Configuration and OpAMP connectivity checks take up 8 seconds in total.
// Setting the default timeout to 20 seconds gives room for the checks to complete while
// avoiding excessively long waits in case of hangs or crashes.
const DEFAULT_VERIFY_TIMEOUT: Duration = Duration::from_secs(20);
const POLL_INTERVAL: Duration = Duration::from_secs(2);

/// Errors that can occur while running the verification subprocess.
#[derive(Debug, Error)]
pub enum VerifyError {
    /// The verification subprocess could not be spawned or waited on.
    #[error("dry-run check of new version failed due to subprocess error: {0}")]
    SubProcessError(String),

    /// The verification subprocess did not finish within the timeout.
    #[error("dry-run check of new version timed out after {0:?}")]
    Timeout(Duration),

    /// Returned when the command exits with a non-zero status code, indicating
    /// that verification did not pass. The message is the human-readable
    /// explanation written by the command to stdout.
    #[error("dry-run check of new version failed with: {0}")]
    VerificationFailed(String),

    /// Returned when the command exits with a non-zero status code and its
    /// stdout cannot be parsed as [`CommandResult`].
    #[error("dry-run check of new version failed unexpectedly")]
    UnexpectedFailure,
}

/// Output written by the verify command to stdout.
#[derive(Debug, Serialize, Deserialize)]
pub struct CommandResult {
    /// Human-readable result message written by the verify command.
    pub message: String,
}

/// Abstraction for executing the verification command. For testing purposes.
pub trait VerifyExecutor {
    /// Runs the verification command for the given binary and arguments.
    fn execute(&self, binary_path: &Path, args: &[&str]) -> Result<(), VerifyError>;
}

/// Timeout for the verification subprocess, defaulting to `DEFAULT_VERIFY_TIMEOUT`.
#[derive(Debug, Clone, Copy, PartialEq, WrapperWithDefault)]
#[wrapper_default_value(DEFAULT_VERIFY_TIMEOUT)]
pub struct VerifyTimeout(Duration);

/// Real implementation of [`VerifyExecutor`] that spawns an OS subprocess.
///
/// ## Command contract
///
/// The verify command (`<binary> verify`) is expected to behave as follows:
///
/// - **stdout**: always contains a JSON-encoded `CommandResult` with a human-readable
///   `message`, regardless of whether verification succeeded or failed. This
///   message is suitable for logging or surfacing to operators.
/// - **exit code**: `0` signals that verification passed; any non-zero exit code
///   signals that verification failed. The message in stdout describes the reason.
#[derive(Debug, Default)]
pub struct ProcessVerifyExecutor {
    timeout: VerifyTimeout,
    /// Override to the configured local dir of the running Agent Control, forwarded to the verify process so it
    /// checks the same configuration. Only debug builds honor it.
    #[cfg(debug_assertions)]
    local_dir: Option<PathBuf>,
    /// Override to the configured remote dir of the running Agent Control, forwarded to the verify process so it
    /// checks the same configuration. Only debug builds honor it.
    #[cfg(debug_assertions)]
    remote_dir: Option<PathBuf>,
}

impl ProcessVerifyExecutor {
    /// Builds an executor with the given verification timeout.
    pub fn new(timeout: impl Into<VerifyTimeout>) -> Self {
        Self {
            timeout: timeout.into(),
            #[cfg(debug_assertions)]
            local_dir: None,
            #[cfg(debug_assertions)]
            remote_dir: None,
        }
    }

    /// Makes the verify process use the given local directory instead of the OS
    /// defaults. It is a no-op in release builds, where the directories cannot be overridden.
    #[cfg(debug_assertions)]
    pub fn with_local_dir(self, local_dir: &Path) -> Self {
        let local_dir = local_dir.to_path_buf().into();
        Self { local_dir, ..self }
    }

    /// Makes the verify process use the given remote directory instead of the OS
    /// defaults. It is a no-op in release builds, where the directories cannot be overridden.
    #[cfg(debug_assertions)]
    pub fn with_remote_dir(self, remote_dir: &Path) -> Self {
        let remote_dir = remote_dir.to_path_buf().into();
        Self { remote_dir, ..self }
    }

    /// Waits for the process to exit. On timeout the whole process tree is killed, so no
    /// descendant of the verify process outlives it.
    fn wait_for_exit(
        &self,
        mut process: ShortLivedProcess<impl TrackedProcessGroup>,
        timeout: Duration,
    ) -> Result<ProcessExit, VerifyError> {
        let deadline = Instant::now() + timeout;
        loop {
            match process.try_wait() {
                ProcessState::Exited(exit) => return Ok(exit),
                ProcessState::Running(running) => {
                    if Instant::now() >= deadline {
                        running.force_kill().map_err(|err| {
                            VerifyError::SubProcessError(format!("killing verify process: {err}"))
                        })?;
                        return Err(VerifyError::Timeout(timeout));
                    }
                    std::thread::sleep(POLL_INTERVAL);
                    process = running;
                }
            }
        }
    }
}

impl VerifyExecutor for ProcessVerifyExecutor {
    fn execute(&self, binary_path: &Path, args: &[&str]) -> Result<(), VerifyError> {
        debug!(binary = %binary_path.display(), ?args, "Spawning verify subprocess");
        // The child inherits the parent environment by default. The directory overrides travel as
        // environment variables, not flags, so binaries without debug assertions ignore them.
        let mut command = Command::new(binary_path);
        command.args(args);

        #[cfg(debug_assertions)]
        {
            if let Some(local_dir) = &self.local_dir {
                command.env(LOCAL_DIR_ENV_VAR, local_dir);
            }
            if let Some(remote_dir) = &self.remote_dir {
                command.env(REMOTE_DIR_ENV_VAR, remote_dir);
            }
        }

        // The default tracker keeps no cgroup or named Job Object, so nothing outlives Agent Control.
        let (process, output) = ShortLivedProcess::spawn(
            &PlatformProcessGroupTracker::default(),
            &GroupId::new(&AgentID::AgentControl, &ExecId::Verify),
            &AgentID::AgentControl,
            command,
        )
        .map_err(|err| VerifyError::SubProcessError(format!("spawning verify process: {err}")))?;

        debug!("Verify subprocess started");

        let exit_status = self.wait_for_exit(process, self.timeout.into())?;

        debug!(%exit_status, "Verify subprocess exited");

        // The exit code is the authoritative signal for success/failure.
        // On success we do not need to inspect stdout.
        if exit_status.success() {
            return Ok(());
        }

        let mut stdout_buf = String::new();
        if let Some(mut stdout) = output.stdout {
            let _ = stdout.read_to_string(&mut stdout_buf);
        }

        let mut stderr_buf = String::new();
        if let Some(mut stderr) = output.stderr {
            let _ = stderr.read_to_string(&mut stderr_buf);
        }

        // On failure the command is expected to have written a structured
        // CommandOutput to stdout. If parsing fails the binary likely crashed
        // (e.g., a panic) rather than performing a controlled verification failure.
        let output_to_parse = stdout_buf
            .lines()
            .filter_map(|line| serde_json::from_str::<CommandResult>(line).ok())
            .next_back();

        match output_to_parse {
            Some(output) => Err(VerifyError::VerificationFailed(output.message)),
            None => {
                // exit code of -1 indicates that the process was terminated by a signal (Unix)
                error!(stdout = %stdout_buf, stderr = %stderr_buf, exit_code = exit_status.code().unwrap_or(-1), "Verification subprocess failed and output couldn't be parsed");
                Err(VerifyError::UnexpectedFailure)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use assert_matches::assert_matches;
    use rstest::rstest;
    use std::time::Duration;
    use tracing_test::traced_test;

    #[rstest]
    #[cfg_attr(unix, case("true", vec![]))]
    #[cfg_attr(windows, case("powershell", vec!["-NoProfile", "-Command", "exit 0"]))]
    fn test_process_executor_succeeds_on_zero_exit(
        #[case] bin: &'static str,
        #[case] args: Vec<&'static str>,
    ) {
        let executor = ProcessVerifyExecutor::new(Duration::from_secs(60));
        assert!(executor.execute(Path::new(bin), &args).is_ok());
    }

    #[traced_test]
    #[rstest]
    #[cfg_attr(unix, case("sh", vec!["-c", "printf 'some stdout'; printf 'some stderr' >&2; exit 2"]))]
    #[cfg_attr(windows, case("powershell", vec!["-NoProfile", "-Command", r#"[Console]::Write('some stdout'); [Console]::Error.Write('some stderr'); exit 2"#]))]
    fn test_process_executor_unexpected_failure_contains_stdout_stderr_and_exit_status(
        #[case] bin: &'static str,
        #[case] args: Vec<&'static str>,
    ) {
        let executor = ProcessVerifyExecutor::new(Duration::from_secs(60));
        let err = executor.execute(Path::new(bin), &args).unwrap_err();
        assert_matches!(err, VerifyError::UnexpectedFailure);

        assert!(logs_contain(
            "Verification subprocess failed and output couldn't be parsed stdout=some stdout stderr=some stderr exit_code=2"
        ));
    }

    #[rstest]
    #[cfg_attr(unix, case("sh", vec!["-c", r#"printf 'previous lines\n{"message":"pre-flight check failed"}'; exit 1"#]))]
    #[cfg_attr(windows, case("powershell", vec!["-NoProfile", "-Command", r#"Write-Output 'previous lines'; Write-Output '{"message":"pre-flight check failed"}'; exit 1"#]))]
    fn test_process_executor_verification_failed_on_json_stdout(
        #[case] bin: &'static str,
        #[case] args: Vec<&'static str>,
    ) {
        let executor = ProcessVerifyExecutor::new(Duration::from_secs(60));
        let err = executor.execute(Path::new(bin), &args).unwrap_err();
        assert_matches!(err, VerifyError::VerificationFailed(msg) if msg == "pre-flight check failed");
    }

    #[test]
    #[cfg(unix)]
    fn test_process_executor_timeout_kills_descendants() {
        use crate::utils::retry::retry;

        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("grandchild.pid");
        let script = format!("sleep 30 & echo $! > {}; wait", pid_file.display());
        let executor = ProcessVerifyExecutor::new(Duration::from_millis(500));
        let err = executor
            .execute(Path::new("sh"), &["-c", &script])
            .unwrap_err();
        assert_matches!(err, VerifyError::Timeout(_));

        let pid: i32 = std::fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        // Signal 0 only checks existence; the killed grandchild is reparented and reaped by init.
        let gone = retry(
            50,
            Duration::from_millis(100),
            || match nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None) {
                Err(_) => Ok(()),
                Ok(()) => Err("the grandchild process survived the timeout"),
            },
        );
        gone.unwrap();
    }

    #[rstest]
    #[cfg_attr(unix, case("sleep", vec!["3"]))]
    #[cfg_attr(windows, case("powershell", vec!["-NoProfile", "-Command", "Start-Sleep -Seconds 3"]))]
    fn test_process_executor_times_out(#[case] bin: &'static str, #[case] args: Vec<&'static str>) {
        let executor = ProcessVerifyExecutor::new(Duration::from_millis(200));
        assert!(matches!(
            executor.execute(Path::new(bin), &args).unwrap_err(),
            VerifyError::Timeout(_)
        ));
    }
}
