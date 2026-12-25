# Neo-rs Deployment Guide

> **Version**: 1.2.0
> **Last Updated**: 2026-12-25
> **Target Compatibility**: Neo N3 v3.11.6 / HF_Iara (NeoVM v3.11.5)

Comprehensive deployment documentation for the Neo N3 Rust node implementation.

## Table of Contents

- [Prerequisites](#prerequisites)
- [Build Instructions](#build-instructions)
- [Configuration](#configuration)
- [Docker Deployment](#docker-deployment)
- [Running a Node](#running-a-node)
- [Hardware Requirements](#hardware-requirements)
- [Upgrading](#upgrading)

---

## Prerequisites

### System Requirements

#### Supported Operating Systems

| OS | Version | Status |
|----|---------|--------|
| Ubuntu | 20.04 LTS, 22.04 LTS, 24.04 LTS | ✅ Fully supported |
| Debian | 11 (Bullseye), 12 (Bookworm) | ✅ Fully supported |
| CentOS/RHEL | 8, 9 | ✅ Supported |
| Alpine Linux | 3.18+ | ⚠️ Requires static linking |
| macOS | 13+ (Ventura) | ✅ Development only |
| Windows | 10/11, Server 2019+ | ⚠️ Community support |

### Dependencies

#### Required System Packages

**Ubuntu/Debian:**
```bash
sudo apt-get update
sudo apt-get install -y \
    build-essential \
    gcc \
    g++ \
    cmake \
    make \
    pkg-config \
    libsnappy-dev \
    liblz4-dev \
    libzstd-dev \
    libssl-dev \
    clang \
    git \
    curl
```

`libmdbx` is compiled from C source via `mdbx-sys` and linked statically into
`neo-node`; no external RocksDB or database shared library is required at runtime.

**CentOS/RHEL:**
```bash
sudo yum install -y \
    gcc \
    gcc-c++ \
    cmake \
    make \
    pkgconfig \
    openssl-devel \
    clang \
    git \
    curl
```

No external database package is required: `libmdbx` is compiled and linked statically.

#### Rust Toolchain

Minimum supported Rust version (MSRV): **1.100**. Inside the repository rustup
selects the pinned toolchain (1.100.0) from `rust-toolchain.toml`; see
[TOOLCHAIN.md](TOOLCHAIN.md).

```bash
# Install Rust via rustup
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
source $HOME/.cargo/env

# Verify installation
rustc --version  # Should be >= 1.100.0
```

#### Optional Dependencies

| Package | Purpose | Installation |
|---------|---------|--------------|
| `docker` | Container deployment | [Docker Docs](https://docs.docker.com/engine/install/) |
| `docker-compose` | Multi-container orchestration | Included with Docker Desktop |
| `systemd` | Service management | Pre-installed on most Linux distros |
| `prometheus` | Metrics collection | See [MONITORING.md](./MONITORING.md) |
| `libudev-dev` / `systemd-devel` | Ledger hardware wallet HSM support | Required when building with `hsm-ledger` on Linux |

---

## Build Instructions

### Release Build

For production deployments, always use the release profile:

```bash
# Clone the repository
git clone https://github.com/r3e-network/neo-rs.git
cd neo-rs

# Build the default node crate set in release mode
cargo build --release

# Binaries will be available at:
# - target/release/neo-node  (node daemon)
```

Use `cargo build --release --workspace` for explicit full-workspace validation,
including optional TEE/HSM, telemetry, integration test, and benchmark crates.

### Release Profile

For maximum performance, build with the `--release` profile (which enables fat LTO and single codegen unit in `Cargo.toml`):

```bash
# Build with release optimizations
cargo build --release --locked -p neo-node --features full,ai-first,tee

# Binaries will be at:
# - target/release/neo-node
```

The release profile enables:
- LTO (Link Time Optimization) with `fat` mode
- Single codegen unit for maximum optimization
- Full MDBX + StaticFiles, AI diagnostics, and opt-in TEE support

### Feature Flags

Optional features for specialized deployments:

| Feature | Description | Build Command |
|---------|-------------|---------------|
| `tee` | Trusted Execution Environment support | `--features tee` |
| `tee-sgx` | TEE with Intel SGX hardware | `--features tee-sgx` |
| `hsm` | Hardware Security Module support | `--features hsm` |
| `hsm-ledger` | HSM with Ledger hardware wallet | `--features hsm-ledger` |
| `hsm-pkcs11` | HSM with PKCS#11 interface | `--features hsm-pkcs11` |

Example with TEE support:
```bash
cargo build --release -p neo-node --features tee-sgx
```

`tee-sgx` runs in strict fail-closed mode:
- Requires SGX devices (`/dev/sgx_enclave`, `/dev/sgx_provision`) and DCAP verification library.
- Requires SGX quote evidence and sealing key material at startup.
- Default evidence paths are under `--tee-data-path`:
  `sgx.quote` and `sgx.sealing_key`.
- You can override paths via:
  `NEO_TEE_SGX_QUOTE_PATH`, `NEO_TEE_SGX_SEALING_KEY_PATH`, `NEO_TEE_SGX_SEALING_KEY_HEX`.
- Quote `report_data[0..32]` must match:
  `SHA256("neo-tee-sgx-sealing-key-v1" || sealing_key)`.

Generate evidence from this repo:
```bash
./scripts/generate-sgx-evidence.sh /tmp/neo-tee-strict-test
```

Run node in strict SGX mode:
```bash
target/release/neo-node \
  --network mainnet \
  --tee \
  --tee-data-path /tmp/neo-tee-strict-test \
  --tee-ordering-policy batched
```

Run node in opportunistic mode (use TEE when available, otherwise continue as ordinary node):
```bash
target/release/neo-node \
  --network mainnet \
  --tee-auto \
  --tee-data-path /tmp/neo-tee-strict-test \
  --tee-ordering-policy batched
```

Run node in ordinary mode (no TEE):
```bash
target/release/neo-node \
  --network mainnet
```

Optional (not recommended for production):
- `NEO_TEE_SGX_ALLOW_NON_TERMINAL_QV=1`
- `NEO_TEE_SGX_ALLOW_EXPIRED_COLLATERAL=1`

Real-hardware note:
- If DCAP returns a non-terminal result such as `0xA008` (`configuration and software hardening needed`),
  strict `--tee` mode will fail closed by default.
- Use `--allow-non-terminal-qv` only as an explicit operator override while remediation is in progress.

Automated strict SGX runtime validation:
```bash
scripts/validate-tee-sgx-runtime.sh \
  --config neo_testnet_node.toml \
  --rpc-url http://127.0.0.1:20332 \
  --listen-port 20333 \
  --rpc-port 20332 \
  --tee-data-path /tmp/neo-tee-strict-test \
  --storage /tmp/neo-tee-validate-storage \
  --allow-non-terminal-qv \
  --iterations 100 \
  --require-block-progress
```

Notes:
- The validator asserts SGX log lines, RPC readiness, TEE wallet export denial, and repeated contract execution checks.
- Use `--block-progress-timeout <sec>` to control how long strict block-progress validation waits before failing.
- Use `--listen-port` / `--rpc-port` when default local ports are occupied by another node/process.
- Prefer an isolated `--storage` path for deterministic block-progress checks (avoids stale local chain state affecting timing).
- `--tee` and `--tee-auto` are fail-closed on TEE init errors. Explicit `[tee] backend = "software"` may warn and continue without a hardware enclave.
- To validate fail-closed auto mode, run `neo-node --tee-auto --tee-data-path <invalid-path>` and assert startup aborts (no cleartext fallback).
- Node startup also validates persisted `ContractManagement` state integrity (malformed payloads/duplicate non-native IDs). If corruption is detected, startup fails and the operator should restore from backup or resync.

### Build Verification

```bash
# Verify binary version
./target/release/neo-node --version

# Run preflight checks
make preflight
```

---

## Configuration

### Config File Format

Neo-rs uses TOML configuration files. Three bundled configs are provided:

| Config File | Network | Purpose |
|-------------|---------|---------|
| `neo_mainnet_node.toml` | MainNet | Standard mainnet configuration |
| `neo_testnet_node.toml` | TestNet | Development and testing |
| `neo_production_node.toml` | MainNet | Hardened production settings |

#### Configuration Sections

```toml
# Network identity (optional: the bundled configs and NEO_NETWORK already select it)
[network]
network_magic = 0x334F454E  # MainNet: 0x334F454E, TestNet: 0x3554334E

# Storage backend
[storage]
backend = "mdbx"            # Options: mdbx, memory
data_dir = "./data/mainnet"
read_only = false

# P2P networking
[p2p]
port = 10333
max_connections = 100
min_desired_connections = 10
seed_nodes = [
    "seed1.neo.org:10333",
    "seed2.neo.org:10333",
    "seed3.neo.org:10333",
    "seed4.neo.org:10333",
    "seed5.neo.org:10333"
]
enable_compression = true
broadcast_history_limit = 100000

# JSON-RPC server
[rpc]
enabled = true
port = 10332
bind_address = "127.0.0.1"
cors_enabled = false
# Basic auth: set rpc_user and rpc_pass (or NEO_RPC_USER / NEO_RPC_PASS).
# Non-blank credentials enable auth even when auth_enabled is left false;
# auth_enabled = true without both credentials refuses to start.
auth_enabled = false
max_gas_invoke = 50         # units: GAS (values <= 1000 are GAS; > 1000 are datoshi)
max_iterator_results = 100
disabled_methods = ["openwallet"]

# Consensus (dBFT)
[dbft]
enabled = false
auto_start = false

# Telemetry and metrics
[telemetry]
[telemetry.metrics]
enabled = false
port = 9090
bind_address = "127.0.0.1"

# Logging configuration
[logging]
level = "info"              # Options: trace, debug, info, warn, error
format = "json"             # Options: json, pretty, compact
file_path = "./logs/neo-node-mainnet.log"
max_file_size = "100MB"
max_files = 10

# Blockchain parameters
[blockchain]
block_time = 15000          # 15 seconds in milliseconds
max_transactions_per_block = 200
max_free_transactions_per_block = 20

# Memory pool
[mempool]
max_transactions = 50000
max_transactions_per_sender = 20   # default; share of the pool one account may hold
```

### Environment Variables

All configuration options can be overridden via environment variables:

| Variable | Description | Example |
|----------|-------------|---------|
| `NEO_CONFIG` | Path to TOML config file | `/etc/neo/config.toml` |
| `NEO_NETWORK` | Network selection | `mainnet`, `testnet` |
| `NEO_STORAGE` | Data directory path | `/var/neo/data` |
| `NEO_BACKEND` | Storage backend | `mdbx`, `memory` |
| `NEO_PLUGINS_DIR` | Plugin configuration directory | `/var/neo/Plugins` |
| `NEO_NETWORK_MAGIC` | Override network magic | `860833102` |
| `NEO_LISTEN_PORT` | P2P listen port | `10333` |
| `NEO_RPC_PORT` | RPC server port | `10332` |
| `NEO_RPC_BIND` | RPC bind address | `127.0.0.1` |
| `NEO_RPC_USER` | RPC basic auth username | `admin` |
| `NEO_RPC_PASS` | RPC basic auth password | `secret` |
| `NEO_RPC_TLS_CERT` | Path to TLS certificate | `/etc/neo/cert.pem` |
| `NEO_RPC_TLS_PASS` | TLS certificate password | - |
| `NEO_MAX_CONNECTIONS` | Maximum P2P connections | `100` |
| `NEO_MIN_CONNECTIONS` | Minimum P2P connections | `10` |
| `NEO_BLOCK_TIME` | Block time in seconds (multiplied by 1000 internally) | `15` |
| `NEO_LOG_LEVEL` | Log level | `info` |
| `NEO_LOG_PATH` | Log file path | `/var/log/neo/node.log` |
| `NEO_HEALTH_PORT` | Health and metrics listener port (`--health-port`) | `8080` |
| `NEO_HEALTH_MAX_HEADER_LAG` | Header lag at which `/healthz` answers 503; `0` disables the check | `300` |
| `NEO_STATE_ROOT` | Enable state root calculation | `1` |
| `NEO_STATE_ROOT_PATH` | State root DB path | `/var/neo/stateroot` |
| `RUST_LOG` | Rust logging directive | `info,neo_p2p=debug` |

### Network Selection (MainNet/TestNet)

#### Using Configuration Files

```bash
# MainNet node (built-in golden profile or custom override config)
./target/release/neo-node --network mainnet
./target/release/neo-node --config config/config.example.toml

# TestNet node
./target/release/neo-node --config neo_testnet_node.toml
```

#### Using Environment Variables

```bash
# The NEO_NETWORK variable auto-selects bundled configs
NEO_NETWORK=mainnet ./target/release/neo-node
NEO_NETWORK=testnet ./target/release/neo-node
```

#### Using CLI Flags

```bash
# Override specific settings
./target/release/neo-node \
    --config neo_mainnet_node.toml \
    --network-magic 860833102 \
    --listen-port 10333
```

### Configuration Validation

Validate configuration without starting the node:

```bash
# Check config syntax and paths
./target/release/neo-node --config neo_mainnet_node.toml --check-config

# Check storage connectivity
./target/release/neo-node --config neo_mainnet_node.toml --check-storage

# Run all checks
./target/release/neo-node --config neo_mainnet_node.toml --check-all

# Or use make targets
make check-config CONFIG=neo_mainnet_node.toml
make preflight  # Checks both mainnet and testnet configs
```

---

## Docker Deployment

### Docker Build

```bash
# Build the Docker image
docker build -t neo-rs:latest .

# Build with specific tag
docker build -t neo-rs:v0.7.0 .
```

### Basic Docker Run

```bash
# Run on TestNet with persistent data
docker run -d \
    --name neo-node \
    -p 20332:20332 \
    -p 20333:20333 \
    -v $(pwd)/data:/data \
    -e NEO_NETWORK=testnet \
    neo-rs:latest

# Run on MainNet
docker run -d \
    --name neo-node \
    -p 10332:10332 \
    -p 10333:10333 \
    -v $(pwd)/data:/data \
    -e NEO_NETWORK=mainnet \
    neo-rs:latest
```

### Docker Compose Setup

The project includes a `docker-compose.yml` for easy deployment:

```bash
# Copy environment template
cp .env.example .env

# Edit configuration
nano .env

# Start the node
docker compose up -d neo-node

# View logs
docker compose logs -f neo-node

# Stop the node
docker compose down
```

#### Environment Variables (.env)

```bash
# Network selection: mainnet or testnet
NEO_NETWORK=testnet

# Storage backend
NEO_BACKEND=mdbx

# Plugin directory
NEO_PLUGINS_DIR=/data/Plugins

# Custom config (optional)
# NEO_CONFIG=/config/custom.toml

# Custom storage path (optional)
# NEO_STORAGE=/data/blockchain

# Port overrides (optional)
# NEO_RPC_PORT=20332
# NEO_LISTEN_PORT=20333

# Health / metrics listener (`/live`, `/healthz`, `/metrics`): port and bind
# address inside the container. The compose file publishes the port on host
# loopback only because the routes are unauthenticated.
# NEO_HEALTH_PORT=9090
# NEO_HEALTH_BIND=0.0.0.0
# Header lag at which /healthz answers 503 (0 disables the readiness limit)
# NEO_HEALTH_MAX_HEADER_LAG=300

# Logging
RUST_LOG=info
```

### Volume Mounts

Recommended directory structure for Docker volumes:

```
/data
├── mainnet/          # MainNet blockchain data
├── testnet/          # TestNet blockchain data
├── Plugins/          # Plugin configurations
│   └── RpcServer/
│       └── RpcServer.json
└── Logs/             # Log files
    └── neo-node.log
```

#### Docker Volume Configuration

```yaml
# docker-compose.yml snippet
volumes:
  # Named volume for data persistence
  neo-data:
    driver: local

  # Bind mount for custom configuration
  - ./config:/config:ro

  # Bind mount for logs on host
  - ./logs:/data/Logs
```

### Container Environment Variables

| Variable | Default | Description |
|----------|---------|-------------|
| `NEO_NETWORK` | `testnet` | Network selection |
| `NEO_CONFIG` | - | Custom config path |
| `NEO_STORAGE` | `/data/{network}` | Data directory |
| `NEO_BACKEND` | `mdbx` | Storage backend |
| `NEO_PLUGINS_DIR` | `/data/Plugins` | Plugin directory |
| `NEO_RPC_PORT` | auto | RPC port override |
| `NEO_LISTEN_PORT` | - | P2P port override |
| `RUST_LOG` | `info` | Log level |
| `NEO_HEALTH_PORT` | `9090` | Health / metrics listener port |
| `NEO_HEALTH_BIND` | `0.0.0.0` | Health / metrics bind address (inside the container) |
| `NEO_HEALTH_MAX_HEADER_LAG` | `300` | Header lag at which `/healthz` answers 503 (`0` disables the limit) |

### Monitoring Stack (Prometheus, Alertmanager, Grafana)

The node compose file starts the node only. Metrics are served by the node on
host loopback (`http://127.0.0.1:9090/metrics` with the default port) and a
separate stack scrapes them:

```bash
cd monitoring
GRAFANA_ADMIN_PASSWORD=$(openssl rand -hex 16) docker compose up -d

# Or from the repository root
GRAFANA_ADMIN_PASSWORD=... make compose-monitor

# Grafana:      http://127.0.0.1:3000  (sign in with the password above)
# Prometheus:   http://127.0.0.1:9091  (9090 is the node itself)
# Alertmanager: http://127.0.0.1:9093
```

Five dashboards (blockchain, latency, resources, throughput, cache) and the
alert rules are provisioned automatically; the Alertmanager webhooks point at
`alertmanager-webhook:5001`, a receiver you add to the stack. Details in
[MONITORING.md](MONITORING.md).

### Docker Health Checks

The image health check probes the liveness route `/live` of the health listener
(`http://127.0.0.1:8080/live` in the image's own entrypoint), not the RPC port,
so a node that is still syncing reports `healthy`:

```bash
# Check container health
docker inspect --format='{{.State.Health.Status}}' neo-node

# Manual probes: liveness (always 200 while the process runs) and readiness
# (503 while the header lag exceeds the limit)
docker exec neo-node curl -fsS http://127.0.0.1:8080/live
docker exec neo-node curl -fsS http://127.0.0.1:8080/healthz
```

---

## Running a Node

### Starting the Node

#### Systemd Service (Recommended for Production)

Create `/etc/systemd/system/neo-node.service`:

```ini
[Unit]
Description=Neo N3 Rust Node
After=network.target
Wants=network-online.target

[Service]
Type=simple
User=neo
Group=neo
WorkingDirectory=/opt/neo

# Binary and config
ExecStart=/opt/neo/neo-node --config /opt/neo/neo_production_node.toml --health-port 8080

# Restart policy
Restart=always
RestartSec=5
StartLimitInterval=60s
StartLimitBurst=3

# Resource limits
LimitNOFILE=65535
LimitNPROC=8192

# Security
NoNewPrivileges=true
ProtectSystem=strict
ProtectHome=true
ReadWritePaths=/var/neo/data /var/log/neo

# Environment
Environment=RUST_LOG=info
Environment=NEO_PLUGINS_DIR=/var/neo/Plugins

[Install]
WantedBy=multi-user.target
```

Enable and start:
```bash
sudo systemctl daemon-reload
sudo systemctl enable neo-node
sudo systemctl start neo-node

# Liveness and readiness (loopback only; 503 while the header lag is over the limit)
curl -sf http://127.0.0.1:8080/live
curl -sf http://127.0.0.1:8080/healthz
```

#### Direct Execution

```bash
# Basic start
./target/release/neo-node --config neo_mainnet_node.toml

# With custom data directory
./target/release/neo-node \
    --config neo_mainnet_node.toml \
    --storage /var/neo/data

# With logging options
RUST_LOG=info,neo_p2p=debug ./target/release/neo-node \
    --config neo_mainnet_node.toml

# Hardened RPC mode
NEO_RPC_USER=admin NEO_RPC_PASS=$(openssl rand -hex 16) \
    ./target/release/neo-node \
    --config neo_mainnet_node.toml \
    --rpc-hardened
```

### Monitoring

#### Health Check Endpoints

Enable the listener with `--health-port` (no listener is opened without it or
without an enabled `[telemetry.metrics]` section):

```bash
./target/release/neo-node \
    --config neo_mainnet_node.toml \
    --health-port 8080
# optional: a tighter readiness limit than the default 300 blocks
#   --health-max-header-lag 50
```

The listener is unauthenticated and binds `127.0.0.1` by default; select
another address with `--health-bind` / `NEO_HEALTH_BIND` (IP literals only).
The node logs a warning whenever the bind is not loopback.

Available endpoints (GET only):
- `GET /live` - liveness: `200 {"live":true}` for as long as the process runs,
  whatever the sync state. Use it for restart probes.
- `GET /healthz` (aliases `GET /health`, `GET /ready`, `GET /readyz`) -
  readiness: JSON with `healthy`, `current_height`, `header_height`, `lag`,
  `max_lag`, `rpc_enabled`; `200` when healthy, `503` when the header lag
  exceeds the ceiling. No filesystem paths are reported.
- `GET /metrics` - Prometheus metrics, see [METRICS.md](METRICS.md)

#### Status via JSON-RPC

```bash
# Blockchain height
curl -s -X POST http://localhost:10332 -H 'Content-Type: application/json' \
  -d '{"jsonrpc":"2.0","id":1,"method":"getblockcount","params":[]}'

# Peer information
curl -s -X POST http://localhost:10332 -H 'Content-Type: application/json' \
  -d '{"jsonrpc":"2.0","id":1,"method":"getpeers","params":[]}'

# Check sync status
curl -s -X POST \
    -H 'Content-Type: application/json' \
    --data '{"jsonrpc":"2.0","id":1,"method":"getblockcount","params":[]}' \
    http://localhost:10332
```

#### Log Management

Log configuration in TOML:
```toml
[logging]
level = "info"              # trace, debug, info, warn, error
format = "json"             # json, pretty, compact
file_path = "/var/log/neo/node.log"
max_file_size = "100MB"     # a number with B, KB, MB, GB or TB; 0 switches the limit off
max_files = 10               # files kept besides the current one; 0 keeps any number
```

The node rotates its own file log. When the file reaches `max_file_size`
(default `50MB`) it is moved aside as `node.log.1`, the previous `.1` to `.2`,
and so on; at most `max_files` files besides the current one are kept (default
`5`). The newest log is always at the configured path. A file may pass the limit
by the lines of one write, and a line longer than the limit is never split. A
rotation that fails (a reader holds the file open, a full disk) loses no line: the
log goes on to the current file and the rotation is retried a minute later, with
a line on stderr.

`file_path` may name a directory instead; the node writes
`neo-node-<start date>.log` into it. Such files are named per start date and
are not rotated away, so name a file for a long-running node.

To rotate with logrotate instead, set `max_file_size = "0"` and use
`copytruncate` (`/etc/logrotate.d/neo-node`): the node does not reopen its log
file on `systemctl reload`.
```logrotate
/var/log/neo/node.log {
    daily
    rotate 14
    compress
    delaycompress
    missingok
    notifempty
    copytruncate
}
```

Viewing logs:
```bash
# Via systemd
sudo journalctl -u neo-node -f

# Via log file
tail -f /var/log/neo/node.log

# Filter by level
jq 'select(.level == "ERROR")' /var/log/neo/node.log
```

---

## Hardware Requirements

### Minimum Specifications

For running a basic node (syncing and validating):

| Resource | Minimum |
|----------|---------|
| CPU | 2 cores (x86_64) |
| RAM | 4 GB |
| Storage | 100 GB SSD |
| Network | 10 Mbps symmetric |

### Recommended Specifications

For production nodes with RPC enabled:

| Resource | Recommended |
|----------|-------------|
| CPU | 4+ cores (x86_64 or ARM64) |
| RAM | 8 GB |
| Storage | 500 GB NVMe SSD |
| Network | 100 Mbps symmetric |

### Consensus Node Requirements

For nodes participating in dBFT consensus:

| Resource | Requirement |
|----------|-------------|
| CPU | 8+ cores |
| RAM | 16 GB |
| Storage | 1 TB NVMe SSD |
| Network | 1 Gbps dedicated |
| Latency | < 50ms to other CNs |

### Storage Requirements

| Network | Current Size | Growth Rate |
|---------|-------------|-------------|
| MainNet | ~50 GB | ~2 GB/month |
| TestNet | ~30 GB | ~1 GB/month |

Storage breakdown:
- MDBX hot state + StaticFiles cold blocks/headers: ~90% of storage
- Logs: ~5-10% (with rotation)
- State caches: ~5%

**Important:** MDBX memory-mapped I/O requires fast, local durable storage. Avoid:
- Network-attached storage (NAS/NFS/SMB — incompatible with MDBX `mmap` locking)
- HDDs (insufficient random IOPS)
- tmpfs/ephemeral disks

---

## Upgrading

### Migration Procedures

#### Standard Upgrade

1. **Prepare backup** (a consistent MDBX + StaticFiles snapshot of every store; the target
   directory must not exist yet):
```bash
# Stop the node
sudo systemctl stop neo-node

# Create backup
neo-node --config /etc/neo/config.toml --backup-dir /backups/neo-node-$(date +%Y%m%d)
```

2. **Deploy new version:**
```bash
# Pull latest code
git fetch origin
git checkout v0.7.1  # or latest tag

# Build new version
cargo build --release -p neo-node

# Run preflight checks
make preflight
```

3. **Validate and start:**
```bash
# Check configuration compatibility
./target/release/neo-node --config /opt/neo/config.toml --check-all

# Start the node
sudo systemctl start neo-node

# Monitor logs
sudo journalctl -u neo-node -f
```

#### Major Version Upgrade

For breaking changes (check CHANGELOG.md):

1. Export chain data if migration needed
2. Clear data directory if resync required
3. Update configuration schema
4. Deploy and resync from genesis or bootstrap

### Backup/Restore

A backup is a directory with one consistent MDBX + StaticFiles snapshot per open store and a
`BACKUP_MANIFEST` naming the stores and the block range. Do not `tar` or copy the data
directory of a running node directly: raw filesystem copies race active MDBX write transactions
and static-file appends.

#### Automated Backup

With the node running, through its admin console. The node must run with
`--admin-port` and `--admin-token` ([docs/admin-console.md](admin-console.md));
the script reads the token from `NEO_ADMIN_TOKEN` unless `--token` is given.

```bash
# One-off
scripts/backup-rocksdb.sh --target /backups/neo-node-$(date +%Y%m%d)

# Daily via cron (add to the crontab). Without --target the backup lands in
# $BACKUP_DIR/neo-node-<timestamp>; --archive packs it and removes the directory.
0 2 * * * . /etc/neo/backup.env && /opt/neo/scripts/backup-rocksdb.sh --archive >>/var/log/neo/backup.log 2>&1
```

`/etc/neo/backup.env` (mode 600, root) holds `BACKUP_DIR=/backups` and
`NEO_ADMIN_TOKEN=<token>`.

The mainnet package needs no console: `deployment/mainnet/scripts/backup.sh`
stops the service for the checkpoint and starts it again (`BACKUP_MODE=offline`,
the default) or goes through the console (`BACKUP_MODE=online`, needs
`NEO_ADMIN_PORT` and `NEO_ADMIN_TOKEN`).

#### Manual Backup

With the node stopped:

```bash
# Stop node
sudo systemctl stop neo-node

# Create backup
sudo -u neo neo-node --config /etc/neo/config.toml --backup-dir /backups/neo-node-$(date +%Y%m%d)

# Start node
sudo systemctl start neo-node
```

#### Restore from Backup

`scripts/restore-backup.sh` refuses to run while a `neo-node` process is up. The
stores go back to the paths recorded in the manifest; directories they replace
are kept as `<dir>.pre-restore-<timestamp>`, nothing is deleted.

```bash
# Stop the node
sudo systemctl stop neo-node

# Unpack an archive first
tar -xzf /backups/neo-node-20260128.tar.gz -C /backups

# Show the plan, then restore
sudo -u neo scripts/restore-backup.sh /backups/neo-node-20260128 --dry-run
sudo -u neo scripts/restore-backup.sh /backups/neo-node-20260128

# Start node
sudo systemctl start neo-node
```

`--to <dir>` restores the copies elsewhere, to open them as a second node before
trusting the backup; `--store name=path` places a single store.
`.github/workflows/backup-drill.yml` runs the whole path (online backup, restore,
node boot on the restored stores, offline backup) on every change to the backup
code.

#### Rolling Back

If upgrade fails:
```bash
# Stop current version
sudo systemctl stop neo-node

# Restore previous binaries from backup
sudo cp /backups/neo-node-v0.7.0 /usr/local/bin/neo-node

# Restore the data from the backup taken before the upgrade (node stopped)
sudo -u neo scripts/restore-backup.sh /backups/neo-node-20260128

# Start previous version
sudo systemctl start neo-node
```

---

## Troubleshooting

### Common Issues

#### Node won't start

```bash
# Check configuration
./target/release/neo-node --config /opt/neo/config.toml --check-all

# Verify permissions
ls -la /var/neo/data
ls -la /var/log/neo

# Check logs
sudo journalctl -u neo-node --no-pager -n 50
```

#### Sync is slow

- Check network connectivity to seed nodes
- Verify disk I/O performance
- Increase peer connections in config
- Check for firewall blocking P2P port

#### RPC not responding

```bash
# Test RPC locally
curl -s -X POST \
    -H 'Content-Type: application/json' \
    --data '{"jsonrpc":"2.0","id":1,"method":"getversion","params":[]}' \
    http://127.0.0.1:10332

# Check if RPC is enabled in config
grep -A5 '\[rpc\]' /opt/neo/config.toml
```

### Support Resources

- [GitHub Issues](https://github.com/r3e-network/neo-rs/issues)
- [Operations Guide](./OPERATIONS.md)
- [Monitoring Guide](./MONITORING.md)
- [RPC Hardening Guide](./RPC_HARDENING.md)

---

## Security Checklist

- [ ] Use production profile for builds
- [ ] Enable RPC authentication (`auth_enabled = true`)
- [ ] Disable CORS in production (`cors_enabled = false`)
- [ ] Run as non-root user
- [ ] Configure firewall (P2P port, RPC port)
- [ ] Enable TLS for RPC (via reverse proxy)
- [ ] Restrict RPC bind address to localhost
- [ ] Disable risky RPC methods (`disabled_methods`)
- [ ] Set `max_file_size` / `max_files` in `[logging]` (the node rotates its file log by size)
- [ ] Configure automated backups
- [ ] Enable monitoring and alerting
- [ ] Keep system packages updated

---

## Appendix

### Port Reference

| Network | P2P Port | RPC Port | Usage |
|---------|----------|----------|-------|
| MainNet | 10333 | 10332 | Production network |
| TestNet | 20333 | 20332 | Testing network |
| Private | 30333 | 30332 | Local development |

### File Locations

| Component | Default Path | Configurable |
|-----------|--------------|--------------|
| Binary | `/usr/local/bin/neo-node` | Yes |
| Config | `/etc/neo/` | Yes |
| Data | `/var/neo/data/` | Yes |
| Logs | `/var/log/neo/` | Yes |
| Plugins | `/var/neo/Plugins/` | Yes |
| PID | `/run/neo-node/neo-node.pid` | Via systemd |

### Makefile Reference

| Command | Description |
|---------|-------------|
| `make build-release` | Build release binaries |
| `make compose-up` | Start docker-compose stack |
| `make compose-down` | Stop docker-compose stack |
| `make preflight` | Run config checks |
| `make backup-rocksdb` | Consistent backup of a running node (MDBX snapshot via the admin console; target name retained for compatibility) |
| `make db-backup` | Consistent backup with the node stopped (`neo-node --backup-dir`) |
| `make db-restore` | Put a backup back in place |
| `make ci` | Run full CI checks |
