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
const DATA_DIR: &str = r"C:\ProgramData\New Relic\newrelic-agent-control";
/// Agent Control writes its logs here, so unlike the pre-seeded `shared-filesystem` entries (that
/// it prunes as undeclared by any agent) it is always present once the service has started.
const LOG_DIR: &str = r"C:\ProgramData\New Relic\newrelic-agent-control\log";
const PLANTED_FILE: &str = r"C:\ProgramData\New Relic\newrelic-agent-control\log\planted.yml";
const PLANTED_AGAIN_FILE: &str =
    r"C:\ProgramData\New Relic\newrelic-agent-control\log\planted-again.yml";

/// Pre-creates, as an ordinary user, the directories the PoC in NR-656749 uses (and a file in one
/// of them), granting Administrators access so that the later installation proceeds normally.
const PRESEED_SCRIPT: &str = r#"
$ErrorActionPreference = 'Stop'
$base = 'C:\ProgramData\New Relic\newrelic-agent-control'
$shared = "$base\shared-filesystem"
New-Item -ItemType Directory -Force -Path "$shared\infra-agent-ohi-configs" | Out-Null
New-Item -ItemType Directory -Force -Path "$shared\infra-agent-ohi-binaries" | Out-Null
Set-Content -Path "$shared\infra-agent-ohi-configs\planted.yml" -Value 'integrations: []'
# `log` is never pruned by Agent Control, so what is planted here is still there to be found.
New-Item -ItemType Directory -Force -Path "$base\log" | Out-Null
Set-Content -Path "$base\log\planted.yml" -Value 'integrations: []'
& icacls "$base" /grant '*S-1-5-32-544:(OI)(CI)F' | Out-Null
"#;

