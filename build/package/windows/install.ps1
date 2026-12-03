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
    # Remove inheritance and replace explicit grants with Administrators members only
    # Giving Full Control Access (F) and making it apply to all child objects (OI)(CI)
    #
    # Use SID instead of group name to avoid localization issues. The group name changes
    # based on the configured language.
    # For example, BUILTIN\Administrators (english) vs BUILTIN\Administradores (spanish).
    #
    # S-1-5-32-544 is the well-known SID for BUILTIN\Administrators.
    # Reference: https://learn.microsoft.com/es-es/windows-server/identity/ad-ds/manage/understand-security-identifiers
    & icacls $Path /inheritance:r | Out-Null
    & icacls $Path /grant "*S-1-5-32-544:(OI)(CI)F" | Out-Null
}

# Well-known SIDs of the only principals allowed to own what Agent Control trusts, so that no
# other account can rewrite its permissions: BUILTIN\Administrators and NT AUTHORITY\SYSTEM.
# They are the same on every Windows installation and independent of the system language.
# Reference: https://learn.microsoft.com/en-us/windows-server/identity/ad-ds/manage/understand-security-identifiers#well-known-sids
$trustedSids = @(
    'S-1-5-32-544',
    'S-1-5-18'
)

function Get-PrincipalName {
    param (
        [System.Security.Principal.SecurityIdentifier]$Sid
    )
    try {
        return $Sid.Translate([System.Security.Principal.NTAccount]).Value
    } catch {
        return $Sid.Value
    }
}

# Describes how a principal other than the trusted ones controls $Path: by owning it (the owner can
# always rewrite its permissions) or, if $CheckAccessRules is set, by being explicitly allowed to modify it.
# Anything that cannot be inspected is reported too, so that the check fails closed.
function Get-UntrustedControl {
    param (
        [string]$Path,
        [bool]$CheckAccessRules
    )
    $sidType = [System.Security.Principal.SecurityIdentifier]
    try {
        $acl = Get-Acl -LiteralPath $Path -ErrorAction Stop
        $owner = $acl.GetOwner($sidType)
    } catch {
        return @("$Path cannot be inspected: $($_.Exception.Message)")
    }

    $found = @()
    if ($trustedSids -notcontains $owner.Value) {
        $found += "$Path is owned by $(Get-PrincipalName $owner), expected Administrators or SYSTEM"
    }
    if ($CheckAccessRules) {
        $inheritOnly = [System.Security.AccessControl.PropagationFlags]::InheritOnly
        $modifyRights = [System.Security.AccessControl.FileSystemRights]'WriteData, AppendData, WriteExtendedAttributes, WriteAttributes, DeleteSubdirectoriesAndFiles, Delete, ChangePermissions, TakeOwnership'
        foreach ($rule in $acl.GetAccessRules($true, $true, $sidType)) {
            if ($rule.AccessControlType -ne 'Allow') { continue }
            # Inherited rules come from the parent, which is restricted below.
            if ($rule.IsInherited) { continue }
            if (($rule.PropagationFlags -band $inheritOnly) -ne 0) { continue }
            if ($trustedSids -contains $rule.IdentityReference.Value) { continue }
            if ([int]($rule.FileSystemRights -band $modifyRights) -ne 0) {
                $found += "$Path can be modified by $(Get-PrincipalName $rule.IdentityReference), expected Administrators or SYSTEM only"
            }
        }
    }
    return $found
}

# Any local user can create folders under C:\ProgramData and owns what it creates, including the
# right to rewrite its permissions at any time. Agent Control trusts the content of its data
# directory as SYSTEM, so installing over a directory that another user controls would hand that
# user a way to run code as SYSTEM. Refuse to do so instead of adopting it. Nothing is modified.
function Assert-DataDirIsTrusted {
    param (
        [string]$DataDir
    )
    $violations = @()

    # The parent is shared with other products, so only its owner is checked, not its permissions.
    $parent = [System.IO.Path]::GetDirectoryName($DataDir)
    if ([System.IO.Directory]::Exists($parent)) {
        $violations += @(Get-UntrustedControl -Path $parent -CheckAccessRules $false)
    }

    $pending = New-Object System.Collections.Generic.Stack[string]
    if ([System.IO.Directory]::Exists($DataDir) -or [System.IO.File]::Exists($DataDir)) {
        $pending.Push($DataDir)
    }
    while ($pending.Count -gt 0) {
        $path = $pending.Pop()
        try {
            $attributes = [System.IO.File]::GetAttributes($path)
        } catch {
            $violations += "$path cannot be inspected: $($_.Exception.Message)"
            continue
        }
        # Never follow links: what they point to is not under the data directory.
        if (($attributes -band [System.IO.FileAttributes]::ReparsePoint) -ne 0) {
            $violations += "$path is a link (reparse point), expected a regular file or directory"
            continue
        }
        $violations += @(Get-UntrustedControl -Path $path -CheckAccessRules $true)
        if (($attributes -band [System.IO.FileAttributes]::Directory) -ne 0) {
            try {
                foreach ($entry in [System.IO.Directory]::GetFileSystemEntries($path)) { $pending.Push($entry) }
            } catch {
                $violations += "$path cannot be listed: $($_.Exception.Message)"
            }
        }
    }

    if ($violations.Count -gt 0) {
        foreach ($violation in $violations) {
            Write-Host "Refusing to install: $violation"
        }
        Write-Host "Refusing to install: $DataDir is controlled by other users. Review it and delete it, or restore its owner and permissions, and run the installation again."
        exit 1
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

$acDataDir = [IO.Path]::Combine($env:ProgramData, 'New Relic\newrelic-agent-control')
$acLogsDir = [IO.Path]::Combine($acDataDir, 'log')

Assert-DataDirIsTrusted -DataDir $acDataDir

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
