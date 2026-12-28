# Operator and development scripts

Run these commands from the repository root. Use Bash for `.sh` files and
PowerShell for `.ps1` files. Python 3.11+ covers the TOML readers and native
packager. For a prebuilt archive, start with its own README. Only the operator
files listed in [package_native.py](package_native.py) ship with the binaries.

## Choose a verification lane

| Goal | Command | Scope |
| --- | --- | --- |
| Check local fixtures | `bash scripts/verify-local.sh offline` | Python checks of imports, state roots, comparisons and script compatibility. No live RPC. |
| Run the private network suite | `bash scripts/verify-local.sh roles` | Builds the node and test binary, then runs temporary networks and role, console, Explorer, Agent and recovery checks. |
| Restore a stopped devnet in place | `python3 -B scripts/test_devnet_backup.py --node target/debug/neo-node --restore-script scripts/restore-backup.sh` | The [backup drill](../.github/workflows/backup-drill.yml) uses a temporary single validator, checks both restore previews, restores the ledger and nested databases with the native CLI, then checks the old block, its application log and new block production. Use an isolated Linux runner with no running node and free loopback ports 24101, 24111 and 24121. Omit `--restore-script` for the native checks alone. |
| Isolate one group | `python -B scripts/verify_roles.py --group network` | Choose `network`, `roles`, `operations` or `recovery`. See [private network testing](../docs/DEVNET.md) for the separate NeoFS and mixed-client jobs. |
| Exercise wallet and VM checks | `bash scripts/security-check.sh` | Source checks, focused Rust tests and `cargo check` for the node. |
| Check dependency policy | `bash scripts/verify-local.sh deny` | Requires cargo-deny. Checks licenses, bans, sources and advisories. |
| Build a local release archive | `make dist` | Uses the [release packager](package_native.py) to write the native ZIP or tar.gz and its `.sha256` under `dist/`. |

[verify-local.ps1](verify-local.ps1) accepts the same lanes as
[verify-local.sh](verify-local.sh), for example `./scripts/verify-local.ps1 offline`.
With no lane both run the quick checks, including live public RPC comparisons.
Review skipped lanes before treating a run as complete. The [CI workflow](../.github/workflows/ci.yml)
and [private network workflow](../.github/workflows/private-network.yml) show
the exact tools and platform requirements.

## Operate a node

| Task | Entry points and limits |
| --- | --- |
| Start, monitor or restart | Use [service management](../docs/SYSTEM_INTEGRATION.md) and the [role guide](../docs/NODE_ROLES.md). The console, Agent and Explorer have separate `--web`, `--agent` and `--explorer` switches. The [Docker entrypoint](docker-entrypoint.sh) is for the container image. |
| Monitor through a local Agent | [agent_monitor.py](agent_monitor.py) summarizes a node or devnet. [agent_consensus.py](agent_consensus.py) compares multiple observations. [agent_council.py](agent_council.py) reviews governance transactions. See the [Agent guide](../docs/AGENT_GUIDE.md) for read credentials and exit codes. |
| Review exchange deposits | [agent_receipt.py](agent_receipt.py) checks one receipt. [agent_scan.py](agent_scan.py) scans one page. [agent_outbox.py](agent_outbox.py) persists candidates and delivery checkpoints to SQLite. Keep the scripts together for their shared imports. |
| Back up and recover | [backup-rocksdb.sh](backup-rocksdb.sh) retains its historical name and requests an online MDBX snapshot through the console. Stop the node and signer before using [restore-backup.sh](restore-backup.sh). Review the target mapping with `--dry-run` and follow [deployment guidance](../docs/DEPLOYMENT.md). |
| Upgrade and observe | [rolling-upgrade.sh](rolling-upgrade.sh) coordinates two local systemd units. Read the [upgrade guide](../docs/UPGRADE_GUIDE.md) and [monitoring guide](../docs/MONITORING.md) before operating a deployment. |

The older `checkpoint-on-height.sh`, `list-checkpoints.sh` and
`restore-checkpoint.sh` work with the historical two-directory checkpoint
layout. Keep those checkpoints separate from current MDBX backups.

For an existing installation, replace process-name watchdogs with a service
manager or the node's `--supervise` mode. Follow one store with
`neo-node sync-status --storage PATH --follow`. For a one-off import, use
`neo-node --network testnet --storage PATH --import-acc FILE --import-only`.
After it exits, start the same network and store without the import arguments.
`--no-fast-sync` disables automatic package download. See
[fast sync](../docs/fast-sync.md) for indexed restores and progress reporting.

