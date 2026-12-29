//! Cgroup naming rules.
//!
//! A cgroup is a directory in the cgroup filesystem hierarchy, so creating a cgroup means
//! creating a directory and its name is a directory name. This holds for both cgroup v2 and v1
//! (where the tracker uses a single hierarchy), so the same rules apply to either.
//!
//! Every cgroup is named after the process it was created for: its directory is
//! `<name>_<pid>`, where `<name>` is a [`CgroupName`] and `<pid>` the pid of that process. The
//! directory must be a single, valid path segment that doesn't exceed the filesystem limit for a
//! directory name, with some headroom ([`CgroupName::DIR_NAME_MAX_LEN`]), so a [`CgroupName`] is
//! short enough for any pid to fit.
//!
//! Names can't contain `.`. The kernel creates interface files such as `cgroup.procs` or
//! `memory.max` inside every cgroup directory, and a child cgroup can't share their name. Every
//! interface file but the cgroup v1 `tasks` and `notify_on_release` has a `<prefix>.<file>`
//! form, and those two never end in `_<pid>`, so excluding `.` rules out every clash.
//!
//! The tracker places all of its cgroups under a dedicated [`CGROUP_ROOT`] directory, relative to
//! the tracker base:
//!
//! ```text
//! <base>/
//! └── _nr-ac/            CGROUP_ROOT, owned by the tracker
//!     ├── <name-a>_<pid>/
//!     └── <name-b>_<pid>/
//! ```
//!
//! Keeping every cgroup under a single subtree lets the tracker manage (and clean up) only what
//! it created, without touching cgroups owned by other tools such as systemd.

use crate::error::InvalidCgroupName;
use std::path::PathBuf;
use std::str::FromStr;

/// Directory, relative to the tracker base, holding every cgroup created by the tracker.
pub(crate) const CGROUP_ROOT: &str = "_nr-ac";

/// Name of the cgroups created by the tracker, located at `_nr-ac/<name>_<pid>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CgroupName(String);

impl CgroupName {
    /// Maximum length of a cgroup directory name, `<name>_<pid>`. It is kept below the 255 bytes
    /// limit of common filesystems to leave some headroom.
    pub(crate) const DIR_NAME_MAX_LEN: usize = 200;

    /// Separates the name from the pid in `<name>_<pid>`.
    const PID_SEPARATOR: char = '_';

    /// Number of decimal digits of the longest pid, `u32::MAX`.
    const PID_MAX_DIGITS: usize = u32::MAX.ilog10() as usize + 1;

    /// Length of the `_<pid>` suffix for the longest pid.
    const PID_SUFFIX_MAX_LEN: usize = Self::PID_SEPARATOR.len_utf8() + Self::PID_MAX_DIGITS;

    /// Maximum length of a name, so that any pid fits in [Self::DIR_NAME_MAX_LEN].
    pub(crate) const MAX_LEN: usize = Self::DIR_NAME_MAX_LEN - Self::PID_SUFFIX_MAX_LEN;

    /// Directory of the cgroup of the process `pid`, `<name>_<pid>`.
    pub(crate) fn dir_name(&self, pid: u32) -> String {
        format!("{}{pid}", self.dir_name_prefix())
    }

    /// What precedes the pid in [Self::dir_name], `<name>_`. For callers that append the pid
    /// themselves, such as a forked child that can't allocate.
    pub(crate) fn dir_name_prefix(&self) -> String {
        format!("{self}{}", Self::PID_SEPARATOR)
    }

    /// Path of the cgroup of the process `pid`, relative to the tracker base.
    pub(crate) fn relative_path(&self, pid: u32) -> PathBuf {
        PathBuf::from(CGROUP_ROOT).join(self.dir_name(pid))
    }

    /// Splits a directory built by [Self::dir_name] into its name and pid. `None` if the name is
    /// not valid or the directory does not end in `_<pid>`, where the pid has no leading zeros,
    /// as [Self::dir_name] never adds them.
    pub(crate) fn parse_dir_name(dir_name: &str) -> Option<(Self, u32)> {
        let (name, pid) = dir_name.rsplit_once(Self::PID_SEPARATOR)?;
        if pid.starts_with('0') || !pid.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        Some((name.parse().ok()?, pid.parse().ok()?))
    }
}

