# PowerShell script to install New Relic Agent Control as a Windows Service
# Run this script with Administrator privileges

param(
    [Parameter(Mandatory=$false)]
    [switch]$ServiceOverwrite = $true,

    # Configuration generation inputs
    [Parameter(Mandatory=$false)]
    [switch]$FleetEnabled = $false,

    [Parameter(Mandatory=$false)]
    [string]$Region = "us",

    [Parameter(Mandatory=$true)]
    [string]$LicenseKey,


    # Fleet-enabled auth and org parameters (used only when -FleetEnabled is set)
    [Parameter(Mandatory=$false)]
    [string]$FleetId,

    [Parameter(Mandatory=$false)]
    [string]$OrganizationId,

    [Parameter(Mandatory=$false)]
    [string]$AuthParentToken,

    [Parameter(Mandatory=$false)]
    [string]$AuthParentClientId,

    [Parameter(Mandatory=$false)]
    [string]$AuthParentClientSecret,

    [Parameter(Mandatory=$false)]
    [string]$AuthPrivateKeyPath,

    [Parameter(Mandatory=$false)]
    [string]$AuthClientId,

    # Proxy configuration (optional)
    [Parameter(Mandatory=$false)]
    [string]$ProxyUrl,

    [Parameter(Mandatory=$false)]
    [string]$ProxyCABundleFile,

    [Parameter(Mandatory=$false)]
    [string]$ProxyCABundleDir,

    [Parameter(Mandatory=$false)]
    [switch]$ProxyIgnoreSystem = $false
)

function Set-RestrictedAcl {
    param (
        [string]$Path
    )
    if ([string]::IsNullOrWhiteSpace($Path)) { return }
    if (-not (Test-Path -Path $Path)) { return }
    # Take the directory over before restricting it: any local user can create a directory under
    # %ProgramData% before installation, and its owner keeps the right to rewrite its permissions
    # no matter what is granted afterwards. So: make Administrators the owner, reset its ACL, then
    # remove inheritance and grant Administrators only.
    #
    # Only the directory itself, deliberately not what is inside it: re-owning (/setowner /T) would
    # make content the previous owner planted look like it was created by Administrators. The
    # inheritable grant below still reaches everything inside, and Agent Control, on its first
    # start, deletes content owned by anybody but Administrators or SYSTEM and takes over the rest.
    #
    # Use SID instead of group name to avoid localization issues. The group name changes
    # based on the configured language.
    # For example, BUILTIN\Administrators (english) vs BUILTIN\Administradores (spanish).
    #
    # S-1-5-32-544 is the well-known SID for BUILTIN\Administrators.
    # Reference: https://learn.microsoft.com/es-es/windows-server/identity/ad-ds/manage/understand-security-identifiers
    #
    # /L acts on a symbolic link itself instead of following it.
    Invoke-AclTool -Path $Path -ToolArgs '/setowner', '*S-1-5-32-544', '/L'
    Invoke-AclTool -Path $Path -ToolArgs '/reset', '/L'
    # Remove inheritance and replace explicit grants with Administrators members only
    # Giving Full Control Access (F) and making it apply to all child objects (OI)(CI)
    Invoke-AclTool -Path $Path -ToolArgs '/inheritance:r'
    Invoke-AclTool -Path $Path -ToolArgs '/grant', '*S-1-5-32-544:(OI)(CI)F'
}

