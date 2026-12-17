//! Implementation of the `repair-permissions` command for the on-host cli.
//!
//! Agent Control versions 1.18.0 to 1.20.0 could leave files under its managed directories with
//! permissions it can no longer use (an empty DACL that denies everyone, including SYSTEM). Newer
//! versions no longer create such entries, so this command exists only to recover hosts that were
//! broken by an affected version. It re-stamps the entries that do not grant the access Agent
//! Control needs and leaves healthy ones untouched.
use crate::{
    agent_control::defaults::{AGENT_CONTROL_DATA_DIR, AGENT_CONTROL_LOCAL_DATA_DIR},
    cli::common::error::CliError,
    utils::is_elevated::is_elevated,
};
use fs::win_permissions::ensure_managed_permissions;
use std::path::PathBuf;

/// Repairs the permissions of the directories managed by Agent Control.
#[derive(Debug, clap::Parser)]
pub struct Args {
    /// Directory to repair, together with everything beneath it. Can be repeated. Defaults to the
    /// Agent Control local and remote data directories.
    #[arg(long = "path")]
    paths: Vec<PathBuf>,
}

impl Args {
    fn roots(self) -> Vec<PathBuf> {
        if self.paths.is_empty() {
            vec![
                PathBuf::from(AGENT_CONTROL_DATA_DIR),
                PathBuf::from(AGENT_CONTROL_LOCAL_DATA_DIR),
            ]
        } else {
            self.paths
        }
    }
}

/// Repairs the managed permissions, failing if the command is not elevated or if any entry could
/// not be repaired. The caller must stop the Agent Control service first so no file is in use
/// while it is rewritten.
pub fn repair(args: Args) -> Result<(), CliError> {
    if !is_elevated().map_err(|err| CliError::Precondition(err.to_string()))? {
        return Err(CliError::Precondition(
            "the command must run with elevated permissions".to_string(),
        ));
    }

    let roots = args.roots();
    let report = ensure_managed_permissions(roots.iter().map(PathBuf::as_path));
    report.log();
    if report.has_failed() {
        return Err(CliError::Command(
            "some permissions could not be repaired".to_string(),
        ));
    }
    Ok(())
}
