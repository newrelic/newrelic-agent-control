//! NR-656749: directories pre-created by an unprivileged local user must not stay under that
//! user's control after Agent Control is installed or started.
//!
//! Any local user can create folders under `C:\ProgramData` and owns what it creates, including
//! the right to rewrite its permissions at any time. Agent Control later trusts content in those
//! folders as SYSTEM (e.g. the shared folder the infrastructure agent loads integrations from).
use std::time::Duration;

use tracing::{info, warn};

use crate::common::file::{remove_dirs, write};
use crate::common::health::wait_until_healthy;
use crate::common::on_drop::CleanUp;
use crate::common::{InstallationArgs, RecipeData};
use crate::windows::AGENT_CONTROL_DIRS;
use crate::windows::install::{SERVICE_NAME, install_agent_control_from_recipe, tear_down_test};
use crate::windows::powershell::exec_ps;
use crate::windows::scenarios::DEFAULT_STATUS_PORT;
use crate::windows::service::{STATUS_RUNNING, restart_service, stop_service};

const ATTACKER: &str = "ac-e2e-attacker";
// Throwaway account, created on the test machine and removed at the end of the scenario.
const ATTACKER_PASSWORD: &str = "Pr3seed!Attacker-2026";
/// World-readable, so the attacker can run the scripts written here.
const SCRIPTS_DIR: &str = r"C:\Users\Public\ac-e2e-attacker";
const SHARED_CONFIGS_DIR: &str =
    r"C:\ProgramData\New Relic\newrelic-agent-control\shared-filesystem\infra-agent-ohi-configs";

/// Pre-creates, as an ordinary user, the directories the PoC in NR-656749 uses (and a file in one
/// of them), granting Administrators access so that the later installation proceeds normally.
const PRESEED_SCRIPT: &str = r#"
$ErrorActionPreference = 'Stop'
$base = 'C:\ProgramData\New Relic\newrelic-agent-control'
$shared = "$base\shared-filesystem"
New-Item -ItemType Directory -Force -Path "$shared\infra-agent-ohi-configs" | Out-Null
New-Item -ItemType Directory -Force -Path "$shared\infra-agent-ohi-binaries" | Out-Null
Set-Content -Path "$shared\infra-agent-ohi-configs\planted.yml" -Value 'integrations: []'
& icacls "$base" /grant '*S-1-5-32-544:(OI)(CI)F' | Out-Null
"#;

/// Exits 0 only if the ordinary user can still write inside the directory (new file and existing
/// file alike).
const WRITE_PROBE_SCRIPT: &str = r#"
$ErrorActionPreference = 'Stop'
$dir = 'C:\ProgramData\New Relic\newrelic-agent-control\shared-filesystem\infra-agent-ohi-configs'
try {
    Set-Content -Path "$dir\second.yml" -Value 'integrations: []'
    exit 0
} catch {
    exit 1
}
"#;

/// Fails, listing every offender, if anything under the data directory is owned by, or grants
/// access to, a principal other than Administrators or SYSTEM.
const ASSERT_LOCKED_DOWN_SCRIPT: &str = r#"
$trusted = 'S-1-5-32-544', 'S-1-5-18'
$sid = [System.Security.Principal.SecurityIdentifier]
$base = 'C:\ProgramData\New Relic\newrelic-agent-control'
$paths = @($base) + @(Get-ChildItem -LiteralPath $base -Recurse -Force | ForEach-Object { $_.FullName })
$offenders = @()
foreach ($path in $paths) {
    $acl = Get-Acl -LiteralPath $path
    $owner = $acl.GetOwner($sid).Value
    if ($trusted -notcontains $owner) { $offenders += "$path is owned by $owner" }
    foreach ($rule in $acl.GetAccessRules($true, $true, $sid)) {
        if ($rule.AccessControlType -eq 'Allow' -and $trusted -notcontains $rule.IdentityReference.Value) {
            $offenders += "$path grants access to $($rule.IdentityReference.Value)"
        }
    }
}
if ($offenders.Count -gt 0) { $offenders | ForEach-Object { Write-Output $_ }; exit 1 }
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
    assert!(
        exec_ps(ASSERT_LOCKED_DOWN_SCRIPT).is_err(),
        "sanity check: the pre-seeded directories should be controlled by the unprivileged user"
    );

    info!("Installing Agent Control");
    install_agent_control_from_recipe(&recipe_data);

    info!("Asserting the installation took the pre-seeded directories over");
    assert_locked_down("after installation");
    assert!(
        !run_as_attacker("write_probe.ps1", WRITE_PROBE_SCRIPT),
        "the unprivileged user must not be able to write into the pre-seeded directory"
    );

    // The installer fixes the tree, but Agent Control must not rely on it: it also repairs it on
    // startup (e.g. installations done by an older installer, or an upgrade). Re-poison a
    // directory while the service is stopped, as an administrator, and start it again.
    info!("Re-poisoning a directory while Agent Control is stopped");
    stop_service(SERVICE_NAME);
    exec_ps(format!(
        r#"& icacls '{SHARED_CONFIGS_DIR}' /setowner '{ATTACKER}' | Out-Null; if ($LASTEXITCODE -ne 0) {{ exit 1 }}
& icacls '{SHARED_CONFIGS_DIR}' /grant '{ATTACKER}:(OI)(CI)F' | Out-Null; if ($LASTEXITCODE -ne 0) {{ exit 1 }}
Set-Content -Path '{SHARED_CONFIGS_DIR}\planted-again.yml' -Value 'integrations: []'
& icacls '{SHARED_CONFIGS_DIR}\planted-again.yml' /setowner '{ATTACKER}' | Out-Null; if ($LASTEXITCODE -ne 0) {{ exit 1 }}"#
    ))
    .expect("should be able to hand the directory back to the unprivileged user");

    restart_service(SERVICE_NAME, STATUS_RUNNING);
    wait_until_healthy(DEFAULT_STATUS_PORT);

    info!("Asserting Agent Control took the directory over on startup");
    assert_locked_down("after restarting Agent Control");
    assert!(
        !run_as_attacker("write_probe.ps1", WRITE_PROBE_SCRIPT),
        "the unprivileged user must not be able to write into the directory after a restart"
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

/// Waits for the service to settle (it creates files while starting) and asserts nothing under
/// the data directory is controlled by anyone but Administrators and SYSTEM.
fn assert_locked_down(when: &str) {
    crate::common::test::retry_panic(
        6,
        Duration::from_secs(5),
        format!("data directory locked down {when}"),
        || exec_ps(ASSERT_LOCKED_DOWN_SCRIPT).map(|_| ()),
    );
}
