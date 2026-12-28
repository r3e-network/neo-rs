<#
.SYNOPSIS
Runs selected local verification lanes.

.DESCRIPTION
The Bash script exposes the same lanes. CI also calls the offline lane directly.

A lane whose tool this machine lacks is reported as skipped, never as passed.
The exit code is 1 when a lane failed.

  fmt       rustfmt
  clippy    workspace, all targets, warnings are errors
  test      workspace tests and doctests (nextest when it is installed)
  offline   MainNet import, sampling, comparison and recovery tests without RPC
  parity    offline tests, then protocol surface and preset checks against the C# node
  deny      enforce licence, ban, source and advisory policy
  stable    workspace check with the latest stable toolchain
  features  selected optional feature sets of the node and its crates
  runtime   tests behind a feature: state verifier, consensus, RPC server, validator
  full      check and test the node's full feature profile
  backup    checkpoint tests of the storage layer and the in-process drill
  roles     private 1/4/7-validator networks, operating roles, web and explorer
  miri      the interpreted tests of neo-primitives
  coverage  line and region coverage of the workspace (target/coverage/lcov.info)
  bench     the benchmark regression gate (about ten minutes, needs bash)
  fuzz      a minute of libFuzzer per target (Linux and macOS only)
  formal    every Coq model, compiled and kernel-checked (needs coqc)
  release   the release build of the node

.EXAMPLE
scripts/verify-local.ps1
The local quick gate.

.EXAMPLE
scripts/verify-local.ps1 miri coverage
The named lanes.

.EXAMPLE
scripts/verify-local.ps1 all
Every lane this machine can run.
#>
param(
    [Parameter(ValueFromRemainingArguments = $true)]
    [string[]]$Lanes
)

# Native tools write to stderr; that is output, not an error.
$ErrorActionPreference = 'Continue'
Set-Location (Split-Path -Parent $PSScriptRoot) -ErrorAction Stop

$quick = 'fmt', 'clippy', 'test', 'parity', 'deny'
$every = 'fmt', 'clippy', 'test', 'parity', 'deny', 'stable', 'features', 'runtime', 'full', 'backup', 'roles',
    'miri', 'coverage', 'bench', 'fuzz', 'formal', 'release'

function Has([string]$tool) {
    [bool](Get-Command $tool -CommandType Application -ErrorAction SilentlyContinue)
}

function Tool([string[]]$names) {
    $found = @(foreach ($name in $names) {
        if (Has $name) { Get-Command $name -CommandType Application | ForEach-Object Source }
    })
    # The aliases under WindowsApps only open the Microsoft Store, and the
    # bash.exe of System32 is the launcher of a Linux subsystem that may have
    # no distribution installed.
    $real = @($found | Where-Object {
        $_ -notmatch '\\WindowsApps\\' -and $_ -notmatch '\\Windows\\System32\\bash\.exe$'
    })
    if ($real) { return $real[0] }
    return @($found)[0]
}

# Resolved once, so that a function named `cargo` in a profile is passed over.
$cargo = Tool 'cargo.exe', 'cargo'
$rustup = Tool 'rustup.exe', 'rustup'
$python = Tool 'python3.exe', 'python3', 'python.exe', 'python'
if (-not $cargo -and ($Lanes.Count -ne 1 -or $Lanes[0] -ne 'offline')) {
    Write-Host 'cargo is not installed'
    exit 1
}

class LaneSkipped : System.Exception {
    LaneSkipped([string]$reason) : base($reason) {}
}

function Skip([string]$reason) {
    Write-Host "skipped: $reason"
    throw [LaneSkipped]::new($reason)
}

# Runs the program named first; a nonzero exit code fails the lane.
function Run {
    $command = $args[0]
    $arguments = @($args | Select-Object -Skip 1)
    Write-Host "+ $($arguments -join ' ')"
    & $command @arguments
    if ($LASTEXITCODE -ne 0) { throw "exit code $LASTEXITCODE" }
}

function Cargo { Run $script:cargo @args }

# `Tests <arguments of one cargo test>`; the arguments end in --no-fail-fast.
function Tests {
    if (Has 'cargo-nextest') { Cargo nextest run @args } else { Cargo test @args }
}