function Protect-SharedParentDir {
    # The directory shared by every New Relic product (e.g. %ProgramData%\New Relic) is not
    # restricted, since other products live in it. If an unprivileged user created it, though, that
    # user could rename our directory away while the service is stopped and put theirs in its
    # place, so it gets the same ownership treatment, but only when its owner is not trusted and
    # never what is inside it.
    param (
        [string]$Path
    )
    if ([string]::IsNullOrWhiteSpace($Path)) { return }
    if (-not (Test-Path -LiteralPath $Path)) { return }
    # SYSTEM, Administrators and TrustedInstaller
    $trusted = 'S-1-5-18', 'S-1-5-32-544', 'S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464'
    try {
        $owner = (Get-Acl -LiteralPath $Path).GetOwner([System.Security.Principal.SecurityIdentifier]).Value
    } catch {
        $owner = $null
    }
    if ($trusted -contains $owner) { return }
    Write-Host "'$Path' is owned by '$owner', not by Administrators or SYSTEM. Taking it over."
    Invoke-AclTool -Path $Path -ToolArgs '/setowner', '*S-1-5-32-544', '/L'
    Invoke-AclTool -Path $Path -ToolArgs '/reset', '/L'
}

function Invoke-AclTool {
    # Fails the installation if icacls does: carrying on would leave a directory that may still be
    # controlled by an unprivileged user.
    param (
        [string]$Path,
        [string[]]$ToolArgs
    )
    & icacls $Path @ToolArgs | Out-Null
    if ($LASTEXITCODE -ne 0) {
        throw "icacls $($ToolArgs -join ' ') failed for '$Path' (exit code $LASTEXITCODE)"
    }
}

function Remove-StandaloneInfraAgent {
    # Removes the standalone infra agent, mirroring what Linux packaging already does via Conflicts/Replaces.
    $infraAgent = Get-ItemProperty -Path @(
        'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\*',
        'HKLM:\SOFTWARE\Wow6432Node\Microsoft\Windows\CurrentVersion\Uninstall\*'
    ) -ErrorAction SilentlyContinue | Where-Object { $_.DisplayName -eq 'New Relic Infrastructure Agent' } | Select-Object -First 1

    if (-not $infraAgent) { return }

    Write-Host "Detected an existing standalone New Relic Infrastructure Agent installation. Removing it to avoid duplicate host reporting; if you still want it, add it as an Agent Control managed sub-agent in your configuration."

    $infraService = Get-Service -Name "newrelic-infra" -ErrorAction SilentlyContinue
    if ($infraService -and $infraService.Status -eq 'Running') {
        Stop-Service -Name "newrelic-infra" -ErrorAction SilentlyContinue | Out-Null
    }
    # Wait for the process to fully exit (graceful shutdown can linger) so msiexec doesn't hit a file lock.
    Get-Process -Name "newrelic-infra" -ErrorAction SilentlyContinue | Wait-Process -Timeout 30 -ErrorAction SilentlyContinue

    $msiProcess = Start-Process -FilePath "msiexec.exe" -ArgumentList @('/x', $infraAgent.PSChildName, '/qn') -Wait -PassThru -ErrorAction SilentlyContinue
    if (-not $msiProcess -or $msiProcess.ExitCode -ne 0) {
        Write-Warning "Failed to remove the standalone New Relic Infrastructure Agent installation. Continuing with Agent Control installation; both agents may report data for this host until it's removed manually."
    }
}

# Check for administrator privileges
$currentPrincipal = New-Object Security.Principal.WindowsPrincipal([Security.Principal.WindowsIdentity]::GetCurrent())
if (-not $currentPrincipal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    Write-Error "Admin permission is required. Please, open a Windows PowerShell session with administrative rights.";
    exit 1
}

Remove-StandaloneInfraAgent

$serviceName = "newrelic-agent-control"
$serviceDisplayName = "New Relic Agent Control"

$acProgramFilesDir = [IO.Path]::Combine($env:ProgramFiles, 'New Relic\newrelic-agent-control')
$acLocalConfigDir = [IO.Path]::Combine($acProgramFilesDir, 'local-data\agent-control')
$acIdentityKeyDir = [IO.Path]::Combine($acProgramFilesDir, 'keys')
$acIdentityKeyPath = [IO.Path]::Combine($acIdentityKeyDir, 'agent-control-identity.key')
$acEnvFilePath = [IO.Path]::Combine($acProgramFilesDir, 'environment_variables.yaml')
$acExecPath = [IO.Path]::Combine($acProgramFilesDir, 'newrelic-agent-control.exe')

