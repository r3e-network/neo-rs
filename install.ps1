# neo-rs Windows PowerShell installer
# Usage:
#   irm https://github.com/r3e-network/neo-rs/releases/latest/download/install.ps1 | iex
#
# Environment variables:
#   $env:NEO_RS_VERSION      Release tag to install (default: latest)
#   $env:NEO_RS_INSTALL_DIR  Destination folder (default: $HOME\.neo-rs\bin)
#   $env:NEO_RS_REPO         GitHub repo owner/name (default: r3e-network/neo-rs)

& {
    $ErrorActionPreference = "Stop"
    $Repo = if ($env:NEO_RS_REPO) { $env:NEO_RS_REPO } else { "r3e-network/neo-rs" }
    $Version = if ($env:NEO_RS_VERSION) { $env:NEO_RS_VERSION } else { "latest" }
    $InstallDir = if ($env:NEO_RS_INSTALL_DIR) { $env:NEO_RS_INSTALL_DIR } else { Join-Path $HOME ".neo-rs\bin" }
    $ConfigDir = Join-Path $HOME ".neo-rs\config"

    function Resolve-LatestTag {
        $latestUrl = "https://github.com/$Repo/releases/latest"
        try {
            $req = [System.Net.HttpWebRequest]::Create($latestUrl)
            $req.Method = "HEAD"
            $req.AllowAutoRedirect = $true
            $resp = $req.GetResponse()
            try {
                $finalUri = $resp.ResponseUri.AbsoluteUri
                if ($finalUri -match '/releases/tag/([^/?#]+)$') {
                    return $Matches[1]
                }
            } finally {
                $resp.Close()
            }
        } catch {
            # Fall back to GitHub API below.
        }
        $apiResp = Invoke-RestMethod -Uri "https://api.github.com/repos/$Repo/releases/latest" -Headers @{ "User-Agent" = "neo-rs-installer" }
        if (-not $apiResp.tag_name) {
            throw "Failed to resolve latest release tag for $Repo"
        }
        return [string]$apiResp.tag_name
    }

    if ($Version -eq "latest") {
        $Tag = Resolve-LatestTag
    } elseif ($Version.StartsWith("v")) {
        $Tag = $Version
    } else {
        $Tag = "v$Version"
    }

    $Target = "x86_64-pc-windows-msvc"
    $PkgName = "neo-rs-$Tag-$Target"
    $Asset = "$PkgName.zip"
    $BaseUrl = "https://github.com/$Repo/releases/download/$Tag"

    $TmpDir = Join-Path ([System.IO.Path]::GetTempPath()) ("neo-rs-install-" + [Guid]::NewGuid().ToString("N"))
    New-Item -ItemType Directory -Force -Path $TmpDir | Out-Null
    try {
        $ZipPath = Join-Path $TmpDir $Asset
        $SumPath = Join-Path $TmpDir "$Asset.sha256"

        Write-Host "neo-rs-install: downloading $BaseUrl/$Asset..."
        Invoke-WebRequest -Uri "$BaseUrl/$Asset" -OutFile $ZipPath -UseBasicParsing
        Invoke-WebRequest -Uri "$BaseUrl/$Asset.sha256" -OutFile $SumPath -UseBasicParsing

        $Expected = ((Get-Content -Path $SumPath -Raw).Trim() -split '\s+')[0].ToLowerInvariant()
        $Actual = (Get-FileHash -Algorithm SHA256 -Path $ZipPath).Hash.ToLowerInvariant()
        if (-not $Expected -or $Expected -ne $Actual) {
            throw "SHA-256 verification failed for ${Asset}: expected '$Expected', got '$Actual'"
        }
        Write-Host "neo-rs-install: SHA-256 verified ($Actual)"

        $ExtractDir = Join-Path $TmpDir "extract"
        Expand-Archive -Path $ZipPath -DestinationPath $ExtractDir -Force
        $PkgDir = Join-Path $ExtractDir $PkgName
        if (-not (Test-Path $PkgDir)) {
            throw "Unexpected archive layout: missing $PkgName\"
        }

        New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null
        foreach ($bin in @("neo-node.exe", "neo-anvil.exe", "neo-validator.exe")) {
            $src = Join-Path $PkgDir $bin
            if (-not (Test-Path $src)) {
                throw "Archive missing expected binary: $bin"
            }
            Copy-Item -Path $src -Destination (Join-Path $InstallDir $bin) -Force
        }

        $exampleCfg = Join-Path $PkgDir "config\config.example.toml"
        $destCfg = Join-Path $ConfigDir "config.example.toml"
        if ((Test-Path $exampleCfg) -and -not (Test-Path $destCfg)) {
            New-Item -ItemType Directory -Force -Path $ConfigDir | Out-Null
            Copy-Item -Path $exampleCfg -Destination $destCfg -Force
        }

        $userPath = [Environment]::GetEnvironmentVariable("Path", "User")
        $entries = @()
        if ($userPath) { $entries = $userPath -split ';' | Where-Object { $_ } }
        if ($entries -notcontains $InstallDir) {
            $newUserPath = (@($entries) + $InstallDir) -join ';'
            [Environment]::SetEnvironmentVariable("Path", $newUserPath, "User")
            Write-Host "neo-rs-install: added $InstallDir to user PATH"
        }
        if (($env:PATH -split ';') -notcontains $InstallDir) {
            $env:PATH = "$InstallDir;$env:PATH"
        }

        $verOut = & (Join-Path $InstallDir "neo-node.exe") --version
        Write-Host "neo-rs-install: installed $verOut in $InstallDir"
        Write-Host ""
        Write-Host "Installed commands:"
        Write-Host "  $InstallDir\neo-node.exe       Neo N3 full-node daemon (MDBX + StaticFiles, NCSP fast sync, AI OODA, TPM 2.0)"
        Write-Host "  $InstallDir\neo-anvil.exe      Local in-memory & remote-fork developer sandbox"
        Write-Host "  $InstallDir\neo-validator.exe  Online state-root validator & JSON-RPC safety gateway"
        Write-Host ""
        Write-Host "Quick start:"
        Write-Host "  neo-node --network mainnet"
        Write-Host "  neo-node --network testnet"
    } finally {
        if (Test-Path $TmpDir) {
            Remove-Item -Recurse -Force $TmpDir
        }
    }
}