# Sets the variables for the duration of the block and restores them afterwards.
function With-Env([hashtable]$variables, [scriptblock]$block) {
    $saved = @{}
    foreach ($name in $variables.Keys) {
        $saved[$name] = [Environment]::GetEnvironmentVariable($name, 'Process')
        [Environment]::SetEnvironmentVariable($name, $variables[$name], 'Process')
    }
    try { & $block } finally {
        foreach ($name in $saved.Keys) {
            [Environment]::SetEnvironmentVariable($name, $saved[$name], 'Process')
        }
    }
}

$featureSets = @(
    'neo-node --all-targets --no-default-features --features tee'
    'neo-node --all-targets --no-default-features --features tee-sgx'
    'neo-node --all-targets --no-default-features --features hsm'
    'neo-node --all-targets --no-default-features --features hsm-ledger'
    'neo-node --all-targets --no-default-features --features hsm-pkcs11'
    'neo-node --all-targets --no-default-features --features full'
    'neo-node --all-targets --no-default-features --features full,tee-sgx,hsm-ledger,hsm-pkcs11'
    'neo-rpc-server --all-targets --no-default-features'
    'neo-system --all-targets --no-default-features --features state-verifier'
    'neo-system --all-targets --no-default-features --features full'
    'neo-storage --all-targets --no-default-features --features mdbx'
    'neo-oracle --all-targets --no-default-features --features neofs-grpc'
)

$fuzzTargets = 'fuzz_transaction_parse', 'fuzz_script_parse', 'fuzz_message_parse', 'fuzz_neofs_uri', 'fuzz_range'

# A property test runs 16 cases instead of 256: Miri interprets the program, and
# the default ran past its timeout in CI. Under its isolation Miri passes no
# environment variable but its own into the interpreted program, so the
# proptest switches are named in MIRIFLAGS as well.
$miriEnvironment = @{
    PROPTEST_DISABLE_FAILURE_PERSISTENCE = '1'
    PROPTEST_CASES = '16'
    MIRIFLAGS = '-Zmiri-env-forward=PROPTEST_DISABLE_FAILURE_PERSISTENCE -Zmiri-env-forward=PROPTEST_CASES'
}

function Invoke-OfflineVerification {
    if (-not $python) { Skip 'python is not installed' }
    Run $python -B -m unittest discover -s scripts/tests -p 'test_mainnet_*.py'
    Run $python -B -m unittest scripts/tests/test_script_layout.py scripts/tests/test_benchmark_reports.py scripts/tests/test_validate_state_roots.py scripts/tests/test_audit_entrypoints.py scripts/tests/test_operator_entrypoints.py
    Run $python -B -m unittest scripts/tests/test_download_reference_roots.py scripts/tests/test_csharp_sources.py scripts/tests/test_compare_offline_runs.py scripts/tests/test_compare_state_roots.py scripts/tests/test_verify_protocol_consistency.py scripts/tests/test_parity_runners.py scripts/tests/test_reconcile_vector_report.py
    Run $python -B -m unittest discover -s tools/state-root-diff/tests -p 'test_*.py'
    Run $python -B -m unittest discover -s tools/parity-oracle -p 'test_*.py'
}

