//! Detection of the `systemd` unit configuration against the real `systemd`.
//!
//! The tests are ignored by default because they need root and a host booted with `systemd`. They
//! load throwaway units, under names of their own, from `/run/systemd/system`: the
//! `newrelic-agent-control` unit of the host is never touched.

use newrelic_agent_control::on_host::systemd_unit::{
    UnitConfiguration, detect_unit_configuration_of,
};
use std::fs;
use std::path::PathBuf;
use std::process::Command;

const SYSTEMD_UNITS_DIR: &str = "/run/systemd/system";

/// A loaded unit that is never started. It is removed, and `systemd` reloaded, when dropped.
struct TestUnit {
    name: String,
}

impl TestUnit {
    fn load_packaged() -> Self {
        let unit = Self {
            name: format!("nr-ac-test-unit-{}", std::process::id()),
        };
        fs::write(
            unit.path(),
            "[Service]\nExecStart=/bin/true\nKillMode=mixed\n",
        )
        .unwrap();
        daemon_reload();
        unit
    }

    /// Writes the drop-in `systemctl edit` would create, without loading it.
    fn write_process_adoption_drop_in(&self) {
        let dir = PathBuf::from(format!("{}.d", self.path().display()));
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("process-adoption.conf"),
            "[Service]\nKillMode=process\nDelegate=yes\n",
        )
        .unwrap();
    }

    fn path(&self) -> PathBuf {
        PathBuf::from(SYSTEMD_UNITS_DIR).join(format!("{}.service", self.name))
    }
}

impl Drop for TestUnit {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(format!("{}.d", self.path().display()));
        let _ = fs::remove_file(self.path());
        // Cleanup must not panic: it also runs while a failed assertion unwinds.
        let _ = Command::new("systemctl").arg("daemon-reload").status();
    }
}

fn daemon_reload() {
    let status = Command::new("systemctl").arg("daemon-reload").status();
    assert!(status.unwrap().success(), "systemctl daemon-reload failed");
}

#[test]
#[ignore = "requires root and systemd"]
fn test_detect_unit_configuration_follows_the_loaded_unit_as_root() {
    let unit = TestUnit::load_packaged();
    assert_eq!(
        detect_unit_configuration_of(&unit.name),
        Ok(UnitConfiguration::ProcessKill)
    );

    unit.write_process_adoption_drop_in();
    assert_eq!(
        detect_unit_configuration_of(&unit.name),
        Ok(UnitConfiguration::ProcessKill)
    );

    daemon_reload();
    assert_eq!(
        detect_unit_configuration_of(&unit.name),
        Ok(UnitConfiguration::ProcessAdoption)
    );
}

#[test]
#[ignore = "requires root and systemd"]
fn test_detect_unit_configuration_of_unknown_unit_as_root() {
    assert!(detect_unit_configuration_of("nr-ac-test-unit-does-not-exist").is_err());
}
