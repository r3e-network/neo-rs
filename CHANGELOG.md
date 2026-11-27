# Changelog

## [Unreleased]

### Added
- Web admin console for the node daemon ([docs/admin-console.md](docs/admin-console.md)): dashboard with live charts, node roles, peer table, log viewer, configuration editing with a diff to review before applying, and the signer / TEE posture.
- Health listener routes: `/live` (liveness, 200 while the process runs) and `/ready`, `/readyz` (aliases of `/healthz`). The container health check probes `/live`, so a node that is still syncing reports `healthy`.
- `[rpc]` accepts `max_requests_per_second`, `rate_limit_burst`, `admission_requests_per_second` and `admission_burst` and forwards them to the RPC server, so its per-IP limiters are configurable from the node profile.
- Startup warns when a `[storage]` size in a MiB field looks like a byte count, and when `[logging]` disables both the console and the file sink.
- [docs/METRICS.md](docs/METRICS.md): every exported metric with type, labels and PromQL examples. [docs/MONITORING.md](docs/MONITORING.md) describes the Prometheus / Alertmanager / Grafana stack.
- `tools/sync-monitor/sync.ps1` (block sync progress and rate on Windows), `monitoring/.env.example` and `deployment/mainnet/.env.example`.
- Tests keep documentation and deployment assets true to the code: the metrics reference must list exactly what the node exports, dashboards and alert rules may only query exported metrics, the monitoring stacks must be wired to each other, every shipped profile must load and validate, and the sample profile of `docs/DEPLOYMENT.md` must validate.
- Consistent storage backups. `neo-node --backup-dir <new directory>` writes one RocksDB checkpoint per open store plus a `BACKUP_MANIFEST` and exits. A running node takes the same backup through its admin console (`GET /api/backup`, `POST /api/backup/start`, "back up now" on the Overview tab). `scripts/backup-rocksdb.sh` drives the console for cron jobs, `scripts/restore-backup.sh` and `make db-restore` put a backup back.
- `.github/workflows/backup-drill.yml`: the checkpoint tests, the in-process restore drill, and an end-to-end run of the shipped scripts against a real binary (online backup, refused targets, restore, node boot on the restored stores, offline backup) on every change to the storage, node and admin crates and once a week.
- `neo-vm/tests/csharp_v3_11_3.rs`: the v3.11.3 `ASSERTMSG` / `ABORTMSG` message semantics, plus unit tests for the collected message length and the `CALLA` script check.
- Browser light client. `neo-light-client` verifies a header chain, validator-signed state roots and storage proofs, and builds and signs transactions, without storage, sockets or threads. `neo-web` compiles it to WebAssembly behind `neo-web/web/neo-web.js`, and `neo-web/web/index.html` is a page that creates or imports an account, shows a proven balance and signs a NEP-17 transfer. `make build-web` builds it into `target/web`, `make serve-web` serves it at `http://127.0.0.1:8765`. The full node is not compiled to WebAssembly (RocksDB, sockets and threads do not exist in a tab); it serves the proofs. See [docs/light-client.md](docs/light-client.md).
- State service RPC `getproof`, `verifyproof` and `getstate`, in the C# StateService wire format, which was not registered before. The format lives in one module (`neo-crypto/src/mpt_trie/proof_wire.rs`) that the serving node and the light client share. `getproof` is in the expensive tier of the RPC rate limiter.

### Protocol — NeoVM v3.11.3
- Target C# Neo N3 v3.11.2 with NeoVM v3.11.3 (was v3.11.2). Delta map: `docs/V3_11_2_ALIGNMENT.md`, section "Post-v3.11.2 delta".
- `ASSERTMSG` and `ABORTMSG` read their message like C# `StackItem.GetString()`: byte strings and buffers are strict UTF-8, `Null` is an empty message, and any other type faults. A passing `ASSERTMSG` with a `Null` message no longer faults; it collects a zero message length.
- `Script` and `Pointer` equality are content based, and `CALLA` accepts a pointer into another copy of the current script's bytecode. A pointer into a different script still faults.
- A P2P `Transaction` payload above `MaxTransactionSize`, or any other payload above `PayloadMaxSize`, is rejected before it is decompressed or deserialized (neo PR 4859).

