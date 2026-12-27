<p align="center">
  <img src="assets/neo_rust_banner.png" alt="neo-rs banner" width="100%">
</p>

# neo-rs

AI-driven Neo N3 blockchain full node and CLI tools, written in Rust.

[![Build Status](https://github.com/r3e-network/neo-rs/workflows/CI/badge.svg)](https://github.com/r3e-network/neo-rs/actions)
[![Release](https://img.shields.io/badge/release-v1.2.0-brightgreen.svg)](https://github.com/r3e-network/neo-rs/releases/tag/v1.2.0)
[![Neo N3 Parity](https://img.shields.io/badge/Neo%20N3-v3.11.6%20Iara-blue.svg)](https://github.com/neo-project/neo/releases/tag/v3.11.6)
[![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](https://opensource.org/licenses/MIT)
[![Rust Version](https://img.shields.io/badge/rust-1.100+-blue.svg)](https://www.rust-lang.org)

## Quick Install

**Linux / macOS / WSL:**

```bash
curl -fsSL https://github.com/r3e-network/neo-rs/releases/latest/download/install.sh | bash
```

**Windows (PowerShell):**

```powershell
irm https://github.com/r3e-network/neo-rs/releases/latest/download/install.ps1 | iex
```

Installs precompiled `neo-node` (`MDBX + StaticFiles`, `NCSP v3` verifiable fast sync, AI OODA defense, opt-in TEE), `neo-anvil` (local/fork sandbox), and `neo-validator` (online state-root safety gateway) with automatic SHA-256 verification. On platforms without a prebuilt archive, `install.sh` automatically falls back to building from source when `cargo` is installed.

## Cross-Client Performance Benchmark (`neo-rs` vs `neo-go` vs `neo-cli`)

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/three_way_benchmark_dark.svg">
    <source media="(prefers-color-scheme: light)" srcset="assets/three_way_benchmark_light.svg">
    <img src="assets/three_way_benchmark_light.svg" alt="Neo N3 3-Way Performance Benchmark: neo-rs vs neo-go vs neo-cli" width="100%">
  </picture>
</p>

Head-to-head warmed-up incremental slope (`ΔWork / ΔT`) benchmark on the same x86_64 workstation comparing **`neo-rs` (`--release`)**, **`neo-go v0.125.0` (Release)**, and **`neo-cli` / Neo C# `v3.11.6` (`.NET 10.0` Release)**. Measuring incremental delta throughput cancels fixed process startup and genesis setup overhead; all 9 workloads assert strict 3-way equivalence (`HALT` / stack / gas for VM benchmarks, byte-exact `StateRoot` for block benchmarks, admission outcomes for mempool benchmarks, and proof verification equality for RPC benchmarks).

| ID | Workload (Unit) | 3-Way Parity Check | `neo-cli` (C# `v3.11.6`) | `neo-go` (`v0.125.0`) | `neo-rs` (Same-Harness Mode) | `neo-rs` Extra Modes | Speedup (`vs C#` / `vs Go`) |
| :--- | :--- | :--- | ---: | ---: | ---: | :--- | :---: |
| **BM-1** | NeoVM Compute Loop (`MIPS`, 19 ops/iter) | `HALT` / `gas=40716040` | `24.51` (`40,793.3 µs`) | `27.40` (`36,495.8 µs`) | **`16,352.24`** (`61.2 µs`) | — | **`667.2x` / `596.8x`** |
| **BM-2** | `StdLib` Serialize + Deserialize (`ops/s`) | `HALT` / `gas=898129444` | `37,102` (`26.95 µs`) | `205,335` (`4.87 µs`) | **`2,722,274`** (`0.37 µs`) | — | **`73.4x` / `13.26x`** |
| **BM-3** | On-Chain P-256 ECDSA + SHA256 (`verifies/s`) | `HALT` / `gas=498592593` | `8,753` (`114.25 µs`) | `21,660` (`46.17 µs`) | **`360,815`** (`2.77 µs`) | — | **`41.2x` / `16.66x`** |
| **BM-4** | Empty Block Persist + MPT `StateRoot` (`blk/s`) | `3c9a6631f6..` | `1,793` (`557.72 µs`) | `27,012` (`37.02 µs`) | **`178,971`** (`5.59 µs`) | Canonical: `120,431` (`8.30 µs`); Batch Fast: `171,336` (`5.84 µs`) | **`99.8x` / `6.63x`** |
| **BM-5** | NEP-17 `GasToken.transfer` + MPT (`TPS`, 20 tx/blk) | `9e13a80378..` | `12,714` (`78.65 µs`) | `100,205` (`9.98 µs`) | **`465,062`** (`2.15 µs`) | Canonical\*: `128,580` (`7.78 µs`); Batch Fast\*: `277,508` (`3.60 µs`); Batch MDBX\*: `111,251` (`8.99 µs`) | **`36.6x` / `4.64x`** |
| **BM-6** | Contract Storage + Iterator + MPT (`TPS`, 12 tx/blk) | `8eb83a758e..` | `4,540` (`220.28 µs`) | `18,091` (`55.28 µs`) | **`84,481`** (`11.84 µs`) | Canonical\*: `71,470` (`13.99 µs`); Batch+Block-STM\*: `57,500` (`17.39 µs`) | **`18.6x` / `4.67x`** |
| **BM-7a** | Mempool Cold ECDSA + Sort (`tx/s`, unseen sigs) | `230/230`, 0 hits | `8,269` (`120.94 µs`) | `20,240` (`49.41 µs`) | **`139,256`** (`7.18 µs`) | — | **`16.8x` / `6.88x`** |
| **BM-7b** | Mempool Warm `SignatureCache` + Sort (`tx/s`) | `230/230`, hit | `8,115` (`123.22 µs`) | `20,609` (`48.52 µs`) | **`385,134`** (`2.60 µs`) | — | **`47.5x` / `18.69x`** |
| **BM-8** | MPT Proof `getproof` + `verifyproof` RPC (`QPS`) | `440/440` proofs | `9,788` (`102.17 µs`) | `77,193` (`12.96 µs`) | **`337,781`** (`2.96 µs`) | — | **`34.5x` / `4.38x`** |

**Key Takeaways & Measurement Notes:**
- **9/9 clean sweep across all workloads**: `neo-rs` leads `neo-cli` C# `v3.11.6` by **`16.8x–667.2x`** and `neo-go v0.125.0` by **`4.38x–596.8x`** across every measured workload — including NeoVM tight compute loops (**`16,352.2 MIPS`**, `667.2x` vs C# / `596.8x` vs Go via a general-purpose x86-64 W^X native integer loop JIT with exact overflow/gas/instruction bailout), `StdLib` binary serialize/deserialize (**`2.72M ops/s`**, `0.37 µs`, `73.4x` vs C# / `13.26x` vs Go via fused `PACK -> System.Contract.Call` in-burst dispatch, TLS-batched compound IDs, lock-free pooled compounds, stack-buffered flat serialization, and cached `StatelessBurstCache` accounting), on-chain P-256 verification (**`360.8k ver/s`**, `2.77 µs`, `41.2x` vs C# / `16.66x` vs Go via 4-way VEX `AVX-IFMA` radix-2^52 Montgomery arithmetic + Two-Tier Signed Comb + zero-FFI `SHA-NI` + ADX/BMI2 Bernstein-Yang `divsteps62`), empty block persistence + MPT (**`179.0k blk/s`** single / **`171.3k blk/s`** batch, `99.8x` vs C# / `6.63x` vs Go via direct pruned `StateService` staging + zero-alloc `PathTrie::flush_dirty_with` + `RawWriteArena` commits), NEP-17 `GasToken.transfer` blocks (**`465.1k TPS`** single / **`277.5k TPS`** batch, `36.6x` vs C# / `4.64x` vs Go via zero-VM `SimpleTx` direct pruned fast path), smart contract storage + iterator blocks (**`84.5k TPS`**, `18.6x` vs C# / `4.67x` vs Go via slice-based zero-alloc `Storage.Local.*` in-burst dispatch, `OverlayStorageItem` lock-free paged cursors, and in-block contract/policy cache reuse), MPT proof RPC (**`337.8k QPS`**, `2.96 µs`, `34.5x` vs C# / `4.38x` vs Go via `ConsistentRawReader`, root-verified direct path walks, stack `ProofNodeArena`, and zero-alloc Base64/`StateProof::decode_borrowed`), and cold/warm mempool verification (**`139.3k tx/s`** cold `16.8x` C# / `6.88x` Go; **`385.1k tx/s`** warm `47.5x` C# / `18.69x` Go via linearizable head-pin read-only MVCC snapshots, inline `ClassifiedWitnesses`, and `FxHashMap` validation caches).
- **Cold vs. warm mempool separation**: `BM-7a` feeds 5 disjoint batches of never-seen P-256 signatures (0 cache hits), isolating pure verification + sorting cost (`139,256 tx/s`). `BM-7b` reflects repeated verification (e.g., mempool-to-block replay), where `neo-rs`'s `SignatureCache` reaches `385,134 tx/s`; neither `neo-cli` nor `neo-go` maintains an equivalent verified-signature cache.
- **\* `exec_blocks` IPC overhead disclosure**: Extra modes marked `*` in `BM-5`/`BM-6` (`Canonical*`, `Batch Fast*`, `Batch MDBX*`, `Batch+Block-STM*`) run through the `exec_blocks` oracle op, which serializes every `final_storage` KV entry as hex JSON at the end of the call (`~4–6 µs/tx` extra overhead compared to the same-harness `state_rpc_batch` path with `calls: []`). Even including that JSON dump and real disk persistence via `MdbxStore::commit_raw_arena_and_deletes`, `neo-rs` `Batch MDBX*` (**`111,251 TPS`**) runs **`8.75x` faster** than in-memory `neo-cli` C# (`12,714 TPS`) and **`1.11x` faster** than in-memory `neo-go v0.125.0` (`100,205 TPS`).

## v1.2.0 Highlights — Full-Stack Release Optimizations, `NCSP v3` Stateful Fast Sync & Deep C# `v3.11.6` Parity

- **Verified Full-Stack Speedups (468 Release ABBA Runs + Scoped Hot-Path `unsafe`, 100% Checksum Parity)**:
  - **Primitives & Crypto**: Zero-FFI x86-64 `SHA-NI` SHA-256 / fused double-SHA-256 & 4-way VEX `AVX-IFMA` + ADX/BMI2 P-256 ECDSA verifier with Bernstein-Yang `divsteps62` and Two-Tier byte-aligned `d=8` Signed Comb (**`360.8k ver/s`**, `41.2x` vs C# / `16.66x` vs Go), thread-local Zstd **`69.47x`** compress / **`14.10x`** decompress, zero-alloc `UInt256` hex format **`11.78x`**, C#-compatible JSON writer **`5.01x`**, `.NET` Base64 clean **`2.75x`**, inline `ECPoint` **`2.27x`**, unchecked `MemoryReader`/`var_int` codecs, stack `secp256k1_ecrecover` **`1.58x`** (`668 → 1` alloc).
  - **MPT & Storage**: `ConsistentRawReader`, root-verified direct path lookup & `getstate` / `getproof` raw callbacks, stack `ProofNodeArena`, zero-`Node` raw-byte MPT extraction & TLS+global `(root, script_hash) -> contract_id` cache (**`337.8k QPS`** RPC, `34.5x` vs C# / `4.38x` vs Go), zero-alloc `StateProof::decode_borrowed` & raw-cursor `verify_proof_slices_with` (`6.79x` proof verify, `128 → 1` alloc), direct pruned `StateService` staging + zero-alloc `PathTrie::flush_dirty_with` + `RawWriteArena` commits on both `MemoryStore` and `MdbxStore` (**`179.0k blk/s`** BM-4, **`111.3k TPS`** on-disk MDBX BM-5), lock-free head-pin MVCC `MemoryStore` snapshots, `MaybeUninit` branch/extension hashing, 16-shard `HotKeyCache` **`2.65x`**, 64-shard `GlobalNodeCache` **`2.39x`**, zero-alloc `KeyBuilder` **`1.89x`**, parallel pruned `PathTrie` rebuild **`1.70x`**, MDBX zero-hit skip + `MDBX_APPEND`/`MDBX_RESERVE` batching.
  - **NeoVM, Execution & Batch Sync**: General-purpose x86-64 W^X native integer loop JIT (**`16,352.2 MIPS`**, `667.2x` vs C# / `596.8x` vs Go), fused `PACK -> System.Contract.Call` & in-burst `SYSCALL` dispatch (`StdLib`, `CryptoLib`, slice-based `Storage.Local.*`, `Iterator.*`) + `StatelessBurstCache` + TLS-batched compound IDs + lock-free pooled compounds + stack-buffered flat serialization (**`2.72M ops/s`** `StdLib` codec, `73.4x` vs C# / `13.26x` vs Go), direct pruned `SimpleTx` fast path (**`465.1k TPS`** single / **`277.5k TPS`** batch BM-5), in-block contract/policy cache retention & `OverlayStorageItem` lock-free iterators (**`84.5k TPS`** BM-6), pinned MVCC `SnapshotValidationCache` + inline `ClassifiedWitnesses` + lazy ledger presence (**`139.3k tx/s`** cold / **`385.1k tx/s`** warm mempool), parallel `Header v1` batch verification **`5.43x`** (`-98.80%` allocs, `-90.87%` RAM), zero-copy `JsonSerializer` **`1.91x`**, inline `HF_Huyao` dynamic `FastGasPlan` **`1.70x`**, zero-alloc `MultiSigScriptCache` **`1.66x`**, lock-free `WindowValidationIndex` replay **`1.53x`**.
  - **P2P & Direct Raw-JSON RPC**: Zero-copy inbound P2P block decode (`-42.7%` heap bytes) & lock-free `MemoryPressureController` **`1.27x`**; fixed-snapshot raw-JSON RPC callbacks for `findstorage` **`3.46x`** (`-82.1%` B), `getstateroot` **`3.19x`** (`-86.9%` B), `getstateheight` **`2.96x`** (`-87.8%` B), `getnep17balances` **`2.54x`** (`-59.4%` B), `getnativecontracts` (`7,230+ → 3` allocs, `-99.9%` latency), and `getcandidates` (cold `-58.5%..-74.5%` B, warm `4` allocs). See [docs/performance-baselines.md](./docs/performance-baselines.md).
- **Verifiable Stateful Fast Sync (`NCSP v3`, [docs/ncsp-v3.md](./docs/ncsp-v3.md))**: Four-phase zero-trust stateful bootstrap combining `ML-DSA-65`-signed cutoff MPT state, parallel NeoVM Section 6 non-native NEP-17/NEP-11 holder balance proofs (zero trusted amounts), dual-lane parallel Section 7 tail replay producing authentic `ApplicationLogs` / `TokensTracker` / `StateRoot`, and a final tip committee + BFT witness seal (`--export-ncsp-cutoff-storage`, `--export-ncsp-tokens-storage`).
- **Bounded Stateful Indexing (`TokensTracker`)**: Added `[tokens_tracker] max_transfers_per_account` (JSON alias `MaxTransfersPerAccount`) alongside `retention_blocks` to cap retained sent/received transfers per account in exact C# descending order while keeping all live NEP-17/NEP-11 balances intact.
- **Deep Neo C# `v3.11.6` RPC, Wallet & Reliability Alignment**: Aligned `getcandidates`, `getwalletbalance`, `getunclaimedgas`, `getwalletunclaimedgas`, `invokecontractverify`, `calculatenetworkfee`, `sendrawtransaction`, `submitblock`, `relay`, `dumpprivkey`/`importprivkey`/`signmsg`/`verifymsg`, `StateService`, and `TokensTracker` with live C# `v3.11.6`; eliminated production MDBX reader-exhaustion panics across `neo-rpc-server`; added O(1) `validateaddress` DoS guard, queued read cancellation, fail-closed `--tee-auto`, and hardened TUI/MCP/Admin concurrency and body budgets.

## v1.1.0 Highlights — Neo N3 v3.11.6 / `HF_Iara` Parity & Production Operations

- **Full Neo N3 `v3.11.6` / `HF_Iara` & `NeoVM v3.11.5` Alignment**: Complete protocol parity across on-chain post-quantum `CryptoLib` verifiers (`Falcon-padded-1024`, `SQIsign-I`, `UOV-Is-PKC`), `Header v1` scriptless witnesses + `LedgerContract` script tracking, `PolicyContract` contract-fee whitelist removal & `AccountBlocked`/`AccountUnblocked` events, `CommitteeOnly` upfront authz, `MaxGas` cap, `MaxInvocationStackSize = 128`, `ExceptionMessageFormat::Release`, pending `finally` exception ref-counting, `MPTTrie` 162-nibble keys, and `RpcServer` / `ApplicationLogs` / `TokensTracker` / `OracleService` v3.11.6 fixes.
- **Zero-Divergence C# `v3.11.6` Verification**: **`10,147 / 10,147`** differential parity oracle cases passed (`0` failures; `196/196` opcodes, `43/43` syscalls, `130/130` dynamic natives), **`131/131`** native methods (`155/155` hardfork windows) & **`43/43`** syscalls semantic parity, **`14,781`** recorded 3-way triangulation checks (`RS_OUTLIER = 10` rust-stricter Ping/Pong trailing bytes, `THREE_WAY_SPLIT = 3`, `0` 6-way proof issues; see `tools/parity-oracle/last_3way_report.json`), and contiguous MainNet state-root verification through height **`15,950,967`** (`0` mismatches).
- **NIST Post-Quantum Cryptography & Security Hardening**: Pure-Rust zero-`unsafe` NIST FIPS 203 **`ML-KEM-768`** (default opt-in TEE encrypted mempool with Enclave-sealed restart persistence and standard-pool primary reveal) and NIST FIPS 204 **`ML-DSA-65`** (`NCSP v2` signed compact sync catalog & package verification), TLS 1.3-only control plane, bounded `serde_json` recursion, P2P pre-handshake 16 KiB frame cap, UPnP SSRF pinning, and `rusqlite 0.44` (`CVE-2026-119375` remediated).
- **Production Validator & Indexer Engine**: Outbound **SecureSign** gRPC workload-HMAC consensus signer (`[dbft.remote_signer]`) with HTTP/2 keepalive and 12 dBFT/SecureSign Prometheus metrics, per-block **`StateReadsService` + `getblockstatereads` RPC**, handler-attached empty/simple-tx fast-path receipt & `state_reads` coexistence, dual-lane parallel `.acc` replay, sliding-window **`retention_blocks`** pruning for `ApplicationLogs` & `TokensTracker` (preserving balances), `NCSP v2` native balance bootstrap, and instant trailing-window crash recovery.

## v1.0.0 Production GA Highlights

- **Clean-Slate 5-Layer Architecture**: Consolidated 31+ legacy crates into **18 orthogonal production crates + 5 dev/verification tools** (45,000+ LOC removed; RocksDB, `neo-actors`, `neo-json`, duplicate VM engines retired; `37/37` acyclic `layer_boundary_tests` enforced).
- **`MDBX + StaticFiles` Default Storage Engine**: Multi-DBI v2 layout (`INTEGERKEY + APPEND`), `512 MiB` growth step, cold `StaticFileStore` & `FlatHistoryStore` tiering, lock-free online backup/restore, and `O(1)` clean-restart hydration.
- **`NCSP v1/v2` Compact Fast Sync & Built-In Parallel `.acc.zip`**: A fresh MainNet node automatically downloads the signed `NCSP v2` catalog, verifies the `ML-DSA-65` signatures and external state root, and imports the compact package. An explicit NGD catalog or `.acc` URL keeps the NGD package path. See [fast-sync.md](./docs/fast-sync.md).
- **AI-First Autonomous Self-Healing Node & DoS Defense**: Immutable `AiConstitution`, crate-isolated `neo-probe`, Base58Check secret redaction, closed-loop OODA SRE playbooks, `--supervise` watchdog, opt-in MCP 2.0 Hermes Agent gateway (`--features mcp`), multi-dimensional `TxAnomalyFirewall`, and `O(min(|V|, |U|))` anti-churn mempool merge defeating incremental fee-bump sorting DoS.
- **Enterprise `neo-keystore` & 16-Target 3-Way Verification**: Unified dBFT signer across multi-TEE (`SGX` / `TDX` / `SEV-SNP` / `Nitro`), TPM 2.0 Low-S, MPC-TSS, and mTLS `SignClient`; NAT64/DNS-pinning SSRF guards; **`24,409+`** deterministic parity checks + 24-core 3-way continuous soak fuzzing (`neo-rs` vs `neo-csharp v3.11.3` vs `neo-go v0.124.0`).

## v0.26.0 Performance & Quality Showcase

### Generational Performance (`v0.25.0` → `v0.26.0` Historical Baseline)

Criterion release medians (`lto = "fat"`, `codegen-units = 1`) measured head-to-head on the same Windows x86_64 workstation across core block persistence, NEP-17 execution, and MPT state-root workloads (prior to the `v0.27` `MDBX + StaticFiles` migration that removed RocksDB):

| Workload (`neo-benches`) | `v0.25.0` (Prev Gen) | `v0.26.0` (Current) | Latency Delta | Speedup |
| :--- | ---: | ---: | ---: | ---: |
| Empty Block Persist (`persist_empty_block`) | `1.4598 ms` | **`4.07 µs`** | `-99.72%` | **`358.9x`** |
| 32 Consecutive Empty Blocks (`persist_consecutive_empty_blocks_32`) | `40.643 ms` | **`148.66 µs`** | `-99.63%` | **`273.4x`** |
| 1-Tx `GasToken` Transfer — Auto Fast Path (`persist_one_gas_transfer/auto`) | `1.7064 ms` | **`9.19 µs`** | `-99.46%` | **`185.6x`** |
| 10-Tx `GasToken` Transfers — Auto Fast Path (`persist_ten_gas_transfers/auto`) | `4.0070 ms` | **`39.32 µs`** | `-99.02%` | **`101.9x`** |
| 10-Tx `RET` Block — Auto Fast Path (`persist_block_ten_ret_txs_auto`) | `1.5334 ms` | **`15.58 µs`** | `-98.98%` | **`98.4x`** |
| 1-Tx `RET` Block (`persist_block_one_ret_tx`) | `1.6295 ms` | **`19.77 µs`** | `-98.79%` | **`82.4x`** |
| 1-Tx `GasToken` Transfer — Canonical VM (`persist_one_gas_transfer/canonical`) | `1.9722 ms` | **`27.66 µs`** | `-98.60%` | **`71.3x`** |
| 32-Tx `GasToken` Block — Auto Serial (`persist_block_32_transfers/auto_serial`) | `6.3184 ms` | **`112.40 µs`** | `-98.22%` | **`56.2x`** |
| 10-Tx `RET` Block — Canonical VM (`persist_block_ten_ret_txs`) | `1.5334 ms` | **`43.77 µs`** | `-97.15%` | **`35.0x`** |
| 10-Tx `GasToken` Transfers — Canonical VM (`persist_ten_gas_transfers/canonical`) | `3.7408 ms` | **`143.39 µs`** | `-96.17%` | **`26.1x`** |
| 32-Tx `GasToken` Block — Auto Parallel (`persist_block_32_transfers/auto_parallel`) | `6.3815 ms` | **`342.98 µs`** | `-94.63%` | **`18.6x`** |
| 32-Tx `GasToken` Block — Canonical Serial (`persist_block_32_transfers/serial`) | `6.3184 ms` | **`430.13 µs`** | `-93.19%` | **`14.7x`** |
| MPT 10,000-Key Point Lookup (`mpt_get_10000`) | `1.6765 ms` | **`845.22 µs`** | `-49.58%` | **`1.98x`** |
| MPT 1,000-Entry Sorted Batch (`mpt_batch_1000`) | `1.0347 ms` | **`922.60 µs`** | `-10.83%` | **`1.12x`** |
| MPT 1,000-Entry Build (`mpt_build_1000`) | `1.8483 ms` | **`1.72 ms`** | `-7.12%` | **`1.08x`** |

#### Production Storage & VM Burst Throughput (`v0.26.0` Historical Baseline)

| Subsystem Benchmark | `v0.26.0` Median | Effective Throughput |
| :--- | ---: | ---: |
| RocksDB 256 Empty Blocks Batch (`rocksdb_persist_256_empty_blocks_batch`) | **`1.02 ms`** | **`~251,050 blocks/s`** |
| RocksDB 32 Transfer Blocks Batch — Auto (`rocksdb_persist_32_transfer_blocks_batch_auto`) | **`1.20 ms`** | **`~26,630 blocks/s`** (`1.69x` vs canonical RocksDB batch) |
| RocksDB 256 Blocks + Live MPT `StateRoot` (`rocksdb_persist_256_empty_blocks_state_service_batch`) | **`14.05 ms`** | **`~18,220 blocks/s`** |
| NeoVM Superinstruction `ADD` Loop × 1,000 (`engine_add_loop_1000`) | **`2.65 µs`** | **`~378M iterations/s`** |
| NeoVM Mixed Arithmetic Loop × 1,000 (`engine_arith_loop_1000`) | **`14.80 µs`** | **`~67.6M iterations/s`** |
| NeoVM `NOP` Dispatch × 5,000 (`vm_nop_5000`) | **`11.45 µs`** | **`~436M opcodes/s`** |

#### Optimization Architecture Summary

- **Zero-VM Execution & Deferred Block Batching**: Specialized `EmptyBlockFastPath` and `SimpleTxFastState` bypass VM instantiation for empty blocks, `RET`-only scripts, and plain NEP-17 `GasToken` transfers while preserving exact C# `v3.11.3` fees, notifications, storage bytes, and MPT state roots.
- **NeoVM Burst Loop & Superinstructions**: Compact `fast_loop` opcode dispatch, exact-accounting superinstruction fusions, and single-lock evaluation stack operations.
- **In-Block Engine Reuse & Block-STM Wave Pooling**: Single-engine transaction reset across serial blocks (`try_reset_for_next_transaction_in_block`), immediate speculative engine pool recycling, and copy-on-write native contract descriptor sharing across Rayon waves.
- **Storage, `DataCache` & MPT Acceleration**: MVCC undo-log `MemoryStore` (eliminating full-tree snapshot clones), O(1) prefix-bitmask short-circuiting and singleton write coalescing in `PersistenceDataCache`, in-place `TransactionState` wire encoding, single-lock `TrieCommitState`, zero-key-clone sorted MPT batch updates, and optional MDBX + static-file hybrid storage.

### Engineering, Security & Parity Scorecard (`v0.26.0`)

| Metric | Verified Statistic |
| :--- | :--- |
| **Total Issues Resolved (`v0.25.0` → `v0.26.0`)** | **`129`** fixes across **`31`** workspace crates & tools |
| **Security & DoS Hardening Remediations** | **`121`** (`10` Critical · `37` High · `1` Critical/High multi-crate wave · `49` Medium · `1` Low/Medium · `23` Low) |
| **C# `v3.11.3` Consensus / Interop Divergences Fixed** | **`5`** resolved (**`0`** remaining divergences) |
| **Runtime Sync / RPC / Interpreter Edge Fixes** | **`3`** resolved |
| **C# `v3.11.3` Differential Parity Oracle** | **`11,189 / 11,189`** passed (**`0`** failed) |
| **Dynamic Protocol Surface Coverage Gate** | **`196 / 196`** NeoVM opcodes · **`43 / 43`** syscalls · **`127 / 127`** native ABI methods · **`23 / 23`** P2P commands · **`12 / 12`** native contracts |
| **3-Way Cross-Client Differential Fuzzing** (`neo-rs` vs `neo-csharp v3.11.3` vs `neo-go v0.124.0`) | **`32,832`** vectors/chains · **`1,482`** persisted blocks · **`0`** `neo-rs` vs `neo-csharp` diffs |
| **Automated Workspace Test Suite** | **`6,612`** passing tests (`216` workspace suites: `6,339` passed, `0` failed + `273` RocksDB storage tests) |
| **Static Analysis & Supply-Chain Gates** | **`0`** Clippy warnings (`-D warnings`) · **`0`** Rustdoc warnings · **`0`** `cargo deny` advisories |

## Quick Start

### Installation

#### Option 1: One-Line Binary Install (Recommended)

```bash
# Linux / macOS / WSL (latest release)
curl -fsSL https://github.com/r3e-network/neo-rs/releases/latest/download/install.sh | bash

# Pin a specific version or custom directory
curl -fsSL https://github.com/r3e-network/neo-rs/releases/latest/download/install.sh | bash -s -- --version v1.2.0 --install-dir /usr/local/bin
```

```powershell
# Windows PowerShell (includes native Windows TPM 2.0 support)
irm https://github.com/r3e-network/neo-rs/releases/latest/download/install.ps1 | iex
```

You can also inspect the installer directly at [`install.sh`](./install.sh) or [`install.ps1`](./install.ps1), or run the attested container image:

```bash
docker pull ghcr.io/r3e-network/neo-rs:v1.2.0
```

#### Option 2: Build from Source

```bash
# Clone the repository
git clone https://github.com/r3e-network/neo-rs.git
cd neo-rs

# Build the full-node daemon with MDBX + StaticFiles, NeoFS sync, SQLite wallet, AI-first, and opt-in TEE support.
cargo build --release --locked -p neo-node --features full,ai-first,tee
```

### Running a Node

#### Simple Usage

The role, devnet, Agent and automatic upgrade commands below require a build of this source tree or a later release that includes them. The pinned `v1.2.0` downloads above predate these commands. Check `neo-node roles`, `neo-node devnet --help` and `neo-node --help` on the installed binary.

Use one launch command at a time. The examples assume `neo-node` is on your `PATH`. For a local build, use `./target/release/neo-node` or `.\target\release\neo-node.exe` in PowerShell.

```bash
# MainNet node (built-in profile)
neo-node --network mainnet

# TestNet node
neo-node --network testnet

# Inspect deployment profiles without starting a node
neo-node roles
neo-node --role exchange --show-role

# Local private N3 network, optional management console and read-only explorer
neo-node devnet --nodes 4 --web --explorer

# Opt in to supervised release checks and automatic updates
neo-node --network testnet --autoupgrade --upgrade-dir ./upgrades

# Local read-only Agent on 127.0.0.1:49342 (prepare a private token file first)
neo-node --network testnet --agent --agent-token-file /run/secrets/neo-read

# Or run with a custom TOML config and validate it before starting
neo-node --config config/config.example.toml --check-config
```

The [management console](docs/admin-console.md) starts only with `--web`.
The [block explorer](docs/DEVNET.md) has its own `--explorer` switch. For a
single-node or seven-validator private network, change `--nodes` to `1` or `7`.

Native archives include five read-only [Agent clients](docs/AGENT_GUIDE.md)
for monitoring, consensus, receipts, deposits and Council review. The separate
[exchange outbox](docs/EXCHANGE_INTEGRATION.md) persists verified candidates
and can deliver webhooks. Run `python3 -B scripts/agent_monitor.py --help` in
the extracted directory. These scripts use the Python standard library.
The `mcp` subcommand also works without Python.

#### Advanced Usage
```bash
# Custom storage path
./target/release/neo-node \
  --network mainnet \
  --storage /opt/neo/data

# Hardened RPC mode
NEO_RPC_USER=neo NEO_RPC_PASS='change-this' \
./target/release/neo-node \
  --network mainnet \
  --rpc-hardened

# TEE strict mode (requires tee/tee-sgx build)
./target/release/neo-node \
  --network mainnet \
  --tee \
  --tee-data-path /tmp/neo-tee
```

### Querying the Node

The `neo-node` daemon exposes the JSON-RPC API directly. Use `curl` or an
RPC client library for state, block, and contract queries.

```bash
# Get node state
curl -s http://localhost:10332 -H 'Content-Type: application/json' \
  -d '{"jsonrpc":"2.0","method":"getblockcount","params":[],"id":1}'

# Get block information
curl -s http://localhost:10332 -H 'Content-Type: application/json' \
  -d '{"jsonrpc":"2.0","method":"getblock","params":[1000,1],"id":1}'
```

📖 **See [RPC Hardening](docs/RPC_HARDENING.md) for RPC security and reverse-proxy configuration.**

### Running a Light Client in the Browser

The full node does not build for WebAssembly (MDBX, sockets and threads do not
exist in a browser tab). What runs in a tab is a light client that verifies block
headers and proves balances against the RPC peer, without downloading the chain:

```bash
make build-web      # target/web: neo_web.wasm, neo-web.js, index.html
make serve-web      # http://127.0.0.1:8765
```

The page creates or imports an account, shows a proven balance and signs a NEP-17
transfer. See [docs/light-client.md](docs/light-client.md) for what is verified,
what is trusted and how to embed the module.

## Documentation

| Document | Description |
|----------|-------------|
| [Architecture](./ARCHITECTURE.md) | Comprehensive 5-layer architecture guide, dependency rules, and crate boundaries |
| [Three-Way Parity Audit](./docs/THREE_WAY_PARITY_AUDIT.md) | Differential parity verification against Neo C# v3.11.6 and NeoGo v0.124.0 |
| [Fast Sync](./docs/fast-sync.md) | NCSP v3 ML-DSA-65 signed compact/stateful sync and NGD `.acc` bootstrap |
| [NCSP v3 Stateful Sync](./docs/ncsp-v3.md) | Zero-trust verifiable stateful fast sync for `ApplicationLogs` / `TokensTracker` / `StateService` nodes |
| [Performance Baselines](./docs/performance-baselines.md) | Verified `v1.2.0` Release ABBA optimization benchmarks across all layers |
| [Style Guide](./docs/STYLE.md) | Code organization, naming conventions, and standards |
| [Toolchain Policy](./docs/TOOLCHAIN.md) | Pinned Rust version, MSRV, lint policy, compiler-level performance |
| [Plugin System](./docs/PLUGIN_SYSTEM.md) | Plugin architecture and adding new services |
| [CLI Usage](./docs/CLI_USAGE.md) | `neo-node` subcommands, flags, TEE modes, and RPC queries |
| [Deployment](./docs/DEPLOYMENT.md) | Production deployment guide |
| [Node upgrades](./docs/UPGRADE_GUIDE.md) | `--autoupgrade` for official stable releases, `--supervise` for staged swaps and canary rollback, and rolling upgrades |
| [Node roles](./docs/NODE_ROLES.md) | Role defaults, election and designation requirements, and NeoFS storage |
| [System integration](./docs/SYSTEM_INTEGRATION.md) | Service plans, installation, health checks and deployment |
| [Private network](./docs/DEVNET.md) | Local 1, 4 and 7 validator networks, the management console and block explorer |
| [Administration](./docs/admin-console.md) | Access policy, key configuration, transaction review and operator controls |
| [Council transactions](./docs/COUNCIL.md) | Manual transaction import, Neo3Scan proposals, local review, AI analysis and signature handoff |
| [Exchange integration](./docs/EXCHANGE_INTEGRATION.md) | Deposit scans, receipt checks, durable outbox and webhook delivery |
| [Agent access](./docs/AGENT_GUIDE.md) | Local MCP over HTTP or stdio, read-only monitoring, exchange reconciliation and restricted operations |
| [Exchange Custody Deployment](./docs/EXCHANGE_DEPLOYMENT.md) | Active-active dual-node HA exchange custody blueprint, `--rpc-exchange`, DEPOSafe deposit scan, PoR reconciliation |
| [Operations](./docs/OPERATIONS.md) | Day-to-day operations and maintenance |
| [Light Client](./docs/light-client.md) | Neo light client in the browser (`neo-light-client`, `neo-web`): what it verifies, the RPC peer, embedding |

## Architecture

```
┌─────────────────────────────────────────────────────────────────────────┐
│                    L4 Daemon, AI Runtime & Tooling                      │
│  neo-node (default: mdbx)  ·  neo-probe (opt-in)  ·  tools/*  ·  zkvm   │
├─────────────────────────────────────────────────────────────────────────┤
│                    L3 Services, Networking & Security                   │
│  neo-rpc-server · neo-system · neo-consensus · neo-p2p · neo-oracle     │
│  neo-neofs · neo-wallets · neo-keystore · neo-light-client · neo-web    │
├─────────────────────────────────────────────────────────────────────────┤
│                      L2 Deterministic Core Kernel                       │
│  neo-execution (12 natives + ledger) · neo-vm (32B StackItem)           │
│  neo-storage (MDBX + StaticFiles) · neo-mpt (StateRoot & Proofs)        │
├─────────────────────────────────────────────────────────────────────────┤
│                           L1 Protocol Layer                             │
│  neo-protocol (Block/Tx/Witness/Hardfork/Scripts, zero neo-vm dep)      │
├─────────────────────────────────────────────────────────────────────────┤
│                      L0 Foundation (#![no_std])                         │
│  neo-primitives (20B/32B UInt, Codec) · neo-cryptography (ECC/BLS/Hash) │
└─────────────────────────────────────────────────────────────────────────┘
```

## Compatibility

| neo-rs Version | Neo N3 Version | C# Reference                                                                                      |
| -------------- | -------------- | ------------------------------------------------------------------------------------------------- |
| **1.2.0**      | **3.11.6**     | [v3.11.6](https://github.com/neo-project/neo/releases/tag/v3.11.6) with NeoVM [v3.11.5](https://github.com/neo-project/neo-vm/releases/tag/v3.11.5) (**Full-stack Release ABBA optimizations**, verifiable stateful **`NCSP v3`** fast sync, `TokensTracker` `max_transfers_per_account`, deep C# `v3.11.6` RPC/wallet/indexer parity, fail-closed `--tee-auto`, reader-exhaustion hardening) |
| 1.1.0          | 3.11.6         | [v3.11.6](https://github.com/neo-project/neo/releases/tag/v3.11.6) with NeoVM [v3.11.5](https://github.com/neo-project/neo-vm/releases/tag/v3.11.5) (Neo N3 v3.11.6 / `HF_Iara` parity: on-chain PQ CryptoLib, Header v1, NIST `ML-KEM-768`/`ML-DSA-65`, SecureSign gRPC, `getblockstatereads`, fast-path receipts, dual-lane ACC replay, sliding-window retention) |
| 1.0.0          | 3.11.3         | [v3.11.3](https://github.com/neo-project/neo/releases/tag/v3.11.3) with NeoVM [v3.11.3](https://github.com/neo-project/neo-vm/releases/tag/v3.11.3) (Production GA: 5-layer 18-crate architecture, `MDBX + StaticFiles` default, `NCSP v1/v2` compact fast sync, AI self-healing node, enterprise `neo-keystore`, 16-target 3-way parity) |
| 0.26.0         | 3.11.3         | [v3.11.3](https://github.com/neo-project/neo/releases/tag/v3.11.3) with NeoVM [v3.11.3](https://github.com/neo-project/neo-vm/releases/tag/v3.11.3) (up to 359x persistence speedup, 129 security/DoS & parity fixes, 11,189-case differential oracle & 32,832-vector 3-way fuzzing) |
| 0.25.0         | 3.11.3         | [v3.11.3](https://github.com/neo-project/neo/releases/tag/v3.11.3) with NeoVM [v3.11.3](https://github.com/neo-project/neo-vm/releases/tag/v3.11.3) (full 12-native-contract / 196-opcode / 43-syscall v3.11.3 alignment & modularization) |
| 0.24.0         | 3.11.2         | [v3.11.2](https://github.com/neo-project/neo/releases/tag/v3.11.2) with NeoVM [v3.11.3](https://github.com/neo-project/neo-vm/releases/tag/v3.11.3) (security hardening, admin console, browser light client, Rust API guidelines) |
| 0.23.0         | 3.11.2         | [v3.11.2](https://github.com/neo-project/neo/releases/tag/v3.11.2) with NeoVM [v3.11.3](https://github.com/neo-project/neo-vm/releases/tag/v3.11.3) (`ASSERTMSG`/`ABORTMSG` message semantics, content-based script equality for `CALLA`, P2P payload size limits; NEP-2 standard keys) |
| 0.22.0         | 3.11.2         | [v3.11.2](https://github.com/neo-project/neo/releases/tag/v3.11.2) (HF_Iara / HF_Jackalope, TemporaryStorage, Huyao dynamic pricing) |
| 0.21.0         | 3.10.2         | [v3.10.2](https://github.com/neo-project/neo/releases/tag/v3.10.2) |
| 0.20.0         | 3.10.2         | [v3.10.2](https://github.com/neo-project/neo/releases/tag/v3.10.2) (multisig public-key check; NeoVM stays v3.10.1; Rust 1.99) |
| 0.19.1         | 3.10.1         | [v3.10.1](https://github.com/neo-project/neo/releases/tag/v3.10.1) (packaging hotfix; execution replay through block 1,352,000) |
| 0.19.0         | 3.10.1         | [`v3.10.1`](https://github.com/neo-project/neo/releases/tag/v3.10.1) (execution replay through block 1,352,000) |
| 0.18.0         | 3.10.1         | [`v3.10.1`](https://github.com/neo-project/neo/releases/tag/v3.10.1) (presets & serialization validated) |
| 0.17.0         | 3.10.1         | [`v3.10.1`](https://github.com/neo-project/neo/releases/tag/v3.10.1) (presets & serialization validated) |
| 0.4.x          | 3.8.2          | [`ede620e`](https://github.com/neo-project/neo/commit/ede620e5722c48e199a0f3f2ab482ae090c1b878) |

`neo-rs v1.2.0` implements C# Neo [v3.11.6](https://github.com/neo-project/neo/releases/tag/v3.11.6) / `HF_Iara` with NeoVM [v3.11.5](https://github.com/neo-project/neo-vm/releases/tag/v3.11.5). CI surface-parity jobs (`131/131` native methods across `155/155` hardfork windows, `43/43` syscalls, `196/196` opcodes, `23/23` P2P commands) and the differential parity oracle (`10,147/10,147`) run against official C#. The checked-in 3-way report (`14,781` cases) still records `RS_OUTLIER = 10` (Ping/Pong trailing-byte rust-stricter) and `THREE_WAY_SPLIT = 3`; see `docs/THREE_WAY_PARITY_AUDIT.md`. Contiguous MainNet state roots match through height **`15,950,967`**.

### C# Feature Parity

The following C# Neo features are fully implemented:

| Feature | Status | Description |
|---------|--------|-------------|
| **VersionPayload NodeKey/NodeId** | ✅ Complete | P2P identity using ECDSA public key + SHA256(node_id) |
| **P2P Signature Verification** | ✅ Complete | VersionPayload cryptographic signature for handshake |
| **BIP-0032 HD Wallets** | ✅ Complete | ExtendedKey, KeyPath derivation (m/44'/888'/i'/0/0) |
| **BIP-0039 Mnemonics** | ✅ Complete | Multi-language wordlists (10 languages) |
| **NEP-30 Oracle/Notary/Treasury** | ✅ Complete | NEP-30 standard support for native contracts |
| **NEP-11 NFT Methods** | ✅ Complete (9 tests) | mintNFT, burnNFT, transferNFT, getNFTInfo, getNFTs, getNFTsOfOwner, balanceOf |
| **Fungible Token (NEP-17)** | ✅ Complete | Full implementation with mintable_address validation |
| **Gas Token (NEP-17)** | ✅ Complete | Mint, burn, transfer with `onNEP17Payment` callback |
| **Neo Token (NEP-17)** | ✅ Complete | Voting, candidate registration, GAS distribution |
| **Notary Contract** | ✅ Complete | Multi-signature deposits, GAS locking |
| **Oracle Contract** | ✅ Complete | External data requests with NEP-30 support |
| **Policy Contract** | ✅ Complete | Fee management, account blocking |
| **Role Management** | ✅ Complete | Oracle/Notary role designation |
| **Ledger Contract** | ✅ Complete | Block/transaction storage, state roots |
| **StdLib Crypto** | ✅ Complete | SHA256, RIPEMD160, BLS12-381, Keccak256 |
| **Base58 Security** | ✅ Complete | Stack allocation bounds checking |

### Native Contract IDs

All native contract hashes match the C# reference implementation:

| Contract | ID | Hash (LE) |
|----------|---|-----------|
| ContractManagement | -1 | `0xfffdc93764dbaddd97c48f252a53ea4643faa3fd` |
| StdLib | -2 | `0xacce6fd80d44e1796aa0c2c625e9e4e0ce39efc0` |
| CryptoLib | -3 | `0x726cb6e0cd8628a1350a611384688911ab75f51b` |
| LedgerContract | -4 | `0xda65b600f7124ce6c79950c1772a36403104f2be` |
| NeoToken | -5 | `0xef4073a0f2b305a38ec4050e4d3d28bc40ea63f5` |
| GasToken | -6 | `0xd2a4cff31913016155e38e474a2c06d08be276cf` |
| PolicyContract | -7 | `0xcc5e4edd9f5f8dba8bb65734541df7a1c081c67b` |
| RoleManagement | -8 | `0x49cf4e5378ffcd4dec034fd98a174c5491e395e2` |
| OracleContract | -9 | `0xfe924b7cfe89ddd271abaf7210a80a7e11178758` |
| Notary | -10 | `0xc1e14f19c3e60d0b9244d06dd7ba9b113135ec3b` |
| Treasury | -11 | `0x156326f25b1b5d839a4d326aeaa75383c9563ac1` |
| TemporaryStorage | -12 | `0x93463501fc72d6a55ba38ead9c8b1ae91b15c2bb` |

### Test Coverage

Last verified 2026-12-25 on `v1.2.0` (`cargo fmt --all --check`, `CARGO_BUILD_WARNINGS=deny cargo clippy --workspace --all-targets --profile test`, `CARGO_BUILD_WARNINGS=deny cargo clippy --workspace --bins --lib`, `CARGO_BUILD_WARNINGS=deny cargo clippy -p neo-node --all-targets --features full,ai-first,tee,enterprise --profile test`, `cargo test --workspace`, `cargo test --workspace --doc`, `cargo test -p neo-node --features full,ai-first,tee,enterprise --bins`, `cargo deny check licenses bans sources advisories`, `scripts/verify-*-parity.py` & `verify-*-semantics.py`, and `tools/parity-oracle/run_parity_suite.py --suite all --release`):

```
✅ 5-layer acyclic workspace boundary gate: 37/37 passed · VM facade invariants: 92/92 passed
✅ 0 Clippy warnings across entire workspace & full-feature neo-node (test + non-test, CARGO_BUILD_WARNINGS=deny)
✅ 0 cargo-deny vulnerabilities, yanked crates, or license violations
✅ C# v3.11.6 / NeoVM v3.11.5 surface & semantic parity: 131/131 natives (155/155 windows), 43/43 syscalls, 196/196 opcodes, 23/23 P2P commands
✅ 10,147/10,147 C# v3.11.6 differential parity oracle cases passed (0 failed; 196/196 opcodes, 43/43 syscalls, 130/130 dynamic natives)
✅ 468 Release ABBA optimization runs across crypto/MPT/storage/VM/P2P/RPC: 100% checksum parity
✅ 14,781 recorded 3-way triangulation checks (neo-rs vs neo-csharp vs neo-go): RS_OUTLIER = 10 (rust-stricter Ping/Pong), THREE_WAY_SPLIT = 3, 0 6-way proof issues
✅ Contiguous MainNet persisted StateRoot sweep [0, 15,950,967]: 0 mismatches; live 230/230 C# goldens & MainNet/TestNet presets match
```

Test counts drift as tests are added — treat the commands above, not these
numbers, as the source of truth. Exact NeoVM and protocol conformance vectors run on
every push via `neo-vm/tests/vm_vector_regression.rs` and `ci.yml`, while full-feature
builds and tests are gated by the `node-full-check` and `node-full-tests` CI jobs.

## Prerequisites

- Rust 1.100.0 (pinned by `rust-toolchain.toml`; rustup selects it inside the repository)
- Standard C toolchain (MSVC Build Tools on Windows, `build-essential` on Debian/Ubuntu) for compiling `libmdbx` via `mdbx-sys`. No RocksDB / C++ `librocksdb` build is required.

## Build

```bash
cargo build
```

Release build for production:

```bash
# `full,ai-first,tee` matches the official release binaries (MDBX + StaticFiles, NeoFS, SQLite wallet, AI OODA, opt-in TEE)
cargo build --release --locked -p neo-node --features full,ai-first,tee
```

Default builds (`cargo build`) already include the `mdbx` storage backend; use `--backend memory` for ephemeral local testing.

Use `cargo build --workspace` when you explicitly need optional crates such as
TEE/HSM integrations, telemetry, tests, and benchmarks.

## Run the node

`neo-node` is the daemon, providing P2P synchronization and the optional JSON-RPC server.

```bash
cargo run -p neo-node --release --features full -- --network mainnet
```

Common overrides:

- `--storage <path>`: custom MDBX + StaticFiles directory path
- `--backend <memory|mdbx|hybrid>`: storage backend
- `--network-magic <u32>` / `--listen-port <u16>`: network parameters

Use `cargo run -p neo-node -- --help` for the full daemon flag list.

Query a running node:

```bash
curl -s http://localhost:10332 -H 'Content-Type: application/json' \
  -d '{"jsonrpc":"2.0","method":"getblockcount","params":[],"id":1}'
```

Validate a node config without starting the daemon:

```bash
cargo run -p neo-node -- --network mainnet --check-config
```

Validate storage accessibility without starting the daemon:

```bash
cargo run -p neo-node -- --network mainnet --check-storage
```

Run both checks in one go:

```bash
cargo run -p neo-node -- --network mainnet --check-all
```

Preflight both bundled configs:

```bash
make preflight
```

Environment overrides:

- `NEO_CONFIG` (path to TOML), `NEO_STORAGE` (data path), `NEO_BACKEND` (storage backend)
- `NEO_STORAGE_READONLY` (open storage read-only; use with `--check-*` only)
- `NEO_NETWORK_MAGIC`, `NEO_LISTEN_PORT`, `NEO_SEED_NODES`
- `NEO_MAX_CONNECTIONS`, `NEO_MIN_CONNECTIONS`, `NEO_MAX_CONNECTIONS_PER_ADDRESS`, `NEO_BROADCAST_HISTORY_LIMIT`
- `NEO_BLOCK_TIME`, `NEO_DISABLE_COMPRESSION`, `NEO_DAEMON`
- `NEO_RPC_BIND`, `NEO_RPC_PORT`, `NEO_RPC_DISABLE_CORS`, `NEO_RPC_USER`, `NEO_RPC_PASS`, `NEO_RPC_TLS_CERT`, `NEO_RPC_TLS_PASS`
- `NEO_RPC_ALLOW_ORIGINS`, `NEO_RPC_DISABLED_METHODS`
- `NEO_LOG_PATH`, `NEO_LOG_LEVEL`, `NEO_LOG_FORMAT`
- `NEO_STATE_ROOT` to enable state root calculation/validation (`--state-root`/`--stateroot`)
- `NEO_STATE_ROOT_PATH` to choose the StateRoot DB path (defaults to `<storage>/StateRoot`)
- `NEO_STATE_ROOT_FULL_STATE` to keep full historical state (enables old-root proofs; larger DB)
- `NEO_HEALTH_PORT` to expose `/live`, `/healthz`, `/health` and `/metrics` on loopback
- `NEO_HEALTH_BIND` to bind that listener to another address (loopback only by default; the routes are unauthenticated)
- `NEO_HEALTH_MAX_HEADER_LAG` to fail `/healthz` if header lag exceeds the threshold (defaults to 300; set to 0 to disable)
- `/live` is the liveness probe (always 200 while the process runs); `/healthz` (alias `/readyz`) is readiness and answers 503 while the header lag is over the limit.
- `/metrics` in Prometheus text format is served on the same listener; the same listener is opened by `[telemetry.metrics] enabled = true` in the profile (default port 9090, loopback).
- A ready-made Prometheus/Alertmanager/Grafana stack lives in `monitoring/` (see [Monitoring](docs/MONITORING.md)).
- Only `--web` starts the [management console](docs/admin-console.md). `NEO_ADMIN_PORT` changes its port. Use `--admin-token-file` to supply a persistent login token.
- With `--role council --web`, [Council members and observers](docs/COUNCIL.md) can review a pasted N3 transaction or load proposals from Neo3Scan. Review local governance effects and optionally request AI suggestions before signing. Signing requires `--admin-signing`, a dedicated account and a fresh second factor. The console returns a copyable transaction without broadcasting it.
- On any N3 node, use the [pool inspector](docs/COUNCIL.md#mempool-review) or [read-only Agent](docs/AGENT_GUIDE.md#council-review) to review a fully signed local Council transaction. The hash and witness revision must still match.
- `--explorer` starts the read-only block explorer independently. When both interfaces run, the console links to the transaction or common block on that network. See [node roles](docs/NODE_ROLES.md) and [private networks with 1, 4 or 7 validators](docs/DEVNET.md).
- `NEO_BACKUP_DIR` writes a consistent storage backup (MDBX + StaticFiles snapshot of every open store) into that new directory and exits.

Hardened & exchange RPC presets:

- Use `--rpc-hardened` (or set via CLI) to disable CORS, require auth, and disable `openwallet`, `closewallet`, `listplugins`, `dumpprivkey`, `importprivkey`, `getnewaddress`, `getwalletbalance`, `getwalletunclaimedgas`, `listaddress`, `sendfrom`, `sendtoaddress`, `sendmany`, `canceltransaction`, `sendrawtransaction`, and `startconsensus` by default; combine with `NEO_RPC_USER/NEO_RPC_PASS`.
- For self-hosted **exchange custody nodes** (internal deposit scanning + offline HSM/MPC withdrawal relay), use `--role exchange` or `neo-node init --role exchange`. This enables the required indexes and checks their progress. The standalone `--rpc-exchange` option only restricts RPC methods. See [docs/EXCHANGE_DEPLOYMENT.md](docs/EXCHANGE_DEPLOYMENT.md) and [`deployment/exchange/`](deployment/exchange/) for authentication, allowed IPs, mTLS, readiness, deposit scans and rebroadcast settings.

Example hardened run:

```bash
NEO_RPC_USER=admin NEO_RPC_PASS="$(openssl rand -hex 16)" \
NEO_RPC_BIND=127.0.0.1 NEO_RPC_PORT=10332 \
cargo run -p neo-node -- --network mainnet --rpc-hardened --check-all
```

## Docker

Build an image and run on TestNet with a persistent data volume:

```bash
docker build -t neo-rs .
docker run -d --name neo-node \
  -p 20333:20333 \
  -v neo-testnet-data:/data \
  -e NEO_NETWORK=testnet \
  neo-rs
```

This publishes only the TestNet P2P port. See the [Docker deployment guide](docs/DEPLOYMENT.md) for authenticated RPC access.

Key environment knobs:

- `NEO_NETWORK`: `testnet` (default) or `mainnet` to pick the bundled TOML config.
- `NEO_STORAGE`: MDBX + StaticFiles path inside the container (defaults to `/data/testnet` or `/data/mainnet` based on `NEO_NETWORK`).
- `NEO_CONFIG`: custom config path if you bind-mount your own TOML.
- `NEO_PLUGINS_DIR`: where plugin configs (e.g., RpcServer.json) are written; defaults to `/data/Plugins`.
- `NEO_BACKEND`: storage backend passed to `--backend` (default `mdbx` in Docker/compose).
- `NEO_RPC_PORT`: override the RPC port (passed to the node as `--rpc-port`).
- `NEO_LISTEN_PORT`: override the P2P listen port without editing the TOML.
- `NEO_HEALTH_PORT` / `NEO_HEALTH_BIND`: port and bind address of the health and metrics listener (8080 and 127.0.0.1 by default). A caller that passes its own `--health-*` flag keeps full control.
- Containers run as an unprivileged `neo` user with home at `/home/neo`; mount data under `/data` for persistence.

The image health check probes the liveness route `/live` of the health listener, not the RPC port: RPC may be disabled or require credentials, which would mark a healthy node as unhealthy. See `docker-compose.yml` for a compose-based setup; it publishes the health listener on `127.0.0.1:9090`.

## Security

Please see `SECURITY.md` for vulnerability reporting guidelines.

## Contributing

See `CONTRIBUTING.md` for development, testing, and release note guidelines before opening a PR.
Use the GitHub issue templates for bug reports and feature requests; for security issues, follow `SECURITY.md`.

Using Docker Compose (defaults to TestNet):

```bash
# optional: cp .env.example .env and tweak values
docker compose up -d neo-node
# or use Makefile helpers
make compose-up   # start
make compose-logs # tail logs
make compose-down # stop/remove
make compose-ps   # status
```

Monitoring (Prometheus, Alertmanager, Grafana) is a separate compose project that scrapes the node at `host.docker.internal:9090`:

```bash
cd monitoring
GRAFANA_ADMIN_PASSWORD=... docker compose up -d
# or from the repository root
GRAFANA_ADMIN_PASSWORD=... make compose-monitor
```

Grafana is served on `http://127.0.0.1:3000`, Prometheus on `127.0.0.1:9091` and Alertmanager on `127.0.0.1:9093`; five dashboards and the alert rules are provisioned automatically. See [docs/MONITORING.md](docs/MONITORING.md).

Adjust `.env` or environment variables to switch to mainnet (`NEO_NETWORK=mainnet`), mount your own config (`NEO_CONFIG`), pick a backend (`NEO_BACKEND`), tweak ports, or change the storage location. The compose file also raises `nofile`/`nproc` limits for better production defaults.

## Tests

Run the full suite:

```bash
cargo test --workspace
```

For faster iterations you can target a specific crate or test:

```bash
cargo test -p neo-vm
```

## Neo N3 v3.11.6 Parity Validation

Run protocol surface, opcode/syscall/native parity, semantics, and state-root checks locally:

```bash
python3 scripts/verify-opcode-parity.py
python3 scripts/verify-syscall-parity.py
python3 scripts/verify-native-parity.py
python3 scripts/verify-p2p-parity.py
python3 scripts/verify-native-semantics.py
python3 scripts/verify-syscall-semantics.py
python3 scripts/verify-protocol-consistency.py compare-goldens --local http://127.0.0.1:10332
```

For full differential execution against official Neo C# `v3.11.6` and NeoGo `v0.124.0`, run `python3 tools/parity-oracle/run_parity_suite.py --suite all --release` and `python3 tools/parity-oracle/run_3way_check.py --release` (see [docs/THREE_WAY_PARITY_AUDIT.md](docs/THREE_WAY_PARITY_AUDIT.md)).

## Linting & formatting

```bash
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
```

## Configuration

- Built-in golden profiles: `--network mainnet` and `--network testnet` work with zero config files.
- Use `config/config.example.toml` as a starter template or run `neo-node roles` and `neo-node init --role <role> --output config.toml`. The [role guide](docs/NODE_ROLES.md) covers `full`, `rpc`, `exchange`, `archive`, `candidate`, `consensus` (alias `validator`), `council` (alias `committee`), `oracle`, `state-validator`, `neofs` and `dev`.
- `NEO_PLUGINS_DIR`: set this env var to move plugin state/config to a writable, persistent path.
- Config files reject unknown keys and tables (`deny_unknown_fields`). Supported sections include `[network]`, `[p2p]`, `[storage]`, `[execution]`, `[blockchain]`, `[mempool]`, `[rpc]`, `[state_service]`, `[application_logs]`, `[tokens_tracker]`, `[state_reads]`, `[dbft]` / `[dbft.remote_signer]`, `[privacy]`, `[fast_sync]`, `[neofs_sync]`, `[neofs_node]`, `[oracle_service]`, `[signer_service]`, `[telemetry.metrics]`, `[diagnostics]`, `[logging]`, and `[unlock_wallet]`.
- Validate configs without starting the node via `neo-node --check-config --config <path>`.
- Logging defaults to `/data/Logs/neo-node.log` in Docker and can be moved via `[logging] path`.
- See `docs/RPC_HARDENING.md` for reverse-proxy and RPC security guidance.
- See `docs/MONITORING.md` and `docs/METRICS.md` for signal/alert suggestions.

Logs and data directories default to `Logs/` and `data/` in the repository root; override via CLI flags or the TOML configuration.

## Production notes

- Build with `--release` (`lto = "fat"`, `codegen-units = 1`). `MDBX` (`libmdbx`) is compiled directly into the binary with zero external runtime library dependency.
- Data directories carry `network.meta` and `version.meta` markers (written on first boot); the node refuses a directory that is marked for another network.
- Read-only storage mode is available for offline checks (`NEO_STORAGE_READONLY=1` + `--check-storage/--check-all`); the node will refuse to start in read-only mode.
- Point `--storage` and `--config` to durable volumes; back up storage data regularly.
- RPC security: CORS is disabled by default in the production TOML; expose RPC through a reverse proxy with TLS/auth and rate limits if publishing it beyond localhost.
- Ensure the log directory exists and is writable for the configured path (default `/data/Logs` in the production TOML).
- Keep plugin configs on persistent storage; set `NEO_PLUGINS_DIR` when running from a read-only prefix (containers, packages).
- Tune OS limits: increase `nofile` and `nproc`, and run under a service manager (systemd, supervisord) with restart policies.
- Set logging via `RUST_LOG=info` (or `debug` when diagnosing). The file log rotates by size on its own (`[logging] max_file_size`, default `50MB`, and `max_files`, default `5`); to rotate it with your own log manager set `max_file_size = "0"`.
- Keep peers and network magic consistent with your target network; verify via the TOML files.
- For a systemd-based setup, see `docs/DEPLOYMENT.md` for a sample unit and checklist.
- For day-to-day operations (health checks, backups, upgrades), see `docs/OPERATIONS.md`.
- Backups: `make db-backup` writes a consistent storage backup with the node stopped (`neo-node --backup-dir <new dir>`), and the admin console (`POST /api/backup/start`) triggers an online backup of every open MDBX store. Never `tar` or copy the open data directory. Restore with `make db-restore` or `scripts/restore-backup.sh <backup_dir>`, and keep backups off the data volume.
- Store sizes: `neo-node --db-stat` opens the chain store read-only (no node is started, nothing is written), prints how much every table holds (entries, bytes and share per table) and exits; a running node measures every open store on demand through its admin console ("measure now" on the Overview tab, report at `GET /api/storage`). The measurement reads every entry once, so on a running node measure in a quiet moment.
- Monitoring: see `docs/MONITORING.md` for suggested signals and alerts.
- Releases: `docs/RELEASE.md` covers tagging and the GHCR publish workflow.