# Define marker file path to detect successful previous installations
$installMarkerPath = [IO.Path]::Combine($acProgramFilesDir, '.nr-ac-install')

$acDataDir = [IO.Path]::Combine($env:ProgramData, 'New Relic\newrelic-agent-control')
$acLogsDir = [IO.Path]::Combine($acDataDir, 'log')

# If the service already exists and overwriting is allowed, the service is stopped and removed.
$existingService = Get-Service -Name $serviceName -ErrorAction SilentlyContinue
if ($existingService) {
    if ($ServiceOverwrite -eq $false)
    {
        "service $serviceName already exists. Use flag '-ServiceOverwrite' to update it"
        exit 1
    }
    Write-Host "Service '$serviceName' already exists. Stopping and removing..."
    Stop-Service $serviceName | Out-Null

    $serviceToRemove = Get-WmiObject -Class Win32_Service -Filter "name='$serviceName'"
    if ($serviceToRemove)
    {
        $serviceToRemove.delete() | Out-Null
    }
}

$versionData = (& ".\newrelic-agent-control.exe" version) -replace ',.*$', ''
Write-Host "Installing $versionData"

Write-Host "Creating New Relic Agent Control directories..."

[System.IO.Directory]::CreateDirectory("$acProgramFilesDir") | Out-Null
[System.IO.Directory]::CreateDirectory("$acDataDir") | Out-Null
Set-RestrictedAcl -Path $acProgramFilesDir
Protect-SharedParentDir -Path (Split-Path -Parent $acDataDir)
Set-RestrictedAcl -Path $acDataDir
[System.IO.Directory]::CreateDirectory("$acLogsDir") | Out-Null
[System.IO.Directory]::CreateDirectory("$acLocalConfigDir") | Out-Null

Write-Host "Copying New Relic Agent Control program files..."
Copy-Item -Path ".\newrelic-agent-control.exe" -Destination "$acProgramFilesDir"

# Copy uninstall script if it exists
if (Test-Path ".\uninstall.ps1") {
    Copy-Item -Path ".\uninstall.ps1" -Destination "$acProgramFilesDir\uninstall.ps1"
    Write-Host "Uninstall script copied to $acProgramFilesDir"
}

# Generate configuration based on inputs
$localConfigPath = Join-Path $acLocalConfigDir 'local_config.yaml'

# Common args
$cliArgs = @(
    'generate-config',
    '--output-path', $localConfigPath,
    '--region', $Region,
    '--env-vars-file-path', $acEnvFilePath,
    '--newrelic-license-key', $LicenseKey
)

# Private key path is provided whenever an existing key is to be used.
# If not provided, a new key will be generated and stored in the keys directory.
if ([string]::IsNullOrWhiteSpace($AuthPrivateKeyPath)) {
    [System.IO.Directory]::CreateDirectory($acIdentityKeyDir) | Out-Null
    $AuthPrivateKeyPath = $acIdentityKeyPath
}

if (-not $FleetEnabled) {
    $cliArgs += '--fleet-disabled'
} else {
    if ($FleetId) { $cliArgs += @('--fleet-id', $FleetId) }
    if ($OrganizationId) { $cliArgs += @('--organization-id', $OrganizationId) }
    if ($AuthParentToken) { $cliArgs += @('--auth-parent-token', $AuthParentToken) }
    if ($AuthParentClientId) { $cliArgs += @('--auth-parent-client-id', $AuthParentClientId) }
    if ($AuthParentClientSecret) { $cliArgs += @('--auth-parent-client-secret', $AuthParentClientSecret) }
    if ($AuthPrivateKeyPath) { $cliArgs += @('--auth-private-key-path', $AuthPrivateKeyPath) }
    if ($AuthClientId) { $cliArgs += @('--auth-client-id', $AuthClientId) }
}

