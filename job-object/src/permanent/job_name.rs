//! Job Object naming rules.
//!
//! Windows names objects like file paths, with `\` between directories, so a `\` in a name would
//! point to a nested directory. The name is also passed to Windows as a NUL-terminated string, so
//! a NUL would cut it short. Names are restricted to ASCII alphanumerics, `-` and `_`, which rules
//! out both. Windows accepts names far longer than [`JobName::OBJECT_NAME_MAX_LEN`]; the limit
//! keeps them as short as the cgroup names of the Linux tracker, which follow the same rules.
//!
//! Every job is named after the process it was created for: its object name is `<name>_<pid>`,
//! where `<name>` is a [JobName] and `<pid>` the pid of that process. A [JobName] is short enough
//! for any pid to fit.
//!
//! Every job is created in the [`JOB_DIRECTORY`] of the [`NAMESPACE`], so each object name maps to
//! `\BaseNamedObjects\_nr-ac\<name>_<pid>`. Directory and jobs are all reached by this NT path,
//! with the `Nt*` functions, never by the `Global\` alias that the Win32 functions translate to it:
//!
//! ```text
//! \BaseNamedObjects\     the namespace Win32 reaches as `Global\`, shared by all sessions
//! └── _nr-ac\            JOB_DIRECTORY, created by this crate
//!     ├── <name-a>_<pid>  one job per process
//!     └── <name-b>_<pid>
//! ```
//!
//! The directory keeps the jobs apart from the objects other software creates in that namespace.
//! The `directory` module creates it and checks who else can use it.

use std::fmt::{Display, Formatter};
use std::str::FromStr;

/// Object manager directory of the namespace of every job, shared by all sessions. Win32 names
/// reach it as `Global\`.
pub(super) const NAMESPACE: &str = r"\BaseNamedObjects";

/// Directory of every job, inside the [`NAMESPACE`]. Windows looks it up ignoring case, unlike the
/// jobs in it (see the `directory` module).
pub(super) const JOB_DIRECTORY: &str = "_nr-ac";

/// The given string is not a valid [JobName].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid JobObject name '{name}': {reason}")]
pub struct InvalidJobName {
    name: String,
    reason: &'static str,
}

/// Name of the Job Objects created for a process, located at `\BaseNamedObjects\_nr-ac\<name>_<pid>`.
/// It displays as the name alone, without the pid or that location.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobName(String);

impl JobName {
    /// Maximum length of the name of the object, `<name>_<pid>`, without the [`NAMESPACE`] and
    /// [`JOB_DIRECTORY`].
    pub(crate) const OBJECT_NAME_MAX_LEN: usize = 200;

    /// Separates the name from the pid in `<name>_<pid>`.
    const PID_SEPARATOR: char = '_';

    /// Number of decimal digits of the longest pid, `u32::MAX`.
    const PID_MAX_DIGITS: usize = u32::MAX.ilog10() as usize + 1;

    /// Length of the `_<pid>` suffix for the longest pid.
    const PID_SUFFIX_MAX_LEN: usize = Self::PID_SEPARATOR.len_utf8() + Self::PID_MAX_DIGITS;

    /// Maximum length of a name, so that any pid fits in [Self::OBJECT_NAME_MAX_LEN].
    pub(crate) const MAX_LEN: usize = Self::OBJECT_NAME_MAX_LEN - Self::PID_SUFFIX_MAX_LEN;

    /// Name of the object of the process `pid`, `<name>_<pid>`.
    pub(crate) fn object_name(&self, pid: u32) -> String {
        format!("{self}{}{pid}", Self::PID_SEPARATOR)
    }

    /// The full NT path of the object of the process `pid`, e.g.
    /// `\BaseNamedObjects\_nr-ac\<name>_<pid>`.
    pub(crate) fn nt_path(&self, pid: u32) -> String {
        format!(r"{NAMESPACE}\{JOB_DIRECTORY}\{}", self.object_name(pid))
    }

    /// Splits an object name built by [Self::object_name] into its name and pid. `None` if the
    /// name is not valid or the object name does not end in `_<pid>`, where the pid has no leading
    /// zeros, as [Self::object_name] never adds them. The directory listing returns any job, so
    /// such names are possible.
    pub(crate) fn parse_object_name(object_name: &str) -> Option<(Self, u32)> {
        let (name, pid) = object_name.rsplit_once(Self::PID_SEPARATOR)?;
        if pid.starts_with('0') || !pid.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        Some((name.parse().ok()?, pid.parse().ok()?))
    }
}

