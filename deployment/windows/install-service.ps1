<#
.SYNOPSIS
Plans, registers, or operates a native neo-node Windows service.
.DESCRIPTION
Install retains the old automatic boot setting. Use -Manual to opt out
or -Start to run immediately. Plan and Install -WhatIf print a preview.
Use -Supervise with Plan or Install to run the built-in crash supervisor.
The work directory defaults to the config's parent. Prepare it and grant
LocalService the required access first. This script never changes ACLs.
The legacy name NeoRsNode maps to neo-rs-node. Existing legacy registrations
can be inspected, but are never replaced, started, stopped, or deleted here.
#>
[CmdletBinding(SupportsShouldProcess = $true)]
param(
    [ValidateSet("Plan", "Install", "Uninstall", "Status", "Start", "Stop", "Restart")]
    [string]$Action = "Install",
    [ValidatePattern('^[A-Za-z][A-Za-z0-9_-]*$')]
    [string]$ServiceName = "NeoRsNode",
    [string]$BinaryPath = "C:\Program Files\neo-rs\neo-node.exe",
    [string]$ConfigPath = "C:\ProgramData\neo-rs\config.toml",
    [string]$StoragePath = "C:\ProgramData\neo-rs\data",
    [ValidateRange(1, 65535)]
    [int]$HealthPort = 9090,
    [string]$WorkDir,
    [switch]$Manual,
    [switch]$Start,
    [switch]$Supervise
)

$ErrorActionPreference = "Stop"
if ($Start -and $Action -ne "Install") {
    throw "-Start applies only to Install."
}
if ($Manual -and $Action -notin "Install", "Plan") {
    throw "-Manual applies only to Install or Plan."
}
if ($Supervise -and $Action -notin "Install", "Plan") {
    throw "-Supervise applies only to Install or Plan."
}

$instance = if ($ServiceName -eq "NeoRsNode") {
    "node"
} else {
    $ServiceName.ToLowerInvariant() -replace '^neo-rs-', ''
}
if ($instance -cnotmatch '^[a-z][a-z0-9_-]{0,47}$') {
    throw "Use a service instance such as node or exchange-1."
}
$target = "neo-rs-$instance"
if ($Action -notin "Plan", "Status" -and -not $PSCmdlet.ShouldProcess($target, $Action)) {
    if ($Action -ne "Install" -or -not $WhatIfPreference) { return }
    $Action = "Plan"
}

# Ordinary console processes registered by the old installer are not SCM hosts.
if ($Action -ne "Plan" -and $ServiceName -ne $target) {
    $legacy = $null
    try {
        $legacy = Get-Service -Name $ServiceName -ErrorAction Stop
    } catch {
        if ($_.FullyQualifiedErrorId -notlike 'NoServiceFoundForGivenName,*') { throw }
    }
    if ($null -ne $legacy) {
        if ($Action -eq "Status") {
            Write-Warning "Legacy registration '$ServiceName'. No native service command was executed."
            $legacy
            return
        }
        throw "Review existing registration '$ServiceName' before migrating to '$target'. No service was changed."
    }
}

if (-not (Test-Path -LiteralPath $BinaryPath -PathType Leaf)) {
    throw "neo-node binary not found at '$BinaryPath'."
}
$exe = (Get-Item -LiteralPath $BinaryPath).FullName
$serviceArgs = @("service", $Action.ToLowerInvariant(), "--name", $instance)
if ($Action -in "Install", "Plan") {
    $config = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($ConfigPath)
    $storage = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($StoragePath)
    $work = if ($WorkDir) {
        $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($WorkDir)
    } else {
        [System.IO.Path]::GetDirectoryName($config)
    }
    $serviceArgs += @("--work-dir", $work)
    if (-not $Manual) { $serviceArgs += "--boot" }
    if ($Action -eq "Install" -and $Start) { $serviceArgs += "--start" }
    $serviceArgs += @("--", "run", "--config", $config, "--storage", $storage, "--health-port", "$HealthPort")
    if ($Supervise) { $serviceArgs += "--supervise" }
}
& $exe @serviceArgs
if ($LASTEXITCODE -ne 0) {
    throw "neo-node service $Action failed with exit code $LASTEXITCODE. Check service status before retrying."
}
