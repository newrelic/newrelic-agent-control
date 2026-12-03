//! NR-656749: the installer must refuse to adopt directories pre-created by an unprivileged local
//! user, and must keep working over the directories a previous installation created itself.
//!
//! Any local user can create folders under `C:\ProgramData` and owns what it creates, including
//! the right to rewrite its permissions at any time. Agent Control later trusts content in those
//! folders as SYSTEM (e.g. the shared folder the infrastructure agent loads integrations from).
use tracing::{info, warn};

use crate::common::file::{remove_dirs, write};
use crate::common::health::wait_until_healthy;
use crate::common::on_drop::CleanUp;
use crate::common::test::TestResult;
use crate::common::{InstallationArgs, RecipeData};
use crate::windows::AGENT_CONTROL_DIRS;
use crate::windows::install::{
    SERVICE_NAME, install_agent_control_from_recipe, tear_down_test,
    try_install_agent_control_from_recipe,
};
use crate::windows::powershell::exec_ps;
use crate::windows::scenarios::DEFAULT_STATUS_PORT;
use crate::windows::service::{STATUS_RUNNING, check_service_status};

const ATTACKER: &str = "ac-e2e-attacker";
// Throwaway account, created on the test machine and removed at the end of the scenario.
const ATTACKER_PASSWORD: &str = "Pr3seed!Attacker-2026";
/// World-readable, so the attacker can run the scripts written here.
const SCRIPTS_DIR: &str = r"C:\Users\Public\ac-e2e-attacker";
const DATA_DIR: &str = r"C:\ProgramData\New Relic\newrelic-agent-control";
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

/// What the installer tells the administrator to do: take the directory back (here, by deleting
/// it, which is what removes whatever the other user planted in it). `takeown /a` hands the
/// ownership to the Administrators group instead of the invoking account.
const REMEDIATE_SCRIPT: &str = r#"
$ErrorActionPreference = 'Stop'
$base = 'C:\ProgramData\New Relic\newrelic-agent-control'
# The shared parent is only taken over, other products live in it.
& takeown /a /f 'C:\ProgramData\New Relic' | Out-Null
if ($LASTEXITCODE -ne 0) { exit 1 }
& takeown /a /f $base /r /d y | Out-Null
if ($LASTEXITCODE -ne 0) { exit 1 }
& icacls $base /grant '*S-1-5-32-544:(OI)(CI)F' /t /c | Out-Null
Remove-Item -LiteralPath $base -Recurse -Force
"#;

/// Fails, listing the offenders, unless Administrators, SYSTEM or TrustedInstaller own the data
/// directory, its shared parent and everything in between.
const ASSERT_TRUSTED_OWNERS_SCRIPT: &str = r#"
$trusted = 'S-1-5-32-544', 'S-1-5-18', 'S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464'
$sid = [System.Security.Principal.SecurityIdentifier]
$ErrorActionPreference = 'Stop'
$base = 'C:\ProgramData\New Relic\newrelic-agent-control'
$paths = @((Split-Path -Parent $base), $base) + @(Get-ChildItem -LiteralPath $base -Recurse -Force | ForEach-Object { $_.FullName })
$offenders = @()
foreach ($path in $paths) {
    $owner = (Get-Acl -LiteralPath $path).GetOwner($sid).Value
    if ($trusted -notcontains $owner) { $offenders += "$path is owned by $owner" }
}
if ($offenders.Count -gt 0) { $offenders | ForEach-Object { Write-Output $_ }; exit 1 }
"#;

fn clean_up() {
    tear_down_test();
    let _ = exec_ps(format!(
        "Remove-LocalUser -Name '{ATTACKER}' -ErrorAction SilentlyContinue"
    ))
    .inspect_err(|err| warn!("Failed to remove the attacker user: {err}"));
    let _ = remove_dirs(&[SCRIPTS_DIR])
        .inspect_err(|err| warn!("Failed to remove the attacker scripts: {err}"));
    let _ = remove_dirs(AGENT_CONTROL_DIRS)
        .inspect_err(|err| warn!("Failed to remove Agent Control directories: {err}"));
}

/// Creates the unprivileged user, pre-seeds the directories as it and checks it owns them.
fn preseed_as_attacker() {
    info!("Creating the unprivileged user and its scripts");
    create_attacker();

    info!("Pre-seeding the directories as the unprivileged user, before installation");
    assert!(
        run_as_attacker("preseed.ps1", PRESEED_SCRIPT).is_ok(),
        "the unprivileged user should be able to pre-create the directories"
    );
    assert!(
        preseeded_paths_owned_by_attacker().is_ok(),
        "sanity check: the pre-seeded directories should be owned by the unprivileged user"
    );
}

/// Installs once and asserts the installer rejects it because of the pre-seeded directories.
fn assert_installation_rejected(recipe_data: &RecipeData) {
    info!("Installing Agent Control, which must be rejected");
    // The New Relic CLI exits with 0 even when the installation step fails, so the rejection is
    // found in what the installer printed, not in the exit code.
    let output = match try_install_agent_control_from_recipe(recipe_data, 1) {
        Ok(output) => output,
        Err(error) => error.to_string(),
    };
    info!("Installer output:\n{output}");
    // A failure for any other reason (network, recipe...) must not pass for the right one.
    assert!(
        output.contains("Refusing to install"),
        "the installation must be rejected by the ownership check: {output}"
    );
    assert!(
        output.contains(&format!("{DATA_DIR} is owned by")) && output.contains(ATTACKER),
        "the installer must name the pre-seeded directory and its owner: {output}"
    );
    assert!(
        service_exists().is_err(),
        "no service must be registered by a rejected installation"
    );
}

