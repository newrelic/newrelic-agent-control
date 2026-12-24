//! Validated operating system process ids.

use thiserror::Error;

#[cfg(target_family = "unix")]
use nix::{
    errno::Errno,
    sys::signal::{Signal, kill},
    unistd::Pid,
};

/// The id of an operating system process, never one that has a special meaning for the system
/// calls taking it.
///
/// The system calls that signal or wait for a process give meaning to some values: on Unix `0`
/// is the caller's own process group and values above `i32::MAX` wrap into negative numbers, which
/// address process groups or every process. Only the ids this type accepts can reach them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ProcessId(u32);

/// A value that is not the id of a process.
#[derive(Debug, Error, PartialEq, Eq)]
#[error("invalid process id {pid}: {reason}")]
pub struct InvalidProcessId {
    pid: u32,
    reason: &'static str,
}

impl TryFrom<u32> for ProcessId {
    type Error = InvalidProcessId;

    fn try_from(pid: u32) -> Result<Self, Self::Error> {
        match pid {
            0 => Err(InvalidProcessId {
                pid,
                reason: "it is reserved by the operating system",
            }),
            #[cfg(target_family = "unix")]
            pid if i32::try_from(pid).is_err() => Err(InvalidProcessId {
                pid,
                reason: "it does not fit in a pid_t",
            }),
            pid => Ok(Self(pid)),
        }
    }
}

impl std::fmt::Display for ProcessId {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(formatter)
    }
}

impl From<ProcessId> for u32 {
    fn from(pid: ProcessId) -> Self {
        pid.0
    }
}

/// The id as the system calls expect it. It fits, as it was validated.
#[cfg(target_family = "unix")]
impl From<ProcessId> for Pid {
    fn from(pid: ProcessId) -> Self {
        Pid::from_raw(pid.0 as i32)
    }
}

/// Lets the calls taking `impl Into<Option<Pid>>`, such as `waitpid`, take the id directly.
#[cfg(target_family = "unix")]
impl From<ProcessId> for Option<Pid> {
    fn from(pid: ProcessId) -> Self {
        Some(Pid::from(pid))
    }
}

#[cfg(target_family = "unix")]
impl ProcessId {
    /// Sends the signal to every process of the group this process leads (pgid = pid).
    ///
    /// Pid 1 is rejected with `EINVAL`: `kill(-1, ..)` signals every process the caller can.
    pub fn signal_group(self, signal: Signal) -> nix::Result<()> {
        let pid = Pid::from(self);
        if pid.as_raw() == 1 {
            return Err(Errno::EINVAL);
        }
        kill(Pid::from_raw(-pid.as_raw()), signal)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use assert_matches::assert_matches;
    use rstest::rstest;

    #[rstest]
    #[case::smallest(1)]
    #[case::typical(4242)]
    #[case::largest_pid_t(i32::MAX as u32)]
    fn valid_process_ids(#[case] pid: u32) {
        assert_eq!(u32::from(ProcessId::try_from(pid).unwrap()), pid);
    }

    #[test]
    fn zero_is_not_a_process_id() {
        assert_matches!(ProcessId::try_from(0), Err(InvalidProcessId { pid: 0, .. }));
    }

    #[test]
    fn process_id_displays_as_the_number() {
        assert_eq!(ProcessId::try_from(4242).unwrap().to_string(), "4242");
    }

    #[test]
    fn error_names_the_value_and_the_reason() {
        let err = ProcessId::try_from(0).unwrap_err();

        assert_eq!(
            err.to_string(),
            "invalid process id 0: it is reserved by the operating system"
        );
    }

    #[cfg(target_family = "unix")]
    #[rstest]
    #[case::first_overflowing(i32::MAX as u32 + 1)]
    #[case::wraps_to_minus_one(u32::MAX)]
    fn unix_rejects_what_does_not_fit_in_a_pid_t(#[case] pid: u32) {
        assert_matches!(ProcessId::try_from(pid), Err(InvalidProcessId { .. }));
    }

    #[cfg(target_family = "unix")]
    #[test]
    fn unix_converts_to_the_pid_of_the_system_calls() {
        assert_eq!(
            Pid::from(ProcessId::try_from(42).unwrap()),
            Pid::from_raw(42)
        );
    }

    #[cfg(target_family = "unix")]
    #[test]
    fn signaling_the_group_of_pid_one_is_rejected() {
        let init = ProcessId::try_from(1).unwrap();

        assert_eq!(init.signal_group(Signal::SIGKILL), Err(Errno::EINVAL));
    }

    #[cfg(target_family = "unix")]
    #[test]
    fn signaling_a_group_reaches_its_leader() {
        use std::os::unix::process::{CommandExt, ExitStatusExt};

        let mut leader = std::process::Command::new("sleep")
            .arg("30")
            .process_group(0)
            .spawn()
            .unwrap();
        let pid = ProcessId::try_from(leader.id()).unwrap();

        pid.signal_group(Signal::SIGKILL).unwrap();

        assert_eq!(
            leader.wait().unwrap().signal(),
            Some(Signal::SIGKILL as i32)
        );
    }
}
