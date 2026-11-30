<p align="center">
  <img src="assets/neo_rust_banner.png" alt="neo-rs banner" width="100%">
</p>

# neo-rs

AI-driven Neo N3 blockchain full node and CLI tools, written in Rust.

[![Build Status](https://github.com/r3e-network/neo-rs/workflows/CI/badge.svg)](https://github.com/r3e-network/neo-rs/actions)
[![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](https://opensource.org/licenses/MIT)
[![Rust Version](https://img.shields.io/badge/rust-1.100+-blue.svg)](https://www.rust-lang.org)

## Quick Start

### Installation

```bash
# Clone the repository
git clone https://github.com/r3e-network/neo-rs.git
cd neo-rs

# Build all components. `--features full` enables the RocksDB production
# storage provider; the shipped *.toml configs select RocksDB by default, so
# a plain `cargo build --release` produces a binary that cannot start with
# those configs.
cargo build --release --features full
```

### Running a Node

#### Simple Usage
```bash
# MainNet node (default config)
./target/release/neo-node --config neo_mainnet_node.toml

# TestNet node
./target/release/neo-node --config neo_testnet_node.toml

# Validate config before starting
./target/release/neo-node --config neo_mainnet_node.toml --check-config
```

#### Advanced Usage
```bash
# Custom storage path
./target/release/neo-node \
  --config neo_mainnet_node.toml \
  --storage /opt/neo/data

# Hardened RPC mode
NEO_RPC_USER=neo NEO_RPC_PASS='change-this' \
./target/release/neo-node \
  --config neo_mainnet_node.toml \
  --rpc-hardened

# TEE strict mode (requires tee/tee-sgx build)
./target/release/neo-node \
  --config neo_mainnet_node.toml \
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

The full node does not build for WebAssembly (RocksDB, sockets and threads do not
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
| [Architecture](./ARCHITECTURE.md) | Comprehensive architecture guide with diagrams, dependency rules, and design principles |
| [Architecture Details](./docs/ARCHITECTURE.md) | Layering and service boundaries |
| [Architecture Comparison](./docs/ARCHITECTURE_COMPARISON.md) | C# vs Rust implementation differences |
| [Style Guide](./docs/STYLE.md) | Code organization, naming conventions, and standards |
| [Toolchain Policy](./docs/TOOLCHAIN.md) | Pinned Rust version, MSRV, lint policy, compiler-level performance |
| [Plugin System](./docs/PLUGIN_SYSTEM.md) | Plugin architecture and adding new services |
| [CLI Architecture](./docs/CLI_ARCHITECTURE.md) | CLI design and wallet operation model |
| [Deployment](./docs/DEPLOYMENT.md) | Production deployment guide |
| [Operations](./docs/OPERATIONS.md) | Day-to-day operations and maintenance |
| [Light Client](./docs/light-client.md) | Neo light client in the browser (`neo-light-client`, `neo-web`): what it verifies, the RPC peer, embedding |

## Architecture

```
┌─────────────────────────────────────────────────────────────┐
│                    Application Layer                        │
│  neo-node (Node Daemon)   neo-web (browser light client)   │
├─────────────────────────────────────────────────────────────┤
│              Services & Infrastructure Layer                │
│  neo-rpc │ neo-admin │ neo-tee │ neo-hsm                   │
├─────────────────────────────────────────────────────────────┤
│                 VM & Protocol Layer                          │
│  neo-vm │ neo-smart-contract │ neo-ledger │ neo-p2p          │
│  neo-native-contracts │ neo-consensus │ neo-system          │
├─────────────────────────────────────────────────────────────┤
│                    Crypto Layer                             │
│  neo-crypto                                                 │
├─────────────────────────────────────────────────────────────┤
│                    Foundation Layer                         │
│  neo-primitives │ neo-json │ neo-storage │ neo-io │ neo-config│
└─────────────────────────────────────────────────────────────┘
```

## Compatibility

| neo-rs Version | Neo N3 Version | C# Reference                                                                                      |
| -------------- | -------------- | ------------------------------------------------------------------------------------------------- |
| Unreleased     | 3.11.2         | [v3.11.2](https://github.com/neo-project/neo/releases/tag/v3.11.2) with NeoVM [v3.11.3](https://github.com/neo-project/neo-vm/releases/tag/v3.11.3) (no additional behavioural delta yet) |
| 0.23.0         | 3.11.2         | [v3.11.2](https://github.com/neo-project/neo/releases/tag/v3.11.2) with NeoVM [v3.11.3](https://github.com/neo-project/neo-vm/releases/tag/v3.11.3) (`ASSERTMSG`/`ABORTMSG` message semantics, content-based script equality for `CALLA`, P2P payload size limits; NEP-2 standard keys) |
| 0.22.0         | 3.11.2         | [v3.11.2](https://github.com/neo-project/neo/releases/tag/v3.11.2) (HF_Iara / HF_Jackalope, TemporaryStorage, Huyao dynamic pricing) |
| 0.21.0         | 3.10.2         | [v3.10.2](https://github.com/neo-project/neo/releases/tag/v3.10.2) |
| 0.20.0         | 3.10.2         | [v3.10.2](https://github.com/neo-project/neo/releases/tag/v3.10.2) (multisig public-key check; NeoVM stays v3.10.1; Rust 1.99) |
| 0.19.1         | 3.10.1         | [v3.10.1](https://github.com/neo-project/neo/releases/tag/v3.10.1) (packaging hotfix; execution replay through block 1,352,000) |
| 0.19.0         | 3.10.1         | [`v3.10.1`](https://github.com/neo-project/neo/releases/tag/v3.10.1) (execution replay through block 1,352,000) |
| 0.18.0         | 3.10.1         | [`v3.10.1`](https://github.com/neo-project/neo/releases/tag/v3.10.1) (presets & serialization validated) |
| 0.17.0         | 3.10.1         | [`v3.10.1`](https://github.com/neo-project/neo/releases/tag/v3.10.1) (presets & serialization validated) |
| 0.4.x          | 3.8.2          | [`ede620e`](https://github.com/neo-project/neo/commit/ede620e5722c48e199a0f3f2ab482ae090c1b878) |

The current tree targets C# Neo [v3.11.2](https://github.com/neo-project/neo/releases/tag/v3.11.2) with NeoVM [v3.11.3](https://github.com/neo-project/neo-vm/releases/tag/v3.11.3). The port map from the v3.10.2 baseline, including the post-v3.11.2 delta, is `docs/V3_11_2_ALIGNMENT.md`. CI diffs the native contract methods, syscalls, P2P commands and opcodes against those tags on every change (`scripts/verify-*-parity.py`). This implementation maintains byte-for-byte serialization compatibility with the official C# Neo implementation for blocks, transactions, and P2P messages. Validation status: serialization (block hash, size, header fields, byte round-trip) is verified against 27 real MainNet blocks captured from a live v3.10.1 seed, and the consensus protocol presets (network magic, ms-per-block, hardfork activations, standby committee) are reconciled field-by-field against live MainNet/TestNet nodes in CI. Execution replay is validated for 1,152,001 roots (blocks 200,000–1,352,000) and a separate 99,877-block from-genesis run; a single uninterrupted genesis-to-tip sync with state-root comparison is **not yet validated** — see `MAINNET-STATUS.md`.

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

### Test Coverage

Last verified 2026-09-05 on `protocol-v3.10.1-compliance` with the per-crate
features below (`cargo test --workspace --lib --locked --no-fail-fast`, run
with `neo-core --features runtime` and `neo-rpc --features server`; the plain
default-feature workspace run passes fewer tests — e.g. neo-core lib 586):

```
✅ 2,230 library tests passed across 15 workspace crates
   (neo-core 741, neo-rpc 567, neo-primitives 264, neo-storage 160,
    neo-crypto 124, neo-vm 128, neo-consensus 110, neo-tee 54,
    telemetry/io/p2p/config/hsm/json 87 combined)
✅ JSON manifest parity with C# reference (byte-for-byte)
✅ Contract hash verification (all 11 native contracts)
✅ NEP-17 Transfer/NEP-30 Oracle callbacks tested
✅ NEP-11 NFT operations (mint, burn, transfer, enumerate)
```

Test counts drift as tests are added — treat the commands above, not these
numbers, as the source of truth. Protocol/gas conformance vectors run in the
v3.10.1 compatibility workflow (`.github/workflows/compatibility-v3101.yml`);
note that push/PR lanes execute with a gas tolerance of 1,000,000 — exact-vector
mode (tolerance 0) currently requires a manual workflow dispatch. The
full-feature build is gated by the `node-full` CI job.

## Prerequisites

- Rust 1.100.0 (pinned by `rust-toolchain.toml`; rustup selects it inside the repository)
- A C++ build toolchain: the `rocksdb` crate compiles RocksDB from source and links it statically, so no system `librocksdb` is needed (the built binary has no `librocksdb` dependency). On Ubuntu/Debian: `sudo apt-get install build-essential clang cmake`; on Windows use the MSVC toolchain with Visual Studio Build Tools.

## Build

```bash
cargo build
```

Release build for production:

```bash
# `full` is required for the RocksDB storage backend the shipped configs use
cargo build --release --features full
```

Development builds keep the default feature set (memory storage, faster
compile): `cargo build`.

Use `cargo build --workspace` when you explicitly need optional crates such as
TEE/HSM integrations, telemetry, tests, and benchmarks.

## Run the node

`neo-node` is the daemon, providing P2P synchronization and the optional JSON-RPC server.

```bash
cargo run -p neo-node --release --features full -- --config neo_mainnet_node.toml
```

Common overrides:

- `--storage <path>`: custom RocksDB path
- `--backend <memory|rocksdb>`: storage backend
- `--network-magic <u32>` / `--listen-port <u16>`: network parameters

Use `cargo run -p neo-node -- --help` for the full daemon flag list.

Query a running node:

```bash
curl -s http://localhost:10332 -H 'Content-Type: application/json' \
  -d '{"jsonrpc":"2.0","method":"getblockcount","params":[],"id":1}'
```

Validate a node config without starting the daemon:

```bash
cargo run -p neo-node -- --config neo_mainnet_node.toml --check-config
```

Validate storage accessibility without starting the daemon:

```bash
cargo run -p neo-node -- --config neo_mainnet_node.toml --check-storage
```

Run both checks in one go:

```bash
cargo run -p neo-node -- --config neo_mainnet_node.toml --check-all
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
- `NEO_ADMIN_PORT` starts the web admin console ([docs/admin-console.md](docs/admin-console.md)), `NEO_ADMIN_TOKEN` sets its bearer token (at least 16 characters).
- `NEO_BACKUP_DIR` writes a consistent storage backup (RocksDB checkpoint of every open store) into that new directory and exits.

Hardened RPC preset:

- Use `--rpc-hardened` (or set via CLI) to disable CORS, require auth, and disable `openwallet`, `closewallet`, `listplugins`, `dumpprivkey`, `importprivkey`, `getnewaddress`, `getwalletbalance`, `getwalletunclaimedgas`, `listaddress`, `sendfrom`, `sendtoaddress`, `sendmany`, `canceltransaction`, `sendrawtransaction`, and `startconsensus` by default; combine with `NEO_RPC_USER/NEO_RPC_PASS`.

Example hardened run:

```bash
NEO_RPC_USER=admin NEO_RPC_PASS="$(openssl rand -hex 16)" \
NEO_RPC_BIND=127.0.0.1 NEO_RPC_PORT=10332 \
cargo run -p neo-node -- --config neo_mainnet_node.toml --rpc-hardened --check-all
```

## Docker

Build an image and run on TestNet with a persistent data volume:

```bash
docker build -t neo-rs .
docker run -d --name neo-node \
  -p 20332:20332 -p 20333:20333 \
  -v $(pwd)/data:/data \
  -e NEO_NETWORK=testnet \
  neo-rs
```

Key environment knobs:

- `NEO_NETWORK`: `testnet` (default) or `mainnet` to pick the bundled TOML config.
- `NEO_STORAGE`: RocksDB path inside the container (defaults to `/data/testnet` or `/data/mainnet` based on `NEO_NETWORK`).
- `NEO_CONFIG`: custom config path if you bind-mount your own TOML.
- `NEO_PLUGINS_DIR`: where plugin configs (e.g., RpcServer.json) are written; defaults to `/data/Plugins`.
- `NEO_BACKEND`: storage backend passed to `--backend` (default `rocksdb` in Docker/compose).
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

## Neo v3.10.1 Consistency Validation

Run continuous protocol/vector compatibility checks locally:

```bash
bash scripts/validate-v3101-consistency.sh --network all
```

Key checks performed:

- Local `neo-node` `getversion.protocol` parity vs live C# (`Neo:3.10.1`) and NeoGo endpoints.
- Full execution-spec vector run against local `neo-node` for MainNet/TestNet.
- Optional C# vs NeoGo baseline compatibility to detect reference endpoint drift.

CI automation:

- Workflow: `.github/workflows/compatibility-v3101.yml`
- Triggers: schedule every 12 hours, `workflow_dispatch`, and PR/push affecting core protocol paths.
- Artifacts: `reports/compat-v3101/**` with protocol snapshots, logs, and vector reports.

## Linting & formatting

```bash
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
```

## Configuration

- `neo_mainnet_node.toml`: default mainnet settings.
- `neo_production_node.toml`: production template you can adjust for your environment.
- `NEO_PLUGINS_DIR`: set this env var to move plugin state/config (like `Plugins/RpcServer.json`) to a writable, persistent path.
- Config files are strict: unknown keys/tables fail parsing. Supported sections are `[network]`, `[p2p]`, `[storage]`, `[blockchain]`, `[rpc]`, `[logging]`, `[unlock_wallet]`, `[contracts]`, `[plugins]`.
- Validate configs without starting the node via `neo-node --check-config --config <path>`.
- Logging defaults to `/data/Logs/neo-node.log` in Docker and can be moved via the config `logging.path`.
- If you use the bundled production TOML outside Docker, create the configured log directory (or override `logging.path`).
- See `docs/RPC_HARDENING.md` for a hardened `RpcServer.json` example and reverse-proxy guidance.
- See `docs/MONITORING.md` for signal/alert suggestions.
- Sample RPC plugin config: `config/Plugins/RpcServer/RpcServer.json.example` (copy to your `Plugins/RpcServer` directory and adjust network/credentials).

Logs and data directories default to `Logs/` and `data/` in the repository root; override via CLI flags or the TOML configuration.

## Production notes

- Build with `--release` (or the `production` profile). RocksDB is linked statically; the host only needs a C++ toolchain at build time and `libssl3`, `libsnappy`, `liblz4`, `libzstd`, `zlib` and `libbz2` at run time (see the runtime stage of `Dockerfile`).
- Data directories carry `network.meta` and `version.meta` markers (written on first boot); the node refuses a directory that is marked for another network.
- Read-only storage mode is available for offline checks (`NEO_STORAGE_READONLY=1` + `--check-storage/--check-all`); the node will refuse to start in read-only mode.
- Point `--storage` and `--config` to durable volumes; back up RocksDB data regularly.
- RPC security: CORS is disabled by default in the production TOML; expose RPC through a reverse proxy with TLS/auth and rate limits if publishing it beyond localhost.
- Ensure the log directory exists and is writable for the configured path (default `/data/Logs` in the production TOML).
- Keep plugin configs on persistent storage; set `NEO_PLUGINS_DIR` when running from a read-only prefix (containers, packages).
- Tune OS limits: increase `nofile` and `nproc`, and run under a service manager (systemd, supervisord) with restart policies.
- Set logging via `RUST_LOG=info` (or `debug` when diagnosing). The file log rotates by size on its own (`[logging] max_file_size`, default `50MB`, and `max_files`, default `5`); to rotate it with your own log manager set `max_file_size = "0"`.
- Keep peers and network magic consistent with your target network; verify via the TOML files.
- For a systemd-based setup, see `docs/DEPLOYMENT.md` for a sample unit and checklist.
- For day-to-day operations (health checks, backups, upgrades), see `docs/OPERATIONS.md`.
- Backups: `make backup-rocksdb` (or `scripts/backup-rocksdb.sh --target <new dir>`) asks a running node for a RocksDB checkpoint of every open store through its admin console; `make db-backup` writes the same layout with the node stopped (`neo-node --backup-dir <new dir>`). Never `tar` or copy the open data directory. Restore with `make db-restore` or `scripts/restore-backup.sh <backup_dir>`, and keep backups off the data volume.
- Store sizes: `neo-node --db-stat` opens the chain store read-only (no node is started, nothing is written), prints how much every table holds (entries, bytes and share per table) and exits; a running node measures every open store on demand through its admin console ("measure now" on the Overview tab, report at `GET /api/storage`). The measurement reads every entry once, so on a running node measure in a quiet moment.
- Monitoring: see `docs/MONITORING.md` for suggested signals and alerts.
- Releases: `docs/RELEASE.md` covers tagging and the GHCR publish workflow.
