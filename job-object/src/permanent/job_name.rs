//! Job Object naming rules.
//!
//! Windows names objects like file paths, with `\` between directories, so a `\` in a name would
//! point to a nested directory. The name is also passed to Windows as a NUL-terminated string, so
//! a NUL would cut it short. Names are restricted to ASCII alphanumerics, `-` and `_`, which rules
//! out both. Windows accepts names far longer than [`MAX_LEN`]; the limit keeps them as short as
//! the cgroup names of the Linux tracker.
//!
//! Every job is named `<prefix>_<pid>`, after a [JobNamePrefix] and the pid of the process it was
//! created for. The prefix is shorter than [`MAX_LEN`], so the name built with any pid still fits.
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

/// Object manager directory of the namespace of every job, shared by all sessions. Win32 names
/// reach it as `Global\`.
pub(super) const NAMESPACE: &str = r"\BaseNamedObjects";

/// Directory of every job, inside the [`NAMESPACE`]. Windows looks it up ignoring case, unlike the
/// jobs in it (see the `directory` module).
pub(super) const JOB_DIRECTORY: &str = "_nr-ac";

/// Maximum length of a name, without the [`NAMESPACE`] and [`JOB_DIRECTORY`].
const MAX_LEN: usize = 200;

/// Separates the [JobNamePrefix] from the pid in a [JobName].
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

/// Name of a named Job Object, `<prefix>_<pid>`: a [JobNamePrefix] and the pid of the process the
/// job was created for. It is located at `\BaseNamedObjects\_nr-ac\<name>`, and displays as the
/// name alone, without that location.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobName {
    prefix: JobNamePrefix,
    pid: u32,
}

/// Parses a name built by [JobName::new]: a valid [JobNamePrefix], `_` and a pid. The listing
/// returns any job of the directory, so it may hold names that are not.
impl TryFrom<&str> for JobName {
    type Error = InvalidJobName;

    fn try_from(name: &str) -> Result<Self, Self::Error> {
        match split_prefix_and_pid(name) {
            Ok((prefix, pid)) => Ok(Self { prefix, pid }),
            Err(reason) => Err(InvalidJobName {
                name: name.to_string(),
                reason,
            }),
        }
    }
}

impl JobName {
    /// The name of the job of the process `pid`: `<prefix>_<pid>`.
    pub fn new(prefix: &JobNamePrefix, pid: u32) -> Self {
        Self {
            prefix: prefix.clone(),
            pid,
        }
    }

    /// The prefix the name starts with.
    pub fn prefix(&self) -> &JobNamePrefix {
        &self.prefix
    }

    /// Pid of the process the job was created for. It may have exited.
    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// The full NT path of the object, e.g. `\BaseNamedObjects\_nr-ac\<name>`.
    pub(crate) fn nt_path(&self) -> String {
        format!(r"{NAMESPACE}\{JOB_DIRECTORY}\{self}")
    }
}

impl Display for JobName {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}{PID_SEPARATOR}{}", self.prefix, self.pid)
    }
}

/// Splits `name` into the prefix and the pid [JobName::new] would build it from. The error is
/// why it could not have been built by it.
fn split_prefix_and_pid(name: &str) -> Result<(JobNamePrefix, u32), String> {
    let Some((prefix, pid)) = name.rsplit_once(PID_SEPARATOR) else {
        return Err(format!("it does not end with `{PID_SEPARATOR}<pid>`"));
    };
    // Rejects leading zeros, which `JobName::new` never writes.
    let pid = match pid.parse::<u32>() {
        Ok(parsed) if parsed.to_string() == pid => parsed,
        _ => return Err(format!("'{pid}' is not a pid")),
    };
    if let Err(reason) = check_prefix(prefix) {
        return Err(format!("its prefix '{prefix}' is invalid: {reason}"));
    }
    Ok((JobNamePrefix(prefix.to_string()), pid))
}

/// Prefix of a [JobName], which [JobName::new] completes with the pid. It is short enough for
/// the name built with any pid to be a valid [JobName].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobNamePrefix(String);

/// Validates the prefix. It must be made of ASCII alphanumerics, `-` and `_`, and can't be empty.
impl TryFrom<String> for JobNamePrefix {
    type Error = InvalidJobNamePrefix;

