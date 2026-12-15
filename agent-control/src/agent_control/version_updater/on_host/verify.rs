//! Dry-run verification of a downloaded Agent Control binary before self-replacing.

use serde::{Deserialize, Serialize};
use std::io::Read;
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};
use thiserror::Error;
use tracing::{debug, error};
use wrapper_with_default::WrapperWithDefault;

use crate::agent_control::agent_id::AgentID;
use crate::agent_type::runtime_config::on_host::executable::ExecId;
use crate::sub_agent::on_host::process_group_tracker::{
    GroupId, PlatformProcessGroupTracker, ProcessGroupTracker, TrackedProcessGroup,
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
}

impl ProcessVerifyExecutor {
    /// Builds an executor with the given verification timeout.
    pub fn new(timeout: impl Into<VerifyTimeout>) -> Self {
        Self {
            timeout: timeout.into(),
        }
    }

    /// Waits for the child to exit. On timeout the whole process group is killed, so no
    /// descendant of the verify process outlives it.
    fn wait_for_exit(
        &self,
        child: &mut Child,
        process_group: impl TrackedProcessGroup,
        timeout: Duration,
    ) -> Result<ExitStatus, VerifyError> {
        let deadline = Instant::now() + timeout;
        loop {
            match child.try_wait().map_err(|err| {
                VerifyError::SubProcessError(format!("waiting for verify process: {err}"))
            })? {
                Some(status) => return Ok(status),
                None => {
                    if Instant::now() >= deadline {
                        process_group.kill_with_child(child).map_err(|err| {
                            VerifyError::SubProcessError(format!("killing verify process: {err}"))
                        })?;
                        // Reaps the killed child so it does not linger as a zombie.
                        let _ = child.wait();
                        return Err(VerifyError::Timeout(timeout));
                    }
                    std::thread::sleep(POLL_INTERVAL);
                }
            }
        }
    }
}

impl VerifyExecutor for ProcessVerifyExecutor {
    fn execute(&self, binary_path: &Path, args: &[&str]) -> Result<(), VerifyError> {
        debug!(binary = %binary_path.display(), ?args, "Spawning verify subprocess");
        // The child inherits the parent environment by default; no explicit
        // .envs() call needed.
        let mut command = Command::new(binary_path);
        command
            .args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // The default tracker keeps no cgroup or named Job Object, so nothing outlives Agent Control.
        let process_group = PlatformProcessGroupTracker::default()
            .group(&GroupId::new(&AgentID::AgentControl, &ExecId::verify()))
            .map_err(|err| {
                VerifyError::SubProcessError(format!("creating process group: {err}"))
            })?;
        let mut child = process_group.spawn(command).map_err(|err| {
            VerifyError::SubProcessError(format!("spawning verify process: {err}"))
        })?;

        debug!("Verify subprocess started");

        let exit_status = self.wait_for_exit(&mut child, process_group, self.timeout.into())?;

        debug!(%exit_status, "Verify subprocess exited");

        // The exit code is the authoritative signal for success/failure.
        // On success we do not need to inspect stdout.
        if exit_status.success() {
            return Ok(());
        }

        let mut stdout_buf = String::new();
        if let Some(mut stdout) = child.stdout.take() {
            let _ = stdout.read_to_string(&mut stdout_buf);
        }

        let mut stderr_buf = String::new();
        if let Some(mut stderr) = child.stderr.take() {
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