[validate-tee-sgx-runtime.sh](validate-tee-sgx-runtime.sh) runs a live SGX
test. Use a dedicated test data directory and review `--help` before running
it. The built-in profile selects MainNet and disables package download.
Specify an isolated profile with `--config` or `NEO_CONFIG` to override it.

## Compare chain data

The [native contracts](verify-native-parity.py), [syscalls](verify-syscall-parity.py),
[opcodes](verify-opcode-parity.py) and [P2P commands](verify-p2p-parity.py)
checks fetch versioned C# sources on a cache miss. Each retries transient
server errors or interrupted reads twice, after one and two seconds.
Add `--offline` to each command to require its exact source files in
`.cache/csharp-parity/`. A missing source exits with code 2. A completed
comparison with differences exits with code 1. These checks compare names
and identifiers. Use execution tests for behavior.

- [neo_verify.py](../tools/neo-verify/neo_verify.py) lists the available runner
  scripts with `list --check`. Use `state-root RUST.json CSHARP.json DIFF.md`
  for [offline root fixtures](../tools/state-root-diff/FULL-VERIFICATION-GUIDE.md).
  The `parity` and `3way` commands require the
  [client builds](../tools/parity-oracle/README.md). Select them with
  `--rust-exe`, `--csharp-dll` and, for three clients, `--go-exe`.
- [mainnet-full-validation.sh](mainnet-full-validation.sh) orchestrates imports,
  [sampled RPC checks](mainnet-full-verify.py) and campaign runs. For reference
  root archives use [download_reference_roots.py](download_reference_roots.py).
  Follow the [protocol consistency guide](../docs/PROTOCOL_CONSISTENCY.md)
  for the difference between sampling, dense replay and offline comparison.
- [find-stateroot-divergence.py](find-stateroot-divergence.py) samples
  running nodes supplied via `--local` and `--reference`. It assumes
  persistent divergence after the first mismatch. Inspect the sampled
  heights in `divergence_result.json`. If the command fails, an older
  report may still be present.
- [validate-state-roots.py](validate-state-roots.py) checks every height in an inclusive range.
  `--end 0` selects genesis. For continuous comparison use
  [continuous-stateroot-validation.py](continuous-stateroot-validation.py)
  or its [Bash wrapper](validate-stateroot-continuous.sh). Set the local and
  reference endpoints explicitly and use separate status and resume files per
  network. Start a new checkpoint when migrating from the old fixed-host loop.
- [compare-block-notifications.sh](compare-block-notifications.sh) compares
  ApplicationLogs from two running nodes. Set `LOCAL_RPC` and `CSHARP_RPC`
  on the same network, then pass `HEIGHT` or `START-END` and optionally
  `--verbose`. Both nodes must retain the logs. `SKIP_IMPORT=1` with
  `TRACE_LOG` is a separate diagnostic for an existing legacy trace.
- For TestNet, compare the same height and block hash on two TestNet RPCs
  before comparing roots. The retired RocksDB key inspectors have no direct
  MDBX equivalent. See [operations](../docs/OPERATIONS.md).
- [generate-block-test-vectors.py](generate-block-test-vectors.py) captures
  MainNet blocks by RPC into `target/vectors/mainnet_blocks.json`.
  [gen-chain-vm-vectors.py](gen-chain-vm-vectors.py) reads that capture offline.
  Use `--blocks PATH` for an older capture and `--out PATH` to write a separate
  result for review. The default result replaces `vectors/vm/chain-vectors.json`.

## Reproduce experiments

Use [bench-regression.sh](bench-regression.sh) with the
[benchmark guide](../docs/BENCHMARK_REGRESSION.md). The Linux
[NCSP comparison](benchmark/bench_ncsp_import.py) uses a local signed package,
two recorded anchors and fresh stores. See [fast sync](../docs/fast-sync.md)
before preparing inputs. The [profiling scripts](profiling/) and
[metrics collectors](benchmark/) serve separate profiling and sampling tasks.

For reproducible model checks start with [the TLC gate](../formal/ci/run_tlc_ci.sh)
or `bash scripts/verify-local.sh formal` for Coq. The
[individual model scripts](formal-verification/) also include exploratory
runs with expected counterexamples. Review their output before drawing conclusions.
