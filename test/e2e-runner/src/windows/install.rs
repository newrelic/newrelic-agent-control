use std::{path::PathBuf, process::Command, time::Duration};

use tempfile::tempdir;
use tracing::{debug, info, warn};

use crate::common::RecipeData;
use crate::common::exec::exec_cmd;
use crate::common::file::write;
use crate::common::logs::show_logs;
use crate::common::test::TestResult;
use crate::windows::DEFAULT_LOG_PATH;
use crate::{common::test::retry, windows::powershell::exec_ps};

pub const SERVICE_NAME: &str = "newrelic-agent-control";
pub const UNINSTALL_SCRIPT: &str =
    r"C:\Program Files\New Relic\newrelic-agent-control\uninstall.ps1";

/// Installs Agent Control using the recipe as configured in the provided [RecipeData].
pub fn install_agent_control_from_recipe(data: &RecipeData) {
    let output = try_install_agent_control_from_recipe(data, 3)
        .unwrap_or_else(|err| panic!("failure executing recipe after retries: {err}"));
    info!("Output:\n{output}");
}

/// Like [install_agent_control_from_recipe], but returns the installation error after `attempts`
/// tries instead of panicking, for scenarios where the installation is expected to be rejected.
pub fn try_install_agent_control_from_recipe(
    data: &RecipeData,
    attempts: i64,
) -> TestResult<String> {
    info!("Installing Agent Control from recipe");

    // Obtain recipes repository
    let recipes_dir = tempdir().expect("failure creating temp dir");
    let recipes_dir_path = recipes_dir.path().display();
    let recipes_repo = data.args.recipes_repo.clone();
    let recipes_branch = data.args.recipes_repo_branch.clone();
    let git_command = format!(
        r"git clone {recipes_repo} --single-branch --branch {recipes_branch} {recipes_dir_path}"
    );
    info!(%recipes_repo, %recipes_branch, "Checking out recipes repo");
    debug!("Running command: \n{git_command}");
    let _ = exec_ps(&git_command)
        .unwrap_or_else(|err| panic!("could not checkout recipes repository: {err}"));

    install_newrelic_cli();

    // By default, the windows recipe will download the zip file from https://download.newrelic.com and put it
    // in "$env:TEMP\newrelic-agent-control-{version}.zip". If the zip file already exists, the recipe will skip the
    // download. We can take advantage of this behavior by placing our zip file in the expected location.
    // That way we avoid trying to download the artifact from the wrong place.
    if let Some(path) = &data.args.artifacts_package_dir {
        info!(
            "Using local artifacts package directory: {}",
            path.display()
        );

        let zip_name = PathBuf::from(path).join(format!(
            "newrelic-agent-control_{}_windows_amd64.zip",
            data.args.agent_control_version
        ));
        let extract_path = format!(
            "$env:TEMP/newrelic-agent-control-{}.zip",
            data.args.agent_control_version
        );

        let copy_zip_command = format!("cp {} {}", zip_name.display(), extract_path);
        info!("Copying zip file");
        debug!("Running command: \n{copy_zip_command}");
        let _ =
            exec_ps(&copy_zip_command).unwrap_or_else(|err| panic!("could not copy zip: {err}"));
    }

    // Install agent control through recipe
    // We need to use 2>&1 to redirect stderr to stdout for debugging.
    // Otherwise, newrelic cli won't show any error messages.
    let install_command = format!(
        r#"
$env:NEW_RELIC_CLI_SKIP_CORE='1'; `
$env:NEW_RELIC_LICENSE_KEY='{}'; `
$env:NEW_RELIC_API_KEY='{}'; `
$env:NEW_RELIC_ACCOUNT_ID='{}'; `
$env:NEW_RELIC_AUTH_PROVISIONED_CLIENT_ID='{}'; `
$env:NEW_RELIC_AUTH_PRIVATE_KEY_PATH='{}'; `
$env:NEW_RELIC_AGENT_VERSION='{}'; `
$env:NEW_RELIC_REGION='{}'; `
$env:NR_CLI_FLEET_ID='{}'; `
$env:NEW_RELIC_AGENT_CONTROL_FLEET_ENABLED='{}'; `
$env:NEW_RELIC_AGENT_CONTROL='true'; `
$env:NEW_RELIC_AGENT_CONTROL_PROXY_URL='{}'; `
$env:HTTPS_PROXY='{}'; `
$env:NEW_RELIC_AGENT_CONTROL_SKIP_BINARY_SIGNATURE_VALIDATION='true'; `
& "C:\Program Files\New Relic\New Relic CLI\newrelic.exe" install `
--localRecipes {} `
-n {}
"#,
        data.args.nr_license_key,
        data.args.nr_api_key,
        data.args.nr_account_id,
        data.args.system_identity_client_id,
        data.args.agent_control_private_key,
        data.args.agent_control_version,
        data.args.nr_region,
        data.fleet_id,
        data.fleet_enabled,
        data.proxy_url,
        data.proxy_url,
        recipes_dir_path,
        data.recipe_list,
    );

    try_run_newrelic_install(install_command, attempts)
}

