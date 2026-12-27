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

### Choose a deployment role or a private network

These examples assume `neo-node` is on your `PATH`. After the build above,
you can also use `./target/release/neo-node` or, in Windows PowerShell,
`.\target\release\neo-node.exe`.

```sh
neo-node roles
neo-node --role exchange --network testnet --show-role
neo-node init --role candidate --output ./candidate.toml
neo-node --config ./candidate.toml --web

# An in-memory development node with a read-only explorer.
# This profile does not produce blocks on its own.
neo-node --role dev --explorer

# Choose one to create or resume a foreground dBFT network.
neo-node devnet --nodes 1
neo-node devnet --nodes 4 --explorer
neo-node devnet --nodes 7 --web --explorer
```

[Deployment profiles](NODE_ROLES.md) include `full`, `rpc`, `exchange`, `candidate`,
`consensus` (alias `validator`), `council` (alias `committee`), `oracle`, `state-validator`, `archive`, `dev` and
`neofs`. A profile can be selected with `--role`, `NEO_ROLE` or a top-level
`role` in the configuration. Use `--show-role` to inspect defaults before
provisioning credentials. The NeoFS storage role runs a separately installed
`neofs-node` with a native storage profile. Add `--web` to supervise the
storage process, inspect the local Netmap view and manage access. The N3
`--explorer` option is unavailable for this role.

For N3 nodes and [private networks](DEVNET.md), `--web` enables the
[authenticated management console](admin-console.md) on `127.0.0.1:49340`.
`--explorer` enables the read-only explorer on `127.0.0.1:49341`. Both are off
by default and can run independently. Changing a port or setting a token
does not start either service. Use `--admin-port` and `--explorer-port` to
avoid conflicts. The explorer always binds to IPv4 loopback. The default
build includes `admin` for the console and `mdbx` for private networks.

The [Agent endpoint](AGENT_GUIDE.md) is a separate opt-in. Provision a
private file containing a 32–128 character token. Use a different credential
for each purpose. No Web, RPC, wallet or model is required to query health,
consensus and local transaction status on an N3 node. A devnet supervisor
reports the entire private network and lets a control credential operate
one member within quorum limits. NeoFS exposes read-only storage and
netmap status and rejects control credentials.

```bash
neo-node --network testnet --agent --agent-token-file /run/secrets/neo-read
# From the client process
neo-node mcp --agent-url http://127.0.0.1:49342/mcp --token-file /run/secrets/neo-read
```

Use `neo-node agent init --dir ./neo-agent` to generate an owner-only local
read token and matching stdio configuration in a new directory. For
[OS-managed services](SYSTEM_INTEGRATION.md), preview the launch command
without changing the host. For example, use
`neo-node service plan --name lab --work-dir . -- devnet --nodes 4 --explorer`.

