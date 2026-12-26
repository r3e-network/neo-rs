# neo-node Usage

Current command-line reference for the `neo-node` daemon and its JSON-RPC API in `neo-rs` (Neo N3 v3.11.6 / HF_Iara, NeoVM v3.11.5).

> The former `neo-cli` client was merged into `neo-node`; use the node's JSON-RPC endpoint or an external RPC client.

## Quick Start

### Build binaries

```bash
# Node daemon (RPC client tools are external)
cargo build --release -p neo-node

# Optional TEE/SGX-enabled node binary
cargo build --release -p neo-node --features tee-sgx
```

### Start a node

```bash
# MainNet. `--config` is optional: with no file, `--network` selects the
# built-in profile (default `mainnet`).
./target/release/neo-node --network mainnet

# TestNet
./target/release/neo-node --network testnet

# Custom storage path + hardened RPC settings
NEO_RPC_USER=neo NEO_RPC_PASS='change-this' \
./target/release/neo-node \
  --network mainnet \
  --storage /var/lib/neo/mainnet \
  --rpc-hardened
```

Storage override note:
- `--storage <path>` now consistently overrides `storage.path` for startup checks and runtime store opening.
- Use an isolated `--storage` path for reproducible sync/validation runs.

### Preflight checks (without starting networking)

```bash
# Config schema/validation checks
./target/release/neo-node --network mainnet --check-config

# Storage backend access check
./target/release/neo-node --network mainnet --check-storage

# Both checks
./target/release/neo-node --network mainnet --check-all
```

## TEE Modes

`neo-node` supports three runtime modes:

```bash
# Strict TEE mode (fail-closed)
./target/release/neo-node \
  --network mainnet \
  --tee \
  --tee-data-path ./tee_data

# Auto-detect TEE mode (fail-closed on init error unless [tee] backend = "software")
./target/release/neo-node \
  --network mainnet \
  --tee-auto \
  --tee-data-path ./tee_data

# Ordinary mode (no TEE)
./target/release/neo-node --network mainnet
```

Notes:
- `--tee` is strict. TEE init/self-check/attestation failures stop startup.
- `--tee-auto` attempts TEE first and **fails closed** on init failure (same as `--tee`), unless `[tee] backend = "software"` is explicitly selected (warns, then continues).
- If `--tee*` flags are missing from `neo-node --help`, rebuild with `--features tee` or `--features tee-sgx`.
- For full SGX runtime validation (peer connectivity, sync progression, repeated RPC checks, TEE wallet export denial), use:
  `scripts/validate-tee-sgx-runtime.sh --iterations 100 --require-block-progress`.
- If default ports are already used by another local process, run validator with explicit overrides:
  `--listen-port <p2p_port> --rpc-port <rpc_port> --rpc-url http://127.0.0.1:<rpc_port>`.
- If DCAP returns non-terminal QV status (for example `0xA008`), strict mode fails closed by default; use `--allow-non-terminal-qv` only as an explicit operator override.

## neo-node Reference

Usage:

```bash
neo-node [OPTIONS] [COMMAND]
```

Subcommands:

| Subcommand | Description |
|------------|-------------|
| `run` | Run the Neo N3 node daemon (`--network`, `--config`, `--storage`, `--backend`, `--health-port`, `--check-config`) |
| `init` | Generate a minimal role-tailored TOML config override (`--role full\|rpc\|validator\|archive\|exchange\|dev`, `--output`) |
| `doctor` | Run local health diagnostics (clock, storage, mmap, `--repair` for torn JSONL tails) |
| `db` | Database inspection, backup, restore, pruning, and MPT rebuild (`backup`, `verify-backup`, `restore`, `prune-history`, `rebuild-mpt`, `dump-storage`) |
| `snapshot` | Snapshot export/import and NeoFS snap-sync |
| `ncsp` | Post-quantum `ML-DSA-65` NCSP signing (`keygen`, `pubkey`, `sign`, `verify`, `sign-catalog`, `verify-catalog`) |
| `wallet` | Offline wallet creation/inspection utilities |
| `tui` / `attach` | Live terminal dashboard attached to a running node's RPC |
| `mcp` | Stdio MCP 2.0 bridge to a running node |
| `upgrade <check\|stage\|apply\|rollback\|status>` | Self-upgrade manager: release check, SHA-256 staging & preflight, atomic swap, height-scheduled live upgrade, instant rollback |

Each `tui` frame makes six concurrent read-only requests under one five-second
deadline. Ctrl-C can interrupt a refresh. Completed fields remain visible if
another request times out. `Mempool Size` counts verified hashes returned by
`getrawmempool([])`. It excludes the unverified list. A missing or malformed
list displays as `n/a`. The dashboard and stdio adapter accept pool replies up
to 16 MiB and other status replies up to 1 MiB.

