<#
.SYNOPSIS
Runs neo-node and prints its synchronisation progress.

.DESCRIPTION
The node is started with the given profile and its console output is written to
logs\neo-sync-<timestamp>.log. Progress is read from the node itself: /healthz
on the metrics listener when the profile enables [telemetry.metrics], otherwise
getblockcount on the RPC port. Nothing is estimated or simulated. Press Ctrl+C
to stop the node; a report is written to reports\ when the node stops.

.PARAMETER Config
Node profile relative to the repository root. Defaults to config/testnet-production.toml
when present and to the built-in TestNet profile otherwise.

.PARAMETER Node
neo-node executable (default target\release\neo-node.exe, then neo-node on PATH).

.PARAMETER Interval
Seconds between progress lines (default 5).

.EXAMPLE
tools\sync-monitor\sync.ps1 -Interval 10
#>
[CmdletBinding()]
param(
    [ValidateNotNullOrEmpty()]
    [string]$Config = "config/testnet-production.toml",
    [string]$Node = "",
    [ValidateRange(1, 3600)]
    [int]$Interval = 5
)

$ErrorActionPreference = "Stop"

function Write-Info { Write-Host "[INFO] $args" }
function Write-Warn { Write-Host "[WARN] $args" -ForegroundColor Yellow }
function Write-Err { Write-Host "[ERROR] $args" -ForegroundColor Red }

# Returns the value of a key of a TOML table, with comments and quotes removed.
function Get-ConfigValue {
    param([string]$Path, [string]$Table, [string]$Key)
    $inside = $false
    $header = '^\s*\[' + [regex]::Escape($Table) + '\]\s*$'
    $entry = '^\s*' + [regex]::Escape($Key) + '\s*=\s*(.*?)\s*(#.*)?$'
    foreach ($line in Get-Content -LiteralPath $Path) {
        if ($line -match $header) { $inside = $true; continue }
        if ($inside -and $line -match '^\s*\[') { break }
        if ($inside -and $line -match $entry) { return ($Matches[1] -replace '"', '') }
    }
    return $null
}

function Format-Uptime {
    param([int]$Seconds)
    return "{0}h{1:00}m" -f [int][math]::Floor($Seconds / 3600), [int](($Seconds % 3600) / 60)
}

