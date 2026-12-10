//! Implementation of the `verify-data-dir` command for the on-host cli.
//!
//! Any local user can create folders under `C:\ProgramData` and owns what it creates, including the
//! right to rewrite its permissions at any time. Agent Control trusts the content of its data
//! directory as SYSTEM, so installing over a directory that another user controls would hand that
//! user a way to run code as SYSTEM. This command tells the installer whether the directory can be
//! trusted so it can refuse to adopt it. It never modifies anything.
//!
//! The decision lives in `find_violations`, which works on a [`PermissionInspector`] and a
//! [`DirectoryManager`] so it can be tested without touching the real file system. The module is
//! only built on Windows.
use crate::{cli::common::error::CliError, utils::is_elevated::is_elevated};
use ::windows::Win32::{
    Foundation::{GENERIC_ALL, GENERIC_WRITE},
    Storage::FileSystem::{
        DELETE, FILE_APPEND_DATA, FILE_DELETE_CHILD, FILE_WRITE_ATTRIBUTES, FILE_WRITE_DATA,
        FILE_WRITE_EA, WRITE_DAC, WRITE_OWNER,
    },
};
use fs::{
    directory_manager::{DirectoryManager, DirectoryManagerFs},
    permission_inspector::{Acl, Entry, PermissionInspector, PermissionInspectorFs, Security},
};
use std::{
    io,
    path::{Path, PathBuf},
};

/// String form of the SIDs of `BUILTIN\Administrators` and `NT AUTHORITY\SYSTEM`, the only
/// principals allowed to own, or modify, what Agent Control trusts. Well-known SIDs are the same on
/// every Windows installation and independent of the system language.
const TRUSTED_SIDS: [&str; 2] = ["S-1-5-32-544", "S-1-5-18"];

fn is_trusted(sid: &str) -> bool {
    TRUSTED_SIDS.contains(&sid)
}

/// Access rights that let a principal change an object or its permissions, plus the not yet mapped
/// `GENERIC_WRITE` and `GENERIC_ALL`.
const MODIFY_RIGHTS: u32 = FILE_WRITE_DATA.0
    | FILE_APPEND_DATA.0
    | FILE_WRITE_EA.0
    | FILE_DELETE_CHILD.0
    | FILE_WRITE_ATTRIBUTES.0
    | DELETE.0
    | WRITE_DAC.0
    | WRITE_OWNER.0
    | GENERIC_WRITE.0
    | GENERIC_ALL.0;

/// Why a path cannot be trusted. Accounts are kept as SIDs, which are only named when it is
/// described: the walk does not need their names.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Violation {
    Owner { path: PathBuf, sid: String },
    Writable { path: PathBuf, sid: String },
    NoAcl { path: PathBuf },
    Link { path: PathBuf },
    Unreadable { path: PathBuf, reason: String },
}

impl Violation {
    /// What is wrong, with the accounts it mentions named by `inspector`.
    fn describe(&self, inspector: &impl PermissionInspector) -> String {
        match self {
            Self::Owner { path, sid } => format!(
                "{} is owned by {}, expected Administrators or SYSTEM",
                path.display(),
                inspector.principal_name(sid)
            ),
            Self::Writable { path, sid } => format!(
                "{} can be modified by {}, expected Administrators or SYSTEM only",
                path.display(),
                inspector.principal_name(sid)
            ),
            Self::NoAcl { path } => format!(
                "{} can be modified by Everyone (no access control list), expected Administrators or SYSTEM only",
                path.display()
            ),
            Self::Link { path } => format!(
                "{} is a link (reparse point), expected a regular file or directory",
                path.display()
            ),
            Self::Unreadable { path, reason } => {
                format!("{} cannot be inspected: {reason}", path.display())
            }
        }
    }
}

