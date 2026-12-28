# Neo-rs architecture

Start at [neo-node/src/main.rs](neo-node/src/main.rs) for process dispatch and
[neo-system/src/neo_system/core.rs](neo-system/src/neo_system/core.rs) for a running N3 node.
The protocol compatibility targets are Neo N3 v3.11.6, including HF_Iara, and NeoVM v3.11.5.
Each network's [protocol settings](neo-protocol/src/config.rs) determine activation heights.

## Workspace map

The root [Cargo manifest](Cargo.toml) selects `neo-node` as its default member.
The [boundary tests](tests/tests/layer_boundary_tests.rs) classify 19 production
packages in four layers. Arrows below show selected direct dependencies.
The full set of allowed pairs lives in the tests.

```text
L3            L2                                 L1                    L0
neo-node ───► neo-rpc-server ──► neo-system ───► neo-execution ──────► neo-storage
    ├───────► neo-oracle ──────► neo-p2p ──────► neo-protocol ───────► neo-primitives
    └───────► neo-consensus ───────────────────► neo-protocol ───────► neo-cryptography
```

| Layer | Packages and ownership |
| --- | --- |
| L0 · Foundation | [neo-primitives](neo-primitives/src/lib.rs) owns byte codecs and shared types. [neo-cryptography](neo-cryptography/src/lib.rs) supplies cryptographic operations. [neo-mpt](neo-mpt/src/lib.rs) implements tries and proofs. [neo-storage](neo-storage/src/lib.rs) provides stores, snapshots and caches. |
| L1 · Protocol and execution | [neo-protocol](neo-protocol/src/lib.rs) defines wire payloads and network rules. [neo-vm](neo-vm/src/lib.rs) runs bytecode. [neo-execution](neo-execution/src/lib.rs) provides the application engine, native contracts and ledger validation. |
| L2 · Runtime | [neo-system](neo-system/src/lib.rs) coordinates persistence, the pool and actors. [neo-p2p](neo-p2p/src/lib.rs) handles peers and inventory. [neo-consensus](neo-consensus/src/lib.rs) runs dBFT rounds. [neo-rpc-server](neo-rpc-server/src/lib.rs) serves queries and owns the log and token indexes. |
| L2 · Integrations | [neo-wallets](neo-wallets/src/lib.rs) provides wallet types. [neo-keystore](neo-keystore/src/lib.rs) supplies signing providers. [neo-oracle](neo-oracle/src/lib.rs) processes requests. [neo-neofs](neo-neofs/src/lib.rs) provides the storage network client. [neo-probe](neo-probe/src/lib.rs) provides isolated prevalidation and optional diagnostics. |
| L2 · Light client | [neo-light-client](neo-light-client/src/lib.rs) tracks headers and checks proofs. [neo-web](neo-web/src/lib.rs) exposes the client through WebAssembly. The node administration UI lives in [neo-rpc-server](neo-rpc-server/src/admin/ui/). |
| L3 · Assembly | [neo-node](neo-node/src/main.rs) selects operating roles, storage, plug-ins, signers and listeners. |

The seven other workspace members are [integration tests](tests/), [benchmarks](benches-package/),
[neo-anvil](tools/neo-anvil/), [neo-validator](tools/neo-validator/),
[state-root-diff](tools/state-root-diff/), [parity-oracle](tools/parity-oracle/) and
[parity-fuzz](tools/parity-fuzz/). The root manifest excludes [fuzz](fuzz/) and
[zkvm](zkvm/) from the workspace.

## Process entry points

| Request | Where to follow it |
| --- | --- |
| Run a node | [CLI normalization](neo-node/src/cli/normalize.rs) and [startup](neo-node/src/startup/run.rs) load the deployment and apply [role defaults](neo-node/src/config/role.rs) and [explicit overrides](neo-node/src/startup/cli.rs). The resulting network settings and storage identity are checked before joining peers. |
| Operate a service | [Service commands](neo-node/src/ops/service.rs) manage the host service definition. The optional [process supervisor](neo-node/src/ops/supervisor.rs) handles child exits, restart limits and staged [upgrades](neo-node/src/ops/upgrade.rs). See [system integration](docs/SYSTEM_INTEGRATION.md). |
| Run a private network | [devnet](neo-node/src/ops/devnet.rs) uses a [network supervisor](neo-node/src/ops/devnet/supervisor.rs) to manage one, four or seven separate validator processes. Its monitoring and control state belong to the supervisor. See [private networks](docs/DEVNET.md). |
| Serve NeoFS objects | [The NeoFS role](neo-node/src/ops/neofs_node.rs) runs the native storage engine instead of starting an N3 ledger. Importing archived N3 blocks through the NeoFS client is a separate path. |
| Inspect or stage snapshots | [NCSP dispatch](neo-node/src/sync/ncsp/signing_command.rs) handles inspection. [Stage](neo-node/src/startup/run/stage.rs) restores into a persistent destination. [Sync status](neo-node/src/sync/progress.rs) reads the local progress record without opening a second node. |