/// Validates the name. It must be made of ASCII alphanumerics, `-` and `_`, can't be empty and
/// must leave room for any `_<pid>` suffix.
impl TryFrom<String> for CgroupName {
    type Error = InvalidCgroupName;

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
            Some(reason) => Err(InvalidCgroupName { name, reason }),
        }
    }
}

impl FromStr for CgroupName {
    type Err = InvalidCgroupName;

    fn from_str(name: &str) -> Result<Self, Self::Err> {
        Self::try_from(name.to_string())
    }
}

impl AsRef<str> for CgroupName {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for CgroupName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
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
    #[case::plain("agent", "_nr-ac/agent_42")]
    #[case::composed("my-agent_1_exec", "_nr-ac/my-agent_1_exec_42")]
    #[case::controller_name("memory", "_nr-ac/memory_42")]
    #[case::v1_tasks("tasks", "_nr-ac/tasks_42")]
    #[case::v1_notify("notify_on_release", "_nr-ac/notify_on_release_42")]
    fn valid_names(#[case] name: &str, #[case] expected: &str) {
        let name = name.parse::<CgroupName>().unwrap();
        assert_eq!(name.relative_path(42), PathBuf::from(expected));
        assert_eq!(name.to_string(), name.as_ref());
    }

    #[rstest]
    #[case::empty("")]
    #[case::dot(".")]
    #[case::dot_dot("..")]
    #[case::dot_inside("a.b")]
    #[case::kernel_file("cgroup.procs")]
    #[case::controller_file("memory.max")]
    #[case::slash("agent/exec")]
    #[case::space("my agent")]
    #[case::non_ascii("agénte")]
    #[case::nul("a\0b")]
    #[case::too_long_for_a_pid(&"a".repeat(CgroupName::MAX_LEN + 1))]
    fn invalid_names(#[case] name: &str) {
        assert_matches!(name.parse::<CgroupName>(), Err(InvalidCgroupName { .. }));
    }

    #[rstest]
    #[case::one_digit(7, "agent_exec_7")]
    #[case::many_digits(4194304, "agent_exec_4194304")]
    #[case::max(u32::MAX, "agent_exec_4294967295")]
    fn dir_name_appends_the_pid(#[case] pid: u32, #[case] expected: &str) {
        let name = "agent_exec".parse::<CgroupName>().unwrap();

        let dir_name = name.dir_name(pid);

        assert_eq!(dir_name, expected);
        assert_eq!(CgroupName::parse_dir_name(&dir_name), Some((name, pid)));
    }

    #[rstest]
    #[case::one_digit(7)]
    #[case::max(u32::MAX)]
    fn dir_name_prefix_followed_by_a_pid_parses_back(#[case] pid: u32) {
        let name = "agent_exec".parse::<CgroupName>().unwrap();

        let prefix = name.dir_name_prefix();
        let dir_name = format!("{prefix}{pid}");

        assert_eq!(prefix, "agent_exec_");
        assert_eq!(CgroupName::parse_dir_name(&dir_name), Some((name, pid)));
    }

    #[test]
    fn longest_name_with_the_longest_pid_fits_the_dir_name_limit() {
        let name = CgroupName::try_from("a".repeat(CgroupName::MAX_LEN)).unwrap();

        let dir_name = name.dir_name(u32::MAX);

        assert_eq!(dir_name.len(), CgroupName::DIR_NAME_MAX_LEN);
        assert_eq!(
            CgroupName::parse_dir_name(&dir_name),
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
    fn parse_dir_name_rejects_dirs_without_a_name_and_a_pid(#[case] dir_name: &str) {
        assert_eq!(CgroupName::parse_dir_name(dir_name), None);
    }

    #[test]
    fn parse_dir_name_keeps_separators_in_the_name() {
        assert_eq!(
            CgroupName::parse_dir_name("_a__b_12"),
            Some(("_a__b".parse::<CgroupName>().unwrap(), 12))
        );
    }
}
