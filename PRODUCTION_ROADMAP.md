# Production Roadmap

State of the tree, and what stands between it and a mainnet-grade Neo N3 full
node. The evidence behind every item is in
[`docs/full-node-audit-2026-11-26.md`](docs/full-node-audit-2026-11-26.md).

## Snapshot (2026-11-26)

| | |
|---|---|
| Workspace | 34 members, 30 source crates, 206.7k production LOC |
| Tests | 118.4k LOC, run with nextest in CI |
| Toolchain | Rust 1.100.0 pinned, edition 2024 |
| Gates | CI, fifteen minutes at most per job: fmt, clippy with warnings as errors, nextest, forward-compatibility check, cargo-deny, surface parity, protocol goldens. On the developer's machine (`scripts/verify-local`): feature matrix, feature-gated tests, Miri, coverage. By hand or on change: libFuzzer smoke, benchmarks, formal verification, backup drill |
| Releases | `v*` tag to `ghcr.io` with provenance and SBOM |

## P1 — Safety and operability

| # | Item | Done when |
|---|---|---|
| 1 | Peer reputation and bans wired to protocol failures (**done**) | A peer that sends malformed frames or invalid blocks is penalised, then banned; the ban holds on inbound and outbound paths; trusted peers are never auto-banned. Remaining: the ban list survives a restart |
| 2 | Consistent online backup (**done**) | `neo-node --backup-dir`, the admin console and `make backup-rocksdb` take a RocksDB checkpoint of every open store; `backup-drill.yml` restores one and boots a node on the copies on every change to the backup code. Remaining: a timed restore of a mainnet-sized store |
| 3 | Coverage floor | `scripts/verify-local coverage` reports a number and fails below it |
| 4 | UB detection | Miri passes on the foundation crates; an ASan lane runs the VM and codec tests on Linux |
| 5 | Signed binaries | Each tag publishes linux/amd64 and linux/arm64 tarballs with SHA256SUMS |

## P2 — Node capability

| # | Item | Done when |
|---|---|---|
| 6 | Fuzz breadth | VM execution, MPT trie, RPC parameter conversion and storage key decode each have a target that runs in CI |
| 7 | Storage observability | L0 file count, pending compaction bytes and write-stall time are exported as metrics |
| 8 | Multi-node sync simulation | CI starts a private network, a late node catches up, a node restarts and recovers |
| 9 | Large-file split | No production file above 1,000 lines; `neo-node/src/admin.rs` moves to `neo-admin` |

## P3 — Performance and architecture

| # | Item | Done when |
|---|---|---|
| 10 | Staged initial sync | Import, verify and commit are separate resumable stages with per-stage metrics |
| 11 | Historical state-root verification | The state validator can audit a block range in the background |
| 12 | Differential execution fuzzing | Block outcomes are compared against the C# engine and neo-go continuously, not only on fixed vectors |

## Standing rules

* Optional capabilities stay opt-in and each one has a CI feature-matrix leg.
* Every security change ships with call-chain tests whose executed counts are
  non-zero.
* Files with uncommitted changes are not touched by automated fixes; their
  pending work is listed in the audit document.