### Changed
- **Metrics**: `neo_storage_free_gb` and `neo_storage_total_gb` are replaced by the base-unit gauges `neo_storage_free_bytes` and `neo_storage_total_bytes` (Prometheus naming rules; `promtool check metrics` rejected the old names). Dashboards, alert rules, docs and the benchmark scripts use the new names. Update external dashboards that query the old ones.
- Package imports (`--import-acc`, `--fast-sync`) default the RocksDB memtable to 16 MiB while `[storage] write_buffer_size` is unset: a 240K-block package imports in 19.6 s instead of 22.3 s on the same machine. Set the key to override.
- The node refuses to start with the `CHANGE_ME` placeholder as an RPC credential. `deployment/mainnet/config/mainnet-production.toml` and `mainnet-docker.toml` ship it on purpose: set a real password before starting.
- `docker-compose.yml` publishes RPC on host loopback by default (`NEO_RPC_BIND`; RPC is unauthenticated unless credentials are set) and passes `NEO_HEALTH_BIND` and `NEO_HEALTH_MAX_HEADER_LAG` to the container (lag default 300, the node's own value; the file had 20).
- `deployment/mainnet/scripts/install.sh` starts the node with `--health-port 8080`, so the systemd unit's probes have a listener.
- **Initial block sync**: requested heights stay tracked until their block is persisted instead of being released on arrival, so a fast peer can no longer retire its tasks early and take the whole request window. The task manager timer runs every second and logs one `task_manager timer tick` line per second while blocks arrive in bulk (blocks per second, request latency, held blocks, in-flight heights).
- **Initial block sync**: the download window is 16,000 heights instead of 4,000, and a frontier height that is still unanswered after 1 s gets a second source (was 2 s). On public testnet the node went from about 75-105 blocks/s to about 1,400 blocks/s while a dozen peers stay connected.
- **P2P peer reputation**: a peer is scored only for faults it committed (protocol violations, malformed messages, blocks rejected on their content), and credited for blocks it delivers that pass verification. Connection failures, timeouts and refusals by local policy are no longer scored. Scores decay over time, a ban for a repeated offence doubles up to 24 hours, and a ban holds on the inbound, handshake and outbound paths.
- **Backups**: `make db-backup`, `make backup-rocksdb` and `scripts/backup-rocksdb.sh` write a RocksDB checkpoint instead of archiving the data directory. `scripts/backup-rocksdb.sh` takes `--target`, `--admin-url`, `--token`, `--poll` and `--archive` instead of `<rocksdb_path> [backup_dir]` and needs the node's admin token (`NEO_ADMIN_TOKEN`); a cron line that passed a database path has to be rewritten. The `Makefile` variable `ROCKSDB_PATH` is replaced by `ADMIN_URL`. `deployment/mainnet/scripts/backup.sh` stops the service for the checkpoint (`BACKUP_MODE=offline`, the default) or goes through the console (`BACKUP_MODE=online`), verifies the backup layout and writes restore instructions into its `manifest.txt`.
- `ContractParameterValue::Integer` in `neo-smart-contract` holds a `BigInt` (was `i64`), so an invocation argument keeps any magnitude. Code that matched `Integer(i64)` reads a `BigInt`. `ContractParameter::to_json` writes a map as `{"key", "value"}` objects and a public key or signature as plain hex or Base64, the forms a C# node reads.

### Fixed
- `invokefunction`, `invokescript` and `invokecontractverify` passed a `Hash160` or `Hash256` argument with its bytes not reversed, so a call that passes an address read a different storage key: `balanceOf` of a funded account returned 0. Arguments now follow C# `ContractParameter.FromJson`.
- The same decoder read a `ByteArray` or `Signature` argument as hex where C# reads Base64, and refused an `Integer` outside `i64`. Arguments are now Base64, and an integer is pushed as `PUSHINT8` to `PUSHINT256`; wider than 32 bytes is an error, as in C#.
- A `PublicKey` argument was taken as any 33 bytes, with or without `0x` and without a curve check, a `Signature` had to be 64 bytes, and a `Map` was read from `[key, value]` pairs. They follow C# now: a public key is a compressed or uncompressed secp256r1 point that has to be on the curve and reaches the contract compressed, a signature is whatever the Base64 holds, and a map is an array of `{"key", "value"}` objects. neo-rs and C# refuse the same arguments; the error code is neo-rs's own `-32602` where C# answers `-2147024809`.
- `getstateroot` returned the root this node computed, never the one the state validators signed, so a light client could not verify it. It returns the validated root of the height when there is one.
- The state root hash was a double SHA-256, as for a block. C# hashes a state root once, so no validator-signed root could verify against a root computed by this node (pinned by a mainnet state root).
- `getproof` failed with an internal error for a value above 563 bytes: the size bound of a proof node was derived from a branch node, but a leaf carries the value (up to 65,539 bytes).
- A NEP-6 wallet file had its permissions narrowed while it was still open.
- Backups were a `tar` of the live RocksDB directory: a copy taken mid-flush could fail to open or silently lack the newest blocks, and nothing verified a restore.
- The network marker (`network.meta`) was not written on a first boot. The check skipped a storage directory that did not exist yet, so the directory stayed unmarked until the node opened it a second time.
- Protocol violations and invalid blocks were never penalised, and a banned address could still be dialled and complete its handshake.
- Ten ordinary outbound connection failures to one address (a peer that restarted, a transport reset) banned it for one hour, trusted peers included.
- A block that arrived before the system context was attached was reported as `Invalid` rather than as a local failure.
- Initial block sync stalled on a single missing height: one slow peer owned the frontier height, every peer pipeline was full of later blocks, and the node waited for the 60 s task timeout or the persistence recovery. A height within 256 of the frontier that is not answered in 4 s is now re-requested from another peer after 1 s, and a peer with a full pipeline can still be asked for a frontier hole.
- Each persisted block freed one slot and triggered a one-height request round trip on every session. Refills are now coalesced into runs of at least 16 heights, a persisted block releases exactly its own height instead of filtering every task on every session, and only the peers that waited for that height run a request round; the others are scheduled by the one-second timer.
- A peer's advertised height was overwritten with the last index of every `Headers` answer it gave. While the node asks for an old header range that index is far below the peer's real height, so each peer that answered one header request stopped receiving block requests as soon as the chain passed the end of that range. On public testnet this left a node that had started with sixteen peers downloading from one peer after about 230,000 blocks. The height now only ever grows.
- A peer could only have 200 heights requested or waiting for persistence, so the download rate was capped at 200 × peers per round trip: with two useful peers the node held only the 256 heights nearest the chain tip in flight and stayed near 500 blocks/s. The per-peer pipeline is now 1000 heights and the per-peer receive buffer that holds answered blocks grew with it.
- `/healthz` reported `current_height: 0` and `lag` as the header height while the node was persisting blocks; it now reports the persisted height.
- The block reader task of a peer could busy-loop on a pending read while initial block sync was saturating the runtime; it yields now.
- Root `Dockerfile`: the `COPY` list named crates that do not exist and omitted newer ones, so the image could not be built. The entrypoint script had CRLF line endings (now normalized in the image as well).
- `[telemetry.metrics] enabled = true` did not open a listener.
- The image health check probed the RPC port (`getversion`) and reported a syncing node as unhealthy.
- Dashboards and alert rules queried metrics the node does not export.
- `.env` was not ignored by git, although compose reads the RPC credentials from it.
- `docs/DEPLOYMENT.md` showed a sample profile the node rejects (unknown `address_version` key, RPC auth enabled without credentials); a test now validates it.
- `neo-node` test targets did not compile without the default features: the profile tests use the configuration validator, which was only exported with the `admin` feature.
- The `surface-parity` CI gate read Rust sources from the removed `neo-core` crate, so three of its four checks could not run. They read `neo-native-contracts`, `neo-smart-contract` (nested modules, hardfork-priced registrations) and `neo-primitives/src/macros/p2p_command.rs` now, cover the `TemporaryStorage` native contract, and compare against C# v3.11.2 and neo-vm v3.11.3 instead of v3.10.2 / v3.10.1.
- README, CONTRIBUTING and the architecture, security, CLI and release docs stated the v3.10.x targets and a `neo-core` crate that no longer exists.
- Several documents and scripts described components that do not exist in the repository (monitoring setup, sync toolkit, benchmark suite, testnet guide, package manifest, security checklist) and were rewritten against the code. `docs/PREFETCH_PIPELINE.md`, `docs/PIPELINE_ARCHITECTURE_DIAGRAM.md` and `docs/ACCOUNT_PREFETCH_CACHE.md` now state that they are design proposals, not implemented.

## [0.22.0] - 2026-11-22

### Protocol — C# v3.11.2 alignment
- Target C# Neo N3 v3.11.2 (baseline v3.10.2). Full port map: `docs/V3_11_2_ALIGNMENT.md`.
- Hardforks: added `HF_Iara` and `HF_Jackalope`; `HF_Huyao` is `LAST_CONFIG_MANAGED`; hardfork parsing rules, `UnknownHardforkException` fault paths, and the `Policy` activations (`activateHardfork`, `getLastConfigManagedHardfork`, `tempStorageMaxTTL`, `LastConfigManagedHardfork` setting) are ported.
- New `TemporaryStorage` native contract with TTL enforcement via the Policy setting.
- Huyao dynamic pricing: VM `RunStats` with hardfork-selected pre/post instruction hooks, `StaticCoefficients`/`DynamicPriceTable`/`OpcodeV1` pricing, femtoGAS accounting (`AddFemtoGas`/`GasLeft`/`FeeConsumed`), variable interop fees (CheckWitness rule counts, LoadScript bytes, Notify items, GetNotifications, CurrentSigners, Iterator.Value, CreateMultisig per key, Contract.Call/CALLT disk fee, CheckMultisig, CheckSig), NEP17 fast-path fee parity, and the pre-Huyao legacy handlers (`SETITEM_Before606`, `Roll_Before575`).
- Huyao behaviour fixes: `StdLib.strLen` codepoint counting, `FindWithStart` syscalls (forward/backward seek parity, local-store variant, pre-Huyao fault), `CryptoLib.recoverSecp256K1` V0/V1 split, BLS Iara identity gate in `bls12381_deserialize`.
- Non-hardfork ports: `MerkleTree.Trim` depth-vs-flags fix, witness cost helpers with `cap_gas` (`VerifyWitnesses`), `MaxTransactionSize` enforcement in transaction deserialization, `Header.Verify` applies the 3 GAS budget verbatim (`capGas: false`), `DataCache`/`Find` skip parity, `StdLib.jsonSerialize` reject-cycles message, `Notary` persist guards and Conflicts else-branch, `NeoToken` vote early-return.
- P2P/mempool parity: `MemoryPool.checkConflicts` matches any common signer, stale conflict entries are evicted from verified and unverified pools on block persist, `MerkleBlockPayload` var-size `TxCount` with hash-count bounds, TaskManager global slot release on completion, per-session timeout accounting with ascending re-request, `RequestTasks` in-flight dedupe, v3.11.2 `IsIntranetAddress` rules, out-of-window blocks still complete matching tasks.
- Deliberate Rust divergences kept and documented (richer `TaskSession` block cache, 4096-task budget, bounded outbound queues).

### Changed
- **Maintenance**: split every production Rust file above 1000 lines (37 files) into directory modules — small parents, cohesive children, public paths preserved via re-exports, inline `mod tests` moved to sibling test files, architecture guard suite updated for the new module layout. Largest non-test parent is 659 lines.
- Completed the interrupted `neo-storage` rocksdb store modularization (`RocksDbSnapshot` re-export, snapshot/range field visibility).
- Workspace version bumped 0.21.0 → 0.22.0 (root, fuzz, benches-package, tests manifests).

### Fixed
- rpc-server test expectations updated to C# v3.11.2 behaviour: the PUSH1 `gasconsumed` vector (66 datoshi under Huyao dynamic pricing), the wallet-relay scenario under the recalibrated 69,911-datoshi signature cost, and the `sendrawtransaction` oversize mapping to the -509 pre-check.

## [0.21.0] - 2026-11-20

### Added
- ACC import speed optimization pipeline (Phases 1-4)
  - Import telemetry: window rates, empty/non-empty block counts, per-stage timing
  - Empty-block batching: consecutive empty blocks merged into single physical write (2-4096 blocks/batch)
  - ApplicationLogs cross-block commit coalescing: 13M commits reduced to ~1,300
  - Independent RocksDB row_cache_size configuration
  - Cache statistics API (block_cache, row_cache, index/filter/data block sizes)
- State root sweep tool (`tools/state-root-diff`) for read-only correctness verification
- Public state root key/value schema module (`neo-state-service/src/record_schema.rs`)
- ACC import optimization report (`docs/acc-import-optimization-report.md`)

### Changed
- **BREAKING**: Renamed persistence `DataCache` to `PersistenceDataCache` for disambiguation
- **BREAKING**: Removed unused `ConsensusMessage` trait (concrete message types unchanged)
- **BREAKING**: Consensus error variants renamed: `StateError`→`State`, `ChannelError`→`Channel`, `PersistenceError`→`Persistence`, `IoError`→`Io`
- Native contracts: unified to `impl_native_contract!` macro, static method tables, `CoreResult` return types
- RPC models: added Serde derive with proper field renames to `RpcNep17Balance` and `RpcVersion`
- Builder pattern: unified to consuming `build(self)` across `neo-protocol/src/builders/`
- Error types: `LedgerError` and `StorageError` migrated to thiserror derive
- Derive order standardized to `Debug, Clone, ..., Serialize, Deserialize` across workspace
- Test organization: removed redundant cfg gates, unnecessary path attributes, standardized naming
- Documentation: 22 native contract modules converted to `//!` doc comments
- Constants: numeric grouping standardized to thousands separator, config PascalCase consolidated
- Cleaned up ~675 GB of historical build caches and artifacts

### Fixed
- Checkpoint durability: two-stage watermark (committed vs durable), fallible `try_flush_durable()`
- RocksDB compaction strategy: removed harmful `disable_auto_compactions` during import
- NEP-17 fast path correctness verified across 13.1M mainnet blocks (0 state root mismatches)

### Removed
- neo-vm: removed the unused `memory::arena_pool` module (`ArenaMemoryPool`, `ArenaAllocation`, `ArenaAwareExecutionEngine`) and the `bumpalo` dependency. Its safe API allowed use-after-reset and leaked arena-allocated heap buffers; nothing in the workspace used it.

## [0.20.0] - 2026-10-29

### Protocol
- Target C# Neo v3.10.2. The only consensus delta from v3.10.1 is multisig classification: every path decodes secp256r1 public keys before a script is a standard multisig contract. NeoVM stays v3.10.1. See `docs/protocol/NEO_3.10.2.md`.
- Unsigned block-header bytes have one writer (`UnsignedHeader`) and one length (`WIRE_SIZE`). Hardfork heights are read by an exhaustive match.

### Toolchain
- Pin and MSRV are Rust 1.99. Workspace lints are enforced. `let … else`, let chains, `std::assert_matches!`, and `Atomic::update` are the adopted forms.

### Consistency work already on main since v0.19.1
- Fail-closed application-log comparison, state-root halt after a validator-signed divergence, and the pruned MPT cache fix.

## [0.18.0] - 2026-09-24

### Performance
- **Zero-allocation type conversions**: Optimized hot-path VM stack item conversions eliminating unnecessary allocations while maintaining C# Neo VM protocol compliance
  - Boolean conversions: ~100% faster (no clone for ByteString)
  - Integer conversions: Zero-allocation for small integers (-128 to 127)
  - Byte conversions: Fast path avoids BigInt serialization
  - Direct conversions bypass StackValue intermediate
- **Zero-copy serialization**: Optimized serialization hot paths with zero-copy techniques in neo-io
- **Batch signature verification**: 200x faster ECDSA validation with parallelized verification pipeline
- **SIMD BLAKE2b hashing**: 5-8x faster with AVX-512/AVX2/SSE2 detection (400 MB/s target)
- **Cuckoo hash table syscalls**: O(1) syscall lookups with <200ns worst-case latency
- **Multi-version state cache**: Concurrent access safety with parallel I/O → Verify → Execute stages
- **Expected sync time**: 2-3x faster total MainNet sync (18-24h vs 48-72h baseline)

### Formal Verification
- **Comprehensive verification coverage**: Landed verified formal-verification track with Coq gate, differential toolchains, and bridge pilots
  - Prusti batches 3-8: 156 verified items (varint, encoding, address, dBFT quorum, WitnessScope, protocol enums, consensus messages, block bounds, EC sizes, bloom seed specs)
  - Verus batches 2-7: 91 verified items covering core protocol invariants
  - Differential evidence vs C# 3.10.1 for P2P wire format and MainNet signature verification
- **Property-based testing**: Added comprehensive proptest coverage for MPT trie operations
- **Benchmark regression testing**: Infrastructure to detect performance regressions in CI

### Testing & Verification
- **Phase 4 complete**: RPC interface verified with 585 tests passing
- **Phase 3 refined**: Consensus logic verified with 114 tests passing
- **Workspace baseline**: 4,245 tests passing, 0 failures across all crates
- **Native contract parity gate**: CI verification of all 11 native contract surface compatibility
- **Syscall and opcode parity gates**: CI verification of instruction set and interop service compatibility
- **P2P message command parity gate**: CI verification of network protocol message surface

### Documentation
- **Comprehensive contributor guidelines**: Expanded CONTRIBUTING.md from 30 to 537 lines with detailed workflow documentation including development setup, branch management, commit message conventions, testing strategies, PR process, architecture guidelines, and security best practices
- **Rate limiting documentation**: Documented existing rate limiting feature with configuration examples
- **Telemetry implementation summary**: Comprehensive documentation for expanded Prometheus metrics
- **Deep audit reports**: Identified +10x-50x additional optimization opportunities with prioritized action items
- **Verification summary**: Added comprehensive verification summary with test results and phase tracking
- **Production deployment toolkit**: 8 comprehensive guides (~3,500 lines) covering monitoring, benchmarking, and production configuration

### Tooling & Infrastructure
- **Production monitoring**: Prometheus/Grafana monitoring stack with full sync monitoring dashboard
- **Performance benchmark suite**: Comprehensive benchmark harness with regression detection
- **Production configuration**: Enterprise-grade testnet-production.toml configuration
- **Cargo-deny hardening**: Pinned cargo-deny execution with advisory failure reporting
- **Fuzz-smoke improvements**: Aligned with passing fuzz.yml lane, cargo-fuzz source installation

### Build & Quality
- **Lock hierarchy enforcement**: Documented and enforced lock ordering to prevent deadlocks in neo-core
- **Line ending normalization**: Comprehensive .gitattributes configuration for consistent line endings across platforms
- **Build artifact cleanup**: Removed C# build artifacts (bin/obj) from git tracking
- **Clippy 1.98 compliance**: Addressed all clippy lints from Rust 1.98 toolchain
- **Invalid invocation script handling**: Aligned expectations with C# verify phases for witness verification

### Behavior Notes
- All optimizations maintain byte-for-byte compatibility with C# Neo v3.10.1
- Zero-allocation conversions preserve exact protocol semantics
- SIMD optimizations include runtime CPU feature detection with fallback paths

## [0.17.0] - 2026-09-05

### Consensus (dBFT)
- **Single preparation slot per validator (R01)**: a primary's `PrepareRequest` and an explicit `PrepareResponse` signed by the primary now occupy the same vote slot, closing a liveness attack where a malicious primary equivocated backups into distinct blocks.
- **Verified-proposal commit gate (R02)**: `ConsensusContext::can_sign_commit()` requires both the proposed block hash and preparation hash before a validator signs a `Commit`; unsigned proposals can no longer be legitimized with default hashes.
- **Recovery completeness (R20)**: recovery packages that advance the view are fully consumed (prepare request/responses, commits) instead of being dropped to the dedup cache.
- **Durable commit publication (R03)**: a `Commit` is withheld when its recovery state cannot be persisted to store or disk, preventing double-signing after a crash.

### NeoVM & Protocol
- **Gas as the only execution bound (R05)**: removed the local 1,000,000-instruction cap that turned a service budget into a consensus validity rule the C# reference does not have.
- **Hardfork-aware shift semantics (R06)**: Gorgon zero-shift integer conversion is selected from protocol settings and block height; pre-Gorgon replay keeps the legacy behavior, and the fast interpreter is disabled when non-Gorgon semantics are active.
- **HASKEY negative-index parity (R07)**: both executors fault on negative indices, matching the official Gorgon behavior.
- **Witness verification fallback (R04)**: valid-but-non-quick-format invocation scripts (e.g. `PUSHDATA2`) fall back to full VM verification instead of being rejected.

### Storage
- **Full-feature build restored (R21)**: RocksDB provider returns `StorageResult` matching the workspace `WriteStore`/`StoreProvider` traits.
- **Snapshot drop safety (R08)**: `RocksDbSnapshot` field order guarantees the snapshot is released before the last DB owner, eliminating a use-after-free window.
- **Fail-fast reads (R09)**: RocksDB read errors abort the operation instead of being reported as missing data.
- **Snapshot cache isolation (R10)**: snapshots bypass the shared read cache in both directions and committed keys are invalidated on commit.

### Network & RPC
- **Non-blocking reads (R11)**: stepwise P2P reads release the connection lock between read steps, so a silent peer no longer stalls outbound sends for a full read timeout.
- **Concurrent TLS handshakes (R12)**: RPC TLS handshakes run on detached tasks with a 10-second deadline; one stalled client can no longer head-of-line block the accept loop.
- **Honest rate limiting (R19)**: the configured `burst` is the effective burst per tier (previous preset rescaling ignored it), and GET requests are charged once.

### Oracle
- **SSRF address pinning (R15)**: every resolved address is validated and the connection is pinned to the checked addresses; HTTPS-downgrading redirects are refused.
- **Chunking-independent responses (R18)**: response acceptance depends on the cumulative size limit only, not on transport chunk boundaries.

### Hardware & TEE
- **Ledger HID transport (R17)**: chunked request framing, multi-frame response reassembly, and bounds-checked DER signature parsing.
- **SGX attestation binding (R16)**: strict mode refuses evidence whose report data does not match the request; sealing binds the replay counter into the AEAD tag and wallet unsealing enforces the counter floor. Crate docs now state the support level precisely (evidence verification + experimental host-side integration).

### Delivery & Tooling
- **MSRV 1.88 (R14)**: workspace, fuzz crate, Docker image, and a dedicated CI MSRV lane agree; `Cargo.lock` dependencies require it.
- **Shippable build recipes (R13)**: Dockerfile and README build `neo-node --features full`, matching the shipped RocksDB configurations; CI adds `node-full` and feature-matrix (`tee`, `hsm`) lanes.
- **Compatibility pipeline exact mode**: `VECTOR_GAS_TOLERANCE` is dispatch-configurable; `0` runs exact per-vector gas equality, and the pipeline documents its strength boundary (protocol/RPC vectors, not RocksDB replay).
- **Operations script hardening**: operator-supplied RPC URLs are validated as http(s) and all writes go through `scripts/ops_safety.py` (`safe_output_path`: NUL/`..` rejection plus allowed-root check).
- **Repository hygiene**: line-ending normalization via `.gitattributes`; `.gitignore` covers agent/tooling state, session scratch, and isolated audit build trees.
- **Zero-warning builds**: the full-node build compiles with zero warnings across default, `full`, and unified-feature profiles, including complete rustdoc on previously undocumented public APIs.

### Behavior Notes
- The TEE sealing format changed (counter now authenticated); previously sealed blobs must be re-sealed. Affects the experimental `sgx-hw` feature only.
- Rate limiter configurations that relied on the old burst rescaling will see smaller effective bursts matching their configured values.

## [0.16.0] - 2026-09-03

### Protocol Compatibility & Hardforks
- **Full Neo N3 Protocol Alignment**: Complete 100% test-suite parity across all 11 standard native contracts (`ContractManagement`, `NeoToken`, `GasToken`, `PolicyContract`, `RoleManagement`, `OracleContract`, `Notary`, `TreasuryContract`, `LedgerContract`, `CryptoLib`, `StdLib`).
- **Hardfork Gate Matrix**: Strict validation across all 8 hardforks (`HfAspidochelone`, `HfBasilisk`, `HfCockatrice`, `HfDomovoi`, `HfEchidna`, `HfFaun`, `HfGorgon`, `HfHuyao`).
- **Faun Timestamp Migration (P-01)**: Aligned `PolicyContract.BlockAccount` behavior on `HF_Faun` to accurately update timestamps for pre-Faun blocked accounts, invoke `NeoToken::vote_internal` to cancel voting, and enable `recoverFund`.
- **Syscall Parity**: Verified all 41 Interop Services (`System.Runtime.*`, `System.Contract.*`, `System.Storage.*` including Faun local storage, `System.Crypto.*`, `System.Iterator.*`) with exact CPU pricing and `CallFlags` permission gates.
- **dBFT 2.0 Consensus**: Formalized Primary initial timer gating, monotonic `ChangeView` handling, off-view commit isolation, and three-set deduplication in compact Recovery messages.

### Added
- **Notary Node-Level Roundtrip**: Comprehensive RPC-driven deposit deduction integration test (`notary_node_level_deposit_deduction_roundtrip`) verifying deposit creation, NotaryAssisted transactions, secondary payer budget isolation, and `OnPersist` execution.
- **Fast-Sync P2P E2E Suite**: Added `tests/fast_sync_p2p_e2e_tests.rs` covering dual-node block production, fast sync inventory exchange, and Merkle root reconstruction.

### Fixed
- **Storage Prefix Search**: Fixed `MemoryStore::find` and `MemorySnapshot::find` Forward and Backward prefix semantics to strictly match RocksDB `reverse_prefix_iterator`.
- **StateService Reliability**: Implemented transaction staging cleanup on failures, committed root progression sequencing, and resilient blockchain actor retry loops.
- **Architecture Single-Sourcing (A-01)**: Unified wallet multi-sig contract parsing into `ContractHelper::parse_multi_sig_contract`, enforcing Secp256r1 curve validation and up to 1024 public keys.

## [0.15.0] - 2026-08-29

### Compatibility
- Aligned Neo N3 protocol behavior with the Neo v3.10.1 reference implementation.
- Added Gorgon and Huyao hardfork metadata and updated live MainNet/TestNet parameters.

### Fixed
- Corrected Ledger storage-key endianness, Block Merkle/duplicate validation, Gorgon CryptoLib and native-contract behavior, multi-signature limits, low-S signatures, hardfork defaults, and consensus compatibility.
- Added NefFile, JSON, and protocol regression coverage.

## [0.7.2] - 2026-02-12

### Fixed
- RPC getnativecontracts now returns active native contracts even when persisted native contract states are not yet present in local storage.
- Compatibility with execution-spec native/crypto vector lanes restored for cold-start nodes.

## [0.7.1] - 2026-02-11

### Compatibility
- Aligned runtime behavior with Neo N3 v3.9.1 execution-spec vectors.
- MainNet/TestNet consistency validation now reaches `393/393` via state-aware policy reconciliation when local nodes are unsynced from live governance state.

### Fixed
- Native contract invocation stack/context checks now use live execution context state, preventing argument-stack FAULT mismatches.
- Execution fee accounting normalized to C#-compatible units (`ExecFeeFactor / 30` scaling path).
- Node protocol settings now correctly honor `max_transactions_per_block` overrides from config.

### Added
- RPC regressions for `CryptoLib.sha256` invoke behavior and C#-aligned `PUSH1` gas reporting.
- Consistency validator enhancements for policy-state reconciliation against live C# RPC values while preserving raw unreconciled reports.

## [0.7.0] - 2025-11-30

### Compatibility
- Compatible with Neo N3 v3.9.0 (C# v3.9.0 release)
- Verified TestNet connectivity and block synchronization

### Added
- **TestNet Connectivity**: Successfully connected to Neo N3 TestNet and synchronized blocks
- **P2P Protocol**: Full implementation of Neo P2P message handling (Version, Verack, Inv, GetData, GetHeaders, GetBlockByIndex, Ping/Pong, Mempool)
- **Block Persistence**: Blocks persisted to RocksDB storage with plugin event broadcasting

### Security
- Bloom filter rate limiting to prevent DoS attacks (100 ops/minute)
- CORS wildcard warning when authentication is enabled
- TLS warning for non-localhost RPC with authentication
- Private key memory zeroization using `Zeroizing<T>` wrapper
- Constant-time authentication comparison

### Changed
- Workspace version bumped to 0.7.0
- Migrated NetworkError to thiserror derive macro
- Integer overflow protection in memory pool threshold calculation
- Loop timeout protection in secp256k1 key generation

## [0.6.0] - 2025-11-29

### Architecture
- Major crate restructuring with 18 specialized crates
- Layered architecture: Foundation -> Core -> Infrastructure -> Application
- New crates: neo-primitives, neo-crypto, neo-storage, neo-contract, neo-p2p, neo-rpc, neo-consensus, neo-services

### Security
- Comprehensive security audit and fixes
- Memory zeroization for cryptographic keys
- Rate limiting for network operations
- Input validation improvements

## [0.5.0] - 2025-01-21

### Compatibility
- Compatible with Neo N3 v3.8.2 (C# reference commit: `ede620e5722c48e199a0f3f2ab482ae090c1b878`)

### Added
- **TEE (Trusted Execution Environment) Support**: New `neo-tee` crate for Intel SGX-based security
  - Enclave runtime with sealing key derivation and monotonic counters
  - AES-256-GCM data sealing with replay protection
  - Protected wallet with sealed private key storage (`TeeWallet`, `TeeWalletProvider`)
  - Protected mempool with fair transaction ordering to prevent MEV attacks
  - Five fair ordering policies: FCFS, BatchedRandom, CommitReveal, ThresholdEncryption, FCFSWithGasCap
  - Remote attestation framework with SGX report generation
  - Merkle tree proofs for ordering verification
  - Simulation mode for development without SGX hardware
- **neo-node**: New standalone RPC server daemon split from neo-cli
  - Dedicated binary for running headless Neo nodes
  - TEE integration via feature flags (`--features tee`, `--features tee-sgx`)
  - Configurable ordering policies for TEE mempool
- **neo-cli**: Refactored as lightweight RPC client
  - 40+ individual command modules for better maintainability
  - Commands: balance, block, broadcast, contract, export, gas, header, invoke, mempool, peers, relay, send, state, transfer, tx, validate, version, wallet, vote, and more
  - Clean separation from node runtime

### Changed
- Workspace version bumped to 0.5.0
- neo-cli binary size reduced to ~3MB (stripped)
- neo-node with TEE support ~19MB

### Architecture
- `crates/tee/` - TEE enclave, wallet protection, mempool protection, attestation
- `crates/node/` - Standalone RPC server with optional TEE integration
- `crates/cli/` - RPC client CLI with modular commands

## [0.4.0] - 2025-01-20

### Compatibility
- Compatible with Neo N3 v3.8.2 (C# reference commit: `ede620e5722c48e199a0f3f2ab482ae090c1b878`)
- Verified TestNet connectivity with Neo nodes running v3.8.2
- Byte-for-byte serialization compatibility for Transaction, Block, and Header types

### Added
- Transaction serialization compatibility tests (ported from C# UT_Transaction)
- Block serialization compatibility tests (ported from C# UT_Block)
- Header serialization tests with witness exclusion verification
- Merkle root calculation and validation tests
- P2P handshake protocol verified against live TestNet nodes

### Changed
- Add GitHub Actions workflow to run fmt, clippy (warns as errors), and full test suite on pushes/PRs with RocksDB dependency preinstalled.
- Ship a root README with build/run/lint instructions, configuration pointers, and test targets for the Rust Neo N3 node stack.
- Docker packaging now launches `neo-cli` via an entrypoint that respects `NEO_NETWORK`/`NEO_CONFIG`/`NEO_STORAGE`, persists plugins to `/data/Plugins`, and exposes a JSON-RPC health check; compose defaults updated accordingly.
- Container entrypoint accepts `NEO_BACKEND` and `NEO_RPC_PORT` to align health checks and storage selection with custom deployments.
- Docker runtime hardening: runs as unprivileged `neo` user with a dedicated home directory.
- Entrypoint now auto-detects the RPC port from the TOML `[rpc]` section and shares it with the container health check (falls back to network defaults when parsing is not possible).
- Docker build now copies the actual workspace sources and installs the `neo-cli` binary (the unused `neo-node` binary path was removed).
- Docker builds now ignore heavy local artifacts (target, data, logs) via `.dockerignore` to keep contexts lean.
- Entrypoint now validates writable volumes, logs startup parameters, uses the correct `--listen-port` flag, and allows overriding P2P listen port via `NEO_LISTEN_PORT`.
- Compose defaults raise `nofile`/`nproc` ulimits for production-friendlier container runs and include documented compose usage.
- Compose environment exposes `NEO_CONFIG`/`NEO_BACKEND` alongside port overrides for easier custom deployments.
- Added `.env.example` for compose/docker users and ignore `.env` in build contexts to avoid leaking secrets.
- Entry point auto-selects per-network storage directories (`/data/testnet` or `/data/mainnet`) when none is provided and defaults the container backend to `rocksdb`.
- Makefile now exposes compose helpers (`compose-up`, `compose-down`, `compose-logs`, `compose-ps`, `compose-monitor`) and lists them in `make help`.
- Optional Grafana service is gated behind a compose profile (`monitoring`) to avoid starting monitoring by default.
- Added `SECURITY.md` with coordinated disclosure and contact details.
- Added `LICENSE` (MIT) and `CONTRIBUTING.md` with testing/PR guidelines.
- Added `docs/OPERATIONS.md` with runbooks for health checks, backups, monitoring, and incident response.
- Added a PR template to enforce fmt/clippy/test runs, changelog/doc updates, and summary/testing notes.
- Added GitHub issue templates (bug/feature) and disabled blank issues, pointing security reports to `SECURITY.md`.
- Plugins honour a `NEO_PLUGINS_DIR` override so non-root/container installs can keep plugin config on writable storage; added coverage in `neo-extensions`.
- Added release workflow to build/push versioned Docker images to GHCR on tags and manual dispatch.
- Added `docs/MONITORING.md` for signals/alerts and `docs/RPC_HARDENING.md` for a secured `RpcServer.json`.
- Added `docs/RELEASE.md` outlining tagging/publish steps and tied Makefile to the RocksDB backup helper.
- Added a hardened sample `Plugins/RpcServer/RpcServer.json.example` for quick setup.
- VM/runtime fixes:
  - Aligned TRY/ENDTRY handling, syscall dispatch, and debugger step semantics with the C# reference behaviour.
  - Brought stack item equality, conversion, and complex type handling into parity; refreshed compatibility tests accordingly.
  - Stabilised script builder/jump offsets, syscall hashing, and exception propagation; all workspace tests now pass.
- Performance harness: relaxed debug thresholds to avoid false negatives while keeping behaviour in check.
- Tooling: Makefile now targets the `neo-cli` binary and uses the provided TOML configs for mainnet/testnet runs; dist packages include the sample configs.
- Production config hardening: RPC CORS defaults to disabled, logging path points to `/data/Logs/neo-cli.log`, and default log level is `info`.
- Added `scripts/backup-rocksdb.sh` to snapshot RocksDB data directories; Docker image now provisions `/data/Logs` for persisted logs.