/// Asserts the service is running and healthy and only trusted principals own the data directory.
fn assert_installed_and_trusted(when: &str) {
    info!("Asserting Agent Control is running and owns its directories {when}");
    check_service_status(SERVICE_NAME, STATUS_RUNNING)
        .unwrap_or_else(|err| panic!("the service should be running {when}: {err}"));
    wait_until_healthy(DEFAULT_STATUS_PORT);
    let owners = exec_ps(ASSERT_TRUSTED_OWNERS_SCRIPT);
    assert!(
        owners.is_ok(),
        "only Administrators and SYSTEM should own the data directory {when}: {owners:?}"
    );
}

pub fn test_preseeded_directories(args: InstallationArgs) {
    let recipe_data = RecipeData {
        args,
        ..Default::default()
    };

    let _clean_up = CleanUp::new(clean_up);

    preseed_as_attacker();
    assert_installation_rejected(&recipe_data);

    assert!(
        path_exists(PLANTED_FILE).is_ok(),
        "a rejected installation must leave the pre-seeded content as it found it"
    );
    info!("Pre-seeded directories scenario passed");
}

/// The rejection is actionable: after the administrator takes the directory back, as the installer
/// asks, the same installation goes through.
pub fn test_preseeded_directories_remediated(args: InstallationArgs) {
    let recipe_data = RecipeData {
        args,
        ..Default::default()
    };
    let _clean_up = CleanUp::new(clean_up);

    preseed_as_attacker();
    assert_installation_rejected(&recipe_data);

    info!("Taking the directories back as an administrator");
    exec_ps(REMEDIATE_SCRIPT)
        .expect("the administrator should be able to take the directories back");

    info!("Installing Agent Control again");
    install_agent_control_from_recipe(&recipe_data);

    assert_installed_and_trusted("after remediating the pre-seeded directories");
    assert!(
        path_exists(PLANTED_FILE).is_err(),
        "what the unprivileged user planted must not survive the remediation"
    );
    info!("Remediated pre-seeded directories scenario passed");
}

/// The check must not get in the way of legitimate reinstallations and manual updates: the second
/// run of the installer finds the directories the first one created.
pub fn test_reinstall_over_own_directories(args: InstallationArgs) {
    let recipe_data = RecipeData {
        args,
        ..Default::default()
    };
    let _clean_up = CleanUp::new(|| {
        tear_down_test();
        let _ = remove_dirs(AGENT_CONTROL_DIRS)
            .inspect_err(|err| warn!("Failed to remove Agent Control directories: {err}"));
    });

    info!("Installing Agent Control (first install)");
    install_agent_control_from_recipe(&recipe_data);
    assert_installed_and_trusted("after the first installation");

    info!("Installing Agent Control again, without uninstalling it");
    install_agent_control_from_recipe(&recipe_data);
    assert_installed_and_trusted("after installing it over itself");
    info!("Reinstall over its own directories scenario passed");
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

/// Runs `script` as the unprivileged user; fails if it exits with a non-zero code.
fn run_as_attacker(name: &str, script: &str) -> TestResult<String> {
    let path = format!(r"{SCRIPTS_DIR}\{name}");
    write(&path, script);
    exec_ps(format!(
        r#"$credential = New-Object System.Management.Automation.PSCredential('{ATTACKER}', (ConvertTo-SecureString '{ATTACKER_PASSWORD}' -AsPlainText -Force))
$process = Start-Process powershell.exe -Credential $credential -LoadUserProfile -WorkingDirectory 'C:\Windows\Temp' `
  -ArgumentList '-NoProfile', '-NonInteractive', '-ExecutionPolicy', 'Bypass', '-File', '{path}' -Wait -PassThru -WindowStyle Hidden
exit $process.ExitCode"#
    ))
}

/// Fails unless `path` exists.
fn path_exists(path: &str) -> TestResult<String> {
    exec_ps(format!(
        "if (Test-Path -LiteralPath '{path}') {{ exit 0 }} else {{ exit 1 }}"
    ))
}

/// Fails unless the Agent Control service is registered.
fn service_exists() -> TestResult<String> {
    exec_ps(format!(
        "if (Get-Service -Name '{SERVICE_NAME}' -ErrorAction SilentlyContinue) {{ exit 0 }} else {{ exit 1 }}"
    ))
}

/// Fails, listing the offenders, unless every directory and file pre-seeded by the unprivileged
/// user is owned by it.
fn preseeded_paths_owned_by_attacker() -> TestResult<String> {
    exec_ps(format!(
        r#"$ErrorActionPreference = 'Stop'
$base = '{DATA_DIR}'
$paths = $base, "$base\shared-filesystem", "$base\shared-filesystem\infra-agent-ohi-configs",
    "$base\shared-filesystem\infra-agent-ohi-binaries", '{PLANTED_FILE}'
$offenders = @()
foreach ($path in $paths) {{
    $owner = (Get-Acl -LiteralPath $path).GetOwner([System.Security.Principal.NTAccount]).Value
    if ($owner -notlike '*\{ATTACKER}') {{ $offenders += "$path is owned by $owner" }}
}}
if ($offenders.Count -gt 0) {{ $offenders | ForEach-Object {{ Write-Output $_ }}; exit 1 }}"#
    ))
}
