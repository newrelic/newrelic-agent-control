//! Implementation of the `verify-data-dir` command for the on-host cli.
//!
//! Any local user can create folders under `C:\ProgramData` and owns what it creates, including the
//! right to rewrite its permissions at any time. Agent Control trusts the content of its data
//! directory as SYSTEM, so installing over a directory that another user controls would hand that
//! user a way to run code as SYSTEM. This command tells the installer whether the directory can be
//! trusted so it can refuse to adopt it. It never modifies anything.
//!
//! The decision lives in [`find_violations`], which works on a [`FileSystem`] so it can be tested on
//! any platform. Only the Windows implementation of that trait reads real owners and permissions.
use crate::cli::common::error::CliError;
use std::{
    io,
    path::{Path, PathBuf},
};

#[cfg(windows)]
mod windows;

/// `BUILTIN\Administrators`. Well-known SIDs are the same on every Windows installation and
/// independent of the system language.
/// <https://learn.microsoft.com/en-us/windows-server/identity/ad-ds/manage/understand-security-identifiers#well-known-sids>
pub const ADMINISTRATORS_SID: &str = "S-1-5-32-544";
/// `NT AUTHORITY\SYSTEM`.
pub const SYSTEM_SID: &str = "S-1-5-18";
/// The only principals allowed to own, or modify, what Agent Control trusts.
const TRUSTED_SIDS: [&str; 2] = [ADMINISTRATORS_SID, SYSTEM_SID];

/// Access rights that let a principal change an object or its permissions: `FILE_WRITE_DATA`,
/// `FILE_APPEND_DATA`, `FILE_WRITE_EA`, `FILE_DELETE_CHILD`, `FILE_WRITE_ATTRIBUTES`, `DELETE`,
/// `WRITE_DAC`, `WRITE_OWNER`, plus the not yet mapped `GENERIC_WRITE` and `GENERIC_ALL`.
pub const MODIFY_RIGHTS: u32 =
    0x2 | 0x4 | 0x10 | 0x40 | 0x100 | 0x1_0000 | 0x4_0000 | 0x8_0000 | 0x4000_0000 | 0x1000_0000;

/// What the check needs to know about a file or directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EntryKind {
    File,
    Directory,
    /// A symbolic link, junction or any other reparse point. Never followed: what it points to is
    /// not under the data directory.
    Link,
}

/// An access-allowed rule of a discretionary access control list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AllowRule {
    /// String form of the SID the rule grants access to, e.g. `S-1-5-18`.
    pub sid: String,
    /// Access mask granted.
    pub rights: u32,
    /// Rule inherited from the parent, which is checked on its own.
    pub inherited: bool,
    /// Rule that only applies to children, not to the object itself.
    pub inherit_only: bool,
}

/// Owner and permissions of a file or directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub kind: EntryKind,
    /// String form of the owner's SID.
    pub owner: String,
    pub allow_rules: Vec<AllowRule>,
    /// The object has no DACL, which grants everyone full access.
    pub everyone_allowed: bool,
}

/// What the check reads from the machine.
pub trait FileSystem {
    fn exists(&self, path: &Path) -> bool;
    fn entry(&self, path: &Path) -> io::Result<Entry>;
    fn children(&self, path: &Path) -> io::Result<Vec<PathBuf>>;
    /// Human-readable name of a principal, e.g. `CORP\jsmith`. Falls back to the SID.
    fn principal_name(&self, sid: &str) -> String;
}

/// Why a path cannot be trusted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Violation {
    Owner { path: PathBuf, owner: String },
    Writable { path: PathBuf, principal: String },
    Link { path: PathBuf },
    Unreadable { path: PathBuf, reason: String },
}

