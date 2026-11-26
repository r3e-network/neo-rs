# Full-Node Audit — 2026-11-26

Audited commit: `3920f469c` (main) with a dirty working tree of 209 tracked files.
Scope: 34 workspace members (30 source crates), 206.7k production LOC,
118.4k test LOC.

Reference points: geth (peer scoring, storage, fuzzers, hive), reth (pipeline,
CI lanes, tooling), solana (repair, snapshots, cluster harness), neo-go (dBFT
node behaviour).

## How to read this document

Every finding names the file and line that proves it. Claims marked
*(inferred)* come from docs or directory layout and were not confirmed by
reading the executing code.

## Scorecard

| Dimension | Rating | Evidence |
|---|---|---|
| Workspace, lints, toolchain pin | Strong | `Cargo.toml`, `docs/TOOLCHAIN.md`, nextest, feature matrix |
| Protocol parity (C# / neo-go) | Strong *(inferred)* | surface-parity job, golden vectors, `vectors/vm`, mainnet replay |
| Storage tuning (RocksDB) | Good | `neo-storage/.../rocksdb/provider.rs` |
| RPC hardening | Good | body/batch/depth limits, rate limiter, gate, TLS |
| Consensus (dBFT 2.0) | Good *(inferred)* | `neo-consensus/src/service/policy/*`, cluster tests |
| P2P peer behaviour management | Weak (now fixed) | findings 1 and 2 |
| Online backup and restore | Weak (now fixed) | finding 3 |
| Release engineering | Weak (now fixed) | finding 4 |
| Coverage visibility | **Missing** | finding 5 |
| UB detection (Miri, sanitizers) | **Missing** | finding 5 |
| Fuzz breadth | Narrow | finding 6 |
| Roadmap accuracy | Stale | finding 7 |

## Findings

### 1. P0 — Misbehaving peers are never penalised (fixed)

State at the audited commit. The fix is described under *Reputation wiring*
(below).

`PeerReputationTracker` and `BanList` are fully implemented
(`neo-p2p/src/p2p/peer_policy.rs`) but almost nothing feeds them:

* The only production callers are the handshake-success and
  `ConnectionFailed` arms in `neo-p2p/src/p2p/local_node/actor.rs:149-190`.
  `reputation::PROTOCOL_VIOLATION`, `INVALID_DATA`, `VALID_BLOCK_RELAY` and
  `VALID_TRANSACTION_RELAY` are never applied.
* `RemoteNode::fail` (`neo-p2p/src/p2p/remote_node.rs:428`) handles every
  protocol violation, malformed frame and handshake timeout by logging and
  stopping the actor. No score change, no ban. An inbound peer can reconnect
  immediately; the only friction left is the connection-rate and
  per-address caps.
* Invalid blocks and transactions carry explicit TODOs:
  `neo-p2p/src/p2p/task_manager/completion_flow.rs:374` and `:390`
  ("Future: Track validation failures per peer for reputation").
* No score decay. A peer that accumulated penalties stays below the threshold
  for the life of the process.

geth scores every peer in the eth and snap subprotocols and disconnects or
bans on protocol errors; reth evicts peers on request/response failures. The
gap here is against geth and reth, not against neo-go, which is equally lax.

### 2. P1 — Bans do not bind, and they bind the wrong peers (fixed)

State at the audited commit:

* `BanList::is_banned` is reached from one place only
  (`LocalNode::validate_inbound_connection`, `local_node/state.rs:701`).
  `handle_peer_timer` → `queue_outbound_connect` and `allow_new_connection`
  (`state.rs:403`) never check it, so the node still dials a banned IP and
  registers its handshake.
* Every outbound connection failure is recorded as `handshake_failure`
  (`actor.rs:179`), including a peer that restarted or a transport reset. Ten
  such failures ban the IP for one hour. `is_trusted` is not consulted.

### 3. P1 — Backups are a `tar` of a live RocksDB directory (fixed)

State at the audited commit. The fix is described under *Consistent backups*
(below).

`Makefile:243` (`db-backup`) and `scripts/backup-rocksdb.sh:28` archive the
data directory without stopping the node and without a RocksDB checkpoint.
SST, WAL and MANIFEST files captured mid-flush can produce an unrestorable or
silently stale backup. There is no restore drill in CI. RocksDB's `Checkpoint`
API yields a consistent point-in-time copy while the node keeps running.

### 4. P1 — Release pipeline could not reliably publish (fixed)

`release.yml` built with no layer cache under a 15-minute timeout. The image is
a cold fat-LTO build of the workspace plus the RocksDB C++ toolchain, so the
job was likely to time out. It also attached no provenance or SBOM.

### 5. P1 — No coverage measurement and no undefined-behaviour lane (fixed)

`ci.yml` runs fmt, clippy, nextest, a libFuzzer smoke and cargo-deny. Nothing
reports coverage, and no Miri or sanitizer job exists.

### 6. P2 — Fuzzing covers parsing only

Five targets exist: transaction parse, script parse, message parse, NeoFS
URI, range. Nothing executes scripts, walks an MPT trie, converts RPC
parameters or runs native contracts. geth keeps dedicated fuzzers for bytecode,
RLP, transactions, keystore and CLI input under `tests/fuzzers/`.

### 7. P2 — Roadmap and metrics drift

`PRODUCTION_ROADMAP.md` still describes a two-week plan from the 22-crate
era ("1,811 TODO markers", "remove all unwrap"), which no longer reflects the
tree. Six production files still exceed 1,000 lines; the largest is
`neo-node/src/admin.rs` with 2,044 lines inside the node daemon.

## Not defects (checked and found sound)

* `neo-vm/src/execution_engine/exception.rs`: every `expect` follows an
  explicit `has_try_context` or non-empty check.
* Of 262 `unwrap`/`expect`/`panic!`/`unreachable!` sites in production code,
  the ones sampled are documented invariants (in-memory writes, checked
  slices, opcode routing defaults).
* RPC: request body limit, batch size limit, parameter depth limit, per-client
  rate limiter and a 64 KiB WebSocket frame cap are in place.
* RocksDB: checksum verification on by default, explicit byte-sized caches,
  pinned index and filter blocks, L0 write-stall triggers raised for initial
  sync.

## Changes made in this round

| File | Change |
|---|---|
| `.github/workflows/release.yml` | GHA layer cache, 60-minute timeout, `build-push-action@v6`, SLSA provenance and SBOM attestations, `id-token` permission |
| `.github/workflows/quality.yml` | New: `cargo llvm-cov` workspace coverage with lcov artifact and best-effort Codecov upload; Miri on `neo-primitives` and `neo-json` |
| `PRODUCTION_ROADMAP.md` | Replaced the stale plan with the prioritised backlog below |
| `docs/full-node-audit-2026-11-26.md` | This document |
| `neo-p2p/src/p2p/` (`peer_policy.rs`, `error.rs`, `remote_node.rs`, `local_node/`, `task_manager/`), `neo-system/.../block_processing.rs` | Peer faults are scored and bans enforced on every connection path; see *Reputation wiring* below |
| `neo-storage/src/persistence/` (`store.rs`, `store_provider.rs`, `providers/rocksdb/`) | `Store::checkpoint` and `StoreProvider::checkpoint_all`: one RocksDB checkpoint per open store |
| `neo-node/src/backup.rs`, `cli.rs`, `admin.rs`, `startup/` | Backup layout and manifest, `--backup-dir`, the console job, the in-process restore drill |
| `neo-admin/src/` (`api.rs`, `state.rs`, `tests.rs`, `ui/index.html`) | `GET /api/backup`, `POST /api/backup/start`, storage backup row on the Overview tab |
| `scripts/backup-rocksdb.sh`, `scripts/restore-backup.sh`, `Makefile`, `deployment/mainnet/scripts/backup.sh` | Backup and restore tooling on the checkpoint layout |
| `.github/workflows/backup-drill.yml` | New: checkpoint tests, in-process drill, end-to-end drill with the shipped scripts |

`ci.yml` carried uncommitted changes during the first round and was left
untouched.

## Reputation wiring (findings 1 and 2, applied in the follow-up round)

The standing policy excludes modified files from automated edits, so the first
round only specified this fix. It was applied once the tree was committed.

* `peer_policy.rs`: `PeerFault { ProtocolViolation, InvalidMessage, InvalidBlock }`
  and `PeerContribution { HandshakeSuccess, ValidBlock, ValidTransaction }`
  replace the bare score constants. A score decays one point toward zero per
  ten minutes of idleness, positive scores are capped at 100, and a repeated
  offence doubles the ban term (one hour, up to 24 hours).
* `P2PError::peer_fault` (`error.rs`) is the single classifier. Protocol
  violations, malformed frames and payloads that fail to decode are scored;
  connection failures, transport errors, timeouts and refusals by local policy
  are not.
* `RemoteNode::fail` scores the fault; `LocalNode::penalize` bans the address
  when the score reaches -100. Trusted peers are scored but never banned.
* The verification verdict of a relayed block travels back as `RelayOutcome`
  to the remote node that sent it. A block rejected on its content is scored
  as `InvalidBlock` and the session is closed. Neutral verdicts (duplicate,
  expired, not yet valid, out of memory, unable to verify, conflicts, local
  failure) are not scored. The first peer to deliver a block that passes
  verification is credited, so a peer works its way back from an earlier fault.
  Transactions are not scored: a transaction that fails verification says
  nothing about whether the relaying peer authored it, and geth does not
  penalise for them either.
* Bans bind on every path: inbound accept (`validate_inbound_connection`),
  handshake policy (`allow_new_connection`), deferred connects, `Connect`
  commands and the peer timer. IPv4-mapped addresses share the ban of the IPv4
  address, and expired bans are cleaned up by the peer timer.
* No longer scored: outbound connection failures, handshake timeouts, a
  network magic mismatch and a connection refused by local policy. A block that
  arrives with no system context reports `LocalFailure` instead of `Invalid`.

Tests: fault classification table, decay, score cap, ban escalation, trusted
peers never banned, banned address rejected by the handshake policy,
IPv4-mapped ban sharing, `relay_fault` and `relay_contribution` tables,
`IncomingBlockDisconnect::fault`, threshold reached by two protocol violations,
valid blocks working an address back from a fault.

Verification: `cargo test -p neo-p2p` 291 passed, `cargo test -p neo-system`
passed, `cargo clippy --workspace --all-targets -- -D warnings` clean,
`cargo fmt --all --check` clean (Rust 1.100.0).

Not done: the ban list and the scores are in memory and are lost on restart;
request timeouts are not attributed to the peer that failed to answer, as
geth's request lifecycle scoring does.

## Quality lanes: first local run (Windows host, 2026-11-26)

Both lanes of `quality.yml` were run on the development machine before the
first CI run, with the pinned toolchain where the lane uses one.

* Coverage (`cargo llvm-cov --workspace --lcov`): 174 test binaries, 5,639
  tests passed, no failure. Line coverage is 73.9% (109,270 of 147,824 lines in
  942 source files). The lowest crates are `neo-oracle` (41%), `tools` (48%)
  and `neo-node` (51%); the best are `neo-rpc-client` (91%) and `neo-ai-agent`
  (91%). The reputation code sits at `peer_policy.rs` 95.8%,
  `local_node/state.rs` 88.3%, `remote_node.rs` 76.9%.
* Miri (`cargo +nightly miri test -p neo-primitives -p neo-json`): 540 tests
  passed, 0 failed, 11 ignored, about 60 minutes. No undefined behaviour was
  reported. On Windows the run needs `MIRIFLAGS=-Zmiri-disable-isolation`:
  proptest's failure persistence calls `GetCurrentDirectoryW`, which Miri
  refuses under isolation. The CI runner is Linux, where the equivalent
  `getcwd` call is supported, so the lane keeps full isolation there.
* One flake seen once in three coverage runs and not reproduced:
  `neo-storage` `durable_flush_persists_wal_disabled_writes_across_reopen`
  failed to reopen its store (`Failed to rename ... CURRENT: Access is
  denied`). It is a file-handle race on Windows in the test's reopen, not a
  production path; it should be retried before a coverage floor gates CI.

The coverage floor (roadmap item 3) is not set yet: platform-specific code
moves the number between Windows and the Linux runner, so the floor should be
chosen from the first Linux CI report, with 70% as the working estimate.

## Consistent backups (finding 3, applied in the follow-up round)

A backup is a directory with one RocksDB checkpoint per open store and a
`BACKUP_MANIFEST` (`format=neo-rs-backup/1`; network, block height and hash when
the copy started, the store names with their source paths, `primary_store`).
Nothing reads the open database files at file level any more.

* `neo-storage`: `Store::checkpoint` wraps RocksDB's `Checkpoint` API.
  `StoreProvider::checkpoint_all` copies every store a provider still has open,
  in opening order, and names each copy after its source directory (a name
  clash gets a suffix). It refuses a target that exists or overlaps an open
  store, and holds only weak references, so a store the node closed is neither
  copied nor kept locked. The memory provider refuses checkpoints.
* `neo-node --backup-dir <new directory>` (`NEO_BACKUP_DIR`) writes a backup
  with the node stopped and exits. `neo-node/src/backup.rs` owns the layout:
  the manifest is written last, so a directory without one is not a backup. The
  storage marker files (`network.meta`, `version.meta`) are copied next to the
  primary store; without them a restored node could not tell which network the
  data belongs to.
* Admin console: `GET /api/backup` reports the last or running job, `POST
  /api/backup/start` starts one, and the Overview tab has a "back up now"
  button. One job at a time, on its own thread; the node keeps serving. The
  stores are copied one after another, so a derived store can be slightly
  newer than the chain store; the manifest records both heights.
* Tooling: `scripts/backup-rocksdb.sh` starts an online backup through the
  console and waits for it (`--archive` packs the result).
  `scripts/restore-backup.sh` puts a backup back: `--dry-run`, refusal while a
  `neo-node` process runs, `--to <dir>` to restore elsewhere first, and a
  replaced directory is renamed to `<dir>.pre-restore-<timestamp>`, never
  deleted. `make db-backup`, `db-restore` and `backup-rocksdb` wrap the three.
  `deployment/mainnet/scripts/backup.sh` stops the service for the checkpoint
  (`BACKUP_MODE=offline`, the default) or uses the console (`online`).
* `.github/workflows/backup-drill.yml`, on every change to the storage, node
  and admin crates and weekly: the checkpoint tests, the in-process drill, and
  the shipped scripts against a real binary: online backup, the refusals
  (existing target, target inside a store, restore while running, directory
  without a manifest), a restore, a node boot on the restored stores, an
  offline backup.

The first drill run on a real binary found two gaps, both closed: the network
marker was not written on a first boot (`check_storage_network` returned early
for a directory that did not exist yet), and the manifest recorded a relative
source path for a store opened through a relative profile path.

Tests: checkpoint is a point-in-time copy of a live store (the copy opens and
returns the source's writes, a later write is not in it), an existing target is
refused, every live store is copied in opening order, no live store and an
overlapping target fail, the memory provider refuses; manifest round trip and
format refusal, values that would add a line are refused, the target must be
new and resolves to an absolute path, a store without checkpoint support names
its backend, the primary store matches the storage path however it is spelled,
and the drill (`backup_restores_into_a_node_that_boots_on_it`: copy every
store of a running system, boot a node on the copies, read the same genesis
block and the row written before the backup; a row written after it is absent).
Console: the report is served with the token and 503 without its source, the
start action hands over the target.

Verification (Windows host, 2026-11-26): `cargo test -p neo-storage --features
rocksdb --lib` 249 passed; `cargo test -p neo-admin` 54 passed; `cargo test -p
neo-node --features full backup` 7 passed; `cargo test -p neo-node` (default
features) 269 passed. Clippy with `-D warnings` is clean for `neo-storage` (with
and without `rocksdb`), `neo-admin` and `neo-node` (default features, `full`,
`tee`, `tee-sgx`, `hsm-ledger`, `hsm-pkcs11`, and `full` plus the three optional
capabilities, each also without the default features); `cargo fmt --all --check`
is clean. The script body of the workflow was
run locally against a debug build with the `full` feature: online backup of a
running node (stores `live`, `app-logs`), existing and overlapping targets
refused, archive written and listed, restore refused while the node was up,
dry run left nothing behind, restore, node healthy on the restored stores,
second restore kept the previous copies, offline backup, directory without a
manifest refused.

Not done: the drill uses a node at height 0, so the time a checkpoint of a
mainnet-sized store takes is not measured, and a restored store is opened but
not compared block by block with its source.

## Specified, not yet applied

This fix was specified while its files carried local changes; the
specification stands as the plan.

### Fuzz targets (finding 6)

New targets need a `[[bin]]` entry in `fuzz/Cargo.toml` and a matching matrix
leg in `fuzz.yml`, otherwise they are built but never run. Recommended targets,
in order: bounded VM execution over random opcodes with a gas cap, MPT trie
insert and proof round-trip, RPC parameter conversion, storage key decode.

## Backlog, in priority order

Each item names the reference implementation that proves it is worth doing.

### P1 — Safety and operability

1. Reputation and ban wiring: done (above). Next steps are a persistent ban
   list and per-session request timeout scoring. *geth, reth.*
2. Consistent online backup with restore verification: done (above). *geth
   `geth export`, solana snapshots.*
3. Coverage baseline from the new lane, then `--fail-under-lines` so coverage
   cannot regress. *reth.*
4. Extend Miri to `neo-actors` once its tests run clean under it; add an
   ASan job for `neo-vm` and `neo-io` codecs on Linux. *reth.*
5. Binary releases next to the image: linux/amd64 and linux/arm64 tarballs
   with SHA256SUMS. The arm64 image needs a cross toolchain in the builder
   stage; QEMU alone is too slow for the RocksDB C++ build.

### P2 — Node capability

6. Fuzz breadth (above), with a corpus directory committed for each target.
   *geth `tests/fuzzers/`.*
7. RocksDB observability: periodic statistics dump, compaction rate limiter,
   Prometheus gauges for L0 file count, pending compaction bytes and write
   stall time. The options are well tuned but invisible to operators.
   *geth, reth.*
8. Multi-node sync simulation: a private 4-to-7 node network started in CI
   that reaches consensus and syncs N blocks, including one node joining late
   and one going offline. Consensus cluster tests exist; the full node path
   does not. *geth hive, solana local-cluster.*
9. Finish the large-file split: six files remain above 1,000 lines, starting
    with `neo-node/src/admin.rs`, which should move to `neo-admin`.

### P3 — Performance and architecture

10. A reth-style staged description of initial sync (import, verify, commit)
    with per-stage metrics and resumability, building on the existing
    prefetch pipeline and ACC import. *reth staged sync.*
11. State-root verification as a background stage on historical ranges
    rather than only on the tip. *reth, solana ledger-tool verify.*
12. Continuous differential fuzzing against the C# engine and neo-go for
    block outcomes, beyond fixed golden vectors. *reth hive, geth evm tests.*
