//! Cgroup naming rules.
//!
//! A cgroup is a directory in the cgroup filesystem hierarchy, so creating a cgroup means
//! creating a directory and its name is a directory name. This holds for both cgroup v2 and v1
//! (where the tracker uses a single hierarchy), so the same rules apply to either. That is why a
//! [`CgroupName`] must be a single, valid path segment that doesn't exceed the filesystem limit
//! for a directory name, with some headroom ([`CgroupName::MAX_LEN`]).
//!
//! Names can't contain `.`. The kernel creates interface files such as `cgroup.procs` or
//! `memory.max` inside every cgroup directory, and a child cgroup can't share their name. All of
//! them have a `<prefix>.<file>` form, so excluding `.` rules out the clashes without keeping a
//! list of controllers. The exceptions are the cgroup v1 files in [`RESERVED_NAMES`].
//!
//! The tracker places all of its cgroups under a dedicated [`CGROUP_ROOT`] directory, relative to
//! the tracker base, so each name maps to `<base>/_nr-ac/<name>`:
//!
//! ```text
//! <base>/
//! └── _nr-ac/          CGROUP_ROOT, owned by the tracker
//!     ├── <name-a>/    one cgroup per CgroupName
//!     └── <name-b>/
//! ```
//!
//! Keeping every cgroup under a single subtree lets the tracker manage (and clean up) only what
//! it created, without touching cgroups owned by other tools such as systemd.

use crate::error::InvalidCgroupName;
use std::path::PathBuf;

/// Directory, relative to the tracker base, holding every cgroup created by the tracker.
pub(crate) const CGROUP_ROOT: &str = "_nr-ac";

/// cgroup v1 interface files that don't contain a `.`. Every other interface file is named
/// `<controller>.<file>`, which can't clash with a name since `.` is not allowed.
const RESERVED_NAMES: &[&str] = &["tasks", "notify_on_release"];

/// Name of a cgroup created by the tracker, located at `_nr-ac/<name>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CgroupName(String);

impl CgroupName {
    /// Maximum length of a single cgroup directory name. It is kept below the 255 bytes limit of
    /// common filesystems to leave some headroom. [PidCgroupPrefix] fits the `_<pid>` suffix of
    /// its names within this limit.
    pub(crate) const MAX_LEN: usize = 200;

    /// Path relative to the tracker base.
    pub(crate) fn relative_path(&self) -> PathBuf {
        PathBuf::from(CGROUP_ROOT).join(&self.0)
    }

    /// Splits a name built by [PidCgroupPrefix::with_pid] into its prefix and pid. `None` if the
    /// name does not end in `_<pid>`, where the pid has no leading zeros, as
    /// [PidCgroupPrefix::with_pid] never adds them.
    pub fn split_pid(&self) -> Option<(&str, u32)> {
        let (prefix, pid) = self.0.rsplit_once('_')?;
        if pid.starts_with('0') || !pid.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        Some((prefix, pid.parse().ok()?))
    }
}

/// Validates the name. It must be made of ASCII alphanumerics, `-` and `_`, can't be empty and
/// can't be one of the reserved names for cgroups.
impl TryFrom<String> for CgroupName {
    type Error = InvalidCgroupName;

    fn try_from(name: String) -> Result<Self, Self::Error> {
        let maybe_error = match name.as_str() {
            "" => Some("name is empty"),
            n if n.len() > Self::MAX_LEN => Some("name is too long"),
            n if !n.chars().all(is_valid_char) => {
                Some("only ASCII alphanumerics, `-` and `_` are allowed")
            }
            n if RESERVED_NAMES.contains(&n) => Some("name is reserved for kernel interface files"),
            _ => None,
        };
        match maybe_error {
            None => Ok(Self(name)),
            Some(reason) => Err(InvalidCgroupName { name, reason }),
        }
    }
}

impl TryFrom<&str> for CgroupName {
    type Error = InvalidCgroupName;

