# Neo Node Migration Guide

This guide covers migrating an existing **neo-cli (C#)** or **neo-go** Neo N3 node deployment to **neo-rs** (`v1.2.0+`, aligned with Neo N3 `v3.11.6` / `HF_Iara`).

## Storage Engine Compatibility

`neo-rs` uses **MDBX + StaticFiles** (`backend = "mdbx"`) as its persistent storage engine. Direct on-disk database copying from `neo-cli` (RocksDB/LevelDB) or `neo-go` (BoltDB/LevelDB) is **not** supported.

Instead, bootstrap chain state cleanly via one of four verified paths:

1. **Signed NCSP v2 compact fast sync (recommended for MainNet full/RPC/validator nodes)**:
   ```bash
   neo-node --network mainnet --storage /var/lib/neo/mainnet
   ```
   A fresh MainNet storage directory automatically downloads the signed `NCSP v2` catalog, verifies `ML-DSA-65` signatures and state-root anchors, imports the compact package, and catches up over P2P.
2. **Signed NCSP v3 verifiable stateful fast sync (recommended for `ApplicationLogs` / `TokensTracker` indexers)**:
   ```bash
   neo-node --config /etc/neo/config.toml --storage /var/lib/neo/mainnet --import-ncsp /path/to/chain-v3.ncsp --import-only
   ```
   Combines a verified cutoff MPT snapshot with zero-trust NeoVM token holder verification and dual-lane parallel tail replay so recent `ApplicationLogs`, `TokensTracker` balances/transfers, and `StateRoot` are locally proven; see [docs/ncsp-v3.md](./docs/ncsp-v3.md).
3. **NGD `.acc.zip` / `.acc` bootstrap (MainNet / TestNet)**:
   ```bash
   neo-node --network testnet --fast-sync --storage /var/lib/neo/testnet
   # Or import a pre-downloaded .acc / .acc.zip file:
   neo-node --network mainnet --storage /var/lib/neo/mainnet --import-acc /path/to/chain.0.acc.zip
   ```
4. **Full P2P sync from genesis**:
   ```bash
   neo-node --network mainnet --no-fast-sync --storage /var/lib/neo/mainnet
   ```

## Neo N3 Network Magic Reference

| Network | Magic (Dec) | Magic (Hex) | Default P2P | Default RPC |
| --- | --- | --- | --- | --- |
| **MainNet** | `860833102` | `0x334F454E` | `10333` | `10332` |
| **TestNet T5** | `894710606` | `0x3554334E` | `20333` | `20332` |

## Wallet Migration

`neo-rs` supports standard Neo N3 wallets byte-for-byte:

- **NEP-6 JSON wallets (`.json`)**: Copy directly and open via `[unlock_wallet]` or `--wallet-password-file`.
- **C# SQLiteWallet (`.db3`)**: Supported natively when built with `--features full` (or `sqlite`), using lazy per-account decryption compatible with Neo C# `SQLiteWallet`.
- **Validator Remote Signer (SecureSign)**: For validators migrating from `neo-go` + SecureSign, configure `[dbft.remote_signer]` (see [config/config.example.toml](./config/config.example.toml) and [docs/OPERATIONS.md](./docs/OPERATIONS.md)). Never run two consensus signers for the same validator key simultaneously.

## Configuration Migration

1. Generate a minimal role-tailored TOML override:
   ```bash
   neo-node init --role <full|rpc|validator|archive|dev> --output /etc/neo/config.toml
   ```
2. Validate config and storage without starting the daemon:
   ```bash
   neo-node --config /etc/neo/config.toml --check-all
   ```
3. Enable optional indexing plugins (`[state_service]`, `[application_logs]`, `[tokens_tracker]`, `[state_reads]`) as needed, using `retention_blocks` on `application_logs`/`tokens_tracker` and `max_transfers_per_account` on `tokens_tracker` to bound disk usage while preserving live balances.
4. Before cutting over RPC traffic from `neo-cli` or `neo-go`, verify tip parity (`getblockcount`, `getstateroot`, `getapplicationlog`, `getnep17balances`).