# Proxy args (optional)
if ($ProxyUrl) { $cliArgs += @('--proxy-url', $ProxyUrl)}
if ($ProxyCABundleFile) { $cliArgs += @('--proxy-ca-bundle-file', $ProxyCABundleFile) }
if ($ProxyCABundleDir) { $cliArgs += @('--proxy-ca-bundle-dir', $ProxyCABundleDir) }
if ($ProxyIgnoreSystem) { $cliArgs += '--ignore-system-proxy', 'true' }

# Logic to skip configuration generation if previously installed
if (Test-Path $installMarkerPath) {
    Write-Host "Previous installation detected. Skipping configuration generation..."
}
else {
    # This prevents the "invalid path: local key path already exists" error
    # during configuration generation on retries.
    Write-Host "Generating configuration..."
    & ".\newrelic-agent-control-cli.exe" @cliArgs

    if ($LASTEXITCODE -ne 0) {
        Write-Error "Configuration generation failed with exit code $LASTEXITCODE"
        exit $LASTEXITCODE
    }
}


# Install the service
Write-Host "Installing New Relic Agent Control service..."
New-Service -Name $serviceName -DisplayName "$serviceDisplayName" -Description "Manages and monitors New Relic monitoring agents on this system" -BinaryPathName "$acExecPath" -StartupType Automatic | Out-Null
if ($LASTEXITCODE -ne 0) {
    Write-Error "Error creating service $serviceName"
    exit $LASTEXITCODE
}

# Restart on every failure with a 20-second delay.
sc.exe failure $serviceName reset= 0 actions= restart/20000 | Out-Null
# Ensure failure flag is set to enable the configured actions
sc.exe failureflag $serviceName 1 | Out-Null

Start-Service -Name $serviceName | Out-Null
Write-Host "Installation completed!"

# Verify service is running and AC is healthy

# AC has a noop health check for on-host which should return healthy after startup.
$MAX_RETRIES = 5
$INTERVAL_SECONDS = 15
$TRIES = 0

while ($TRIES -lt $MAX_RETRIES) {
    $TRIES++
    Write-Host "Running agent status check attempt $TRIES/$MAX_RETRIES..."

    Try { $statusCheckOutput = Invoke-WebRequest -Uri "http://localhost:51200/status" -UseBasicParsing -ErrorAction SilentlyContinue } Catch { Write-Verbose "Status check request failed; will retry." }
    $statusContent = if ($statusCheckOutput.Content) { $statusCheckOutput.Content } else { "{}" }

    Write-Host "Status check output: $statusContent"

    # Parse JSON for .agent_control.healthy
    $statusJson = $statusContent | ConvertFrom-Json
    $STATUS = $statusJson.agent_control.healthy

    if ($STATUS -eq $true) {
        Write-Host "Agent status check OK."

        # Create marker file to signal successful installation
        New-Item -Path $installMarkerPath -ItemType File -Force | Out-Null

        break
    } elseif ($TRIES -eq $MAX_RETRIES) {
        Write-Host "=== New Relic Agent Control logs ==="
        $acLogFiles = Get-ChildItem -Path "$acLogsDir\agent-control" -Filter "*.newrelic-agent-control.log" -ErrorAction SilentlyContinue | Sort-Object LastWriteTime -Descending
        foreach ($logFile in $acLogFiles) {
            Write-Host "--- $($logFile.FullName) ---"
            Get-Content $logFile.FullName -ErrorAction SilentlyContinue | Write-Host
        }
        Write-Error "New Relic Agent Control verification failed. Visit https://docs.newrelic.com/docs/new-relic-control/agent-control/troubleshooting/#cli-debug for troubleshooting guidance."

        exit 31
    }
    Start-Sleep -Seconds $INTERVAL_SECONDS
}
