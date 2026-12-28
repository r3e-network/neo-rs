# Neo N3 Protocol Consistency Verification

## Overview

**Goal:** make neo-rs ↔ official C# Neo N3 **state-equivalent** in a way that is
**machine-verifiable**, not marketing language.

A claim of “100% protocol consistency” is allowed **only** when all of the
following are true for the claimed height range `[0, H]`:

1. Rust node (or offline replay) produces a **state root** at every height `h ∈ [0, H]`.
2. That root **byte-for-byte equals** the C# reference root for the same `h`
   (from a trusted C# node / seed / committed golden file).
3. The comparison is **fail-closed**: any mismatch, missing local root, or
   unreachable reference for a required height is a hard failure (non-zero exit).
4. Evidence is **reproducible** (script + inputs + recorded report artifact).

Until that holds through tip (or a declared `H`), do **not** claim full MainNet
protocol equivalence. Partial verified ranges may be claimed only as
`verified contiguous [0, H]` with the report attached.

## Why state roots

If two honest Neo N3 nodes execute the same blocks and disagree on
`getstateroot(h)`, their contract storage / MPT diverged. Peers will disagree on
application state even if block hashes still match. State-root equality is the
authoritative cross-implementation consistency signal.

## Verification ladder

| Level | What it proves | Gate |
|-------|----------------|------|
| L0 | Serialization / hashes / vectors | Always-on unit/CI tests |
| L1 | Real MainNet block bytes → header/merkle/hash | `protocol_compliance` CI |
| L2 | Dense C# golden roots committed + RPC/DB compare tooling | Scripts + fixtures |
| L3 | Contiguous Rust↔C# roots for `[0, H]` with zero mismatches | Operator / nightly with synced DB |
| L4 | Continuous tip follow vs C# seeds, mismatch halts promotion | `continuous-stateroot-validation.py` |

**100% claim** ≡ L3 with `H = tip` (or L4 with verified contiguous history from genesis and no open divergence).

## RPC sampling and offline replay

The [local validation profile](../config/mainnet-full-validation.toml) binds
RPC and P2P to loopback and has no seeds or automatic downloads. Its RPC
settings allow 40 connections and 100 requests per second with burst 200.
The values are explicit in the profile. A generated plugin file is unnecessary.

| Command | Inputs | Evidence |
|---|---|---|
| `scripts/mainnet-full-validation.sh verify` | Running local RPC and `REFERENCE_URL` (one or more comma-separated endpoints). | Samples every `VERIFY_STRIDE` heights (minimum and default 100) with `VERIFY_PARALLEL` workers (1–40, default 32). The report lists the sample count and never claims a contiguous range. |
| `scripts/mainnet-full-validation.sh campaign` | Uncompressed `chain.0.acc` and complete `REFERENCE_FILE` with a root at every height from genesis. | A fresh canonical `mainnet-state-verifier` replay compares each executed root. The report checks the summary, contiguous audit records and package boundaries. It makes no receipt claim. |

### MainNet ACC imports

A strict `neo-node --import-acc` replay from genesis has stopped at MainNet
height **5,209**. A run through 5,208 does not exercise that block. The
[historical transaction comparison](OPTIMIZATION_REVIEW.md#执行回执复核)
found four transactions through height 6,000 that failed independent
admission checks at heights 5,209, 5,219, 5,782 and 5,785. Their historical
execution results were `HALT`, `HALT`, `FAULT` and `HALT`, respectively.
Resuming from an earlier checkpoint still checks the affected blocks.

The wrapper's `import` and `all` steps use the strict node importer. They
do not read `REFERENCE_FILE`. Neither StateService nor `NEO_REFERENCE_ROOTS_RPC`
compares every imported block with a C# export. The `--trusted-state-root`
flag pins an NCSP checkpoint. For production, prefer a
[verified NCSP package](fast-sync.md#choose-a-source) that covers the role's
required history. Preserve the existing store and restore into fresh directories.

To build a new NCSP v4 export source with the exchange indexes, use
[`--indexed-source`](../tools/state-root-diff/README.md#indexed-source)
in the source tree. This separate offline replay requires a pinned archive
from genesis and checks header witnesses after genesis, state roots and
execution receipts through the package tip. It preserves the block history
and prunes the state trie. See the [restore checks](releases/v1.3.0-validation.md#indexed-replay)
for the heights and receipt fields exercised.

### Compare a MainNet prefix offline

Use the source tree, Bash and Python 3.11 or later. The native release does
not include `mainnet-state-verifier`. Prepare an uncompressed MainNet ACC
from genesis and an independently trusted C# reference export covering
every height through 6,000. The [reference file check](#checking-a-reference-file)
validates format and coverage. Verify the origin of both inputs separately.
Run from the repository root with `NEO_IMPORT_STOP_HEIGHT` unset.

```bash
cargo build --locked --release -p state-root-diff --bin mainnet-state-verifier
ACC_FILE=data/bootstrap/chain.0.acc REFERENCE_FILE=data/reference_stateroots.jsonl \
  CAMPAIGN_STORE=data/mainnet-audit CAMPAIGN_END=6000 \
  bash scripts/mainnet-full-validation.sh campaign
```

Check for `status=clean` in the campaign report and `reference_roots_compared=6001`
in the run's `last-run.json`. The audit store does not populate the node's
application logs or token indexes. Keep it separate from production storage.
When running the verifier directly, supply `--reference-roots FILE` for
this comparison. Without it, offline replay alone checks no external roots.

Set `NEO_STATE_VERIFIER_BIN` to use a different binary path.
A longer reference export is acceptable when extra heights are the
only issue. Each invocation uses its own `run-*/store` under `CAMPAIGN_STORE`
(default `data/mainnet-full-validation`). Budget for the ledger and per-height
audit stream on each run. `CAMPAIGN_START` limits the reported range, while
execution and comparison always begin at genesis. The success marker refers
to the specific report in `outputs/`. A missing reference height, an early
stop before `CAMPAIGN_END` or a divergence yields a nonzero exit without a
verified prefix. The normal import marker remains independent.

### Sample a running node

For a prefix the node can import, build `neo-node` and run `import`,
`node-start` and `verify` with the same `DATA_DIR`. The `all` workflow also
checks and extracts the downloaded archive first. For a bounded run, set
`NEO_IMPORT_STOP_HEIGHT` and `VERIFY_END` to the same inclusive height.
Use `height` to inspect the partial marker. Increase the limit and repeat
`import` to resume. `verify` reuses matching checkpoints in that
directory and writes separate reports even on immediate retries. Set
`REFERENCE_URL` explicitly for an isolated run. Omitting it selects the
public defaults. The standalone Python verifier retains its stride of 1.

For a custom node TOML without `DATA_DIR`, the wrapper uses `[storage].path`
for the MDBX store, local progress files and PID. Explicit `DATA_DIR` overrides
the profile for both import and startup. Keep import summaries at info level.
The wrapper accepts a completed import only after the current process reports
a final height covering the requested prefix and the store has been persisted.
A cached marker also requires the same package, configuration, node binary and
MDBX file metadata. It only avoids redundant work. It cannot establish the
correctness of the database or the authenticity of an archive.

The combined `all` command checks the archive's published MD5 for accidental
damage. Supply `ACC_MD5_EXPECTED` for a different export. An existing
`ACC_FILE` must match the ZIP payload before the wrapper uses it. A mismatch
stops the run and preserves the file. Choose a separate output path to
extract another archive. If you have only a raw `.acc`, use `import` directly.
Before sampling, `all` requires the local RPC tip to cover `VERIFY_END`
even when the last sampled height is lower.

### Choosing a checkpoint

The wrapper uses `$DATA_DIR/verify-checkpoint.json` by default. Large runs
can use `VERIFY_CHECKPOINT_DB=/path/to/progress.db` with `verify` or `all`.
When calling `scripts/mainnet-full-verify.py` directly, choose one of
`--checkpoint FILE` (JSON) or `--checkpoint-db FILE` (Python `sqlite3`).
Use a fresh path for each RPC setup and network. Existing JSON and SQLite
files are not interchangeable. Start a new checkpoint when the chain or
data source behind a URL changes. A resume reuses successful comparisons
without querying those heights again.

SQLite stores one binary root per matching height. It checks the schema,
endpoints, integrity and row count on open, then looks up missing samples
in windows of up to 4,096 heights. Opening still scans the database.
Both modes persist the first match, then batch up to 1,024 matches or
15 seconds checked on each new match, and flush at shutdown. A sudden
stop can require rechecking the last batch. The report keeps individual
failures, so memory usage can still grow with a large number of failures.

Use one writer per checkpoint. Its sibling `.lock` file can remain on disk
after the process exits. Concurrent writers fail before dispatching queries.
Retry after the active writer finishes. The sampler rejects matching local
and reference endpoints, including known loopback aliases. Operators must
still select independent upstreams.

### Checking a reference file

For a file covering exactly heights 0 through 200, the following command
only scans local files. Set `--end` to the actual final height for a longer
file. The standalone gate rejects extra heights. The prefix campaign above
checks for that single exception separately.

```bash
python3 scripts/download_reference_roots.py --verify-only --start 0 --end 200 \
  --output data/reference-0-200.jsonl
```

For a download, omit `--verify-only` and specify `--seeds`. Bare names
use port 10332 by default. Explicit URLs preserve their path and query,
with default ports 80 and 443 for HTTP and HTTPS. Each response must identify
the requested height. Duplicate, out-of-range or malformed rows in an existing
file stop a resume before new downloads. Inspect the file and retain the
original evidence. Any nonempty failure log blocks completion. For a retry,
choose a fresh `--failed-output` for both the download and its follow-up
`--verify-only` check. Passing the file check proves coverage and format.
Only a separate replay compares those roots with the local execution.

To exercise the offline tests without contacting public RPC endpoints, run
`bash scripts/verify-local.sh offline` or `./scripts/verify-local.ps1 offline`.
These checks use temporary files and simulated responses. The shell wrapper
tests require POSIX Bash and also run in CI on Ubuntu. The `parity` lane runs
these checks before its live checks.

The former expected-stop
heights (5107 `CommitteeInfoContract.setInfo`, 21373 GasToken fee-burn, 980196,
1465790) all **matched** in the 2026-11-20 contiguous persisted-root sweep
[0, 13,141,250] (`reports/mainnet-replay-root-sweep`); see
`docs/protocol-consistency/STATUS.md`.

## API / tooling reference

| Tool | Role |
|------|------|
| `scripts/download_stateroots.py` | Fetch C# `getstateroot` → `data/reference_stateroots.jsonl` |
| `scripts/compare-local-csharp-rust-stateroots.py` | Batch RPC compare local Rust vs C# |
| `scripts/continuous-stateroot-validation.py` | Fail-closed continuous compare while syncing |
| `scripts/verify-protocol-consistency.py` | Orchestrator: golden refresh, compare, report |
| `tools/state-root-diff` (`state-root-sweep` bin) | Offline persisted-root sweep: replay DB vs `reference_stateroots.jsonl`, fail-closed, read-only |
| `neo-vm/tests/vm_vector_regression.rs` | Always-on `cargo test` gate replaying the VM differential corpus (99 diff + 708 chain vectors), pinned census + determinism |

### Environment

- `NEO_RUST_RPC` — local neo-rs RPC (default `http://127.0.0.1:10332`)
- `NEO_CSHARP_RPC` — C# reference (default `http://seed1.neo.org:10332`)
- `NEO_BULK_ROOT_DB_PATH` / `NEO_BULK_ROOT_MAX_HEIGHT` — bulk DB test overrides

## Design

1. **C# is oracle** for MainNet state roots (official seeds / self-hosted C# node).
2. **Never skip heights** in a claimed contiguous range.
3. **Known-bad local DB** must not be used to greenwash: if storage is stale,
   re-sync or cap `H` explicitly in the report.
4. Divergence handling: stop sync promotion → open reproducer → fix → re-verify
   contiguous range from last good height.

## Behaviour lane (application logs)

State roots cover every storage write, but not execution output that never reaches
storage: notifications, result stacks, exception text. The behaviour lane compares
`getapplicationlog` for the block (OnPersist/PostPersist) and every transaction.

As of 2026-12-23, live ApplicationLogs on `data/mainnet-fullsync` match C# for
`[15950656, 15950967]`. Fresh receipt replay matches C# for `[0, 44538]`.
Heights `[44539, 15950655]` still need receipt coverage; see
`reports/mainnet-diff-20261223/summary.md`.

```bash
python scripts/verify-protocol-consistency.py compare-applogs \
  --local http://127.0.0.1:10332 --start 0 --end 200000 --stride 1
```

- Compared per execution: `trigger`, `vmstate`, `exception`, `gasconsumed`,
  `stack`, `notifications` (key case and hex case normalised).
- Fail-closed: any difference, any log missing on either side, or zero compared
  items fails. A height whose fetches failed is retried; a field mismatch
  stops the run on the first attempt. `--collect-all` keeps scanning.
- Each finished height is appended to
  `docs/protocol-consistency/reports/compare-applogs-<start>-<end>-s<stride>.jsonl`.
  A later run of the same range skips heights already marked ok and rechecks
  failures. The JSON report passes only when that journal covers every height.
- The Rust side needs ApplicationLogs enabled. The node registers
  ApplicationLogs and TokensTracker, then persists genesis, then imports.
  Persisting genesis inside `NeoSystem` construction drops height 0: the
  ledger already contains it, and `.acc` import skips `declared_index <=
  local_height` without executing it. `NEO_EXIT_AFTER_GENESIS=1` persists
  genesis on a scratch chain that shares the ApplicationLogs path and exits,
  which writes the missing genesis log into an existing store.
- Import runs in fast-sync mode, which skips committing handlers unless they
  opt in. `ApplicationLogsService` opts in, and each import checkpoint flushes
  its store, because the import `fast_sync` MDBX profile defers synchronous flushes until checkpoint boundaries.
- Successful OnPersist and PostPersist are recorded as `vmstate=HALT`. The
  engine starts in `BREAK` and those triggers do not enter the VM loop; C#
  `Execute` still reports `HALT`. Logs already stored as `BREAK` can be
  repaired in place with `NEO_REWRITE_PERSIST_VMSTATE=1`, which rewrites only
  those two triggers and then exits.
- C# `ContractManagement.OnDeployAsync` awaits `_initialize` and `_deploy`
  before `SendNotification` of `Deploy` or `Update`. Those user-contract
  notifications therefore precede the native `Deploy`/`Update` event. Rust
  runs that hook to completion inside `deploy`/`update` before emitting the
  native event. Queuing it until after `System.Contract.CallNative` returns
  records the native event first.
- C# `SendNotification` stores `state.DeepCopy(asImmutable: true)`. A `Buffer`
  becomes a `ByteString` with the same bytes. Rust notification cloning does
  the same conversion. Leaving the `Buffer` in the log fails application-log
  compare even when the bytes match, as at mainnet height 10550
  (`OnDeploy` argument `AQc=`). Logs already stored by the older importer
  keep `Buffer` and emit that native event before the hook. Repairing them
  rewrites `Buffer` to `ByteString` and, when a transaction execution contains
  exactly one ContractManagement `Deploy` or `Update`, moves that event to the
  end of the notification list. A calling script that notifies again after the
  hook still fails the compare, so the repair does not hide that case.
- C# `ApplicationEngine.AddFee` faults with `InvalidOperationException`
  (`Insufficient GAS.`). Application logs store
  `Exception.InnerException.Message`, or `Exception.Message` when there is no
  inner exception. Rust gas faults (`Gas exhausted: used N, limit M`,
  `Insufficient gas: required N, available M`, `Gas limit exceeded`,
  `Out of gas`, `VM exceeded gas limit during execution`) are stored as that
  same string. A trailing VM diagnostic ` [ip=N]` or
  ` [ip=N opcode=NAME eval_depth=N]` is removed; C# does not put the
  instruction pointer in the exception text. `NEO_REWRITE_GAS_EXCEPTION=1`
  rewrites those stored strings in place and then exits. C# `OpCode.ASSERT`
  throws `ASSERT is executed with false result.` (with the period). Rust's
  `AssertFailed` display text omits that period; the stored log uses the C#
  sentence. A missing contract method is the same kind of text difference.
  C# `CallContract` throws
  `Method "name" with N parameter(s) doesn't exist in the contract 0xhash.`
  Rust used to store the VM wrapper around that fault:
  `Interop service error: service System.Contract.Call, error: Invalid operation: Method 'name' with N parameter(s) doesn't exist in the contract UInt160(0xhash).`
  The stored log keeps the C# sentence. `NEO_REWRITE_GAS_EXCEPTION=1` rewrites
  a log that still has the wrapper. Other exception texts stay unchanged so a
  real message difference still fails the compare.
- Genesis OnPersist notifications are part of native initialization: each
  active native contract is initialized, then ContractManagement emits
  `Deploy`. Those events have no transaction container and must still be
  stored. The NEO total-supply mint emits `Transfer` to the standby BFT
  account during that contract's initialization, immediately before its
  `Deploy` notification. Engine construction must not initialize natives,
  or those mint events are recorded before any `Deploy`.
- Tests: `scripts/tests/test_verify_protocol_consistency.py`.

## Runtime divergence gate (live nodes)

Replay campaigns prove history; a running node has no reference file. Its live
oracle is the StateValidator-signed `StateRoot` broadcast by the network.

**Behaviour.** When `StateStore::on_new_state_root` receives a root whose witness
verifies against the designated StateValidators at that height, and the local
root for the same height has a different hash, the node:

1. persists a divergence record (state store key `0x05`: height, local root,
   validated root) so a restart cannot clear it;
2. logs at `error` and counts it in `state_root_divergences` metrics;
3. refuses every later local state-root update, so block persistence stops with
   `state root divergence at height H ...` instead of building more state on a
   fork that the network does not agree with.

C# StateService silently rejects such a root and keeps going. Halting is
deliberately stricter: a node whose state differs from a validator-signed root
must not keep serving or extending that state.

**API.** `StateStore::state_root_divergence() -> Option<StateRootDivergence>`
returns the recorded divergence. Unsigned roots, roots failing witness
verification, and roots for heights without a local root never trigger the gate.

**Recovery.** Investigate the height with a reproducer, fix, then resync the
state store (the record lives in it).

**Tests.** `state_store::tests::validated_root_mismatch_halts_local_root_updates`
covers the record, its persistence across a reopened store, and the refusal of
further local updates; `verifies_state_root_witness_against_designated_state_validators`
covers the matching path.

## Usage examples

```bash
# Refresh committed golden checkpoints (small, CI-friendly)
python scripts/verify-protocol-consistency.py refresh-goldens

# Compare a running neo-rs node to C# for a contiguous range (fail-closed)
python scripts/verify-protocol-consistency.py compare-rpc \
  --local http://127.0.0.1:10332 \
  --reference http://seed1.neo.org:10332 \
  --start 0 --end 10000

# Continuous validation while syncing (halts reporting on first mismatch)
python scripts/continuous-stateroot-validation.py --once \
  --local http://127.0.0.1:10332 \
  --reference http://seed1.neo.org:10332
```

## Test coverage / evidence

- L0/L1: existing `neo-core` protocol compliance tests in CI.
- L2: `tests/fixtures/protocol_consistency/csharp_stateroot_goldens.jsonl` + orchestrator.
- L3/L4: require a synced neo-rs with StateService; reports under
  `docs/protocol-consistency/reports/`.

## Current status (authoritative)

See `docs/protocol-consistency/STATUS.md`. The contiguous persisted-root sweep
(2026-12-23) verified **[0, 15,950,486]** with zero mismatches (offline, read-only
DB; `reports/mainnet-full-height-20261223`). **State-root equality through that
tip is proven.** **100% protocol equivalence is still not proven**: the behaviour
lane (applog compare) remains open, and the sweep is offline persisted-root
equality rather than a fresh genesis replay in the same session.