impl std::fmt::Display for Violation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Owner { path, owner } => write!(
                f,
                "{} is owned by {owner}, expected Administrators or SYSTEM",
                path.display()
            ),
            Self::Writable { path, principal } => write!(
                f,
                "{} can be modified by {principal}, expected Administrators or SYSTEM only",
                path.display()
            ),
            Self::Link { path } => write!(
                f,
                "{} is a link (reparse point), expected a regular file or directory",
                path.display()
            ),
            Self::Unreadable { path, reason } => {
                write!(f, "{} cannot be inspected: {reason}", path.display())
            }
        }
    }
}

fn is_trusted(sid: &str) -> bool {
    TRUSTED_SIDS.contains(&sid)
}

/// Lists everything that lets a principal other than Administrators or SYSTEM control `data_dir`:
/// its owner, rules allowing it to modify it, links, and anything that cannot be inspected, so that
/// the check fails closed.
///
/// The parent is shared with other products, so only its owner is checked. Inside the data
/// directory, inherited rules are skipped because they come from the parent.
pub fn find_violations(fs: &impl FileSystem, data_dir: &Path) -> Vec<Violation> {
    let mut violations = Vec::new();

    if let Some(parent) = data_dir.parent().filter(|parent| fs.exists(parent)) {
        match fs.entry(parent) {
            Ok(entry) => check_owner(fs, parent, &entry, &mut violations),
            Err(err) => violations.push(unreadable(parent, err)),
        }
    }

    // Without a data directory (a fresh installation) there is nothing to adopt.
    let mut pending = Vec::new();
    if fs.exists(data_dir) {
        pending.push(data_dir.to_path_buf());
    }
    while let Some(path) = pending.pop() {
        let entry = match fs.entry(&path) {
            Ok(entry) => entry,
            Err(err) => {
                violations.push(unreadable(&path, err));
                continue;
            }
        };
        if entry.kind == EntryKind::Link {
            violations.push(Violation::Link { path });
            continue;
        }

        check_owner(fs, &path, &entry, &mut violations);
        check_rules(fs, &path, &entry, &mut violations);

        if entry.kind == EntryKind::Directory {
            match fs.children(&path) {
                Ok(children) => pending.extend(children),
                Err(err) => violations.push(unreadable(&path, err)),
            }
        }
    }
    violations
}

fn unreadable(path: &Path, err: io::Error) -> Violation {
    Violation::Unreadable {
        path: path.to_path_buf(),
        reason: err.to_string(),
    }
}

fn check_owner(fs: &impl FileSystem, path: &Path, entry: &Entry, violations: &mut Vec<Violation>) {
    if !is_trusted(&entry.owner) {
        violations.push(Violation::Owner {
            path: path.to_path_buf(),
            owner: fs.principal_name(&entry.owner),
        });
    }
}

fn check_rules(fs: &impl FileSystem, path: &Path, entry: &Entry, violations: &mut Vec<Violation>) {
    if entry.everyone_allowed {
        violations.push(Violation::Writable {
            path: path.to_path_buf(),
            principal: "Everyone (no access control list)".to_string(),
        });
    }
    for rule in &entry.allow_rules {
        if rule.inherited
            || rule.inherit_only
            || is_trusted(&rule.sid)
            || rule.rights & MODIFY_RIGHTS == 0
        {
            continue;
        }
        violations.push(Violation::Writable {
            path: path.to_path_buf(),
            principal: fs.principal_name(&rule.sid),
        });
    }
}

/// Verifies the Agent Control data directory can be trusted.
#[derive(Debug, clap::Parser)]
pub struct Args {
    /// Path to the Agent Control data directory.
    #[arg(long, required = true)]
    path: PathBuf,
}

/// Fails, listing the offenders, if the data directory is controlled by anyone other than
/// Administrators or SYSTEM. A directory that does not exist yet is trusted.
pub fn verify(args: Args) -> Result<(), CliError> {
    verify_in(&current_file_system(), &args.path)
}

