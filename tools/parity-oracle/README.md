# Neo C# v3.11.3 vs `neo-rs` Differential Parity Oracle

Runs a persistent dual-worker differential harness comparing official **Neo C# `v3.11.3`** (`d:\Git\neo-core-v3.11.3` + `d:\Git\neo-node-v3.11.3`) against **`neo-rs`** across the full core protocol:

- **`native-surface`**: All 12 native contract hashes, IDs, methods, events, and standards across every hardfork.
- **`opcodes`**: All **196/196** Neo.VM `v3.11.3` opcodes, edge semantics, `TRY`/`CATCH`/`FINALLY`, `CALLT`, and slot indexing.
- **`syscalls`**: All **43/43** `ApplicationEngine` syscalls and `WitnessCondition` boolean algebra.
- **`natives`**: All **127/127** native contract ABI methods across all 12 native contracts (`ContractManagement`, `CryptoLib`, `GasToken`, `LedgerContract`, `NeoToken`, `Notary`, `OracleContract`, `PolicyContract`, `RoleManagement`, `StdLib`, `TemporaryStorage`, `Treasury`).
- **`manifest-codec`**: `ContractManifest`, `Signer`, `WitnessRule`, and `WitnessCondition` serialization/validation.
- **`block-persist`**: Single-block `OnPersist`/`Application`/`PostPersist` execution, storage diffs, and MPT state roots.
- **`system-blocks`**: Multi-block production `NeoSystem` execution (`ExecutionMode::Auto` / FastPath / Block-STM, `ExecutionMode::Verify`, `ExecutionMode::Canonical`, `persist_block_batch`, `StateService` MPT state roots, committee refresh, Oracle requests/responses, governance, and TemporaryStorage expiry). Every case runs in `single` (receipts, per-tx results compared), `noreceipt` (production `ExecutionMode::Auto`), `batch` (`persist_block_batch` write-back), `verify` (`ExecutionMode::Verify` fail-closed dual-execution), and `canonical` (`ExecutionMode::Canonical`); the non-receipt modes compare block hashes, per-block MPT roots, and full final storage. A deployed `ParityProbe` contract exercises storage, `Storage.Local.*`, iterators, declared-event `Notify`, `BurnGas`, `CheckMultisig`, and `TemporaryStorage` from a contract caller.
- **`hardfork-matrix`**: Replays every distinct `exec_script` case under all ten hardfork levels (pre-Aspidochelone through Iara).
- **`header-tx-attrs`**: `verify_header` (consensus/timestamp/prev-hash/witnesses) and `verify_tx` transaction attributes (`HighPriority`, `NotValidBefore`, `NotaryAssisted`, `OracleResponse`, `Conflicts`) plus `CalculateNetworkFee` parity (`network_fee`).
- **`codec`**: P2P wire-frame (`NetworkMessage` including LZ4 compression and frame mutations) and dBFT consensus message (`PrepareRequest`, `PrepareResponse`, `ChangeView`, `Commit`, `RecoveryRequest`, `RecoveryMessage`) codec differential + mutation fuzzing.
- **`rpc`**: Full JSON-RPC differential (`RpcServer` v3.11.3 vs `neo-rpc-server`) on identical multi-block ledger state (with contract deployment, candidate registration/vote, HALT & FAULT transactions), covering Utilities, Node, Blockchain (`getblock`, `getblockheader`, `getrawtransaction`, `getcontractstate`, `getnativecontracts`, `getstorage`, `findstorage`, `getcommittee`, `getnextblockvalidators`, `getcandidates`, `getrawmempool`), SmartContract (`invokescript`, `diagnostics`, `invokefunction` across parameter types, `calculatenetworkfee`, `getunclaimedgas`, `traverseiterator`, `terminatesession`), and error codes.
- **`state-rpc`**: StateService MPT proof & state RPC differential (`getstateheight`, `getstateroot`, `getstate`, `getproof` + bidirectional `verifyproof` cross-verification, `findstates` pagination and deletion/negative proofs).
- **`mempool`**: `MemoryPool` admission, fee/priority ordering & hash tie-breaks, capacity eviction (`OutOfMemory`), single/multi-conflict replacement & persisted conflict rejection, multi-tx balance tracking, `UpdatePoolForBlockPersisted` expiry/reverification, and seeded randomized churn.
- **`contract-lifecycle`**: Contract deploy/update/destroy and `_deploy(data, update)` rollback, NEF/manifest validation edges, cross-contract `CallFlags` & manifest permissions/signed `groups`, multi-hop `CheckWitness` (`Entry -> A -> B`) across all scopes and `WitnessRules`, `onNEP17Payment` callbacks/rollbacks, `2-of-3` multisig, and contract `verify()` + `CalculateNetworkFee`.
- **`governance`**: Multi-block `NeoToken` candidate registration/unregistration, `vote`/vote-switch, partial NEO transfers + `unclaimedGas`, 21-block committee refreshes, `ContractManagement.update` + `Policy.CleanWhitelist`, `Notary` deposit/extend/withdraw, and `Treasury` payment/verify differential parity.
- **`oracle-crypto-stdlib`**: End-to-end `OracleContract` + `RoleManagement` multi-block lifecycle (2-of-2 designated Oracle BFT signer, callback contract, `Success`/`NotFound`/`Timeout`/`Error` response codes, duplicate-response rejection, permission/argument FAULT edges) plus deep `CryptoLib` (`murmur32`, ECDSA curve/hash variants, Ed25519, `recoverSecp256K1`, BLS12-381 generator pairing bilinearity) and `StdLib` (`serialize`, `jsonSerialize`/`jsonDeserialize`, `base64`/`base64Url`/`base58`/`base58Check`, `itoa`/`atoi`, `memorySearch`, `stringSplit`, `strLen`) edge-case differential matrices.
- **`deep-reentrancy-iterators`**: Deep cross-contract reentrancy (`A -> B -> A`), cross-frame `TRY`/`CATCH`/`FINALLY` propagation vs uncatchable `ABORT` rollback, `CallFlags::READ_STATES` permission attenuation, `Storage.Find` / `Storage.FindWithStart` / `Storage.Local.Find` `FindOptions` + mid-iteration `Put`/`Delete` mutations (forward & backward), and live mid-chain `HF_Huyao` -> `HF_Iara` hardfork activation differential parity.
- **`fuzz`**: Seeded randomized fuzzer covering VM arithmetic/control-flow, structured nested `TRY`/`CATCH`/`FINALLY`, `StdLib`, manifests, signers, `WitnessCondition` trees, block headers, multi-block NEP-17 transfer batches (`fuzz_transfer_blocks`), and mempool admission + `network_fee` (`fuzz_verify_tx`).
- **Coverage Gates (`--suite all`)**: Measured dynamically on the C# reference (`CoverageEngine` via `ApplicationEngine.Provider`). An opcode, syscall, or native ABI method counts only if an engine executed it **and finished in HALT**, i.e. its success path was produced and compared. The run fails unless 196/196 opcodes, 43/43 syscalls, and 127/127 native methods are covered.

## Build & Run

```powershell
$env:PATH = "C:\Program Files\LLVM\bin;C:\Users\Administrator\.cargo\bin;$env:PATH"
$env:LIBCLANG_PATH = "C:\Program Files\LLVM\bin"
$env:BINDGEN_EXTRA_CLANG_ARGS = "--target=x86_64-pc-windows-msvc"

dotnet build d:\Git\neo-rs\tools\parity-oracle\csharp-oracle\csharp-oracle.csproj -c Release -p:NuGetAudit=false --nologo
cargo build -p neo-parity-oracle
python d:\Git\neo-rs\tools\parity-oracle\run_parity_suite.py --suite all --fuzz-count 3000 --seed 20261216
```