    fn try_from(prefix: String) -> Result<Self, Self::Error> {
        match check_prefix(&prefix) {
            Ok(()) => Ok(Self(prefix)),
            Err(reason) => Err(InvalidJobNamePrefix { prefix, reason }),
        }
    }
}

impl TryFrom<&str> for JobNamePrefix {
    type Error = InvalidJobNamePrefix;

    fn try_from(prefix: &str) -> Result<Self, Self::Error> {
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

/// Checks that `prefix` is a valid [JobNamePrefix]. The error is why it is not.
fn check_prefix(prefix: &str) -> Result<(), String> {
    if prefix.is_empty() {
        return Err("it is empty".to_string());
    }
    if prefix.len() > PREFIX_MAX_LEN {
        return Err(format!("it is longer than {PREFIX_MAX_LEN} characters"));
    }
    if !prefix.chars().all(is_valid_char) {
        return Err("only ASCII alphanumerics, `-` and `_` are allowed".to_string());
    }
    Ok(())
}

fn is_valid_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '-' | '_')
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use assert_matches::assert_matches;
    use rstest::rstest;

    /// Pid for the name of a test job, when the test needs just a name and no process: like the
    /// jobs of Agent Control, every job is named after a pid.
    pub fn fake_pid() -> u32 {
        42
    }

    #[rstest]
    #[case::plain("agent_42", "agent", 42)]
    #[case::prefix_holding_the_separator("my-agent_1_exec_42", "my-agent_1_exec", 42)]
    fn valid_names(#[case] name: &str, #[case] prefix: &str, #[case] pid: u32) {
        let job_name = JobName::try_from(name).unwrap();
        assert_eq!(job_name.prefix().as_ref(), prefix);
        assert_eq!(job_name.pid(), pid);
        assert_eq!(job_name.to_string(), name);
        assert_eq!(
            job_name.nt_path(),
            format!(r"\BaseNamedObjects\_nr-ac\{name}")
        );
    }

    #[rstest]
    #[case::empty("")]
    #[case::no_separator("agent")]
    #[case::no_pid("agent_")]
    #[case::no_prefix("_1234")]
    #[case::not_a_number("agent_exec")]
    // `JobName::new` never writes them.
    #[case::leading_zero("agent_01234")]
    #[case::beyond_u32("agent_4294967296")]
    #[case::dot("a.b_1")]
    #[case::backslash(r"agent\exec_1")]
    #[case::namespace(r"Local\agent_1")]
    #[case::space("my agent_1")]
    #[case::non_ascii("agénte_1")]
    #[case::nul("a\0b_1")]
    #[case::prefix_too_long(&format!("{}_1", "a".repeat(PREFIX_MAX_LEN + 1)))]
    fn invalid_names(#[case] name: &str) {
        assert_matches!(JobName::try_from(name), Err(InvalidJobName { .. }));
    }

    #[rstest]
    #[case::empty("")]
    #[case::backslash(r"agent\exec")]
    #[case::too_long(&"a".repeat(PREFIX_MAX_LEN + 1))]
    fn invalid_prefixes(#[case] prefix: &str) {
        assert_matches!(
            JobNamePrefix::try_from(prefix),
            Err(InvalidJobNamePrefix { .. })
        );
    }

    #[test]
    fn a_too_long_prefix_reports_the_prefix_limit() {
        let prefix = "a".repeat(PREFIX_MAX_LEN + 1);

        let err = JobNamePrefix::try_from(prefix.as_str()).unwrap_err();

        assert_eq!(
            err.to_string(),
            format!(
                "invalid JobObject name prefix '{prefix}': it is longer than {PREFIX_MAX_LEN} characters"
            )
        );
    }

    #[rstest]
    #[case::lowest_pid(0)]
    // The longest name.
    #[case::highest_pid(u32::MAX)]
    fn the_longest_prefix_with_any_pid_is_a_valid_name(#[case] pid: u32) {
        let prefix = JobNamePrefix::try_from("a".repeat(PREFIX_MAX_LEN)).unwrap();

        let name = JobName::new(&prefix, pid);

        assert!(name.to_string().len() <= MAX_LEN);
        assert_eq!(JobName::try_from(name.to_string().as_str()), Ok(name));
    }
}
