<#
.SYNOPSIS
    Installs, starts, inspects, or removes neo-node as a Windows Service.
.DESCRIPTION
    Mirrors deployment/systemd/neo-node.service and deployment/k8s/statefulset.yaml
    for Windows hosts using built-in sc.exe (no third-party service wrapper required).
#>
[CmdletBinding()]
param(
    [ValidateSet("Install", "Uninstall", "Status")]
    [string]$Action = "Install",
    [string]$ServiceName = "NeoRsNode",
    [string]$BinaryPath = "C:\Program Files\neo-rs\neo-node.exe",
    [string]$ConfigPath = "C:\ProgramData\neo-rs\config.toml",
    [string]$StoragePath = "C:\ProgramData\neo-rs\data",
    [int]$HealthPort = 9090
)

$ErrorActionPreference = "Stop"

switch ($Action) {
    "Status" {
        sc.exe query $ServiceName
        exit $LASTEXITCODE
    }
    "Uninstall" {
        sc.exe stop $ServiceName | Out-Null
        sc.exe delete $ServiceName
        exit $LASTEXITCODE
    }
    "Install" {
        if (-not (Test-Path -LiteralPath $BinaryPath)) {
            throw "neo-node binary not found at '$BinaryPath'."
        }
        New-Item -ItemType Directory -Force -Path $StoragePath | Out-Null
        $binArgs = "`"$BinaryPath`" run --config `"$ConfigPath`" --storage `"$StoragePath`" --health-port $HealthPort"
        sc.exe create $ServiceName binPath= $binArgs start= auto DisplayName= "Neo-RS Full Node"
        if ($LASTEXITCODE -ne 0) {
            throw "sc.exe create failed with exit code $LASTEXITCODE"
        }
        sc.exe description $ServiceName "neo-rs Neo N3 Full Node (MDBX + StaticFiles)"
        sc.exe failure $ServiceName reset= 86400 actions= restart/10000/restart/30000/restart/60000
        Write-Host "Installed service '$ServiceName'. Start with: sc.exe start $ServiceName"
        Write-Host "Hardening reminder: restrict ACLs on '$ConfigPath' and secret files to the service account."
    }
}