Use `--role council --web` to view [committee governance](admin-console.md#council-governance).
Adding a signature requires a dedicated locked wallet, one transaction key,
`--admin-signing` and an authorized Web session. Manual N3 transactions
and remote Neo3Scan proposals are separate inputs. Both support local
inspection and optional AI review before approval. A complete manual
transaction can still be inspected until confirmation or expiry.

On a full, exchange or consensus node, open the verified transaction in
the [mempool](COUNCIL.md#mempool-review) to review Council changes.
With `--agent` the [read-only client](AGENT_GUIDE.md#council-review)
can do the same using `--pending` and a transaction hash.
With `--explorer` the console can link directly to the matching local
record. None of these options grants signing permission.

For unattended [official release updates](UPGRADE_GUIDE.md), add
`--autoupgrade --upgrade-dir /var/lib/neo-node/upgrades` to the launch command.
It implies `--supervise`. Use `--check-config` with the same options to get a
compatibility report without starting a node. Inspect the last check with
`neo-node upgrade status --upgrade-dir /var/lib/neo-node/upgrades --json`.
Use a separate upgrade directory per installation. Schedule validator
changes to preserve quorum.

`devnet` defaults to one validator and `.neo-devnet/<nodes>` in your working
directory. Restart with the same `--nodes` and `--directory` to reuse the
network. You can omit `--base-port` and `--block-time-ms` on restart to use
the saved values. To run a second network of the same size, choose a new
directory and a non-overlapping port range at initialization. See the
[port table and recovery steps](DEVNET.md).

`devnet` generates its own validator configurations. It rejects explicit
`--role`, `--network`, `--config` and `--wallet` arguments. The private network
console manages validators as a group. Use a standalone N3 node for
`--admin-signing`, `--admin-backup-root` and transaction review.
For optional model-assisted transaction review, build with `--features ai-diagnostics`,
configure the provider and enable the policy in the console.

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
| `roles` | List deployment roles, including their purpose and setup requirements |
| `init` | Generate a role-specific configuration with `--role` and `--output`. Existing files are preserved |
| `devnet` / `localnet` | Create or resume a private dBFT network (`--nodes` accepts 1, 4 or 7, `--directory`, `--base-port`, `--block-time-ms`). Use `--init-only` to prepare or check files without starting services or testing ports |
| `doctor` | Run local health diagnostics (clock, storage, mmap, `--repair` for torn JSONL tails) |
| `db` | Database inspection, backup, restore, pruning, and MPT rebuild (`backup`, `verify-backup`, `restore`, `prune-history`, `rebuild-mpt`, `dump-storage`) |
| `snapshot` | Snapshot export/import and NeoFS snap-sync |
| `ncsp` | Post-quantum `ML-DSA-65` NCSP signing (`keygen`, `pubkey`, `sign`, `verify`, `sign-catalog`, `verify-catalog`) |
| `wallet` | Offline wallet creation/inspection utilities |
| `tui` / `attach` | Live terminal dashboard attached to a running node's RPC |
| `service` | Plan, install, query, start, stop, restart or uninstall an OS-managed instance |
| `agent init` | Generate a read-only MCP client and private token files. Add `--with-control` for a separate control token |
| `mcp` | Stdio adapter with either the dedicated `--agent-url URL --token-file PATH` or the legacy read-only `--rpc URL` |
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
| Deployment | `--role`, `--role-public-key`, `--show-role`, `--neofs-config`, `--neofs-binary`, `--neofs-wallet-pass-file` |
| Web console | `--web`, `--admin-port`, `--admin-bind`, `--admin-token-file`, `--admin-trusted-proxy`, `--admin-public-origin`, `--admin-policy-file`, `--admin-backup-root`, `--admin-signing` |
| Explorer | `--explorer`, `--explorer-port` |
| Local Agent | `--agent`, `--agent-port`, `--agent-token-file`, `--agent-control-token-file` |
| Config & storage | `--config`, `--network`, `--storage`, `--backend`, `--storage-read-only`, `--db-stat` |
| Execution & sync | `--execution-mode`, `--execution-serial`, `--state-root-async`, `--state-root-sync`, `--fast-sync-url`, `--neofs-sync` |
| Network | `--network-magic`, `--listen-port`, `--seed`, `--max-connections`, `--min-connections`, `--max-connections-per-address`, `--broadcast-history-limit`, `--disable-compression`, `--block-time` |
| RPC | `--rpc-bind`, `--rpc-port`, `--rpc-disable-cors`, `--rpc-user`, `--rpc-pass`, `--rpc-pass-file`, `--rpc-tls-cert`, `--rpc-tls-cert-password`, `--rpc-allow-origins`, `--rpc-allowed-ips`, `--rpc-disabled-methods`, `--rpc-hardened`, `--rpc-exchange` |
| Logging | `--logging-path`, `--logging-level`, `--logging-format`, `--daemon` |
| Health & SRE | `--health-port`, `--health-bind` (default `127.0.0.1`), `--health-max-header-lag`, `--health-min-peers`, `--health-max-block-age-secs`, `--shutdown-drain-secs`, `--upgrade-dir`, `--supervise`, `--autoupgrade`, `--autopilot`, `--stop-on-eof` |
| Import / Export | `--import-acc`, `--import-ncsp`, `--import-only`, `--fast-sync`, `--no-fast-sync`, `--export-ncsp`, `--export-ncsp-cutoff-storage`, `--export-ncsp-tokens-storage`, `--trusted-state-root` |
| Validation checks | `--check-config`, `--check-storage`, `--check-all` |
| State root | `--state-root`, `--state-root-path`, `--state-root-full-state` |
| Wallet & signing | `--wallet`, `--wallet-password`, `--wallet-password-file`, `--hsm*` |
| TEE (feature-gated) | `--tee`, `--tee-auto`, `--tee-data-path`, `--tee-ordering-policy` |
| Extensions | `--exex-wasm-plugin` |

Ordinary `.acc` imports need persistent storage for checkpointing. Use
`--import-acc blocks.acc --backend mdbx --storage ./chain` with the intended
network. Add `--check-config` to check the configuration before replay.
A storage path alone does not change a `memory` backend. Packages identified
as NCSP by extension or header follow the NCSP import path. A successful
configuration check does not verify the package contents.

Environment settings
- Most options can also be set via env vars (`NEO_CONFIG`, `NEO_STORAGE`, `NEO_RPC_PORT`, `NEO_LOG_LEVEL`, etc.).
- Run `neo-node --help` to see the exact env var attached to each flag.
- `--fast-sync` (or `[fast_sync] enabled = true`) defaults `NEO_IMPORT_EMPTY_BATCH_SIZE=2048`. A fresh MainNet node downloads the signed `NCSP v3` catalog unless `--fast-sync-url` or `[fast_sync] source_url` names the NGD catalog or an `.acc` package. See [fast-sync.md](fast-sync.md).

### Stop a MainNet replay at a chosen height

From a fresh directory containing the extracted native archive or matching
source tree, supply a local MainNet `chain.0.acc` covering the desired height.
Use the bundled [validation profile](../config/mainnet-full-validation.toml)
with `neo-node` on your PATH. The profile stores the replay under
`./data/mainnet-full-validation`. Keep that path separate from a running node.

```bash
NEO_IMPORT_STOP_HEIGHT=100 neo-node --config config/mainnet-full-validation.toml \
  --import-acc chain.0.acc --import-only
```

The command imports through H100. Run it again without the environment
assignment to continue from the checkpoint. A malformed limit is an error.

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