/// Exits 0 only if the ordinary user can still create a file in `__DIR__`.
const WRITE_PROBE_SCRIPT: &str = r#"
$ErrorActionPreference = 'Stop'
try {
    Set-Content -Path '__DIR__\second.yml' -Value 'integrations: []'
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
$ErrorActionPreference = 'Stop'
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
# The shared parent is not restricted (other products live in it) but must not belong to the user.
$parentOwner = (Get-Acl -LiteralPath (Split-Path -Parent $base)).GetOwner($sid).Value
if ($trusted -notcontains $parentOwner -and $parentOwner -ne 'S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464') {
    $offenders += "$(Split-Path -Parent $base) is owned by $parentOwner"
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
    log_diagnostics("after installation");
    assert_locked_down("after installation");
    assert!(
        !path_exists(PLANTED_FILE),
        "a file the unprivileged user planted must be deleted, not adopted"
    );
    assert!(
        path_exists(LOG_DIR),
        "the log directory must still exist, otherwise the assertions above prove little"
    );
    assert!(
        !attacker_can_write_into(DATA_DIR),
        "the unprivileged user must not be able to write into the pre-seeded data directory"
    );

    // The installer fixes the tree, but Agent Control must not rely on it: it also repairs it on
    // startup (e.g. installations done by an older installer, or an upgrade). Re-poison a
    // directory while the service is stopped, as an administrator, and start it again.
    info!("Re-poisoning a directory while Agent Control is stopped");
    stop_service(SERVICE_NAME);
    exec_ps(format!(
        r#"$ErrorActionPreference = 'Stop'
Set-Content -Path '{LOG_DIR}\planted-again.yml' -Value 'integrations: []'
foreach ($path in '{LOG_DIR}', '{LOG_DIR}\planted-again.yml') {{
    & icacls $path /setowner '{ATTACKER}' | Out-Null
    if ($LASTEXITCODE -ne 0) {{ exit 1 }}
}}
& icacls '{LOG_DIR}' /grant '{ATTACKER}:(OI)(CI)F' | Out-Null
if ($LASTEXITCODE -ne 0) {{ exit 1 }}"#
    ))
    .expect("should be able to hand the log directory back to the unprivileged user");
    assert!(
        attacker_can_write_into(LOG_DIR),
        "sanity check: the unprivileged user should control the log directory again"
    );

    restart_service(SERVICE_NAME, STATUS_RUNNING);
    wait_until_healthy(DEFAULT_STATUS_PORT);

    info!("Asserting Agent Control took the directory over on startup");
    assert_locked_down("after restarting Agent Control");
    assert!(
        path_exists(LOG_DIR),
        "the log directory must still exist, otherwise the assertions above prove nothing"
    );
    assert!(
        !path_exists(PLANTED_AGAIN_FILE),
        "a file owned by the unprivileged user must be deleted on startup, not adopted"
    );
    assert!(
        !attacker_can_write_into(LOG_DIR),
        "the unprivileged user must not be able to write into the log directory after a restart"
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

fn attacker_can_write_into(dir: &str) -> bool {
    run_as_attacker(
        "write_probe.ps1",
        &WRITE_PROBE_SCRIPT.replace("__DIR__", dir),
    )
}

/// Logs what is needed to understand a failure: the service state, what Windows recorded about it
/// and the permissions of the data directory (read in backup mode, since an administrator may not
/// be able to list a directory somebody else owns).
fn log_diagnostics(when: &str) {
    let script = r#"
$ErrorActionPreference = 'Continue'
Get-Service -Name 'newrelic-agent-control' | Format-List Name, Status | Out-String
Get-WinEvent -FilterHashtable @{ LogName = 'System'; ProviderName = 'Service Control Manager' } -MaxEvents 8 -ErrorAction SilentlyContinue |
    Format-List TimeCreated, Id, Message | Out-String
Get-WinEvent -FilterHashtable @{ LogName = 'Application' } -MaxEvents 8 -ErrorAction SilentlyContinue |
    Format-List TimeCreated, ProviderName, Message | Out-String
$copy = Join-Path $env:TEMP 'ac-diagnostics'
Remove-Item -Recurse -Force $copy -ErrorAction SilentlyContinue
& robocopy 'C:\ProgramData\New Relic\newrelic-agent-control' $copy /E /B /COPY:DAT /R:0 /W:0 /NFL /NDL /NJH /NJS | Out-Null
Get-ChildItem -LiteralPath $copy -Recurse -Force -Filter '*.log*' -ErrorAction SilentlyContinue |
    ForEach-Object { "--- $($_.FullName)"; Get-Content -LiteralPath $_.FullName -Tail 40 }
# Backup and restore privileges let an administrator read a descriptor whose DACL grants it nothing.
Add-Type -TypeDefinition @"
using System; using System.Runtime.InteropServices;
public static class Priv {
  [StructLayout(LayoutKind.Sequential, Pack = 1)] struct TP { public int Count; public long Luid; public int Attr; }
  [DllImport("advapi32.dll", SetLastError = true)] static extern bool OpenProcessToken(IntPtr p, int a, out IntPtr t);
  [DllImport("advapi32.dll", SetLastError = true, CharSet = CharSet.Unicode)] static extern bool LookupPrivilegeValue(string s, string n, out long l);
  [DllImport("advapi32.dll", SetLastError = true)] static extern bool AdjustTokenPrivileges(IntPtr t, bool d, ref TP n, int len, IntPtr p, IntPtr r);
  [DllImport("kernel32.dll")] static extern IntPtr GetCurrentProcess();
  public static void Enable(string name) {
    IntPtr token; OpenProcessToken(GetCurrentProcess(), 0x28, out token);
    long luid; LookupPrivilegeValue(null, name, out luid);
    TP tp = new TP { Count = 1, Luid = luid, Attr = 2 };
    AdjustTokenPrivileges(token, false, ref tp, 0, IntPtr.Zero, IntPtr.Zero);
  }
}
"@
[Priv]::Enable('SeBackupPrivilege'); [Priv]::Enable('SeRestorePrivilege')
foreach ($path in 'C:\ProgramData\New Relic', 'C:\ProgramData\New Relic\newrelic-agent-control',
                  'C:\ProgramData\New Relic\newrelic-agent-control\log',
                  'C:\ProgramData\New Relic\newrelic-agent-control\shared-filesystem') {
    "--- SDDL of $path"
    try { (Get-Acl -LiteralPath $path).Sddl } catch { "cannot read: $_" }
}
exit 0
"#;
    match exec_ps(script) {
        Ok(out) => info!("Diagnostics {when}:\n{out}"),
        Err(err) => warn!("Could not collect diagnostics {when}: {err}"),
    }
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
