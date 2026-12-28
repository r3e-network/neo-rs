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

The checks skip opening the live log file and creating the RPC wallet
directory. Storage checks may create a missing writable directory and use
a temporary file to probe an existing one. A read-only storage path must
already exist. See [first boot and fast sync](fast-sync.md).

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
  The script is in the source checkout. Use separate test storage and SGX
  evidence. For an authenticated test RPC set both `NEO_RPC_USER` and
  `NEO_RPC_PASS` in the test environment.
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
| `export-ncsp` / `db export-ncsp` | Write a compact v3 package with `--output PATH`. Add `--indexes` to export indexed v4 at the current tip. |
| `sync-status` | [Read sync progress](fast-sync.md#observe-sync-progress) from `--storage PATH`. Add `--follow` to watch changes or `--json` for one JSON object per observation. No database or listener is opened. |
| `import-ncsp` | Read a signed package with `--input PATH`. Add `--trust-indexes` to require v4 and optionally `--ncsp-package-sha256 HEX` to pin the file. Place top-level options such as `--import-only` before the subcommand. |
| `ncsp` | `ML-DSA-65` operator signing (`keygen`, `pubkey`, `sign`, `verify`, `sign-catalog`, `verify-catalog`), [offline v4 inspection](NCSP_INDEX_PROOFS.md#inspect-a-package-locally) (`inspect`) and [cold v4 restore](fast-sync.md#stage-a-cold-replacement) (`stage`) |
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
| Import / Export | `--import-acc`, `--import-ncsp`, `--trust-ncsp-indexes`, `--ncsp-package-sha256`, `--ncsp-policy`, `--import-only`, `--fast-sync`, `--no-fast-sync`, `--export-ncsp`, `--export-ncsp-indexes`, `--export-ncsp-cutoff-storage`, `--export-ncsp-tokens-storage`, `--trusted-state-root` |
| Validation checks | `--check-config`, `--check-storage`, `--check-all` |
| State root | `--state-root`, `--state-root-path`, `--state-root-full-state` |
| Wallet & signing | `--wallet`, `--wallet-password`, `--wallet-password-file`, `--hsm*` |
| TEE (feature-gated) | `--tee`, `--tee-auto`, `--tee-data-path`, `--tee-ordering-policy` |
| Extensions | `--exex-wasm-plugin` |

Ordinary `.acc` imports need persistent storage for checkpointing. Use
`--import-acc blocks.acc --backend mdbx --storage ./chain` with the intended
network. A ZIP with one `.acc` entry can be passed directly. The importer
streams it without creating an extracted copy. Use `--check-config` to
check the configuration before replay.
A storage path alone does not change a `memory` backend. Packages identified
as NCSP by extension or header follow the NCSP import path. A successful
configuration check does not verify the package contents.

Environment settings
- Most options can also be set via env vars (`NEO_CONFIG`, `NEO_STORAGE`, `NEO_RPC_PORT`, `NEO_LOG_LEVEL`, etc.).
- Run `neo-node --help` to see the exact env var attached to each flag.
- `NEO_IMPORT_EMPTY_BATCH_SIZE` defaults to `2048` for ACC imports. An eligible fresh MainNet node uses the signed NCSP catalog. TestNet defaults to NGD. Only the default MainNet catalog can select the [pinned v2 checkpoint](fast-sync.md#single-mainnet-v2-exception).

### Choose an NCSP package

`--export-ncsp PATH` defaults to [compact v3](ncsp-v3.md). Add
`--export-ncsp-indexes` on a stopped source to include its retained history
and enabled indexes in v4. Omit v3 range, cutoff, window and token-store
options. [Sign the finished file](ncsp-signing.md) separately.

Before restoring v4, [check the receiving profile offline](NCSP_INDEX_PROOFS.md#check-a-receiving-role).
Run in the receiver's working directory with `neo-node` on `PATH`,
`exchange.toml`, `exchange.ncsp`, `exchange.ncsp.sig` and an independently
approved public key in `operator.pub`.

```bash
export NEO_NCSP_ML_DSA_PUBKEY="$(cat ./operator.pub)"
neo-node ncsp inspect --package ./exchange.ncsp \
  --network mainnet --role exchange --config ./exchange.toml
```

Use the intended network. For a private committee, supply its TOML and
omit `--network`. Without explicit target options the report omits `target`.
On success, check `target.requirements` and `target.package_compatible`.
The latter covers the configured indexes, network, genesis and applicable
record formats. `target.state_root_pin_checked` indicates whether the
checkpoint matched a supplied `--trusted-state-root` or profile pin.
Check `target.in_memory` before a one-shot restore.
Inspection opens no node database and checks neither RPC access nor signer
readiness. Use `--check-config` separately for the startup configuration.

When present, `history.state_reads.coverage` describes completed read sets
in the package. `continuous_from` starts the last uninterrupted run through
`history.height`. `covered_blocks` counts heights across all runs, including
recorded empty sets. `ranges` counts the runs. See [imported coverage](admin-console.md#ncsp-import-history)
for the corresponding Web fields.

For ordinary v4 import, use `--import-ncsp PATH --trust-ncsp-indexes --import-only` on
fresh stores. `[fast_sync] trust_indexes = true` is the persistent equivalent
of the trust flag. It requires v4 for local package imports and fast sync,
with no fallback to v3 or ACC. Explicitly pin the operator's public key in
`NEO_NCSP_ML_DSA_PUBKEY`. Use `NEO_NCSP_STATE_ROOT_RPC` for independent
reference RPCs on the same network. `--trusted-state-root` adds a tip check
and leaves the RPC checks in force.

To [prepare a cold replacement](fast-sync.md#stage-a-cold-replacement) before
provisioning role credentials, use `ncsp stage` instead. It writes to fresh
persistent MDBX stores and exits. Supply the operator key and reference RPCs
as above. This Bash example assumes a valid StateValidator witness, an
approved `PACKAGE_SHA256` and the destination storage paths in `exchange.toml`.
Run it from the service working directory.

```bash
neo-node ncsp stage --package ./exchange.ncsp --network mainnet \
  --role exchange --config ./exchange.toml --trust-ncsp-indexes \
  --ncsp-package-sha256 "${PACKAGE_SHA256:?}"
```

Staging requires both index trust and a file pin via CLI or TOML.
Run `--check-config` separately with the normal startup credentials.

To [pin the reviewed v4 file](fast-sync.md#pin-the-approved-v4-file), pass
`--ncsp-package-sha256 HEX` at import or startup, or set `package_sha256`
under `[fast_sync]`. Use the 64 hex digits in `package_sha256` from the
approved report. CLI and profile pins must agree. Import requires explicit
index trust. During `ncsp inspect`, `target.package_pin_checked` covers a
file pin supplied by the profile or `--expect-sha256`. To require an exact file independently
of a profile, pass `--expect-sha256 HEX` to `ncsp inspect`. Any supplied
profile pin must also match. The optional `--expect-id` checks the logical
`snapshot_id`, which can stay the same after recompression.

Use `--expect-index NAME=SHA256` once per required nonempty section
(`application_logs`, `tokens_tracker` or `state_reads`) to
[compare independently replayed indexes](NCSP_INDEX_PROOFS.md#compare-independently-replayed-indexes).
Check `checks.indexes_matched` in the inspection, then pin the approved
package digest at import. An index match does not replay transactions.

Add `--ncsp-policy FILE` or `[fast_sync] ncsp_policy` to enforce a local
v4 policy. Combine it with `--trust-ncsp-indexes`, `--ncsp-package-sha256`
and `--trusted-state-root` or their profile equivalents. Choose an
[explicit checkpoint without a StateValidator witness](fast-sync.md#recover-without-a-statevalidator-witness)
only after independent authentication. `ncsp inspect --write-checkpoint-policy FILE`
requires `--expect-block-hash`, `--expect-sha256` and `--trusted-state-root`.
The [proof policy writer](NCSP_INDEX_PROOFS.md#require-proof-verification-at-import)
can additionally require SP1 verification during import.

Run a fixed package import separately before installing a service or using
`--supervise` or `--autoupgrade`. On success, remove the import arguments
and any fixed package URL. Keep the same working directory, profile and
stores. See [role-specific bootstrap](fast-sync.md#restore-role-indexes-with-ncsp-v4).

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

The limit is inclusive. To resume after H100, repeat the command with a
higher limit. A malformed limit is an error. Removing the limit requests
the rest of the package with the same checks. A strict MainNet import from
genesis has stopped at H5,209. For a comparison across that block, use the
[offline campaign with trusted C# roots](https://github.com/r3e-network/neo-rs/blob/v1.3.1/docs/PROTOCOL_CONSISTENCY.md#mainnet-acc-imports)
from the source tree. For production, [choose a verified NCSP package](fast-sync.md#choose-a-source)
that retains the history your role needs.

## Interacting with a running node

For a local progress check even before RPC is available, run
`neo-node sync-status --storage ./data/mainnet` in another terminal.
Use the writer's actual storage path. Check `stale` in the `--json`
output before acting on the last observation.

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
