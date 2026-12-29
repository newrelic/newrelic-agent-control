//! Job Object naming rules.
//!
//! Windows names objects like file paths, with `\` between directories, so a `\` in a name would
//! point to a nested directory. The name is also passed to Windows as a NUL-terminated string, so
//! a NUL would cut it short. Names are restricted to ASCII alphanumerics, `-` and `_`, which rules
//! out both. Windows accepts names far longer than [`MAX_LEN`]; the limit keeps them as short as
//! the cgroup names of the Linux tracker.
//!
//! The job of a spawned process is named `<prefix>_<pid>`, after a [JobNamePrefix] and the pid of
//! the process. The prefix is shorter than [`MAX_LEN`], so the name built with any pid still fits.
//!
//! Every job is created in the [`JOB_DIRECTORY`] of the [`NAMESPACE`], so each name maps to
//! `\BaseNamedObjects\_nr-ac\<name>`. Directory and jobs are all reached by this NT path, with the
//! `Nt*` functions, never by the `Global\` alias that the Win32 functions translate to it:
//!
//! ```text
//! \BaseNamedObjects\     the namespace Win32 reaches as `Global\`, shared by all sessions
//! └── _nr-ac\            JOB_DIRECTORY, created by this crate
//!     ├── <name-a>       one job per JobName
//!     └── <name-b>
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

/// Maximum length of a name, without the [`NAMESPACE`] and [`JOB_DIRECTORY`].
const MAX_LEN: usize = 200;

/// Separates the [JobNamePrefix] from the pid in the name of the job of a spawned process.
const PID_SEPARATOR: char = '_';

/// Number of decimal digits of the longest pid, `u32::MAX`.
const PID_MAX_DIGITS: usize = u32::MAX.ilog10() as usize + 1;

/// Maximum length of the `_<pid>` suffix: the separator and the digits of the longest pid.
const PID_SUFFIX_MAX_LEN: usize = PID_SEPARATOR.len_utf8() + PID_MAX_DIGITS;

/// Maximum length of a [JobNamePrefix], so that the name with the pid suffix fits in [`MAX_LEN`].
const PREFIX_MAX_LEN: usize = MAX_LEN - PID_SUFFIX_MAX_LEN;

/// The given string is not a valid [JobName].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid JobObject name '{name}': {reason}")]
pub struct InvalidJobName {
    name: String,
    reason: String,
}

/// The given string is not a valid [JobNamePrefix].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid JobObject name prefix '{prefix}': {reason}")]
pub struct InvalidJobNamePrefix {
    prefix: String,
    reason: String,
}

/// Name of a named Job Object, located at `\BaseNamedObjects\_nr-ac\<name>`. It displays as the
/// name alone, without that location.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobName(String);

/// Validates the name. It must be made of ASCII alphanumerics, `-` and `_`, and can't be empty.
impl TryFrom<String> for JobName {
    type Error = InvalidJobName;

    fn try_from(name: String) -> Result<Self, Self::Error> {
        match check_name(&name, MAX_LEN) {
            Ok(()) => Ok(Self(name)),
            Err(reason) => Err(InvalidJobName { name, reason }),
        }
    }
}

impl FromStr for JobName {
    type Err = InvalidJobName;

    fn from_str(name: &str) -> Result<Self, Self::Err> {
        Self::try_from(name.to_string())
    }
}

impl JobName {
    /// The name of the job of the process `pid`: `<prefix>_<pid>`.
    pub fn with_pid(prefix: &JobNamePrefix, pid: u32) -> Self {
        // Valid by construction: the prefix is valid and leaves room for the suffix, which is
        // made of valid characters.
        Self(format!("{prefix}{PID_SEPARATOR}{pid}"))
    }

    /// The prefix and the pid of a name built by [JobName::with_pid], or `None` if the name could
    /// not have been built by it: it does not end with `_<pid>`, or what comes before is not a
    /// valid [JobNamePrefix], e.g. because it is too long. The listing returns any job of the
    /// directory, so such names are possible.
    pub fn prefix_and_pid(&self) -> Option<(JobNamePrefix, u32)> {
        let (prefix, suffix) = self.0.rsplit_once(PID_SEPARATOR)?;
        let pid = suffix.parse::<u32>().ok()?;
        // Rejects leading zeros, which `with_pid` never writes.
        if pid.to_string() != suffix {
            return None;
        }
        let prefix = prefix.parse::<JobNamePrefix>().ok()?;
        Some((prefix, pid))
    }