The [node feature list](neo-node/Cargo.toml) selects `mdbx`, `admin` and `mcp`
by default. Operators enable the [administration console](neo-node/src/admin.rs)
with `--web`, the [local Agent](neo-node/src/ops/agent.rs) with `--agent` and the
[read-only Explorer](neo-node/src/ops/explorer.rs) with `--explorer` independently.
During a supported bootstrap the console can expose a reduced progress view.
[Health and metrics](neo-node/src/startup/health_metrics.rs) report process and
role observations separately. A live process may still be syncing or waiting for a round.

## From transaction to persisted state

1. **Admission.** The [transaction router](neo-system/src/mempool/transaction_router.rs)
   can batch state-independent checks. [Blockchain admission](neo-system/src/blockchain/transaction.rs)
   applies the results in order and checks local [memory pool](neo-system/src/mempool/memory_pool/mod.rs) eligibility.
   A local hold, timeout or diagnostic result cannot invalidate an accepted block.
2. **Selection.** For an explicit consensus role or an opted-in candidate,
   [election](neo-node/src/consensus/election.rs) uses the committed state at H to
   check the validator set for H+1. The [controller](neo-node/src/consensus/controller.rs)
   manages the worker, [proposal selection](neo-node/src/consensus/proposal.rs)
   uses eligible entries, and the [signer factory](neo-node/src/consensus/signer_factory.rs)
   binds the configured signer. Registration, election and active signing are separate
   observations. See [node roles](docs/NODE_ROLES.md).
3. **Execution.** Received and locally proposed blocks pass through [blockchain handling](neo-system/src/blockchain/mod.rs).
   [Persistence](neo-system/src/neo_system/persistence/block_flow.rs) uses the
   [application engine](neo-execution/src/application_engine/mod.rs) and
   [native contracts](neo-execution/src/native/mod.rs). Optimized paths must preserve
   the applicable header rules, transaction order, fees, notifications and state changes.
4. **Commit.** A [store cache](neo-storage/src/persistence/store_cache.rs) stages
   changes against a [snapshot](neo-storage/src/persistence/store_snapshot.rs).
   [MDBX](neo-storage/src/persistence/providers/mdbx/) supplies the default persistent
   backend. The [state service](neo-system/src/state_service/mod.rs) maintains local
   roots and tracks validated roots separately. [Post-persist handling](neo-system/src/blockchain/handlers/persistence.rs)
   removes included and conflicting transactions before further pool verification.
5. **Readback.** [Index setup](neo-node/src/startup/run/maintenance.rs) attaches
   [ApplicationLogs](neo-rpc-server/src/application_logs/mod.rs),
   [TokensTracker](neo-rpc-server/src/tokens_tracker/runtime.rs) and
   [StateReads](neo-system/src/state_reads.rs) as configured before genesis or import.
   A ledger height alone cannot establish an index's historical coverage.

[ACC replay](neo-node/src/sync/import_acc.rs) executes blocks. [NCSP](neo-node/src/sync/ncsp/mod.rs)
can restore state directly. Indexed snapshots add explicit trust, package and
coverage checks for the receiving profile. See [fast sync](docs/fast-sync.md)
for the evidence each import mode retains.

## Concurrency and shutdown

[NeoSystemContext](neo-system/src/neo_system/context.rs) shares actor handles and
typed extensions. [Service registration](neo-system/src/neo_system/services.rs)
releases the extension map before taking `self_ref`. When reading both commit
handler lists, acquire `committing_handlers` before `committed_handlers` and
clone the handles before dispatch. Keep callback registration and pool updates
in separate lock scopes. Release synchronous guards before awaiting work.

[Shutdown](neo-system/src/neo_system/core/services.rs) cancels actor work, moves
task handles out of `core_tasks` before joining them, then drains pending
asynchronous state-root work. See [lock ordering](docs/LOCK_ORDERING.md) for the
scope-specific rules.

## Reviewing a change

- The boundary tests read locked, offline Cargo metadata. They check package
  identity, renamed dependencies, optional and target-specific declarations,
  and explicit production pairs even within one layer. Normal and build edges
  must be acyclic. A dev-only edge needs separate review before production use.
  A production package cannot depend on a tool or test package.
- Keep transaction validation and execution independent of node deployment
  options. For a protocol change, check the block before activation, the
  activation block and its successor, including header version, execution and
  persisted results. Compare replay and live behavior using the
  [protocol consistency guide](docs/PROTOCOL_CONSISTENCY.md).
- To review a workspace change, inspect the declarations, then run the guard.

```sh
cargo metadata --locked --offline --format-version 1 --no-deps
cargo test --locked -p neo-tests --test layer_boundary_tests
```
