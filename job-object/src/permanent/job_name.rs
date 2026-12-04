//! Job Object naming rules.
//!
//! Windows names objects like file paths, with `\` between directories: `Global\_nr-ac-a\b` would
//! be the object `b` inside a directory `_nr-ac-a`, which doesn't exist, so creating it fails.
//! The name is also passed to Windows as a NUL-terminated string, so a NUL would cut it short.
//! Names are restricted to ASCII alphanumerics, `-` and `_`, which rules out both. Windows accepts
//! names far longer than [`MAX_LEN`]; the limit keeps them as short as the cgroup names of the
//! Linux tracker.
//!
//! Every job is created under the [`PREFIX`], so each name maps to `Global\_nr-ac-<name>`:
//!
//! ```text
//! \BaseNamedObjects\     the `Global\` namespace, shared by all sessions
//! ├── _nr-ac-<name-a>    one job per JobName
//! └── _nr-ac-<name-b>
//! ```
//!
//! The prefix keeps the jobs apart from the objects other software creates in that namespace.

use std::fmt::{Display, Formatter};

/// Prefix of the name of every job, in the `Global\` namespace shared by all sessions.
const PREFIX: &str = r"Global\_nr-ac-";

/// Maximum length of a name, without the [`PREFIX`].
const MAX_LEN: usize = 200;

/// The given string is not a valid [JobName].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid JobObject name '{name}': {reason}")]
pub struct InvalidJobName {
    pub(crate) name: String,
    pub(crate) reason: &'static str,
}

/// Name of a named Job Object, located at `Global\_nr-ac-<name>`.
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
            None => Ok(Self(format!("{PREFIX}{name}"))),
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

/// The full name of the object, e.g. `Global\_nr-ac-<name>`.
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
    #[case::plain("agent", r"Global\_nr-ac-agent")]
    #[case::composed("my-agent_1_exec", r"Global\_nr-ac-my-agent_1_exec")]
    fn valid_names(#[case] name: &str, #[case] expected: &str) {
        let name = JobName::try_from(name).unwrap();
        assert_eq!(name.as_ref(), expected);
        assert_eq!(name.to_string(), expected);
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