pub fn install_latest_agent_control(data: &RecipeData) {
    install_newrelic_cli();

    let install_command = format!(
        r#"
$env:NEW_RELIC_CLI_SKIP_CORE='1'; `
$env:NEW_RELIC_LICENSE_KEY='{}'; `
$env:NEW_RELIC_API_KEY='{}'; `
$env:NEW_RELIC_ACCOUNT_ID='{}'; `
$env:NEW_RELIC_AUTH_PROVISIONED_CLIENT_ID='{}'; `
$env:NEW_RELIC_AUTH_PRIVATE_KEY_PATH='{}'; `
$env:NEW_RELIC_REGION='{}'; `
$env:NR_CLI_FLEET_ID='{}'; `
$env:NEW_RELIC_AGENT_CONTROL_FLEET_ENABLED='{}'; `
$env:NEW_RELIC_AGENT_CONTROL='true'; `
& "C:\Program Files\New Relic\New Relic CLI\newrelic.exe" install `
-n {}
"#,
        data.args.nr_license_key,
        data.args.nr_api_key,
        data.args.nr_account_id,
        data.args.system_identity_client_id,
        data.args.agent_control_private_key,
        data.args.nr_region,
        data.fleet_id,
        data.fleet_enabled,
        data.recipe_list,
    );

    let output = try_run_newrelic_install(install_command, 3)
        .unwrap_or_else(|err| panic!("failure executing recipe after retries: {err}"));
    info!("Output:\n{output}");
}

fn install_newrelic_cli() {
    let command = r#"
(New-Object System.Net.WebClient).DownloadFile("https://github.com/newrelic/newrelic-cli/releases/latest/download/NewRelicCLIInstaller.msi", "$env:TEMP\NewRelicCLIInstaller.msi"); `
msiexec.exe /qn /i "$env:TEMP\NewRelicCLIInstaller.msi" | Out-Null;
"#;
    info!("Installing newrelic cli");
    debug!("Running command: \n{command}");
    let _ = exec_ps(command).unwrap_or_else(|err| panic!("could not install New Relic CLI: {err}"));
}

// Create a temporary .ps1 file for the installation command
//
// There's an option that allows running commands directly. That is "-Command". The
// issue with that is that "-ExecutionPolicy" won't bypass all the checks. It seems
// to only work properly using a ps1 script. We are forced to create a temporary script file.
fn try_run_newrelic_install(install_command: String, attempts: i64) -> TestResult<String> {
    info!("Creating install script");
    info!("Install script content: \n{install_command}");
    let script_dir = tempdir().expect("failed to create temp dir for script");
    let script_path = script_dir.path().join("install_command.ps1");
    write(&script_path, &install_command);

    info!("Executing install script to install Agent Control through the recipe");
    retry(
        attempts,
        Duration::from_secs(30),
        "recipe installation",
        || {
            let mut cmd = Command::new("powershell.exe");
            let cmd = cmd
                .current_dir(script_dir.path())
                .arg("-ExecutionPolicy")
                .arg("Bypass")
                .arg("-File")
                .arg(&script_path);

            exec_cmd(cmd)
        },
    )
}

pub fn tear_down_test() {
    let _ = show_logs(DEFAULT_LOG_PATH).inspect_err(|e| warn!("Fail to show logs: {}", e));
    let _ = exec_ps(format!("& '{UNINSTALL_SCRIPT}'"))
        .inspect_err(|err| warn!("Failed to run uninstall script: {}", err));
}
