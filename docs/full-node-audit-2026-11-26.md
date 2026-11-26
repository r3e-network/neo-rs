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
| P2P peer behaviour management | **Weak** | findings 1 and 2 |
| Online backup and restore | **Weak** | finding 3 |
| Release engineering | Weak (now fixed) | finding 4 |
| Coverage visibility | **Missing** | finding 5 |
| UB detection (Miri, sanitizers) | **Missing** | finding 5 |
| Fuzz breadth | Narrow | finding 6 |
| Roadmap accuracy | Stale | finding 7 |

## Findings

### 1. P0 — Misbehaving peers are never penalised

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

### 2. P1 — Bans do not bind, and they bind the wrong peers

* `BanList::is_banned` is reached from one place only
  (`LocalNode::validate_inbound_connection`, `local_node/state.rs:701`).
  `handle_peer_timer` → `queue_outbound_connect` and `allow_new_connection`
  (`state.rs:403`) never check it, so the node still dials a banned IP and
  registers its handshake.
* Every outbound connection failure is recorded as `handshake_failure`
  (`actor.rs:179`), including a peer that restarted or a transport reset. Ten
  such failures ban the IP for one hour. `is_trusted` is not consulted.

### 3. P1 — Backups are a `tar` of a live RocksDB directory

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

`ci.yml` was left untouched because it has uncommitted changes.

## Deferred: blocked by uncommitted work

The standing policy excludes modified files from automated edits. The files
below carry local changes, so the fixes are specified here instead of applied.

### Reputation wiring (findings 1 and 2)

Files: `neo-p2p/src/p2p/remote_node.rs`,
`neo-p2p/src/p2p/task_manager/completion_flow.rs`.

1. `peer_policy.rs` (clean, can be done now): add
   `PeerFault { ProtocolViolation, InvalidData, InvalidBlock, InvalidTransaction }`
   and `PeerFault::of(&P2PError) -> Option<PeerFault>` that maps
   `ProtocolViolation` and `InvalidMessage`/`ProtocolError` to faults and
   returns `None` for `ConnectionError`, `Io`, `Timeout` and `Other`. Add a
   pure `decayed(score, elapsed) -> i32` that moves a score one point toward
   zero every ten minutes, applied in `adjust_score`.
2. `remote_node.rs::fail`: one call before `ctx.stop_self()`:
   `self.local_node.penalize(self.endpoint.ip(), PeerFault::of(&error), self.is_trusted)`.
   Stop sending `ConnectionFailed` penalties from `actor.rs`.
3. `LocalNode::penalize` (`state.rs`): record the violation, and when the
   score is below the threshold ban for one hour, escalating to 24 hours on a
   repeated offence. Trusted peers are scored but never banned.
4. Enforce bans in `allow_new_connection` and in `take_connect_targets`, so
   they bind outbound dials too.
5. `completion_flow.rs::on_relay_result`: call `penalize` with
   `InvalidBlock` / `InvalidTransaction` using the session's peer address.

Tests to add: fault classification table, decay monotonicity, trusted peers
never banned, banned IP rejected on both inbound and outbound paths.

### Fuzz targets (finding 6)

`fuzz/Cargo.toml` and `fuzz.yml` are modified locally. New targets need
`[[bin]]` entries there and a matching matrix leg, otherwise they are built
but never run. Recommended targets, in order: bounded VM execution over random
opcodes with a gas cap, MPT trie insert and proof round-trip, RPC parameter
conversion, storage key decode.

### Backup (finding 3)

`Makefile` is clean but the script it calls is not. Recommended: a
`neo-node db checkpoint` subcommand built on RocksDB `Checkpoint`, with
`make db-backup` calling it, plus a nightly job that restores the checkpoint
and opens it.

## Backlog, in priority order

Each item names the reference implementation that proves it is worth doing.

### P1 — Safety and operability

1. Reputation and ban wiring (above). *geth, reth.*
2. Consistent online backup with restore verification. *geth `geth export`,
   solana snapshots.*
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