Key options:

| Category | Options |
|----------|---------|
| Config & storage | `--config`, `--network`, `--storage`, `--backend`, `--storage-read-only`, `--db-stat` |
| Execution & sync | `--execution-mode`, `--execution-serial`, `--state-root-async`, `--state-root-sync`, `--fast-sync-url`, `--neofs-sync` |
| Network | `--network-magic`, `--listen-port`, `--seed`, `--max-connections`, `--min-connections`, `--max-connections-per-address`, `--broadcast-history-limit`, `--disable-compression`, `--block-time` |
| RPC | `--rpc-bind`, `--rpc-port`, `--rpc-disable-cors`, `--rpc-user`, `--rpc-pass`, `--rpc-pass-file`, `--rpc-tls-cert`, `--rpc-tls-cert-password`, `--rpc-allow-origins`, `--rpc-allowed-ips`, `--rpc-disabled-methods`, `--rpc-hardened`, `--rpc-exchange` |
| Logging | `--logging-path`, `--logging-level`, `--logging-format`, `--daemon` |
| Health, admin & SRE | `--health-port`, `--health-bind` (default `127.0.0.1`), `--health-max-header-lag`, `--health-min-peers`, `--health-max-block-age-secs`, `--shutdown-drain-secs`, `--upgrade-dir`, `--admin-port`, `--supervise`, `--autopilot` |
| Import / Export | `--import-acc`, `--import-ncsp`, `--import-only`, `--fast-sync`, `--no-fast-sync`, `--export-ncsp`, `--export-ncsp-cutoff-storage`, `--export-ncsp-tokens-storage`, `--trusted-state-root` |
| Validation checks | `--check-config`, `--check-storage`, `--check-all` |
| State root | `--state-root`, `--state-root-path`, `--state-root-full-state` |
| Wallet & signing | `--wallet`, `--wallet-password`, `--wallet-password-file`, `--hsm*` |
| TEE (feature-gated) | `--tee`, `--tee-auto`, `--tee-data-path`, `--tee-ordering-policy` |
| Extensions | `--exex-wasm-plugin` |

Environment variables:
- Most options can also be set via env vars (`NEO_CONFIG`, `NEO_STORAGE`, `NEO_RPC_PORT`, `NEO_LOG_LEVEL`, etc.).
- Run `neo-node --help` to see the exact env var attached to each flag.
- `--fast-sync` (or `[fast_sync] enabled = true`) defaults `NEO_IMPORT_EMPTY_BATCH_SIZE=512`. A fresh MainNet node downloads the signed `NCSP v3` catalog unless `--fast-sync-url` or `[fast_sync] source_url` names the NGD catalog or an `.acc` package. See [fast-sync.md](fast-sync.md).

## Interacting with a running node

`neo-node` is a daemon that exposes its capabilities through flags (for
startup/validation) and a JSON-RPC API (for querying chain, wallet, and
invoking contracts). There is no separate `neo-cli` client binary — use the
node's JSON-RPC endpoint or an external RPC client.

### Startup & validation flags

```bash
# Config/storage checks without starting networking
neo-node --network mainnet --check-config
neo-node --network mainnet --check-storage
neo-node --network mainnet --check-all
```

### JSON-RPC queries

```bash
# Node and chain state
curl -s http://localhost:10332 -H 'Content-Type: application/json' \
  -d '{"jsonrpc":"2.0","id":1,"method":"getblockcount","params":[]}'

curl -s http://localhost:10332 -H 'Content-Type: application/json' \
  -d '{"jsonrpc":"2.0","id":1,"method":"getblock","params":[1000,1]}'

curl -s http://localhost:10332 -H 'Content-Type: application/json' \
  -d '{"jsonrpc":"2.0","id":1,"method":"getrawtransaction","params":["0x<tx_hash>",1]}'

# Contract invocation (read-only)
curl -s http://localhost:10332 -H 'Content-Type: application/json' \
  -d '{"jsonrpc":"2.0","id":1,"method":"invokefunction","params":["0xef4073a0f2b305a38ec4050e4d3d28bc40ea63f5","totalSupply",[]]}'

# Peers / mempool
curl -s http://localhost:10332 -H 'Content-Type: application/json' \
  -d '{"jsonrpc":"2.0","id":1,"method":"getpeers","params":[]}'
```

Run `neo-node --help` for the full flag list and `--rpc-port`/`NEO_RPC_PORT`
for the JSON-RPC endpoint configuration.

## Troubleshooting

```bash
# Show all available node flags (depends on enabled features)
neo-node --help
```