# Returns @{ Height = <int>; Header = <int> }, or $null while the node is still
# starting. /healthz answers 503 while the node lags, so the body is read
# rather than the status.
function Get-SyncState {
    if ($script:MetricsUrl) {
        $body = & curl.exe -q --noproxy '*' -s -m 3 "$($script:MetricsUrl)/healthz" 2>$null
        if ("$body" -match '"current_height":\s*(\d+)') {
            $height = [int]$Matches[1]
            $header = if ("$body" -match '"header_height":\s*(\d+)') { [int]$Matches[1] } else { "unknown" }
            return @{ Height = $height; Header = $header }
        }
    }
    if ($script:RpcUrl) {
        # The request body goes through a file: Windows PowerShell 5.1 hands
        # embedded double quotes of an argument to curl unescaped.
        $body = & curl.exe -q --noproxy '*' -s -m 3 -X POST -H "Content-Type: application/json" `
            --data "@$script:RequestFile" $script:RpcUrl 2>$null
        # getblockcount is the number of blocks, i.e. height + 1.
        if ("$body" -match '"result":\s*(\d+)' -and [long]$Matches[1] -gt 0) {
            $height = [int]$Matches[1] - 1
            return @{ Height = $height; Header = "unknown" }
        }
    }
    return $null
}

function Write-Report {
    param(
        [string]$LogFile, [string]$FinalHeight, [string]$Started, [string]$Finished,
        [string]$FirstHeight, [int]$FirstSeconds, [int]$FinalSeconds, [int]$ExitCode
    )
    $average = "--"
    if ($FirstHeight -ne "" -and ($FinalSeconds - $FirstSeconds) -gt 0) {
        $average = "{0:N1}" -f (([int]$FinalHeight - [int]$FirstHeight) / ($FinalSeconds - $FirstSeconds))
    }
    $reportFile = Join-Path $script:ReportDir ("final-sync-report-{0}.md" -f (Get-Date -Format "yyyyMMdd-HHmmss"))
    $lines = @(
        "# Neo N3 Node Sync Report",
        "",
        ('- Profile: `{0}`' -f $script:ConfigPath),
        "- Started: $Started",
        "- Stopped: $Finished (node exit code $ExitCode)",
        "- First observed height: $FirstHeight",
        "- Final height: $FinalHeight",
        "- Average speed between first and last observation: $average blocks/s",
        ('- Node log: `{0}`' -f $LogFile),
        "",
        "The figures above are the heights the node reported while this script ran. No",
        "validation was performed by the script; use ``docs/PROTOCOL_CONSISTENCY.md``",
        "to verify the stored chain."
    )
    Set-Content -LiteralPath $reportFile -Value $lines -Encoding UTF8
    Write-Info "report written to $reportFile"
}

# The paths above are relative to the repository root, not to the caller's
# working directory.
$RepoRoot = (Resolve-Path (Join-Path $PSScriptRoot "..\..")).Path
Push-Location $RepoRoot
$process = $null
try {
    $builtin = -not $PSBoundParameters.ContainsKey("Config") -and -not (Test-Path -LiteralPath $Config)
    if ($builtin) {
        $ConfigPath = "built-in TestNet"
        $nodeArgs = "--network testnet"
    } elseif (Test-Path -LiteralPath $Config -PathType Leaf) {
        $ConfigPath = (Resolve-Path -LiteralPath $Config).Path
        $nodeArgs = '--config "{0}"' -f $ConfigPath
    } else {
        Write-Err "config not found: $Config"
        exit 1
    }

    if ($Node -eq "") {
        if (Test-Path -LiteralPath "target\release\neo-node.exe" -PathType Leaf) {
            $Node = "target\release\neo-node.exe"
        } elseif (Get-Command neo-node -ErrorAction SilentlyContinue) {
            $Node = (Get-Command neo-node).Source
        } else {
            Write-Err "neo-node not found; build it with: cargo build --release -p neo-node"
            exit 1
        }
    }
    $NodePath = (Resolve-Path -LiteralPath $Node).Path

    if (-not (Get-Command curl.exe -ErrorAction SilentlyContinue)) {
        Write-Err "curl.exe is required to read the node's progress"
        exit 1
    }

    $script:MetricsUrl = ""
    $script:RpcUrl = ""
    if ($builtin) {
        $script:RpcUrl = "http://127.0.0.1:20332"
    } else {
        if ((Get-ConfigValue $ConfigPath "telemetry.metrics" "enabled") -eq "true") {
            $script:MetricsUrl = "http://127.0.0.1:" + (Get-ConfigValue $ConfigPath "telemetry.metrics" "port")
        }
        if ((Get-ConfigValue $ConfigPath "rpc" "enabled") -eq "true") {
            $script:RpcUrl = "http://127.0.0.1:" + (Get-ConfigValue $ConfigPath "rpc" "port")
        }
    }
    if ($script:RpcUrl) {
        $script:RequestFile = [IO.Path]::GetTempFileName()
        Set-Content -LiteralPath $script:RequestFile -NoNewline -Encoding Ascii `
            -Value '{"jsonrpc":"2.0","id":1,"method":"getblockcount","params":[]}'
    }
    if ($script:MetricsUrl -eq "" -and $script:RpcUrl -eq "") {
        Write-Err "the profile enables neither [telemetry.metrics] nor [rpc]; progress cannot be read"
        exit 1
    }

    New-Item -ItemType Directory -Force -Path "logs" | Out-Null
    $script:ReportDir = Join-Path $RepoRoot "reports"
    New-Item -ItemType Directory -Force -Path $script:ReportDir | Out-Null
    $stamp = Get-Date -Format "yyyyMMdd-HHmmss"
    $logFile = Join-Path $RepoRoot "logs\neo-sync-$stamp.log"

    Write-Info "node:       $NodePath"
    Write-Info "profile:    $ConfigPath"
    Write-Info "log:        $logFile"
    $healthUrl = if ($script:MetricsUrl) { "$script:MetricsUrl/healthz" }
    Write-Info "progress:   $healthUrl $script:RpcUrl"
    Write-Info "press Ctrl+C to stop the node"

    $started = Get-Date -Format "o"
    $startSeconds = [int](Get-Date -UFormat %s)
    # cmd.exe only redirects the console output of the node into one log file
    # and passes its exit code through. The node shares this console, so Ctrl+C
    # reaches it and shuts it down gracefully; the finally block covers every
    # other way this script ends. A System.Diagnostics.Process started here
    # keeps its handle, so the exit code stays readable after the node ends.
    $startInfo = New-Object System.Diagnostics.ProcessStartInfo
    $startInfo.FileName = $env:ComSpec
    $startInfo.WorkingDirectory = $RepoRoot
    $startInfo.Arguments = '/d /s /c ""{0}" {1} > "{2}" 2>&1"' -f $NodePath, $nodeArgs, $logFile
    $startInfo.UseShellExecute = $false
    $process = New-Object System.Diagnostics.Process
    $process.StartInfo = $startInfo
    $null = $process.Start()

    $lastHeight = ""
    $lastSeconds = $startSeconds
    $firstHeight = ""
    $firstSeconds = $startSeconds
    $height = ""

    while (-not $process.HasExited) {
        Start-Sleep -Seconds $Interval
        if ($process.HasExited) { break }
        $state = Get-SyncState
        $now = [int](Get-Date -UFormat %s)
        if (-not $state) {
            Write-Host ("[{0:HH:mm:ss}] node listener not answering yet" -f (Get-Date))
            continue
        }
        $heightValue = $state.Height
        if ($firstHeight -eq "") {
            $firstHeight = "$heightValue"
            $firstSeconds = $now
        }

        $speed = "--"
        if ($lastHeight -ne "" -and $now -gt $lastSeconds -and $heightValue -gt [int]$lastHeight) {
            $speed = "{0} blk/s" -f ([int](($heightValue - [int]$lastHeight) / ($now - $lastSeconds)))
        }
        Write-Host ("[{0:HH:mm:ss}] block {1}  header {2}  {3}  up {4}" -f `
            (Get-Date), $heightValue, $state.Header, $speed, (Format-Uptime ($now - $startSeconds)))
        if ($heightValue -gt 0 -and $heightValue % 100000 -eq 0 -and "$heightValue" -ne $lastHeight) {
            Write-Info "milestone: block $heightValue"
        }

        $height = "$heightValue"
        $lastHeight = "$heightValue"
        $lastSeconds = $now
    }

    $exitCode = $process.ExitCode
    Write-Host ""
    if ($exitCode -eq 0) {
        Write-Info "node stopped cleanly at height $height"
    } else {
        Write-Err "node exited with code $exitCode; see $logFile"
    }
    Write-Report $logFile $height $started (Get-Date -Format "o") `
        $firstHeight $firstSeconds $lastSeconds $exitCode
    exit $exitCode
}
finally {
    if ($script:RequestFile -and (Test-Path -LiteralPath $script:RequestFile)) {
        Remove-Item -LiteralPath $script:RequestFile -ErrorAction SilentlyContinue
    }
    if ($process -and -not $process.HasExited) {
        # Give a node that is already shutting down ten seconds to finish, then
        # end the whole tree (the wrapper and the node it started).
        if (-not $process.WaitForExit(10000)) {
            & taskkill.exe /PID $process.Id /T /F 2>&1 | Out-Null
        }
    }
    Pop-Location
}
