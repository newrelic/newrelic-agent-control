//! NR-656749: the installer must refuse to adopt directories pre-created by an unprivileged local
//! user.
//!
//! Any local user can create folders under `C:\ProgramData` and owns what it creates, including
//! the right to rewrite its permissions at any time. Agent Control later trusts content in those
//! folders as SYSTEM (e.g. the shared folder the infrastructure agent loads integrations from).
use tracing::{info, warn};

use crate::common::file::{remove_dirs, write};
use crate::common::on_drop::CleanUp;
use crate::common::{InstallationArgs, RecipeData};
use crate::windows::AGENT_CONTROL_DIRS;
use crate::windows::install::{
    SERVICE_NAME, tear_down_test, try_install_agent_control_from_recipe,
};
use crate::windows::powershell::exec_ps;

const ATTACKER: &str = "ac-e2e-attacker";
// Throwaway account, created on the test machine and removed at the end of the scenario.
const ATTACKER_PASSWORD: &str = "Pr3seed!Attacker-2026";
/// World-readable, so the attacker can run the scripts written here.
const SCRIPTS_DIR: &str = r"C:\Users\Public\ac-e2e-attacker";
const PLANTED_FILE: &str = r"C:\ProgramData\New Relic\newrelic-agent-control\shared-filesystem\infra-agent-ohi-configs\planted.yml";

/// Pre-creates, as an ordinary user, the directories the PoC in NR-656749 uses (and a file in one
/// of them), granting Administrators access so that the later installation could otherwise proceed
/// normally.
const PRESEED_SCRIPT: &str = r#"
$ErrorActionPreference = 'Stop'
$base = 'C:\ProgramData\New Relic\newrelic-agent-control'
$shared = "$base\shared-filesystem"
New-Item -ItemType Directory -Force -Path "$shared\infra-agent-ohi-configs" | Out-Null
New-Item -ItemType Directory -Force -Path "$shared\infra-agent-ohi-binaries" | Out-Null
Set-Content -Path "$shared\infra-agent-ohi-configs\planted.yml" -Value 'integrations: []'
& icacls "$base" /grant '*S-1-5-32-544:(OI)(CI)F' | Out-Null
"#;

pub fn test_preseeded_directories(args: InstallationArgs) {
    let recipe_data = RecipeData {
        args,
        ..Default::default()
    };

    let _clean_up = CleanUp::new(|| {
        tear_down_test();
        let _ = exec_ps(format!(
            "Remove-LocalUser -Name '{ATTACKER}' -ErrorAction SilentlyContinue"
        ))
        .inspect_err(|err| warn!("Failed to remove the attacker user: {err}"));
        let _ = remove_dirs(&[SCRIPTS_DIR])
            .inspect_err(|err| warn!("Failed to remove the attacker scripts: {err}"));
        let _ = remove_dirs(AGENT_CONTROL_DIRS)
            .inspect_err(|err| warn!("Failed to remove Agent Control directories: {err}"));
    });

    info!("Creating the unprivileged user and its scripts");
    create_attacker();

    info!("Pre-seeding the directories as the unprivileged user, before installation");
    assert!(
        run_as_attacker("preseed.ps1", PRESEED_SCRIPT),
        "the unprivileged user should be able to pre-create the directories"
    );

    info!("Installing Agent Control, which must be rejected");
    let error = try_install_agent_control_from_recipe(&recipe_data, 1)
        .expect_err("the installation must fail when the data directory belongs to another user");
    info!("The installation failed as expected: {error}");

    assert!(
        !service_exists(),
        "no service must be registered by a rejected installation"
    );
    assert!(
        path_exists(PLANTED_FILE),
        "a rejected installation must leave the pre-seeded content as it found it"
    );
    info!("Pre-seeded directories scenario passed");
}

fn create_attacker() {
    std::fs::create_dir_all(SCRIPTS_DIR).expect("should create the attacker scripts directory");
    exec_ps(format!(
        "Remove-LocalUser -Name '{ATTACKER}' -ErrorAction SilentlyContinue; \
         New-LocalUser -Name '{ATTACKER}' \
           -Password (ConvertTo-SecureString '{ATTACKER_PASSWORD}' -AsPlainText -Force) \
           -PasswordNeverExpires | Out-Null"
    ))
    .expect("should create the unprivileged user");
}

/// Runs `script` as the unprivileged user and returns whether it exited with 0.
fn run_as_attacker(name: &str, script: &str) -> bool {
    let path = format!(r"{SCRIPTS_DIR}\{name}");
    write(&path, script);
    exec_ps(format!(
        r#"$credential = New-Object System.Management.Automation.PSCredential('{ATTACKER}', (ConvertTo-SecureString '{ATTACKER_PASSWORD}' -AsPlainText -Force))
$process = Start-Process powershell.exe -Credential $credential -LoadUserProfile -WorkingDirectory 'C:\Windows\Temp' `
  -ArgumentList '-NoProfile', '-NonInteractive', '-ExecutionPolicy', 'Bypass', '-File', '{path}' -Wait -PassThru -WindowStyle Hidden
exit $process.ExitCode"#
    ))
    .is_ok()
}

fn path_exists(path: &str) -> bool {
    exec_ps(format!(
        "if (Test-Path -LiteralPath '{path}') {{ exit 0 }} else {{ exit 1 }}"
    ))
    .is_ok()
}

fn service_exists() -> bool {
    exec_ps(format!(
        "if (Get-Service -Name '{SERVICE_NAME}' -ErrorAction SilentlyContinue) {{ exit 0 }} else {{ exit 1 }}"
    ))
    .is_ok()
}