    fn try_from(name: &str) -> Result<Self, Self::Error> {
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

/// Prefix of the cgroups named after a pid, `<prefix>_<pid>`, as created by
/// [CgroupTracker::spawn_named_after_pid](crate::CgroupTracker::spawn_named_after_pid).
///
/// A valid [CgroupName] short enough for any pid to be appended without exceeding
/// `CgroupName::MAX_LEN`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PidCgroupPrefix(CgroupName);

impl PidCgroupPrefix {
    /// Length of the `_<pid>` suffix for the longest pid.
    const PID_SUFFIX_MAX_LEN: usize = 1 + (u32::MAX.ilog10() as usize + 1);

    /// Maximum length of a prefix, so that any pid fits in [CgroupName::MAX_LEN].
    pub(crate) const MAX_LEN: usize = CgroupName::MAX_LEN - Self::PID_SUFFIX_MAX_LEN;

    /// Name of the cgroup of the process `pid`, `<prefix>_<pid>`.
    pub fn with_pid(&self, pid: u32) -> CgroupName {
        // Still valid: `_` and digits are allowed, a reserved name never ends in `_<pid>`, and
        // the length fits [CgroupName::MAX_LEN] by construction.
        CgroupName(format!("{self}_{pid}"))
    }
}

/// Validates the prefix. It must be a valid [CgroupName] of at most `PidCgroupPrefix::MAX_LEN`
/// bytes.
impl TryFrom<CgroupName> for PidCgroupPrefix {
    type Error = InvalidCgroupName;

    fn try_from(name: CgroupName) -> Result<Self, Self::Error> {
        if name.0.len() > Self::MAX_LEN {
            return Err(InvalidCgroupName {
                name: name.0,
                reason: "name is too long to append a pid",
            });
        }
        Ok(Self(name))
    }
}

impl TryFrom<String> for PidCgroupPrefix {
    type Error = InvalidCgroupName;

    fn try_from(name: String) -> Result<Self, Self::Error> {
        Self::try_from(CgroupName::try_from(name)?)
    }
}

impl TryFrom<&str> for PidCgroupPrefix {
    type Error = InvalidCgroupName;

    fn try_from(name: &str) -> Result<Self, Self::Error> {
        Self::try_from(name.to_string())
    }
}

impl AsRef<str> for PidCgroupPrefix {
    fn as_ref(&self) -> &str {
        self.0.as_ref()
    }
}

impl std::fmt::Display for PidCgroupPrefix {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use assert_matches::assert_matches;
    use rstest::rstest;

    #[rstest]
    #[case::plain("agent", "_nr-ac/agent")]
    #[case::composed("my-agent_1_exec", "_nr-ac/my-agent_1_exec")]
    #[case::controller_name("memory", "_nr-ac/memory")]
    #[case::reserved_name_inside("tasks-1", "_nr-ac/tasks-1")]
    fn valid_names(#[case] name: &str, #[case] expected: &str) {
        let name = CgroupName::try_from(name).unwrap();
        assert_eq!(name.relative_path(), PathBuf::from(expected));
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
    #[case::too_long(&"a".repeat(CgroupName::MAX_LEN + 1))]
    #[case::v1_tasks("tasks")]
    #[case::v1_notify("notify_on_release")]
    fn invalid_names(#[case] name: &str) {
        assert_matches!(CgroupName::try_from(name), Err(InvalidCgroupName { .. }));
    }

    #[test]
    fn max_length_is_accepted() {
        CgroupName::try_from("a".repeat(CgroupName::MAX_LEN)).unwrap();
    }

    #[rstest]
    #[case::one_digit(7, "agent_exec_7")]
    #[case::many_digits(4194304, "agent_exec_4194304")]
    #[case::max(u32::MAX, "agent_exec_4294967295")]
    fn with_pid_appends_the_pid(#[case] pid: u32, #[case] expected: &str) {
        let name = PidCgroupPrefix::try_from("agent_exec")
            .unwrap()
            .with_pid(pid);

        assert_eq!(name.as_ref(), expected);
        assert_eq!(name.split_pid(), Some(("agent_exec", pid)));
    }

    #[test]
    fn longest_prefix_with_the_longest_pid_is_a_valid_name() {
        let prefix = PidCgroupPrefix::try_from("a".repeat(PidCgroupPrefix::MAX_LEN)).unwrap();

        let name = prefix.with_pid(u32::MAX);

        assert_eq!(name.as_ref().len(), CgroupName::MAX_LEN);
        assert_eq!(CgroupName::try_from(name.as_ref()), Ok(name));
    }

    #[rstest]
    #[case::too_long_for_a_pid(&"a".repeat(PidCgroupPrefix::MAX_LEN + 1))]
    #[case::invalid_name("a.b")]
    fn invalid_pid_prefixes(#[case] prefix: &str) {
        assert_matches!(
            PidCgroupPrefix::try_from(prefix),
            Err(InvalidCgroupName { .. })
        );
    }

    #[rstest]
    #[case::no_separator("agent")]
    #[case::not_a_number("agent_exec")]
    #[case::empty_pid("agent_")]
    #[case::leading_zero("agent_07")]
    #[case::zero("agent_0")]
    #[case::negative("agent_-7")]
    #[case::too_big("agent_4294967296")]
    fn split_pid_rejects_names_without_a_pid(#[case] name: &str) {
        assert_eq!(CgroupName::try_from(name).unwrap().split_pid(), None);
    }

    #[test]
    fn split_pid_keeps_separators_in_the_prefix() {
        let name = CgroupName::try_from("_a__b_12").unwrap();

        assert_eq!(name.split_pid(), Some(("_a__b", 12)));
    }
}