$checks = [ordered]@{
    fmt = { Cargo fmt --all --check }
    clippy = {
        With-Env @{ CARGO_BUILD_WARNINGS = 'deny' } {
            Cargo clippy --workspace --all-targets --profile test --keep-going
        }
    }
    test = {
        Tests --workspace --no-fail-fast
        Cargo test --workspace --doc
    }
    offline = { Invoke-OfflineVerification }
    parity = {
        Invoke-OfflineVerification
        Run $python scripts/verify-protocol-consistency.py verify-goldens-online --reference http://seed1.neo.org:10332
        Run $python scripts/verify-protocol-presets.py
        Run $python scripts/verify-native-parity.py
        Run $python scripts/verify-syscall-parity.py
        Run $python scripts/verify-opcode-parity.py
        Run $python scripts/verify-p2p-parity.py
    }
    deny = {
        if (-not (Has 'cargo-deny')) { Skip 'cargo-deny is not installed' }
        Cargo deny check licenses bans sources
        # Hard, as in CI: the only tolerated notices are the documented
        # "unmaintained" entries in the `ignore` list of deny.toml.
        Cargo deny check advisories
    }
    stable = {
        if (-not $rustup) { Skip 'rustup is not installed' }
        & $rustup run stable cargo --version 2>$null
        if ($LASTEXITCODE -ne 0) { Skip 'the stable toolchain is not installed (rustup toolchain install stable)' }
        Run $rustup run stable cargo check --locked --workspace --all-targets
    }
    features = {
        foreach ($set in $featureSets) {
            $words = $set.Split(' ')
            Cargo check --locked -p @words
        }
    }
    runtime = {
        Tests -p neo-system --all-targets --features state-verifier --no-fail-fast
        Tests -p neo-tests --no-fail-fast
        Tests -p neo-rpc-server --all-targets --no-fail-fast
        Tests -p neo-validator --all-targets --no-fail-fast
    }
    full = {
        Cargo check --locked -p neo-node --all-targets --features full
        Cargo test --locked -p neo-node --features full --no-fail-fast
    }
    backup = {
        Cargo test -p neo-storage --features mdbx --lib checkpoint
        Cargo test -p neo-node --features full backup
    }
    roles = {
        if (-not $python) { Skip 'Python 3 is required for private network acceptance' }
        Run $python scripts/verify_roles.py
    }
    miri = {
        if (-not $rustup) { Skip 'rustup is not installed' }
        & $rustup run nightly cargo miri --version 2>$null
        if ($LASTEXITCODE -ne 0) { Skip 'cargo-miri is not installed for nightly (rustup component add miri --toolchain nightly)' }
        With-Env $miriEnvironment { Run $rustup run nightly cargo miri test -p neo-primitives }
    }
    coverage = {
        if (-not (Has 'cargo-llvm-cov')) { Skip 'cargo-llvm-cov is not installed' }
        $target = if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { 'target' }
        New-Item -ItemType Directory -Force "$target/coverage" | Out-Null
        Cargo llvm-cov --workspace --lcov --output-path "$target/coverage/lcov.info"
    }
    bench = {
        $bash = Tool 'bash.exe', 'bash'
        if (-not $bash) { Skip 'bash is not installed' }
        # The bash.exe of System32 exists without a Linux subsystem distribution.
        & $bash -c 'exit 0' 2>$null
        if ($LASTEXITCODE -ne 0) { Skip 'bash does not start on this machine' }
        # Two passes over the gated subset, so a number has something to be
        # compared with.
        Run $bash scripts/bench-regression.sh --gate --threshold 20
    }
    fuzz = {
        if ([Environment]::OSVersion.Platform -eq 'Win32NT') {
            Skip 'libFuzzer targets link on Linux and macOS only: MSVC cannot link them. CI has a smoke run, started by hand'
        }
        if (-not (Has 'cargo-fuzz')) { Skip 'cargo-fuzz is not installed' }
        Push-Location fuzz
        try {
            Cargo fuzz build --release
            foreach ($target in $fuzzTargets) {
                Cargo fuzz run $target --release -- -max_total_time=60 -rss_limit_mb=2560
            }
        } finally { Pop-Location }
    }
    formal = {
        if (-not (Has 'coqc')) { Skip 'coqc is not installed' }
        if (-not $python) { Skip 'python is not installed' }
        Run $python formal/ci/check_coq.py --all --output reports/formal/local
    }
    release = { Cargo build --release --locked -p neo-node }
}

if (-not $Lanes) {
    $Lanes = $quick
    Write-Host "No lane named: running the quick gate. 'all' runs every lane."
}
if ($Lanes -contains 'all') { $Lanes = $every }
$unknown = @($Lanes | Where-Object { -not $checks.Contains($_) })
if ($unknown) {
    Write-Host "No lane named '$($unknown -join "', '")'. The lanes are listed at the top of this script."
    exit 2
}

$failed = @()
$skipped = @()
$passed = @()
foreach ($lane in $Lanes) {
    Write-Host
    Write-Host "=== $lane"
    $clock = [Diagnostics.Stopwatch]::StartNew()
    try {
        & $checks[$lane]
        $passed += $lane
        Write-Host "--- $lane passed ($([int]$clock.Elapsed.TotalSeconds) s)"
    } catch [LaneSkipped] {
        $skipped += $lane
    } catch {
        $failed += $lane
        Write-Host "--- $lane FAILED ($($_.Exception.Message), $([int]$clock.Elapsed.TotalSeconds) s)"
    }
}

Write-Host
Write-Host "passed: $($passed.Count)  skipped: $($skipped.Count)  failed: $($failed.Count)"
if ($skipped) { Write-Host "skipped: $($skipped -join ' ')" }
if ($failed) {
    Write-Host "failed: $($failed -join ' ')"
    exit 1
}
exit 0
