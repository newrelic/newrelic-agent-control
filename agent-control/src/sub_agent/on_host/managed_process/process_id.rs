//! The id of an operating system process, as Agent Control tracks it.

use std::fmt;
use std::str::FromStr;

/// Id of an operating system process, as [`std::process::Child::id`] returns it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProcessId(u32);

impl ProcessId {
    pub fn as_raw(self) -> u32 {
        self.0
    }

    #[cfg(target_family = "unix")]
    pub fn as_nix_pid(self) -> nix::unistd::Pid {
        nix::unistd::Pid::from_raw(self.0 as i32)
    }
}

impl From<u32> for ProcessId {
    fn from(raw: u32) -> Self {
        Self(raw)
    }
}

/// Unix lists processes by signed ids, which are never negative for a process.
#[cfg(target_family = "unix")]
impl TryFrom<i32> for ProcessId {
    type Error = std::num::TryFromIntError;

    fn try_from(raw: i32) -> Result<Self, Self::Error> {
        u32::try_from(raw).map(Self)
    }
}

impl fmt::Display for ProcessId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Parses only the form [`fmt::Display`] writes: decimal digits without leading zeros. So a process
/// id written in a name has a single text form, and a name in any other form is not one of ours.
/// `0` is rejected too, as Agent Control never tracks that process.
impl FromStr for ProcessId {
    type Err = InvalidProcessId;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        if text.starts_with('0') || !text.bytes().all(|b| b.is_ascii_digit()) {
            return Err(InvalidProcessId(text.to_string()));
        }
        match text.parse::<u32>() {
            Ok(raw) => Ok(Self(raw)),
            Err(_) => Err(InvalidProcessId(text.to_string())),
        }
    }
}

/// Error of parsing a [`ProcessId`] from a text in any form other than the one it writes.
#[derive(Debug, PartialEq, thiserror::Error)]
#[error("invalid process id `{0}`")]
pub struct InvalidProcessId(String);

#[cfg(test)]
mod tests {
    use super::*;

    #[rstest::rstest]
    #[case::one_digit("7", 7)]
    #[case::many_digits("4194304", 4194304)]
    #[case::max("4294967295", u32::MAX)]
    fn parses_the_form_a_process_id_writes(#[case] text: &str, #[case] raw: u32) {
        let pid = ProcessId::from_str(text).unwrap();

        assert_eq!(pid, ProcessId::from(raw));
        assert_eq!(pid.to_string(), text);
    }

    #[rstest::rstest]
    #[case::empty("")]
    #[case::zero("0")]
    #[case::leading_zero("07")]
    #[case::plus_sign("+7")]
    #[case::negative("-7")]
    #[case::whitespace(" 7")]
    #[case::not_a_number("12a")]
    #[case::too_big("4294967296")]
    fn rejects_any_other_form(#[case] text: &str) {
        assert_eq!(
            ProcessId::from_str(text),
            Err(InvalidProcessId(text.to_string()))
        );
    }

    #[cfg(target_family = "unix")]
    #[test]
    fn only_non_negative_unix_ids_are_process_ids() {
        assert_eq!(ProcessId::try_from(42).unwrap(), ProcessId::from(42));
        assert!(ProcessId::try_from(-1).is_err());
    }
}