    /// The full NT path of the object, e.g. `\BaseNamedObjects\_nr-ac\<name>`.
    pub(crate) fn nt_path(&self) -> String {
        format!(r"{NAMESPACE}\{JOB_DIRECTORY}\{}", self.0)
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

/// Prefix of the name of the job of a spawned process, which [JobName::with_pid] completes with
/// the pid. It follows the rules of a [JobName], but is short enough for the name built with any
/// pid to be a valid [JobName].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobNamePrefix(String);

/// Validates the prefix. It must be made of ASCII alphanumerics, `-` and `_`, and can't be empty.
impl TryFrom<String> for JobNamePrefix {
    type Error = InvalidJobNamePrefix;

    fn try_from(prefix: String) -> Result<Self, Self::Error> {
        match check_name(&prefix, PREFIX_MAX_LEN) {
            Ok(()) => Ok(Self(prefix)),
            Err(reason) => Err(InvalidJobNamePrefix { prefix, reason }),
        }
    }
}

impl FromStr for JobNamePrefix {
    type Err = InvalidJobNamePrefix;

    fn from_str(prefix: &str) -> Result<Self, Self::Err> {
        Self::try_from(prefix.to_string())
    }
}

impl AsRef<str> for JobNamePrefix {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl Display for JobNamePrefix {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Checks that `value` is valid as a name, or a prefix, at most `max_len` long. The error is why
/// it is not.
fn check_name(value: &str, max_len: usize) -> Result<(), String> {
    if value.is_empty() {
        return Err("it is empty".to_string());
    }
    if value.len() > max_len {
        return Err(format!("it is longer than {max_len} characters"));
    }
    if !value.chars().all(is_valid_char) {
        return Err("only ASCII alphanumerics, `-` and `_` are allowed".to_string());
    }
    Ok(())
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
    #[case::plain("agent", r"\BaseNamedObjects\_nr-ac\agent")]
    #[case::composed("my-agent_1_exec", r"\BaseNamedObjects\_nr-ac\my-agent_1_exec")]
    fn valid_names(#[case] name: &str, #[case] expected_nt_path: &str) {
        let job_name = name.parse::<JobName>().unwrap();
        assert_eq!(job_name.as_ref(), name);
        assert_eq!(job_name.to_string(), name);
        assert_eq!(job_name.nt_path(), expected_nt_path);
    }

    #[rstest]
    #[case::empty("")]
    #[case::dot("a.b")]
    #[case::backslash(r"agent\exec")]
    #[case::namespace(r"Local\agent")]
    #[case::space("my agent")]
    #[case::non_ascii("agénte")]
    #[case::nul("a\0b")]
    #[case::too_long(&"a".repeat(MAX_LEN + 1))]
    fn invalid_names(#[case] name: &str) {
        assert_matches!(name.parse::<JobName>(), Err(InvalidJobName { .. }));
    }

    #[test]
    fn max_length_is_accepted() {
        JobName::try_from("a".repeat(MAX_LEN)).unwrap();
    }

    #[rstest]
    #[case::empty("")]
    #[case::backslash(r"agent\exec")]
    #[case::too_long(&"a".repeat(PREFIX_MAX_LEN + 1))]
    fn invalid_prefixes(#[case] prefix: &str) {
        assert_matches!(
            prefix.parse::<JobNamePrefix>(),
            Err(InvalidJobNamePrefix { .. })
        );
    }

    #[test]
    fn a_too_long_prefix_reports_the_prefix_limit() {
        let prefix = "a".repeat(PREFIX_MAX_LEN + 1);

        let err = prefix.as_str().parse::<JobNamePrefix>().unwrap_err();

        assert_eq!(
            err.to_string(),
            format!(
                "invalid JobObject name prefix '{prefix}': it is longer than {PREFIX_MAX_LEN} characters"
            )
        );
    }

    #[rstest]
    #[case::lowest_pid(0)]
    #[case::highest_pid(u32::MAX)]
    fn the_longest_prefix_with_any_pid_is_a_valid_name(#[case] pid: u32) {
        let prefix = JobNamePrefix::try_from("a".repeat(PREFIX_MAX_LEN)).unwrap();

        let name = JobName::with_pid(&prefix, pid);

        assert_eq!(name.as_ref().parse::<JobName>(), Ok(name.clone()));
        assert_eq!(name.prefix_and_pid(), Some((prefix, pid)));
    }

    #[test]
    fn the_pid_is_split_from_a_prefix_holding_the_separator() {
        let prefix = "agent_exec".parse::<JobNamePrefix>().unwrap();

        let name = JobName::with_pid(&prefix, 1234);

        assert_eq!(name.as_ref(), "agent_exec_1234");
        assert_eq!(name.prefix_and_pid(), Some((prefix, 1234)));
    }

    #[rstest]
    #[case::no_separator("agent".to_string())]
    #[case::no_pid("agent_".to_string())]
    #[case::no_prefix("_1234".to_string())]
    #[case::not_a_number("agent_exec".to_string())]
    #[case::leading_zero("agent_01234".to_string())]
    #[case::beyond_u32("agent_4294967296".to_string())]
    // A valid name, but longer than any `with_pid` builds with the same pid.
    #[case::prefix_too_long(format!("{}_1", "a".repeat(PREFIX_MAX_LEN + 1)))]
    fn names_not_built_with_a_pid_are_not_split(#[case] name: String) {
        assert_eq!(JobName::try_from(name).unwrap().prefix_and_pid(), None);
    }
}
