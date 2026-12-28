# Neo Node Migration Guide

Use this checklist when moving from Neo N3 `neo-cli` or `neo-go` to
neo-rs v1.3. For an existing neo-rs installation, use the
[upgrade and rollback guide](docs/UPGRADE_GUIDE.md).

## Prepare the destination

Keep the source database and backups intact. neo-rs uses MDBX and
StaticFiles. A direct copy of another client's database cannot be opened
as a neo-rs ledger. Use a fresh working directory, separate storage and
plugin paths, and free ports. Keep the source available for comparison.

Use `neo-node` on `PATH` and inspect the intended [role](docs/NODE_ROLES.md)
before starting. These commands only show the effective profile.

```sh
neo-node --network mainnet --role full --show-role
neo-node --network mainnet --role exchange --show-role
neo-node --network mainnet --role archive --show-role
```

| Network | Magic | Full node storage | P2P | RPC |
| --- | --- | --- | --- | --- |
| MainNet | `860833102` | `./data/mainnet` | 10333 | 10332 |
| [TestNet](TESTNET-DEPLOYMENT-GUIDE.md) | `894710606` | `./data/testnet` | 20333 | 20332 |

Other roles select their own defaults. For example, `exchange` uses
`./data/exchange` on MainNet and `./data/exchange-testnet` on TestNet.
Set up RPC authentication and choose [receipt and transfer coverage](docs/EXCHANGE_DEPLOYMENT.md#choose-the-history-your-scanner-needs)
before the first exchange sync. Keep custody keys outside the node.

## Choose the history to migrate

| Source | What to check |
| --- | --- |
| P2P from genesis or a complete block archive | Enable the required indexes before replay. Choose `archive` for historical state proofs and review retention. |
| [Compact NCSP v3](docs/ncsp-v3.md) | Compact history can omit original bodies and witnesses. A replay tail executes blocks after the cutoff, so earlier receipts cannot be reconstructed from it. |
| [Legacy NCSP v2](docs/fast-sync.md#single-mainnet-v2-exception) | Only one pinned MainNet package on the default signed catalog is accepted. An explicit URL, mirror or local v2 file cannot use this exception. |
| [Indexed NCSP v4](docs/fast-sync.md#restore-role-indexes-with-ncsp-v4) | Use `--trust-ncsp-indexes` with an independently approved operator key and reference RPCs. Restored indexes reflect the source's retained history. A pruned source cannot supply discarded trie nodes. |

NCSP checks the package signature and independent chain evidence. A
StateValidator witness is normally required. The [explicit v4 checkpoint
policy](docs/fast-sync.md#recover-without-a-statevalidator-witness) handles
a missing witness under separate trust requirements. Neither a signed root
nor a contract-state proof establishes execution receipts. Use
[offline inspection](docs/NCSP_INDEX_PROOFS.md#inspect-a-package-locally)
and [receiver history requirements](docs/fast-sync.md#require-history-at-installation)
to check the proposed v4 input before installation.

For a MainNet archive built locally from genesis, start with empty ledger
and index stores and omit all package and NeoFS import options.

```sh
neo-node --network mainnet --role archive --no-fast-sync --check-all
neo-node --network mainnet --role archive --no-fast-sync
```

`--check-all` combines configuration validation with a storage directory
probe. It can create a missing writable directory. It does not open MDBX,
verify existing chain data or measure history coverage.

## Cut over

The standard wallet loader accepts NEP-6 JSON. For C# SQLiteWallet
(`.db3`) use a build with `sqlite-wallet` or `full` and confirm that the
role accepts this wallet. [Council approvals](docs/COUNCIL.md) require
a locked NEP-6 wallet and no startup password.

1. Compare heights and block hashes at the same heights on both systems.
   Check state roots and their witnesses where required. Test known
   transactions, application logs, balances and transfers on both sides
   of any cutoff. A healthy node may still lack older receipts.
2. After an NCSP import check `snapshot_history` in the
   [Web console](docs/admin-console.md) or [Agent](docs/AGENT_GUIDE.md).
   `compact_through` is inclusive. The record describes the installation.
   Check live retention separately.
3. For a signing node, migrate the authorized signer, signing watermarks
   and recovery state separately. NCSP excludes wallets and local signing
   state. Stop the old signer before authorizing the replacement. Check
   the current election or designation and follow the
   [role-specific setup](docs/NODE_ROLES.md).
4. Switch clients only after the required checks pass. Keep a tested way
   to route them back to the source.