fn verify_in(fs: &impl FileSystem, path: &Path) -> Result<(), CliError> {
    let violations = find_violations(fs, path);
    if violations.is_empty() {
        return Ok(());
    }
    let details = violations
        .iter()
        .map(|violation| format!("\n- {violation}"))
        .collect::<String>();
    Err(CliError::Validation(format!(
        "{} is controlled by other users:{details}",
        path.display()
    )))
}

#[cfg(windows)]
fn current_file_system() -> windows::WindowsFileSystem {
    windows::WindowsFileSystem
}

/// Ownership by SID only exists on Windows; elsewhere nothing is inspected and the command fails.
#[cfg(not(windows))]
fn current_file_system() -> Unsupported {
    Unsupported
}

#[cfg(not(windows))]
struct Unsupported;

#[cfg(not(windows))]
impl FileSystem for Unsupported {
    fn exists(&self, _: &Path) -> bool {
        false
    }
    fn entry(&self, _: &Path) -> io::Result<Entry> {
        Err(io::Error::from(io::ErrorKind::Unsupported))
    }
    fn children(&self, _: &Path) -> io::Result<Vec<PathBuf>> {
        Err(io::Error::from(io::ErrorKind::Unsupported))
    }
    fn principal_name(&self, sid: &str) -> String {
        sid.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    const USER: &str = "S-1-5-21-1-2-3-1001";
    const OTHER_USER: &str = "S-1-5-21-1-2-3-1002";
    const USERS_GROUP: &str = "S-1-5-32-545";
    // Forward slashes so that the paths are split in the same way on every platform.
    const PARENT: &str = "/ProgramData/New Relic";
    const DATA: &str = "/ProgramData/New Relic/newrelic-agent-control";
    const SHARED: &str = "/ProgramData/New Relic/newrelic-agent-control/shared-filesystem";
    const PLANTED: &str =
        "/ProgramData/New Relic/newrelic-agent-control/shared-filesystem/planted.yml";

    #[derive(Default)]
    struct FakeFileSystem {
        entries: HashMap<PathBuf, io::Result<Entry>>,
        children: HashMap<PathBuf, io::Result<Vec<PathBuf>>>,
    }

    impl FakeFileSystem {
        fn with(mut self, path: &str, entry: Entry) -> Self {
            self.entries.insert(PathBuf::from(path), Ok(entry));
            self
        }
        fn with_children(mut self, path: &str, children: &[&str]) -> Self {
            self.children.insert(
                PathBuf::from(path),
                Ok(children.iter().map(PathBuf::from).collect()),
            );
            self
        }
        fn with_unreadable(mut self, path: &str) -> Self {
            self.entries.insert(
                PathBuf::from(path),
                Err(io::Error::new(io::ErrorKind::PermissionDenied, "denied")),
            );
            self
        }
        fn with_unlistable(mut self, path: &str) -> Self {
            self.children.insert(
                PathBuf::from(path),
                Err(io::Error::new(io::ErrorKind::PermissionDenied, "denied")),
            );
            self
        }
    }

    impl FileSystem for FakeFileSystem {
        fn exists(&self, path: &Path) -> bool {
            self.entries.contains_key(path)
        }
        fn entry(&self, path: &Path) -> io::Result<Entry> {
            match &self.entries[path] {
                Ok(entry) => Ok(entry.clone()),
                Err(err) => Err(io::Error::new(err.kind(), err.to_string())),
            }
        }
        fn children(&self, path: &Path) -> io::Result<Vec<PathBuf>> {
            match self.children.get(path) {
                Some(Ok(children)) => Ok(children.clone()),
                Some(Err(err)) => Err(io::Error::new(err.kind(), err.to_string())),
                None => Ok(Vec::new()),
            }
        }
        fn principal_name(&self, sid: &str) -> String {
            match sid {
                USER => r"HOST\attacker".to_string(),
                OTHER_USER => r"HOST\other".to_string(),
                USERS_GROUP => r"BUILTIN\Users".to_string(),
                other => other.to_string(),
            }
        }
    }

    fn entry(kind: EntryKind, owner: &str) -> Entry {
        Entry {
            kind,
            owner: owner.to_string(),
            allow_rules: Vec::new(),
            everyone_allowed: false,
        }
    }

    fn dir(owner: &str) -> Entry {
        entry(EntryKind::Directory, owner)
    }

    fn file(owner: &str) -> Entry {
        entry(EntryKind::File, owner)
    }

    fn rule(sid: &str, rights: u32) -> AllowRule {
        AllowRule {
            sid: sid.to_string(),
            rights,
            inherited: false,
            inherit_only: false,
        }
    }

    fn with_rules(mut entry: Entry, rules: Vec<AllowRule>) -> Entry {
        entry.allow_rules = rules;
        entry
    }

    /// A tree an earlier installation would have left behind.
    fn trusted_tree() -> FakeFileSystem {
        FakeFileSystem::default()
            .with(PARENT, dir(SYSTEM_SID))
            .with(
                DATA,
                with_rules(
                    dir(ADMINISTRATORS_SID),
                    vec![
                        rule(ADMINISTRATORS_SID, 0x1f_01ff),
                        rule(SYSTEM_SID, 0x1f_01ff),
                    ],
                ),
            )
            .with_children(DATA, &[SHARED])
            .with(SHARED, dir(SYSTEM_SID))
            .with_children(SHARED, &[PLANTED])
            .with(PLANTED, file(ADMINISTRATORS_SID))
    }

    fn violations(fs: &FakeFileSystem) -> Vec<String> {
        find_violations(fs, Path::new(DATA))
            .iter()
            .map(ToString::to_string)
            .collect()
    }

    #[test]
    fn a_directory_that_does_not_exist_yet_is_trusted() {
        let fs = FakeFileSystem::default().with(PARENT, dir(SYSTEM_SID));
        assert!(violations(&fs).is_empty());
    }

    #[test]
    fn a_missing_parent_is_trusted_too() {
        assert!(violations(&FakeFileSystem::default()).is_empty());
    }

    #[test]
    fn a_tree_owned_by_administrators_and_system_is_trusted() {
        assert!(violations(&trusted_tree()).is_empty());
    }

    #[test]
    fn a_data_directory_owned_by_another_user_is_rejected() {
        let fs = trusted_tree().with(DATA, dir(USER));
        assert_eq!(
            violations(&fs),
            vec![format!(
                r"{DATA} is owned by HOST\attacker, expected Administrators or SYSTEM"
            )]
        );
    }

    #[test]
    fn a_parent_owned_by_another_user_is_rejected() {
        let fs = trusted_tree().with(PARENT, dir(USER));
        assert_eq!(
            violations(&fs),
            vec![format!(
                r"{PARENT} is owned by HOST\attacker, expected Administrators or SYSTEM"
            )]
        );
    }

    #[test]
    fn a_pre_created_tree_reports_every_offender() {
        let fs = trusted_tree()
            .with(DATA, dir(USER))
            .with(SHARED, dir(USER))
            .with(PLANTED, file(OTHER_USER));
        let found = violations(&fs);
        assert_eq!(found.len(), 3);
        assert!(found.iter().any(|v| v.starts_with(DATA)));
        assert!(found.iter().any(|v| v.starts_with(SHARED)));
        assert!(
            found
                .iter()
                .any(|v| v.contains(r"planted.yml is owned by HOST\other"))
        );
    }

    #[test]
    fn an_unknown_owner_is_reported_by_its_sid() {
        let fs = trusted_tree().with(PLANTED, file("S-1-5-21-9-9-9-500"));
        assert!(violations(&fs)[0].contains("owned by S-1-5-21-9-9-9-500"));
    }

    #[test]
    fn another_account_allowed_to_modify_is_rejected() {
        let modifying = [
            0x2,
            0x4,
            0x10,
            0x40,
            0x100,
            0x1_0000,
            0x4_0000,
            0x8_0000,
            0x1000_0000,
            0x4000_0000,
        ];
        for rights in modifying {
            let fs = trusted_tree().with(
                SHARED,
                with_rules(dir(SYSTEM_SID), vec![rule(USERS_GROUP, rights)]),
            );
            assert_eq!(
                violations(&fs),
                vec![format!(
                    r"{SHARED} can be modified by BUILTIN\Users, expected Administrators or SYSTEM only"
                )],
                "rights {rights:#x}"
            );
        }
    }

    #[test]
    fn another_account_that_can_only_read_is_trusted() {
        // FILE_READ_DATA, FILE_READ_EA, FILE_EXECUTE, FILE_READ_ATTRIBUTES, READ_CONTROL, SYNCHRONIZE.
        let read_and_execute = 0x1 | 0x8 | 0x20 | 0x80 | 0x2_0000 | 0x10_0000;
        let fs = trusted_tree().with(
            SHARED,
            with_rules(dir(SYSTEM_SID), vec![rule(USERS_GROUP, read_and_execute)]),
        );
        assert!(violations(&fs).is_empty());
    }

    #[test]
    fn inherited_and_inherit_only_rules_are_ignored() {
        let inherited = AllowRule {
            inherited: true,
            ..rule(USERS_GROUP, 0x1f_01ff)
        };
        let inherit_only = AllowRule {
            inherit_only: true,
            ..rule(USERS_GROUP, 0x1f_01ff)
        };
        let fs = trusted_tree().with(
            SHARED,
            with_rules(dir(SYSTEM_SID), vec![inherited, inherit_only]),
        );
        assert!(violations(&fs).is_empty());
    }

    #[test]
    fn a_missing_access_control_list_is_rejected() {
        let mut open = file(ADMINISTRATORS_SID);
        open.everyone_allowed = true;
        let fs = trusted_tree().with(PLANTED, open);
        assert!(violations(&fs)[0].contains("can be modified by Everyone"));
    }

    #[test]
    fn the_permissions_of_the_parent_are_not_checked() {
        let fs = trusted_tree().with(
            PARENT,
            with_rules(dir(SYSTEM_SID), vec![rule(USERS_GROUP, 0x1f_01ff)]),
        );
        assert!(violations(&fs).is_empty());
    }

    #[test]
    fn links_are_rejected_and_never_followed() {
        let fs = trusted_tree()
            .with(SHARED, entry(EntryKind::Link, USER))
            .with_children(SHARED, &[PLANTED]);
        assert_eq!(
            violations(&fs),
            vec![format!(
                "{SHARED} is a link (reparse point), expected a regular file or directory"
            )]
        );
    }

    #[test]
    fn what_cannot_be_inspected_or_listed_is_rejected() {
        let fs = trusted_tree().with_unreadable(PLANTED);
        assert_eq!(
            violations(&fs),
            vec![format!("{PLANTED} cannot be inspected: denied")]
        );

        let fs = trusted_tree().with_unlistable(SHARED);
        assert_eq!(
            violations(&fs),
            vec![format!("{SHARED} cannot be inspected: denied")]
        );
    }

    #[test]
    fn verify_names_the_directory_and_each_offender() {
        let fs = trusted_tree()
            .with(DATA, dir(USER))
            .with(PLANTED, file(USER));
        let err = verify_in(&fs, Path::new(DATA)).unwrap_err().to_string();
        assert!(err.starts_with(&format!("{DATA} is controlled by other users:")));
        assert!(err.contains(&format!(r"- {DATA} is owned by HOST\attacker")));
        assert!(err.contains(&format!(r"- {PLANTED} is owned by HOST\attacker")));
    }

    #[test]
    fn verify_accepts_a_trusted_tree() {
        assert!(verify_in(&trusted_tree(), Path::new(DATA)).is_ok());
    }
}
