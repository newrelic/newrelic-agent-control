//! Detection of how the `systemd` unit that runs Agent Control is configured.
//!
//! Sub-agents can outlive Agent Control only if `systemd` does not kill them when it stops. The
//! unit needs `KillMode=process`, and `Delegate=yes` so the cgroups of the sub-agents can be managed.

use std::path::Path;
use std::process::Command;

const UNIT_NAME: &str = "newrelic-agent-control";
// The directory `systemd` creates at boot, which is how `sd_booted(3)` tells it is running.
const SYSTEMD_RUNTIME_DIR: &str = "/run/systemd/system";

/// What the loaded `systemd` unit of Agent Control does with the sub-agents when it stops.
#[derive(Debug, PartialEq, Eq)]
pub enum UnitConfiguration {
    /// `KillMode=process` and `Delegate=yes`, sub-agents survive it, so a later run can adopt them.
    ProcessAdoption,
    /// `KillMode=mixed`, `systemd` kills the sub-agents when the unit stops.
    ProcessKill,
}

/// The configuration of the unit could not be read, or it has settings that do not tell what
/// `systemd` does with the sub-agents.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct UnitConfigurationError(String);

/// Whether `systemd` is the init system of the host, the only place a unit can be checked.
pub fn is_systemd_running() -> bool {
    Path::new(SYSTEMD_RUNTIME_DIR).is_dir()
}

/// Reads the settings of the Agent Control unit, see [detect_unit_configuration_of].
pub fn detect_unit_configuration() -> Result<UnitConfiguration, UnitConfigurationError> {
    detect_unit_configuration_of(UNIT_NAME)
}

/// Reads the settings of a unit as `systemd` has them loaded, which is not necessarily what is on
/// disk until the unit files are reloaded.
pub fn detect_unit_configuration_of(
    unit_name: &str,
) -> Result<UnitConfiguration, UnitConfigurationError> {
    let output = Command::new("systemctl")
        .args([
            "show",
            unit_name,
            "--property=KillMode",
            "--property=Delegate",
        ])
        .output();
    match output {
        Ok(output) if output.status.success() => {
            parse_unit_configuration(&String::from_utf8_lossy(&output.stdout))
        }
        Ok(output) => Err(UnitConfigurationError(format!(
            "systemctl show failed with {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        ))),
        Err(err) => Err(UnitConfigurationError(format!(
            "running systemctl show: {err}"
        ))),
    }
}

/// Interprets the `Property=value` lines of `systemctl show`.
pub fn parse_unit_configuration(output: &str) -> Result<UnitConfiguration, UnitConfigurationError> {
    let value_of = |property: &str| {
        output
            .lines()
            .find_map(|line| line.strip_prefix(property)?.strip_prefix('='))
            .map(str::trim)
    };
    match (value_of("KillMode"), value_of("Delegate")) {
        (Some("process"), Some("yes")) => Ok(UnitConfiguration::ProcessAdoption),
        (Some("mixed"), _) => Ok(UnitConfiguration::ProcessKill),
        (kill_mode, delegate) => Err(UnitConfigurationError(format!(
            "unexpected settings, found KillMode={} and Delegate={}",
            kill_mode.unwrap_or("<missing>"),
            delegate.unwrap_or("<missing>")
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;

    #[rstest]
    #[case::kill_mode_first("KillMode=process\nDelegate=yes\n")]
    #[case::delegate_first("Delegate=yes\nKillMode=process\n")]
    fn test_process_adoption_unit(#[case] output: &str) {
        assert_eq!(
            parse_unit_configuration(output),
            Ok(UnitConfiguration::ProcessAdoption)
        );
    }

    #[rstest]
    #[case::packaged_unit("KillMode=mixed\nDelegate=no\n")]
    #[case::mixed_with_delegate("KillMode=mixed\nDelegate=yes\n")]
    #[case::mixed_without_delegate("KillMode=mixed\n")]
    fn test_process_kill_unit(#[case] output: &str) {
        assert_eq!(
            parse_unit_configuration(output),
            Ok(UnitConfiguration::ProcessKill)
        );
    }

    #[rstest]
    #[case::process_without_delegate("KillMode=process\nDelegate=no\n", "process", "no")]
    #[case::default_kill_mode("KillMode=control-group\nDelegate=no\n", "control-group", "no")]
    #[case::none("KillMode=none\nDelegate=yes\n", "none", "yes")]
    #[case::missing_delegate("KillMode=process\n", "process", "<missing>")]
    #[case::missing_kill_mode("Delegate=yes\n", "<missing>", "yes")]
    #[case::empty_output("", "<missing>", "<missing>")]
    fn test_unexpected_settings(
        #[case] output: &str,
        #[case] kill_mode: &str,
        #[case] delegate: &str,
    ) {
        assert_eq!(
            parse_unit_configuration(output),
            Err(UnitConfigurationError(format!(
                "unexpected settings, found KillMode={kill_mode} and Delegate={delegate}"
            )))
        );
    }
}
