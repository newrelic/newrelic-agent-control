//! Job Object naming rules.
//!
//! Windows names objects like file paths, with `\` between directories, so a `\` in a name would
//! point to a nested directory. The name is also passed to Windows as a NUL-terminated string, so
//! a NUL would cut it short. Names are restricted to ASCII alphanumerics, `-` and `_`, which rules
//! out both. Windows accepts names far longer than [`MAX_LEN`]; the limit keeps them as short as
//! the cgroup names of the Linux tracker.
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

/// The given string is not a valid [JobName].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid JobObject name '{name}': {reason}")]
pub struct InvalidJobName {
    pub(super) name: String,
    pub(super) reason: &'static str,
}

/// Name of a named Job Object, located at `\BaseNamedObjects\_nr-ac\<name>`. It displays as the
/// name alone, without that location.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobName(String);

/// Validates the name. It must be made of ASCII alphanumerics, `-` and `_`, and can't be empty.
impl TryFrom<String> for JobName {
    type Error = InvalidJobName;

    fn try_from(name: String) -> Result<Self, Self::Error> {
        let maybe_error = match name.as_str() {
            "" => Some("name is empty"),
            n if n.len() > MAX_LEN => Some("name is too long"),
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

impl TryFrom<&str> for JobName {
    type Error = InvalidJobName;

    fn try_from(name: &str) -> Result<Self, Self::Error> {
        Self::try_from(name.to_string())
    }
}

impl JobName {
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
        let job_name = JobName::try_from(name).unwrap();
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
        assert_matches!(JobName::try_from(name), Err(InvalidJobName { .. }));
    }

    #[test]
    fn max_length_is_accepted() {
        JobName::try_from("a".repeat(MAX_LEN)).unwrap();
    }
}