/// Validates the name. It must be made of ASCII alphanumerics, `-` and `_`, can't be empty and
/// must leave room for any `_<pid>` suffix.
impl TryFrom<String> for JobName {
    type Error = InvalidJobName;

    fn try_from(name: String) -> Result<Self, Self::Error> {
        let maybe_error = match name.as_str() {
            "" => Some("name is empty"),
            n if n.len() > Self::MAX_LEN => Some("name is too long to append a pid"),
            n if !n.chars().all(is_valid_char) => {
                Some("only ASCII alphanumerics, `-` and `_` are allowed")
            }
            _ => None,
        };
        match maybe_error {
            None => Ok(Self(name)),
            Some(reason) => Err(InvalidJobName { name, reason }),
        }
    }
}

impl FromStr for JobName {
    type Err = InvalidJobName;

    fn from_str(name: &str) -> Result<Self, Self::Err> {
        Self::try_from(name.to_string())
    }
}

impl AsRef<str> for JobName {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl Display for JobName {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

fn is_valid_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '-' | '_')
}

#[cfg(test)]
mod tests {
    use super::*;
    use assert_matches::assert_matches;
    use rstest::rstest;

    #[rstest]
    #[case::plain("agent", r"\BaseNamedObjects\_nr-ac\agent_42")]
    #[case::composed("my-agent_1_exec", r"\BaseNamedObjects\_nr-ac\my-agent_1_exec_42")]
    fn valid_names(#[case] name: &str, #[case] expected_nt_path: &str) {
        let job_name = name.parse::<JobName>().unwrap();
        assert_eq!(job_name.as_ref(), name);
        assert_eq!(job_name.to_string(), name);
        assert_eq!(job_name.nt_path(42), expected_nt_path);
    }

    #[rstest]
    #[case::empty("")]
    #[case::dot("a.b")]
    #[case::backslash(r"agent\exec")]
    #[case::namespace(r"Local\agent")]
    #[case::space("my agent")]
    #[case::non_ascii("agénte")]
    #[case::nul("a\0b")]
    #[case::too_long_for_a_pid(&"a".repeat(JobName::MAX_LEN + 1))]
    fn invalid_names(#[case] name: &str) {
        assert_matches!(name.parse::<JobName>(), Err(InvalidJobName { .. }));
    }

    #[test]
    fn a_too_long_name_reports_why() {
        let name = "a".repeat(JobName::MAX_LEN + 1);

        let err = name.parse::<JobName>().unwrap_err();

        assert_eq!(
            err.to_string(),
            format!("invalid JobObject name '{name}': name is too long to append a pid")
        );
    }

    #[rstest]
    #[case::one_digit(7, "agent_exec_7")]
    #[case::many_digits(4194304, "agent_exec_4194304")]
    #[case::max(u32::MAX, "agent_exec_4294967295")]
    fn object_name_appends_the_pid(#[case] pid: u32, #[case] expected: &str) {
        let name = "agent_exec".parse::<JobName>().unwrap();

        let object_name = name.object_name(pid);

        assert_eq!(object_name, expected);
        assert_eq!(JobName::parse_object_name(&object_name), Some((name, pid)));
    }

    #[test]
    fn longest_name_with_the_longest_pid_fits_the_object_name_limit() {
        let name = JobName::try_from("a".repeat(JobName::MAX_LEN)).unwrap();

        let object_name = name.object_name(u32::MAX);

        assert_eq!(object_name.len(), JobName::OBJECT_NAME_MAX_LEN);
        assert_eq!(
            JobName::parse_object_name(&object_name),
            Some((name, u32::MAX))
        );
    }

    #[rstest]
    #[case::no_separator("agent")]
    #[case::not_a_number("agent_exec")]
    #[case::empty_pid("agent_")]
    #[case::empty_name("_42")]
    #[case::invalid_name("a.b_42")]
    #[case::leading_zero("agent_07")]
    #[case::zero("agent_0")]
    #[case::negative("agent_-7")]
    #[case::too_big("agent_4294967296")]
    // A valid name, but too long to have been built with a pid.
    #[case::name_too_long(&format!("{}_1", "a".repeat(JobName::MAX_LEN + 1)))]
    fn parse_object_name_rejects_objects_without_a_name_and_a_pid(#[case] object_name: &str) {
        assert_eq!(JobName::parse_object_name(object_name), None);
    }

    #[test]
    fn parse_object_name_keeps_separators_in_the_name() {
        assert_eq!(
            JobName::parse_object_name("_a__b_12"),
            Some(("_a__b".parse::<JobName>().unwrap(), 12))
        );
    }
}