/// Lists everything that lets a principal other than Administrators or SYSTEM control `data_dir`:
/// its owner, rules allowing it to modify it, links, and anything that cannot be inspected, so that
/// the check fails closed.
///
/// The parent dir is shared with other products, so only its owner is checked, or that it is a
/// link. A data directory that does not exist yet (a fresh installation) has nothing to adopt.
///
/// Every rule of the data directory counts, including the ones it inherits from the shared parent,
/// which nobody else checks: a default `C:\ProgramData` lets any user create files in what is
/// created under it. Below it, inherited rules are skipped because they come from the data
/// directory, which has just been checked in full. An installation made by `install.ps1` has none
/// there, as `Set-RestrictedAcl` removes the inheritance.
///
/// `elevated_user` is the SID of the user running this check, if it is elevated. Owning something
/// is trusted for it too: an elevated user can act as Administrators, and depending on the "System
/// objects" security policy, what it creates is owned by its own account instead of by
/// Administrators, so a reinstall would otherwise reject the directory the installer created.
fn find_violations(
    inspector: &impl PermissionInspector,
    directories: &impl DirectoryManager,
    data_dir: &Path,
    elevated_user: Option<&str>,
) -> Vec<Violation> {
    let mut violations: Vec<Violation> = parent_violation(inspector, data_dir, elevated_user)
        .into_iter()
        .collect();

    // Without a data directory (a fresh installation) there is nothing to adopt.
    if matches!(inspector.entry(data_dir), Err(err) if err.kind() == io::ErrorKind::NotFound) {
        return violations;
    }

    // Explicit worklist instead of recursion: the tree is controlled by the party we do not trust,
    // so a deeply nested one must not be able to overflow the stack of the check. Links are never
    // followed, so the walk cannot loop and needs no record of what it has visited.
    let mut pending = vec![data_dir.to_path_buf()];
    while let Some(path) = pending.pop() {
        let entry = match inspector.entry(&path) {
            Ok(entry) => entry,
            Err(err) => {
                violations.push(unreadable(&path, err));
                continue;
            }
        };
        let entry = if path == data_dir {
            entry
        } else {
            without_inherited_rules(entry)
        };
        let (found, children) = examine(directories, &path, &entry, elevated_user);
        violations.extend(found);
        pending.extend(children);
    }
    violations
}

