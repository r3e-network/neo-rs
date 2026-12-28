# Neo C# v3.11.6 vs `neo-rs` Differential Parity Oracle

Runs a persistent dual-worker differential harness comparing official **Neo C# `v3.11.6`** against **`neo-rs`** across the protocol suites below. The reference uses Neo.VM `v3.11.5`.

- **`native-surface`**: All 12 native contract hashes, IDs, methods, events, and standards across every hardfork.
- **`opcodes`**: All **196/196** Neo.VM `v3.11.5` opcodes, edge semantics, `TRY`/`CATCH`/`FINALLY`, `CALLT`, and slot indexing.
- **`syscalls`**: All **43/43** `ApplicationEngine` syscalls and `WitnessCondition` boolean algebra.
- **`natives`**: Targeted ABI calls across 12 native contracts (`ContractManagement`, `CryptoLib`, `GasToken`, `LedgerContract`, `NeoToken`, `Notary`, `OracleContract`, `PolicyContract`, `RoleManagement`, `StdLib`, `TemporaryStorage`, `Treasury`).
- **`manifest-codec`**: `ContractManifest`, `Signer`, `WitnessRule`, and `WitnessCondition` serialization/validation.
- **`block-persist`**: Single-block `OnPersist`/`Application`/`PostPersist` execution, storage diffs, and MPT state roots.
- **`system-blocks`**: Multi-block production `NeoSystem` execution (`ExecutionMode::Auto` / FastPath / Block-STM, `ExecutionMode::Verify`, `ExecutionMode::Canonical`, `persist_block_batch`, `StateService` MPT state roots, committee refresh, Oracle requests/responses, governance, and TemporaryStorage expiry). Every case runs in `single` (receipts, per-tx results compared), `noreceipt` (production `ExecutionMode::Auto`), `batch` (`persist_block_batch` write-back), `verify` (`ExecutionMode::Verify` fail-closed dual-execution), and `canonical` (`ExecutionMode::Canonical`); the non-receipt modes compare block hashes, per-block MPT roots, and full final storage. A deployed `ParityProbe` contract exercises storage, `Storage.Local.*`, iterators, declared-event `Notify`, `BurnGas`, `CheckMultisig`, and `TemporaryStorage` from a contract caller.
- **`hardfork-matrix`**: Runs distinct opcode, syscall and native invocations at ten levels from pre-Aspidochelone through Iara. Standalone runs include the original fork. Combined runs reuse the three seed suites for that fork.
- **`header-tx-attrs`**: `verify_header` (consensus/timestamp/prev-hash/witnesses) and `verify_tx` transaction attributes (`HighPriority`, `NotValidBefore`, `NotaryAssisted`, `OracleResponse`, `Conflicts`) plus `CalculateNetworkFee` parity (`network_fee`).
- **`codec`**: P2P wire-frame (`NetworkMessage` including LZ4 compression and frame mutations) and dBFT consensus message (`PrepareRequest`, `PrepareResponse`, `ChangeView`, `Commit`, `RecoveryRequest`, `RecoveryMessage`) codec differential + mutation fuzzing.
- **`rpc`**: JSON-RPC differential (`RpcServer` v3.11.6 vs `neo-rpc-server`) on identical multi-block ledger state (with contract deployment, candidate registration/vote, HALT & FAULT transactions), covering Utilities, Node, Blockchain (`getblock`, `getblockheader`, `getrawtransaction`, `getcontractstate`, `getnativecontracts`, `getstorage`, `findstorage`, `getcommittee`, `getnextblockvalidators`, `getcandidates`, `getrawmempool`), SmartContract (`invokescript`, `diagnostics`, `invokefunction` across parameter types, `calculatenetworkfee`, `getunclaimedgas`, `traverseiterator`, `terminatesession`), and strict error codes (`-32601` `error.data` and `-100..-600` Neo domain errors; `getblocksysfee` removed per `v3.11.3`).
- **`state-rpc`**: StateService MPT proof & state RPC differential (`getstateheight`, `getstateroot`, `getstate`, `getproof` + bidirectional `verifyproof` checks against stored values, `findstates` pagination and deletion/negative proofs).
- **`*-mdbx` (`system-blocks-mdbx`, `rpc-mdbx`, `state-rpc-mdbx`, `deep-reentrancy-iterators-mdbx`)**: Re-runs multi-block execution, RPC, StateService proofs, and reentrancy/iterator suites on the production `MDBX + StaticFileStore` hybrid backend (`TieringPolicy::HybridDefault`).
- **`plugins-rpc`**: `ApplicationLogs` (`getapplicationlog` on blocks, `OnPersist`/`PostPersist`, `HALT`/`FAULT`/cyclic-notify txs, unknown hash/trigger) and `TokensTracker` (`getnep17balances`, `getnep17transfers`, `getnep11balances`, `getnep11transfers`, `getnep11properties`) differential parity against official `Neo.Plugins`.
- **`jit-verify`** runs the Rust default and forced single-step engines against C# on Gorgon, Huyao and Iara. Cases cover short loops, integer overflow, repeated native calls and exact GAS boundaries. The x86-64 `neo-vm` tests also count native iterations when executable mappings are supported.
- **`v3116`** checks the 3.11.6 changes, including Iara activation, new native calls and header version handling.
- **`stm-conflict-fuzz`** exercises colliding multi-transaction blocks on MemoryStore and MDBX.
- **`oracle-filter`**: Off-chain `OracleService` HTTPS scheme, redirect, MIME/charset, SSRF IPv4/IPv6/6to4/mapped-IPv6 policy, complex JSONPath, UTF-8, and exact `65535`/`65536` `MAX_RESULT_SIZE` boundary parity.
- **`consensus-fsm`**: Dynamic `dBFT 2.0` `ConsensusService` state-machine differential (normal commit, out-of-order `Prepare`/`Commit`, timeout `ChangeView` & view skip, `RecoveryMessage` embedded/hash-only, `F05` primary equivocation `purged > f`, and block-21 committee rotation).
- **`negative-matrix`**: Negative `FAULT`, `TRY`/`CATCH`/`FINALLY` catchability (vs uncatchable `ABORT`/`ABORTMSG`/OOG), and exact 1-datoshi `GasConsumed` matrix for syscall and native method cases under both `faun` (static) and `huyao` (dynamic `RunStats`) pricing.
- **`mempool`**: 83-scenario `MemoryPool` differential covering fee/priority ordering & hash tie-breaks, capacity eviction (`OutOfMemory`), single/multi-conflict replacement & exact fee-sum boundaries (`sum-1`/`sum`/`sum+1`), persisted conflict rejection, multi-tx balance tracking & cascading GAS exhaustion, `UpdatePoolForBlockPersisted` expiry/reverification, custom contract `verify()` revalidation (`ToggleVerify` flag flip & `HeightGate`), `Policy` block/unblock & `setFeePerByte` changes, `NotaryAssisted`/`OracleResponse` attribute validation, `ValidUntilBlock`/`NotValidBefore` boundaries, and 25 seeded randomized churn scenarios (`cap >= 10` because official C# `v3.11.6` `MemoryPool.cs:651` throws `DivideByZeroException` when `MemoryPoolMaxTransactions < 10`).
- **`contract-lifecycle`**: Contract deploy/update/destroy and `_deploy(data, update)` rollback, NEF/manifest validation edges, cross-contract `CallFlags` & manifest permissions/signed `groups`, multi-hop `CheckWitness` (`Entry -> A -> B`) across all scopes and `WitnessRules`, `onNEP17Payment` callbacks/rollbacks, `2-of-3` multisig, and contract `verify()` + `CalculateNetworkFee`.
- **`governance`**: Multi-block `NeoToken` candidate registration/unregistration, `vote`/vote-switch, partial NEO transfers + `unclaimedGas`, 21-block committee refreshes, `ContractManagement.update` and rejection of the retired fee whitelist mutations, `Notary` deposit/extend/withdraw, and `Treasury` payment/verify differential parity.
- **`oracle-crypto-stdlib`**: End-to-end `OracleContract` + `RoleManagement` multi-block lifecycle (2-of-2 designated Oracle BFT signer, callback contract, `Success`/`NotFound`/`Timeout`/`Error` response codes, duplicate-response rejection, permission/argument FAULT edges) plus deep `CryptoLib` (`murmur32`, ECDSA curve/hash variants, Ed25519, `recoverSecp256K1`, BLS12-381 generator pairing bilinearity) and `StdLib` (`serialize`, `jsonSerialize`/`jsonDeserialize`, `base64`/`base64Url`/`base58`/`base58Check`, `itoa`/`atoi`, `memorySearch`, `stringSplit`, `strLen`) edge-case differential matrices.
- **`deep-reentrancy-iterators`**: Deep cross-contract reentrancy (`A -> B -> A`), cross-frame `TRY`/`CATCH`/`FINALLY` propagation vs uncatchable `ABORT` rollback, `CallFlags::READ_STATES` permission attenuation, `Storage.Find` / `Storage.FindWithStart` / `Storage.Local.Find` `FindOptions` + mid-iteration `Put`/`Delete` mutations (forward & backward), and live mid-chain `HF_Huyao` -> `HF_Iara` hardfork activation differential parity.
- **`fuzz`**: Seeded randomized fuzzer covering VM arithmetic/control-flow, structured nested `TRY`/`CATCH`/`FINALLY`, `StdLib`, manifests, signers, `WitnessCondition` trees, block headers, multi-block NEP-17 transfer batches (`fuzz_transfer_blocks`), and mempool admission + `network_fee` (`fuzz_verify_tx`).
- **Coverage gates** use the C# `CoverageEngine` in `--suite all`. The report counts declared opcode, syscall and native method names. It requires `HALT` except for `ABORT`, `ABORTMSG` and the two retired Policy whitelist mutations, which require `FAULT`. The current lists have 196, 43 and 130 names respectively. Overloads share a name. The report also lists observed `FAULT` coverage separately.

## Intentional `neo-rs` Hardenings Pinned in Parity Tests

1. **P2P `codec` (`Message.cs` receive-leniency)**: 4 exact structurally verified buckets (`empty_payload_null_object`, `payload_on_payloadless_command`, `compression_on_non_compressible_command`, `trailing_bytes_inside_payload`) where C# silently accepts malformed frames never emitted by C# peers while `neo-rs` rejects them.
2. **`consensus-fsm` (`F05` primary equivocation)**: When `purged > f` proves Byzantine primary equivocation, `neo-rs` triggers `ChangeView(1, BlockRejectedByPolicy)` while C# `v3.11.6` silently purges without requesting a view change.
3. **`mempool` (`CS-005` capacity guard)**: When the pool is full (after conflict replacements) and a transaction cannot outbid the lowest-priority pooled item, `neo-rs` returns `OutOfMemory` before running state-dependent witness execution.

## Live dBFT interoperability

The [mixed-client runner](../csharp-consensus-runner/Program.cs) uses the actual
NeoSystem and DBFTPlugin from your local v3.11.6 oracle build. It starts a
fresh loopback devnet and leaves enough seats offline that every running
validator must sign. The reference client occupies one seat. Each run
creates its own test identities and ledger under the OS temporary directory.
Use a trusted machine and a trusted build of neo-node. No account or existing
network directory is an input. Use one process per topology.

After building the C# oracle as described below, run from the repository root
with the .NET 10 SDK. Use `neo-node.exe` on Windows. For a nonstandard C#
build location add `-p:OracleDir=<absolute directory containing csharp-oracle.dll and dependencies>`
to the second command.

```sh
cargo build --release --locked -p neo-node
dotnet build tools/csharp-consensus-runner -c Release
dotnet tools/csharp-consensus-runner/bin/Release/net10.0/csharp-consensus-runner.dll target/release/neo-node 4
dotnet tools/csharp-consensus-runner/bin/Release/net10.0/csharp-consensus-runner.dll target/release/neo-node 7
```

In the default run, for each of the first 8 or 14 blocks the runner verifies the actual
quorum signatures and compares the full block bytes at every Rust peer.
Both clients must serve as primary. A GAS transfer signed by the temporary
multisig must halt successfully, produce the expected transfer event on
every Rust peer and leave the exact balance on both implementations.
The recipient starts empty and receives no committee or primary rewards.
The default run keeps version 0 headers. All three modes use a fixed validator
set. The separate [Rust network tests](../../docs/DEVNET.md) exercise
candidate turnover. Check the exit code after shutdown. Each run allows
six minutes plus validator shutdown time.

Before completing the peer mesh the runner unlocks its temporary signers
and prepares the first transfer. Expensive key derivation during an active
round could otherwise delay the C# validator until the others have voted
to change views. The runner waits for each expected full node to advertise
the private network number and listening port. On failure it emits a bounded
summary of the latest dBFT stages without rendering transaction payloads.
Success is reported after shutdown.

Exactly a quorum signs in the default run, so every block needs the same signers.
With more members online, two validators can persist different valid sets
of signatures for the same block. For that topology, verify the signatures
on each copy and compare the block hash and all bytes outside the block
witness.

To cross a real on-chain version boundary on this private network, append
`--iara` to either invocation. The first transfer also calls the Policy
contract to activate Iara four blocks after inclusion. The seven-seat case
uses separate four-signature committee and five-signature payer witnesses.
The test expects the full verification script on the first version 1 header,
then only the invocation script while the committee is unchanged. It checks
the schedule event, the C# ledger's stored header reference and the block
bytes served by each Rust validator. After a header omitting the script is
persisted, the runner reopens one Rust validator on the same data and submits
a second transfer. Both transfers must halt and the new balance must be
24,690 smallest GAS units on every member.

For recovery, append `--rejoin` to the four- or seven-seat command. This
mode keeps the reference node's P2P service online and delays its dBFT
plugin. A temporary Rust seat enables the first view change at height 1,
then exits before the proposal. The remaining two or four Rust validators
must report the proposal, one vote short of quorum, no commits and all
their votes for view 2. Only then does C# start signing.

The runner requires an accepted Rust recovery reply carrying the full
change-of-view proof for view 1 without abandoned preparations or commits.
The reply may be a broadcast answering another validator. The runner
starts collecting after confirming the stall, matches the sender to the
reference plugin's successful re-verification and requires the first
commit at view 2 or later. It compares all 5 or 8 blocks including witnesses
and checks the only transfer in block 1. This test does not restart the
C# process. The separate `--iara` mode covers a Rust process restart.
The manual [private network workflow](../../.github/workflows/private-network.yml)
runs both `--rejoin` topologies in separate containers without external
connectivity.

## Historical replay

The [block fixture](../state-root-diff/tests/fixtures/test_blocks.json) only spans heights 0 through 10. The oracle's synthetic fork schedules exercise protocol behavior independently of mainnet activation dates. For historical replay use [state-root-diff](../state-root-diff/README.md) with a local block package and independently obtained state roots covering the same heights. State root equality alone does not verify transaction receipts.

## Build and run

The C# project targets .NET 10. Check out the `v3.11.6` tags of
[neo](https://github.com/neo-project/neo/tree/v3.11.6) and
[neo-node](https://github.com/neo-project/neo-node/tree/v3.11.6) next to
the neo-rs checkout as `../neo-core-v3.11.6` and `../neo-node-v3.11.6`.
For other locations, set `NeoCoreSrc` and `NeoNodeSrc` to absolute paths
in the environment or pass `-p:NeoCoreSrc=... -p:NeoNodeSrc=...` to
`dotnet build`. The optional full vector test in `neo-cryptography` also
uses the `NeoCoreSrc` environment variable. Its built-in fixture remains
available without either checkout.

Run these commands at the repository root on Windows.

```powershell
$env:PATH = "C:\Program Files\LLVM\bin;$env:USERPROFILE\.cargo\bin;$env:PATH"
$env:LIBCLANG_PATH = "C:\Program Files\LLVM\bin"
$env:BINDGEN_EXTRA_CLANG_ARGS = "--target=x86_64-pc-windows-msvc"

dotnet build tools/parity-oracle/csharp-oracle/csharp-oracle.csproj -c Release --nologo
cargo build --release --locked -p neo-parity-oracle
python tools/parity-oracle/run_parity_suite.py --release --suite all --fuzz-count 3000 --seed 20261216 --report target/parity.json
```

The optional three-client runner requires Go 1.26 or later. [go.mod](go-oracle/go.mod) selects neo-go v0.125.0. The first build needs access to the Go modules or a populated module cache. Run from the repository root. To reproduce the pinned build when you have a local Go workspace, set `GOWORK=off` for the build.

```powershell
go -C tools/parity-oracle/go-oracle test -mod=readonly ./...
go -C tools/parity-oracle/go-oracle build -mod=readonly -o go-oracle.exe .
python tools/parity-oracle/run_3way_check.py --release --suite all --fuzz-count 3000 --seed 20261216 --report target/parity-3way.json
```

On Linux and macOS, name the binary `go-oracle`. To compare a local neo-go checkout, select it in a separate Go workspace and record its commit with your results.

Both runners accept `--rust-exe FILE` and `--csharp-dll FILE`. The three-client runner also accepts `--go-exe FILE`. Each option overrides only that worker. Relative paths start in the directory where you run Python. An explicit Rust path takes precedence over `--release`. Missing or unreadable files stop the run with exit code 2 before any worker starts. Omitted options keep their usual defaults.

To compare specific builds on Windows, keep the C# DLL with its runtime files and point the runner at each program.

```powershell
python tools/parity-oracle/run_3way_check.py --suite governance `
  --rust-exe target/release/neo-parity-oracle.exe `
  --csharp-dll tools/parity-oracle/csharp-oracle/bin/Release/net10.0/csharp-oracle.dll `
  --go-exe tools/parity-oracle/go-oracle/go-oracle.exe --report target/governance.json
```

Compare `oracle_sha256` across JSON reports even when the advertised versions match. It records the SHA-256 of the selected C# DLL (`cs`), Rust executable (`rs`) and, on three-client runs, Go executable (`go`) before launch. It omits local paths and does not cover runtime dependencies. Keep these files unchanged throughout the run.

Rebuild the Go worker after changing its sources. On its fresh chain, [`AddHeaders`](https://github.com/nspcc-dev/neo-go/blob/v0.125.0/pkg/core/blockchain.go#L1932-L1956) ignores height zero. The worker reports `verification_skipped` instead of a verdict at that height. The report counts those requests under `counts.go_header_skipped` and retains the first 50 in `go_header_skips`. They do not vote in a three-way comparison or contribute to wire partitions. All three decoders and hashes must agree, and the C# and Rust verification results must match. A contradictory skip or a run with no comparable requests exits unsuccessfully.

Use `--suite v3116` on either runner or `--suite jit-verify` on the dual runner to focus on one area. The three-client report separates unsupported fork levels, expected negative-fee rejections and unexpected worker errors. Check `proof_xchecks` for the number of value comparisons per direction. Remaining Go or C# outliers and three-way splits require review even when the runner exits successfully.

The three-client report retains the first three examples in each difference
cluster. Pass `--samples-per-cluster 20` on a focused rerun for more context
(allowed range 1–20). This changes the number of examples saved, leaving
request selection, classification and counts unchanged. RPC examples include
the zero-based call indexes and the first differing fields per client pair in
`rpc_call_diffs`.

## Compare local Rust builds on seven fixed Huyao requests

Build each revision's `neo-parity-oracle` with the same toolchain, profile and features. Keep each executable under a separate path. Use the local C# oracle built above. The runner only starts the supplied programs, without building or downloading dependencies. It requires Python 3.10+ with RIPEMD-160 support.

```powershell
python -B -m unittest discover -s tools/parity-oracle -p test_perf_matrix.py
python -B tools/parity-oracle/run_perf_matrix.py `
  --csharp-dll tools/parity-oracle/csharp-oracle/bin/Release/net10.0/csharp-oracle.dll `
  --warmup 3 --repetitions 2 --report target/perf-matrix.json `
  "v1.2.0=target/oracle-v1.2.0.exe" "606b3b284=target/oracle-606b3b284.exe" "review=target/release/neo-parity-oracle.exe"
```

Pass at least two distinct `LABEL=EXE` arguments and choose a new report path for every run. Add `--check-only` to compare each build once without timing. The runner checks the SHA-256 of each request against the [original workloads](../../docs/OPTIMIZATION_REVIEW.md), generates one C# reference per request, and checks all Rust replies, including warmups and timed calls. Only proof node ordering is normalized. A mismatch stops the run before a report is written.

- In-memory `state_rpc_batch` requests process 2,048 empty blocks, 512 blocks with one GAS transfer each, 96 blocks with 64 transfers each, 4,096 historical `getstate` calls or 1,024 `getproof` calls. The two state queries repeatedly read a small set of keys.
- `exec_script` requests run 250,000 integer loop iterations or 1,000 `StdLib.serialize` calls.

For each case, the persistent workers first check parity, warm up, then take turns in every permutation for two or three builds. Four or more builds use each cyclic rotation and its reverse. The example gives 12 samples per build and case. The JSON records executable and reference hashes, run order, raw milliseconds, inclusive quartiles, median latency and work units per second at the median. Timing includes request and response pipes and excludes Python JSON decoding. Compare runs on an idle host with matching inputs and reference results. These timings describe complete synthetic requests and cannot predict live network throughput.