/// Why the shared parent of the data directory cannot be trusted, if it cannot.
fn parent_violation(
    inspector: &impl PermissionInspector,
    data_dir: &Path,
    elevated_user: Option<&str>,
) -> Option<Violation> {
    let parent = data_dir.parent()?;
    match inspector.entry(parent) {
        Ok(Entry::Link) => Some(link_violation(parent)),
        Ok(Entry::File(security) | Entry::Directory(security)) => {
            owner_violation(parent, &security, elevated_user)
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => None,
        Err(err) => Some(unreadable(parent, err)),
    }
}

/// The rules an entry inherits come from the directory it is in, which has been checked already.
fn without_inherited_rules(mut entry: Entry) -> Entry {
    if let Entry::File(security) | Entry::Directory(security) = &mut entry
        && let Acl::Rules(rules) = &mut security.acl
    {
        rules.retain(|rule| !rule.inherited);
    }
    entry
}

/// Checks a single path, returning its violations and, for a directory, the children to visit.
fn examine(
    directories: &impl DirectoryManager,
    path: &Path,
    entry: &Entry,
    elevated_user: Option<&str>,
) -> (Vec<Violation>, Vec<PathBuf>) {
    let (security, is_directory) = match entry {
        Entry::Link => return (vec![link_violation(path)], Vec::new()),
        Entry::File(security) => (security, false),
        Entry::Directory(security) => (security, true),
    };

    let mut violations: Vec<Violation> = owner_violation(path, security, elevated_user)
        .into_iter()
        .chain(acl_violations(path, security))
        .collect();
    let children = if is_directory {
        directories.list(path).unwrap_or_else(|err| {
            violations.push(unreadable(path, err));
            Vec::new()
        })
    } else {
        Vec::new()
    };
    (violations, children)
}

fn unreadable(path: &Path, err: io::Error) -> Violation {
    Violation::Unreadable {
        path: path.to_path_buf(),
        reason: err.to_string(),
    }
}

fn link_violation(path: &Path) -> Violation {
    Violation::Link {
        path: path.to_path_buf(),
    }
}

fn owner_violation(
    path: &Path,
    security: &Security,
    elevated_user: Option<&str>,
) -> Option<Violation> {
    let trusted = is_trusted(&security.owner) || elevated_user == Some(security.owner.as_str());
    (!trusted).then(|| Violation::Owner {
        path: path.to_path_buf(),
        sid: security.owner.clone(),
    })
}

fn acl_violations(path: &Path, security: &Security) -> Vec<Violation> {
    match &security.acl {
        Acl::Missing => vec![Violation::NoAcl {
            path: path.to_path_buf(),
        }],
        Acl::Rules(rules) => rules
            .iter()
            .filter(|rule| {
                !(rule.inherit_only || is_trusted(&rule.sid) || rule.rights & MODIFY_RIGHTS == 0)
            })
            .map(|rule| Violation::Writable {
                path: path.to_path_buf(),
                sid: rule.sid.clone(),
            })
            .collect(),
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
    verify_in(
        &PermissionInspectorFs,
        &DirectoryManagerFs,
        &args.path,
        elevated_user().as_deref(),
    )
}

/// SID of the user running this command, only if it is elevated. Fails closed: if either cannot be
/// determined nobody is trusted on top of Administrators and SYSTEM.
fn elevated_user() -> Option<String> {
    match is_elevated() {
        Ok(true) => windows_sid::current_user_sid().ok(),
        _ => None,
    }
}

fn verify_in(
    inspector: &impl PermissionInspector,
    directories: &impl DirectoryManager,
    path: &Path,
    elevated_user: Option<&str>,
) -> Result<(), CliError> {
    let violations = find_violations(inspector, directories, path, elevated_user);
    if violations.is_empty() {
        Ok(())
    } else {
        let details = violations
            .into_iter()
            .map(|violation| format!("\n- {}", violation.describe(inspector)))
            .collect::<String>();
        Err(CliError::Validation(format!(
            "{} is controlled by other users:{details}",
            path.display()
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ::windows::Win32::Storage::FileSystem::{
        FILE_ALL_ACCESS, FILE_EXECUTE, FILE_READ_ATTRIBUTES, FILE_READ_DATA, FILE_READ_EA,
        READ_CONTROL, SYNCHRONIZE,
    };
    use fs::permission_inspector::AllowRule;
    use std::collections::HashMap;

    const FULL_ACCESS: u32 = FILE_ALL_ACCESS.0;

    const ADMINISTRATORS_SID: &str = "S-1-5-32-544";
    const SYSTEM_SID: &str = "S-1-5-18";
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

    impl DirectoryManager for FakeFileSystem {
        fn create(&self, _: &Path) -> io::Result<()> {
            unreachable!("the check never modifies anything")
        }

        fn delete(&self, _: &Path) -> io::Result<()> {
            unreachable!("the check never modifies anything")
        }

        fn list(&self, path: &Path) -> io::Result<Vec<PathBuf>> {
            match self.children.get(path) {
                Some(Ok(children)) => Ok(children.clone()),
                Some(Err(err)) => Err(io::Error::new(err.kind(), err.to_string())),
                None => Ok(Vec::new()),
            }
        }
    }

    impl PermissionInspector for FakeFileSystem {
        fn entry(&self, path: &Path) -> io::Result<Entry> {
            match self.entries.get(path) {
                Some(Ok(entry)) => Ok(entry.clone()),
                Some(Err(err)) => Err(io::Error::new(err.kind(), err.to_string())),
                None => Err(io::Error::from(io::ErrorKind::NotFound)),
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

    fn security(owner: &str) -> Security {
        Security {
            owner: owner.to_string(),
            acl: Acl::Rules(Vec::new()),
        }
    }

    fn dir(owner: &str) -> Entry {
        Entry::Directory(security(owner))
    }

    fn file(owner: &str) -> Entry {
        Entry::File(security(owner))
    }

    fn rule(sid: &str, rights: u32) -> AllowRule {
        AllowRule {
            sid: sid.to_string(),
            rights,
            inherited: false,
            inherit_only: false,
        }
    }

    fn modify(mut entry: Entry, change: impl FnOnce(&mut Security)) -> Entry {
        match &mut entry {
            Entry::File(security) | Entry::Directory(security) => change(security),
            Entry::Link => panic!("a link has no security to modify"),
        }
        entry
    }

    fn with_rules(entry: Entry, rules: Vec<AllowRule>) -> Entry {
        modify(entry, |security| security.acl = Acl::Rules(rules))
    }

    fn without_acl(entry: Entry) -> Entry {
        modify(entry, |security| security.acl = Acl::Missing)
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
                        rule(ADMINISTRATORS_SID, FULL_ACCESS),
                        rule(SYSTEM_SID, FULL_ACCESS),
                    ],
                ),
            )
            .with_children(DATA, &[SHARED])
            .with(SHARED, dir(SYSTEM_SID))
            .with_children(SHARED, &[PLANTED])
            .with(PLANTED, file(ADMINISTRATORS_SID))
    }

    fn violations(fs: &FakeFileSystem) -> Vec<String> {
        violations_as(fs, None)
    }

    fn violations_as(fs: &FakeFileSystem, elevated_user: Option<&str>) -> Vec<String> {
        find_violations(fs, fs, Path::new(DATA), elevated_user)
            .iter()
            .map(|violation| violation.describe(fs))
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
            FILE_WRITE_DATA.0,
            FILE_APPEND_DATA.0,
            FILE_WRITE_EA.0,
            FILE_DELETE_CHILD.0,
            FILE_WRITE_ATTRIBUTES.0,
            DELETE.0,
            WRITE_DAC.0,
            WRITE_OWNER.0,
            GENERIC_ALL.0,
            GENERIC_WRITE.0,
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
        let read_and_execute = FILE_READ_DATA.0
            | FILE_READ_EA.0
            | FILE_EXECUTE.0
            | FILE_READ_ATTRIBUTES.0
            | READ_CONTROL.0
            | SYNCHRONIZE.0;
        let fs = trusted_tree().with(
            SHARED,
            with_rules(dir(SYSTEM_SID), vec![rule(USERS_GROUP, read_and_execute)]),
        );
        assert!(violations(&fs).is_empty());
    }

    #[test]
    fn inherited_and_inherit_only_rules_below_the_data_directory_are_ignored() {
        let inherited = AllowRule {
            inherited: true,
            ..rule(USERS_GROUP, FULL_ACCESS)
        };
        let inherit_only = AllowRule {
            inherit_only: true,
            ..rule(USERS_GROUP, FULL_ACCESS)
        };
        let fs = trusted_tree().with(
            SHARED,
            with_rules(dir(SYSTEM_SID), vec![inherited, inherit_only]),
        );
        assert!(violations(&fs).is_empty());
    }

    #[test]
    fn a_rule_the_data_directory_inherits_from_its_parent_is_rejected() {
        // What a default `C:\ProgramData` gives to every folder created under it.
        let inherited = AllowRule {
            inherited: true,
            ..rule(USERS_GROUP, FILE_WRITE_DATA.0 | FILE_APPEND_DATA.0)
        };
        let fs = trusted_tree().with(DATA, with_rules(dir(ADMINISTRATORS_SID), vec![inherited]));
        assert_eq!(
            violations(&fs),
            vec![format!(
                r"{DATA} can be modified by BUILTIN\Users, expected Administrators or SYSTEM only"
            )]
        );
    }

    #[test]
    fn what_the_data_directory_inherits_without_letting_others_modify_it_is_trusted() {
        let read_only = AllowRule {
            inherited: true,
            ..rule(USERS_GROUP, FILE_READ_DATA.0 | FILE_EXECUTE.0)
        };
        let for_children_only = AllowRule {
            inherited: true,
            inherit_only: true,
            ..rule(USERS_GROUP, FULL_ACCESS)
        };
        let fs = trusted_tree().with(
            DATA,
            with_rules(dir(ADMINISTRATORS_SID), vec![read_only, for_children_only]),
        );
        assert!(violations(&fs).is_empty());
    }

    #[test]
    fn a_link_as_the_parent_is_reported_as_a_link() {
        let fs = trusted_tree().with(PARENT, Entry::Link);
        assert_eq!(
            violations(&fs),
            vec![format!(
                "{PARENT} is a link (reparse point), expected a regular file or directory"
            )]
        );
    }

    #[test]
    fn a_link_to_an_ancestor_does_not_make_the_walk_loop() {
        let fs = trusted_tree()
            .with(SHARED, Entry::Link)
            .with_children(SHARED, &[DATA]);
        assert_eq!(violations(&fs).len(), 1);
    }

    #[test]
    fn a_missing_access_control_list_is_rejected() {
        let open = without_acl(file(ADMINISTRATORS_SID));
        let fs = trusted_tree().with(PLANTED, open);
        assert!(violations(&fs)[0].contains("can be modified by Everyone"));
    }

    #[test]
    fn the_permissions_of_the_parent_are_not_checked() {
        let fs = trusted_tree().with(
            PARENT,
            with_rules(dir(SYSTEM_SID), vec![rule(USERS_GROUP, FULL_ACCESS)]),
        );
        assert!(violations(&fs).is_empty());
    }

    #[test]
    fn links_are_rejected_and_never_followed() {
        let fs = trusted_tree()
            .with(SHARED, Entry::Link)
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
    fn a_tree_owned_by_the_elevated_user_is_trusted() {
        // With the "Object Creator" policy, whoever ran the installer owns what it created.
        let fs = trusted_tree()
            .with(DATA, dir(USER))
            .with(SHARED, dir(USER))
            .with(PLANTED, file(USER));
        assert!(violations_as(&fs, Some(USER)).is_empty());
    }

    #[test]
    fn a_parent_owned_by_the_elevated_user_is_trusted() {
        let fs = trusted_tree().with(PARENT, dir(USER));
        assert!(violations_as(&fs, Some(USER)).is_empty());
    }

    #[test]
    fn what_another_user_owns_is_rejected_even_when_elevated() {
        let fs = trusted_tree()
            .with(DATA, dir(USER))
            .with(PLANTED, file(OTHER_USER));
        assert_eq!(
            violations_as(&fs, Some(USER)),
            vec![format!(
                r"{PLANTED} is owned by HOST\other, expected Administrators or SYSTEM"
            )]
        );
    }

    #[test]
    fn the_owner_is_not_trusted_when_the_process_is_not_elevated() {
        let fs = trusted_tree().with(DATA, dir(USER));
        assert_eq!(
            violations(&fs),
            vec![format!(
                r"{DATA} is owned by HOST\attacker, expected Administrators or SYSTEM"
            )]
        );
    }

    #[test]
    fn the_elevated_user_is_not_trusted_to_have_others_modify() {
        let fs = trusted_tree().with(
            SHARED,
            with_rules(dir(USER), vec![rule(USERS_GROUP, FULL_ACCESS)]),
        );
        assert_eq!(
            violations_as(&fs, Some(USER)),
            vec![format!(
                r"{SHARED} can be modified by BUILTIN\Users, expected Administrators or SYSTEM only"
            )]
        );
    }

    #[test]
    fn every_problem_of_a_single_entry_is_reported_owner_first() {
        let fs = trusted_tree().with(
            SHARED,
            with_rules(
                dir(USER),
                vec![
                    rule(USERS_GROUP, FULL_ACCESS),
                    rule(OTHER_USER, FILE_WRITE_DATA.0),
                ],
            ),
        );
        assert_eq!(
            violations(&fs),
            vec![
                format!(r"{SHARED} is owned by HOST\attacker, expected Administrators or SYSTEM"),
                format!(
                    r"{SHARED} can be modified by BUILTIN\Users, expected Administrators or SYSTEM only"
                ),
                format!(
                    r"{SHARED} can be modified by HOST\other, expected Administrators or SYSTEM only"
                ),
            ]
        );
    }

    #[test]
    fn only_the_offending_rules_are_reported() {
        let fs = trusted_tree().with(
            SHARED,
            with_rules(
                dir(SYSTEM_SID),
                vec![
                    rule(ADMINISTRATORS_SID, FULL_ACCESS),
                    rule(USER, FILE_READ_DATA.0),
                    rule(OTHER_USER, FULL_ACCESS),
                ],
            ),
        );
        assert_eq!(
            violations(&fs),
            vec![format!(
                r"{SHARED} can be modified by HOST\other, expected Administrators or SYSTEM only"
            )]
        );
    }

    #[test]
    fn an_unreadable_parent_is_rejected() {
        let fs = trusted_tree().with_unreadable(PARENT);
        assert_eq!(
            violations(&fs),
            vec![format!("{PARENT} cannot be inspected: denied")]
        );
    }

    #[test]
    fn an_unreadable_data_directory_is_rejected_and_not_descended_into() {
        let fs = trusted_tree().with_unreadable(DATA);
        assert_eq!(
            violations(&fs),
            vec![format!("{DATA} cannot be inspected: denied")]
        );
    }

    #[test]
    fn a_link_as_the_data_directory_is_rejected_and_never_followed() {
        let fs = trusted_tree().with(DATA, Entry::Link);
        assert_eq!(
            violations(&fs),
            vec![format!(
                "{DATA} is a link (reparse point), expected a regular file or directory"
            )]
        );
    }

    #[test]
    fn a_child_that_disappears_is_rejected_unlike_a_missing_data_directory() {
        let missing = format!("{SHARED}/vanished.yml");
        let fs = trusted_tree().with_children(SHARED, &[PLANTED, &missing]);
        let found = violations(&fs);
        assert_eq!(found.len(), 1);
        assert!(found[0].starts_with(&format!("{missing} cannot be inspected")));
    }

    #[test]
    fn a_directory_that_cannot_be_listed_still_reports_its_own_problems() {
        let fs = trusted_tree()
            .with(SHARED, dir(USER))
            .with_unlistable(SHARED);
        assert_eq!(
            violations(&fs),
            vec![
                format!(r"{SHARED} is owned by HOST\attacker, expected Administrators or SYSTEM"),
                format!("{SHARED} cannot be inspected: denied"),
            ]
        );
    }

    #[test]
    fn a_very_deep_tree_is_checked_without_overflowing_the_stack() {
        const DEPTH: usize = 100_000;
        let mut fs = trusted_tree();
        let mut parent = PathBuf::from(PLANTED);
        fs.entries
            .insert(parent.clone(), Ok(dir(ADMINISTRATORS_SID)));
        for level in 0..DEPTH {
            let child = PathBuf::from(format!("/deep/{level}"));
            fs.children.insert(parent.clone(), Ok(vec![child.clone()]));
            fs.entries
                .insert(child.clone(), Ok(dir(ADMINISTRATORS_SID)));
            parent = child;
        }
        fs.entries.insert(parent, Ok(dir(USER)));
        let found = violations(&fs);
        assert_eq!(found.len(), 1);
        assert!(found[0].starts_with(&format!("/deep/{} is owned by", DEPTH - 1)));
    }

    #[test]
    fn verify_names_the_directory_and_each_offender() {
        let fs = trusted_tree()
            .with(DATA, dir(USER))
            .with(PLANTED, file(USER));
        let err = verify_in(&fs, &fs, Path::new(DATA), None)
            .unwrap_err()
            .to_string();
        assert!(err.starts_with(&format!("{DATA} is controlled by other users:")));
        assert!(err.contains(&format!(r"- {DATA} is owned by HOST\attacker")));
        assert!(err.contains(&format!(r"- {PLANTED} is owned by HOST\attacker")));
    }

    #[test]
    fn verify_accepts_a_trusted_tree() {
        assert!(verify_in(&trusted_tree(), &trusted_tree(), Path::new(DATA), None).is_ok());
    }
}
