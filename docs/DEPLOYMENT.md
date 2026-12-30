# Neo-rs Deployment Guide

> **Version**: 1.3.2
> **Last Updated**: 2026-12-30
> **Target Compatibility**: Neo N3 v3.11.6 / HF_Iara (NeoVM v3.11.5)

The native archive includes the backup and restore scripts, the operations
runbook and the [exchange](EXCHANGE_DEPLOYMENT.md) and
[Kubernetes](../deployment/k8s/README.md) templates. Use a matching source
checkout for the Docker build, the full monitoring stack, the separate
`deployment/mainnet` installer and the toolchain notes.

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
selects the pinned toolchain (1.100.0) from `rust-toolchain.toml`.
See `docs/TOOLCHAIN.md` in the source checkout.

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

For production deployments, use the release profile. Building the binaries
or base Docker image and running Make targets require a source checkout. The native release
bundle includes the node, [service integration guide](SYSTEM_INTEGRATION.md)
and [exchange templates](EXCHANGE_DEPLOYMENT.md#run-the-two-gateways-in-compose).

```bash
# Clone the repository
git clone https://github.com/r3e-network/neo-rs.git
cd neo-rs

# Build the standard node and its embedded console
cargo build --release --locked -p neo-node

# Binaries will be available at:
# - target/release/neo-node  (node daemon)
```

The examples below use `neo-node` from `target/release` on `PATH` or an
explicit binary path. Check `neo-node --help` on the deployment host to
confirm which options the installed binary supports.

### Release Profile

The release profile uses fat LTO and one codegen unit. The following
build also includes optional storage clients, the AI runtime and TEE support.

```bash
cargo build --release --locked -p neo-node --features full,ai-first,tee
```

### Feature Flags

The standard `neo-node` build includes `mdbx`, `admin` and `mcp`. The Web,
explorer and Agent listeners all default to off. See [Console deployment](#console-deployment).
For a persistent node without the management console use
`cargo build --release --locked -p neo-node --no-default-features --features mdbx`.
That build retains the N3 explorer and local devnets. It omits the `--web`,
`--admin-*` and `--agent` listener options. A build with `admin` alone does
not supply MDBX.

| Feature | Description | Extra build options |
|---------|-------------|---------------|
| `admin` | Compile the management console into a custom MDBX build | `--no-default-features --features mdbx,admin` |
| `mcp` | MCP stdio adapter and optional RPC gateway. The independent Agent listener also requires `admin` | `--no-default-features --features mdbx,admin,mcp` |
| `ai-diagnostics` | Include the optional diagnostics worker and transaction review provider | `--features ai-diagnostics` |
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

Request TEE in auto mode. With a hardware or default backend, failed
initialization stops startup. See [TEE operation modes](OPERATIONS.md#tee-operation-modes).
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

For automated strict SGX runtime validation, supply your own TestNet
profile. The following example assumes it is installed at
`/etc/neo/testnet.toml`.
```bash
scripts/validate-tee-sgx-runtime.sh \
  --config /etc/neo/testnet.toml \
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

Neo-rs has built-in MainNet and TestNet settings. Select one with
`--network mainnet` or `--network testnet`. For an editable profile,
start from a [role template](NODE_ROLES.md) or review the
[example TOML](../config/config.example.toml).

```sh
neo-node roles
neo-node init --role full --output ./node.toml
neo-node --config ./node.toml --network testnet --show-role
neo-node --config ./node.toml --network testnet --check-config
```

Use the same network selection at startup. A role preview resolves service
defaults without opening listeners. Run the configuration check separately
with the intended credentials and Web flags. `init` preserves existing files.
Choose a separate directory for each deployment and each network.

#### Configuration Sections

```toml
# Explicit network identity for a MainNet profile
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
# Pass --rpc-user and --rpc-pass-file at startup to enable Basic authentication.
# Supplying only one credential fails validation. The rpc and exchange roles
# require both even on loopback.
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
file_enabled = true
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

The following environment variables set common deployment options.
Use the explicit command-line flags `--web`, `--explorer` and `--agent`
to start their respective listeners.

| Variable | Description | Example |
|----------|-------------|---------|
| `NEO_CONFIG` | Path to TOML config file | `/etc/neo/config.toml` |
| `NEO_NETWORK` | Network selection | `mainnet`, `testnet` |
| `NEO_ROLE` | Deployment role, equivalent to `--role` | `candidate` |
| `NEO_ROLE_PUBLIC_KEY` | Pin the signing or observation identity | Compressed public key, 66 hex digits |
| `NEO_STORAGE` | Data directory path | `/var/neo/data` |
| `NEO_BACKEND` | Storage backend | `mdbx`, `memory` |
| `NEO_PLUGINS_DIR` | Plugin configuration directory | `/var/neo/Plugins` |
| `NEO_NETWORK_MAGIC` | Override network magic | `860833102` |
| `NEO_LISTEN_PORT` | P2P listen port | `10333` |
| `NEO_RPC_PORT` | RPC server port | `10332` |
| `NEO_RPC_BIND` | RPC bind address | `127.0.0.1` |
| `NEO_RPC_USER` | RPC basic auth username | `admin` |
| `NEO_RPC_PASS` | RPC password. Prefer `--rpc-pass-file` and leave this unset | - |
| `NEO_RPC_TLS_CERT` | PEM file with the server certificate chain and unencrypted key | `/etc/neo/rpc.pem` |
| `NEO_RPC_TLS_PASS` | Legacy option. Leave unset for PEM | - |
| `NEO_MAX_CONNECTIONS` | Maximum P2P connections | `100` |
| `NEO_MIN_CONNECTIONS` | Minimum P2P connections | `10` |
| `NEO_BLOCK_TIME` | Block time in seconds (multiplied by 1000 internally) | `15` |
| `NEO_LOG_LEVEL` | Log level | `info` |
| `NEO_LOG_PATH` | Log file path | `/var/log/neo/node.log` |
| `NEO_HEALTH_PORT` | Health and metrics listener port (`--health-port`) | `8080` |
| `NEO_ADMIN_PORT` | Override the management port when `--web` is present | `49340` |
| `NEO_ADMIN_TOKEN_FILE` | Owner-only file containing the console login token | `/etc/neo/admin.token` |
| `NEO_ADMIN_POLICY_FILE` | Private, writable file for access rules and TOTP state | `/var/lib/neo/admin.json` |
| `NEO_ADMIN_BACKUP_ROOT` | Existing extra directory reserved for online backup targets | `/backups` |
| `NEO_HEALTH_MAX_HEADER_LAG` | Maximum tolerated header lag. `0` disables the header lag check | `300` |
| `NEO_STATE_ROOT` | Enable state root calculation | `true` |
| `NEO_STATE_ROOT_PATH` | State root DB path | `/var/neo/stateroot` |
| `NEO_NCSP_ML_DSA_PUBKEY` | Independently approved snapshot operator public key, required for indexed v4 imports | Raw public key in hex |
| `NEO_NCSP_STATE_ROOT_RPC` | Comma-separated reference RPC URLs for the target network | `http://127.0.0.1:30332` for a local signed-root reference |
| `NEO_NCSP_SP1_HOST` | Absolute path to an approved verifier when an NCSP policy requires SP1 | `/opt/neo/neo-zk-ncsp-host` |
| `RUST_LOG` | Rust logging directive | `info,neo_p2p=debug` |

### Console deployment

Only `--web` starts the [management console](admin-console.md). A port
setting or admin credential alone leaves it off. On a service host, set up
the token file as the node account (Unix mode `0600`) and give the service
a private, writable directory for its access policy. Keep that path stable
across restarts. A missing policy file means first-run access defaults.

```bash
neo-node --config /etc/neo/config.toml --web \
  --admin-token-file /etc/neo/admin.token \
  --admin-policy-file /var/lib/neo/admin.json
```

Use `http://127.0.0.1:49340/` locally or forward the loopback port through
SSH. A remote proxy requires the [trusted HTTPS proxy settings](admin-console.md#behind-a-reverse-proxy).
If the profile is managed externally, keep both the file and its directory
read-only to the service. Use a separate writable policy directory as above.
For console edits, allow the service to stage and replace the profile and
its `.bak` copy in the profile directory. The edits take effect on restart.

On N3 use `--explorer` separately for a read-only local browser at
`http://127.0.0.1:49341/`. It has no administrator login. For an isolated
one-, four- or seven-validator network see [Local devnets](DEVNET.md).

For a local [MCP client](AGENT_GUIDE.md), add `--agent --agent-token-file PATH`.
The endpoint defaults to `http://127.0.0.1:49342/mcp` and uses a separate
read-only token. On one host, give each instance its own credentials,
policy file and ports. Override the enabled listeners with `--admin-port`,
`--explorer-port` and `--agent-port`.

Enrolling an authenticator suspends ordinary Agent access and disables
direct Web bearer automation. For [read-only monitoring with MFA](AGENT_GUIDE.md#agent-policy),
start the service with both `--web` and `--agent` for the initial grant.
In **Access security → Two-step verification → External Agent access**,
select **Allow read-only monitoring** (`mfa_read_only`). Save with the
operator token and a fresh TOTP code. Only the dedicated Agent read token
can connect, subject to IP rules, rate limits and bans. The grant also
applies to replacement read tokens. To run without Web afterward, retain
`--agent`, its read token file and the same `--admin-policy-file` path.
Selecting `off` or removing the authenticator revokes this grant.

For the [NeoFS storage role](admin-console.md#neofs-monitoring), install the
separate `neofs-node` runtime and prepare its native profile. Use `--web`
for monitoring and access settings, `--agent` for read-only status, or both.
This role rejects `--agent-control-token-file` and `--explorer`. The
`neofs-sync` build feature is for downloading N3 chain data.

### Network Selection (MainNet/TestNet)

#### Using Configuration Files

```bash
# MainNet node with built-in settings or custom overrides
./target/release/neo-node --network mainnet
./target/release/neo-node --config config/config.example.toml

# TestNet node
./target/release/neo-node --network testnet
```

#### Using Environment Variables

```bash
# Select a built-in network profile
NEO_NETWORK=mainnet ./target/release/neo-node
NEO_NETWORK=testnet ./target/release/neo-node
```

#### Using CLI Flags

```bash
# Override specific settings
./target/release/neo-node \
    --network mainnet \
    --network-magic 860833102 \
    --listen-port 10333
```

### Configuration Validation

Validate configuration without starting the node:

```bash
# Check the profile created above without opening a listener
./target/release/neo-node --config ./node.toml --network testnet --check-config

# Check storage directory permissions and available space without opening MDBX.
./target/release/neo-node --config ./node.toml --network testnet --check-storage

# Run all checks
./target/release/neo-node --config ./node.toml --network testnet --check-all

# Or use make targets
NEO_NETWORK=testnet make check-config CONFIG=./node.toml
make preflight  # Check both built-in profiles and their storage directories
```

### NCSP service bootstrap

Before first boot, [choose a source](fast-sync.md#choose-a-source) that retains
the required history. A fresh MainNet full node can use the signed catalog
automatically. A compact snapshot can omit earlier receipts, balances and proofs.
An archive defaults to replay from genesis.

Run the [v4 import](fast-sync.md#restore-role-indexes-with-ncsp-v4) once
with `--import-only` on fresh ledger and index paths. For an unprovisioned
signing replacement, [stage the local v4 file](fast-sync.md#stage-a-cold-replacement)
with `neo-node ncsp stage` before loading credentials. Use the service's
working directory and effective profile. Set the public key and reference
RPCs in the import shell. All references must agree at the checkpoint.
The default requires a state-validator witness. An explicitly approved
`pinned_checkpoint` policy can accept an unsigned root and requires at
least two distinct RPC hosts. Confirm that their operators are independent.

For [policy-based imports](SYSTEM_INTEGRATION.md#ncsp-service-policy), keep
`ncsp_policy`, `trusted_state_root`, `package_sha256` and `trust_indexes = true`
in `[fast_sync]`. Resolve the policy path from the service working directory
and its proof paths from the policy's directory. `--check-config` checks
the local policy and pins. Only an actual import runs a required verifier.
Remove the one-shot import flags and fixed NCSP path or URL before
`service plan`, `--supervise` or `--autoupgrade`. Retain the policy file
with the deployment configuration. On
restart, the node compares it with [recorded import checks](admin-console.md#ncsp-import-history).

During startup [follow the local sync sample](fast-sync.md#observe-sync-progress)
even before ordinary RPC and health probes respond. The command reads the
stored progress separately from the ledger. Run it as the service account
with the actual storage directory. For example, the manual unit below uses
`sudo -u neo /opt/neo/neo-node sync-status --storage /var/neo/data --follow`.
After startup check `/readyz`, the role and actual historical queries before
admitting traffic.

---

## Docker Deployment

### Docker Build

Build from the repository root. The entrypoint in `scripts/docker-entrypoint.sh`
invokes `neo-node` and the image has an empty `CMD`. Put Docker options
before the image name and node arguments after it. These local checks
use Docker's `--network none` to isolate the container. The node's
`--network mainnet` selects the profile to preview.

```bash
docker build -t neo-rs:latest .
docker run --rm --network none neo-rs:latest roles
docker run --rm --network none neo-rs:latest init --role candidate
docker run --rm --network none neo-rs:latest --role candidate --network mainnet --show-role
docker run --rm --network none neo-rs:latest service plan --work-dir /data -- --network testnet
```

Put standalone commands such as `agent init`, `service plan`, `devnet`
(alias `localnet`), `upgrade` and `mcp` immediately after the image name.
The entrypoint passes them directly to `neo-node`. Only ordinary startup
and `run` receive image defaults. Specify the intended network and ledger
explicitly for offline maintenance. `init` prints TOML by default.
`--show-role` prints JSON. The startup banner goes to stderr.

`service plan` describes the container's paths and environment. Use the
[native service commands](SYSTEM_INTEGRATION.md) on the target host to
install or operate a service. To provision a local Agent client, choose a
new directory on a persistent volume. Mount it at the same path when
launching the node with the printed `node_args`. The generated client uses
container loopback, so run its stdio adapter inside the running container.
The following command creates the files and exits without starting a listener.

```bash
docker run --rm --network none -v neo-agent-data:/data neo-rs:latest \
  agent init --dir /data/agent-client
```

### Basic Docker Run

With no node arguments the image starts an MDBX node on **TestNet**.
The native executable defaults to MainNet. Check the effective network
and storage before reusing an existing volume.

Choose one network. These commands publish P2P on host loopback and keep
RPC inside the container. Each network uses its own named volume. For a
host bind mount, grant the container user (UID 10001) write access to
the data directory before starting the node.

```bash
docker run -d --name neo-testnet -p 127.0.0.1:20333:20333 \
  -v neo-testnet-data:/data neo-rs:latest

docker run -d --name neo-mainnet -p 127.0.0.1:10333:10333 \
  -v neo-mainnet-data:/data neo-rs:latest --network mainnet
```

For ordinary N3 nodes the image applies these settings in order of priority.

| Setting | First choice | Second choice | Fallback |
| --- | --- | --- | --- |
| Public network profile | `--network` | `NEO_NETWORK` | TOML network or selected magic, then `testnet` |
| Network magic | `--network-magic` | `NEO_NETWORK_MAGIC` | TOML declaration or public profile |
| Profile | `--config` or `-c` | `NEO_CONFIG` | Built-in network profile |
| Ledger directory | `--storage` | `NEO_STORAGE` | TOML path, then `/data/testnet`, `/data/mainnet` or `/data/private-<decimal magic>` |
| Storage backend | `--backend` | `NEO_BACKEND` | TOML backend, then `mdbx` (`memory` for `dev`) |
| RPC port | `--rpc-port` | `NEO_RPC_PORT` | TOML port, then TestNet `20332` or MainNet `10332` |

The entrypoint reads declarations using the node's TOML parser. For a node
without a role, an explicit `--network` or `NEO_NETWORK` takes precedence
over a TOML `network_type` alone. With a named role, the network settings
must agree. The image rejects a public profile paired with a conflicting
magic, including a private magic. It also rejects a selected magic that
differs from an explicit TOML `network_magic`. The native CLI retains its
legacy behavior for unnamed configurations. Use matching settings there too.

Relative paths start in `/data`. Keep each network's ledger and plugin data
on a separate volume. [Check the old volume](#image-upgrades) before
switching images or changing the configuration.

### Private networks and the browser

For an isolated development node, preview the selected magic and in-memory
backend with the first command below. For an existing private chain, the
second example expects a private profile with a matching committee and
network magic. Supply wallet files separately if its role needs them.
Omit public network selectors, including `NEO_NETWORK`. A custom magic
alone cannot define a private committee. A profile with only
`network_type = "private"` in `[network]` uses magic `1313165136`.
Choose a unique nonzero magic and a separate volume for each private chain.

```bash
docker run --rm --network none neo-rs:latest \
  --role dev --network-magic 99102612 --show-role
docker run --rm --network none -v "$PWD/private.toml:/config/node.toml:ro" \
  -v neo-private-data:/data neo-rs:latest --config /config/node.toml --show-role
```

For a browser on the host, run `neo-node devnet --nodes 4 --web --explorer`
on that host. Open the console at <http://127.0.0.1:49340/> and the
explorer at <http://127.0.0.1:49341/>. Each flag enables its own listener.
See [Local devnets](DEVNET.md) for login and network controls.

For an isolated container, start a four-validator chain in the foreground.
Use `--nodes 1` or `--nodes 7` with a separate volume for another size.
Append `--init-only` to prepare the network and exit without listeners.

```bash
docker run --rm --name neo-lab --network none --no-healthcheck \
  -v neo-lab-4:/data neo-rs:latest devnet --nodes 4 --explorer
```

Wait for `Devnet is producing blocks`, then query from a second terminal.

```bash
docker exec neo-lab curl -fsS http://127.0.0.1:49341/chain/blocks/latest
```

The explorer, Agent, member services and default `--web` listener use **container
loopback**. Publishing a port with `-p` alone cannot reach those listeners.
Press Ctrl+C in the first terminal to stop. The named volume retains the
chain and its test wallets and password files under `/data/.neo-devnet/4`.
Keep this volume private and use the identities only for testing.

### Local Agent in a container

Prepare a [read-only Agent token](AGENT_GUIDE.md) in `/etc/neo/agent-read.token`
on the host, readable by UID 10001 with mode `0600`. This example starts
an isolated single-validator network. Omit `--init-only` when using `--agent`.

```bash
docker run --rm --name neo-agent-lab --network none --no-healthcheck \
  --mount type=bind,src=/etc/neo/agent-read.token,dst=/run/secrets/neo-read,readonly \
  -v neo-agent-lab-data:/data neo-rs:latest devnet --nodes 1 \
  --agent --agent-token-file /run/secrets/neo-read
```

From a second terminal run the stdio adapter inside that container. This
example uses the supported MCP 2025-11-25 initialization sequence.

```bash
docker exec -i neo-agent-lab neo-node mcp \
  --agent-url http://127.0.0.1:49342/mcp --token-file /run/secrets/neo-read <<'MCP'
{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"node-monitor","version":"1"}}}
{"jsonrpc":"2.0","method":"notifications/initialized"}
{"jsonrpc":"2.0","id":2,"method":"tools/list"}
{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"neo_get_devnet_status","arguments":{}}}
MCP
```

Check the replies for errors and confirm `serverInfo.readOnly` in the
initialization result. The tool returns JSON in `result.content[0].text`.
Wait for a fresh sample and compare the common height across two readings
to verify progress. Closing the adapter leaves the network running.

### NeoFS storage in the image

```bash
docker run --rm --network none neo-rs:latest --role neofs --show-role
```

This previews the role without starting storage. To serve objects, mount
the separate [NeoFS runtime and native profile](NODE_ROLES.md#neofs-storage),
wallet and persistent storage. Use paths inside the container for
`--neofs-binary`, `--neofs-config` and `--neofs-wallet-pass-file`. The
storage process needs network access. Use `--web` or the read-only
`neo_get_neofs_status` tool with `--agent --agent-token-file PATH`.

The entrypoint recognizes `--role neofs`, `NEO_ROLE=neofs` or a wrapper
profile selected by `--config` or `NEO_CONFIG` and skips N3 defaults.
Explicit N3 flags such as `--network`, `--backend` and `--explorer` remain
invalid. Omit `NEO_NETWORK` and `NEO_BACKEND` as well.
For both NeoFS and devnet, replace the [ordinary N3 health check](#docker-health-checks)
or use `--no-healthcheck`.

### Image upgrades

**Verify the ledger before recreating a container.** Older images supplied
`testnet` and `mdbx` even with a custom TOML and could override its storage
path. A profile that only declares `network_type = "mainnet"` may now select
MainNet. Older launches with `--network mainnet` alone could even store a
MainNet ledger under `/data/testnet`. Check the marker before relying on a
directory name. The bundled `config.example.toml` declares `./data/mainnet`,
which resolves to `/data/data/mainnet` inside this image. An empty directory
can trigger a fresh sync while the previous ledger remains on the volume.

For an existing root Compose node, record the running image ID and volume
mounts. Read the marker in the **actual** ledger directory. This example
assumes the old TestNet default. A missing marker requires a separate check
of the previous configuration and chain identity. Leave the marker intact.

```bash
docker inspect --format '{{.Image}} {{range .Mounts}}{{.Name}} {{.Source}} -> {{.Destination}} {{end}}' neo-rust-node
docker exec neo-rust-node cat /data/testnet/network.meta
```

Preview the candidate locally with the same profile and launch options.
Use the locally built image from above or substitute a reviewed local image.
These previews use disposable storage. Leave the live volume on the running
node. The entrypoint creates and checks directories even for `--show-role`.

```bash
preview=(docker run --rm --pull never --network none --no-healthcheck neo-rs:latest)
"${preview[@]}" --config /etc/neo/config.example.toml --show-role
"${preview[@]}" --config /etc/neo/config.example.toml --show-role \
  --network testnet --storage /data/testnet --backend mdbx
```

For a custom profile, mount a copy read-only before the image name and use
its container path. Compare `network_magic` (TestNet `894710606`, MainNet
`860833102`), `storage_path`, `storage_backend` and ports with the running
installation. Persist the verified values in the actual launch command or
Compose settings. For the second example the root `.env` values would be
`NEO_NETWORK=testnet`, `NEO_STORAGE=/data/testnet` and `NEO_BACKEND=mdbx`.
Run `--check-config` separately with the required credential files. Neither
check proves the old ledger or indexes are compatible.

Keep a restorable backup. Use the [image rollout and rollback guide](UPGRADE_GUIDE.md#container-rollout)
to replace one instance at a time and check readiness after replacement.
The root image runs as `neo` (UID 10001), which cannot replace
`/usr/local/bin/neo-node`. A writable `--upgrade-dir` alone
does not change this. Keep the installation read-only and omit `--autoupgrade`.

If `--autoupgrade` is supplied, the entrypoint warns about an unwritable
installation directory. Node startup continues. The updater may still check
and download releases, but a failed installation-directory check stops the
automatic swap before draining the node. A successful
`--autoupgrade --check-config` only reports configuration and build compatibility.

For a host-managed installation where the service account owns the binary
directory, see [automatic and staged upgrades](UPGRADE_GUIDE.md). Assign a
private upgrade directory to each installation. Coordinate validators and
redundant gateways so a restart leaves enough instances running.

### Docker Compose Setup

The source tree's `docker-compose.yml` builds `neo-rust-node:latest`
and runs an ordinary N3 node. It publishes both networks' P2P ports on
all host interfaces. Stop other instances using those ports first.
With `NEO_NETWORK` and `NEO_BACKEND` unset or empty, the entrypoint follows
the profile and fills missing defaults. An ordinary node with no profile
uses `testnet` and `mdbx`. A value set in the shell or an existing `.env`
still overrides TOML. Use the direct Docker examples above for private
networks and NeoFS.

```bash
cp -n .env.example .env
# Review .env before starting the service.
docker compose up -d --build neo-node
docker compose logs --tail 50 neo-node
```

Use `docker compose down` to stop this deployment and retain its volumes.

#### Environment Variables (.env)

Review any existing `NEO_NETWORK`, `NEO_STORAGE` and `NEO_BACKEND` together
before changing images. The entrypoint also treats empty Compose values for
`NEO_CONFIG`, `NEO_STORAGE`, `NEO_LISTEN_PORT`, `NEO_RPC_PORT`, `NEO_RPC_USER`
and `NEO_RPC_PASS` as unset.

```bash
# Optional explicit public profile and backend overrides
# NEO_NETWORK=testnet
# NEO_BACKEND=mdbx

# Plugin directory
NEO_PLUGINS_DIR=/data/Plugins

# Custom config (optional)
# NEO_CONFIG_HOST_PATH=./node.toml
# NEO_CONFIG=/config/custom.toml

# Custom storage path (optional)
# NEO_STORAGE=/data/blockchain

# Container port overrides also require matching Compose port mappings
# NEO_RPC_PORT=20332
# NEO_LISTEN_PORT=20333

# Health / metrics listener (`/live`, `/healthz`, `/metrics`): port and bind
# address inside the container. The compose file publishes the port on host
# loopback only because the routes are unauthenticated.
# NEO_HEALTH_PORT=9090
# NEO_HEALTH_BIND=0.0.0.0
# Maximum tolerated header lag (0 disables this check only)
# NEO_HEALTH_MAX_HEADER_LAG=300

# Logging
RUST_LOG=info
```

### Volume Mounts

The root Compose file mounts `neo-data` at `/data` and `neo-logs` at
`/data/Logs`. For a custom profile, set both config variables above.
The container sees the mounted profile as read-only. Web configuration
saves and adjacent backups require a writable profile directory.

Compose `command` overrides replace the full argument list. When adding
`--web` or `--agent --agent-token-file PATH`, retain the existing arguments
and supply the required files. For example, both exchange services still
need `--role exchange --rpc-pass-file /run/secrets/rpc_pass`. The separate
`deployment/mainnet` image starts the binary directly. Overriding its `CMD`
also replaces its default `--health-port 8080`. Its Compose file sets 9090
and supplies the RPC and TLS options explicitly.

#### Authenticated RPC from the host

In the root Compose file, `NEO_RPC_BIND=127.0.0.1` controls the **host**
side of port publication. The built-in node listens on container loopback,
so published RPC ports are unreachable by default. To enable host queries
with the built-in profile, keep the host mapping on loopback and save
this override as `compose.rpc.yml`. The listener will also be reachable
from containers on the same bridge. Use a trusted network.

The non-loopback listener in the container requires Basic authentication,
TLS and a positive request limit, even when Docker publishes it only on
host loopback. The built-in profile supplies the rate limit. Prepare two
files on the Docker host, both owned by UID 10001 with mode `0600`.

- `/etc/neo/rpc.password` contains the nonempty RPC password on one line.
- `/etc/neo/rpc.pem` contains the server certificate chain and its matching
  unencrypted private key. Use a certificate with `127.0.0.1` as an IP
  subject alternative name for the URLs below.

Leave `NEO_RPC_USER` and `NEO_RPC_PASS` unset for this override. It uses the
username `reader` and disables wallet and relay methods. Leave the legacy
certificate password options unset. See [RPC hardening](RPC_HARDENING.md)
for client certificates and the differences between TOML and plugin JSON.

```yaml
services:
  neo-node:
    command:
      - --rpc-bind
      - "0.0.0.0"
      - --rpc-hardened
      - --rpc-user
      - reader
      - --rpc-pass-file
      - /run/secrets/neo_rpc_pass
      - --rpc-tls-cert
      - /run/secrets/neo_rpc.pem
    volumes:
      - type: bind
        source: /etc/neo/rpc.password
        target: /run/secrets/neo_rpc_pass
        read_only: true
        bind:
          create_host_path: false
      - type: bind
        source: /etc/neo/rpc.pem
        target: /run/secrets/neo_rpc.pem
        read_only: true
        bind:
          create_host_path: false
```

```bash
docker compose -f docker-compose.yml -f compose.rpc.yml config --quiet
docker compose -f docker-compose.yml -f compose.rpc.yml up -d neo-node
```

Use `https://127.0.0.1:20332` for TestNet or `https://127.0.0.1:10332`
for MainNet. The example below prompts for the password and verifies the
server against your issuer's public CA certificate on the host. Include both
Compose files again when recreating the service.

```bash
curl --fail --cacert /etc/neo/rpc-ca.pem --user reader \
  -H 'Content-Type: application/json' \
  --data '{"jsonrpc":"2.0","id":1,"method":"getblockcount","params":[]}' \
  https://127.0.0.1:20332/
```

### Container Environment Variables

| Variable | Default | Description |
|----------|---------|-------------|
| `NEO_NETWORK` | From profile or magic, otherwise `testnet` | Public network selection |
| `NEO_NETWORK_MAGIC` | From profile | Network magic for direct image runs |
| `NEO_CONFIG` | - | Custom config path |
| `NEO_STORAGE` | TOML path or network-specific directory | Data directory |
| `NEO_BACKEND` | TOML backend or role default | Storage backend, normally `mdbx` |
| `NEO_PLUGINS_DIR` | `/data/Plugins` | Plugin directory |
| `NEO_RPC_PORT` | auto | RPC port override |
| `NEO_LISTEN_PORT` | - | P2P port override |
| `RUST_LOG` | `info` | Log level |
| `NEO_HEALTH_PORT` | `9090` in Compose, `8080` in the image | Health / metrics listener port |
| `NEO_HEALTH_BIND` | `0.0.0.0` in Compose, `127.0.0.1` in the image | Health / metrics bind address inside the container |
| `NEO_HEALTH_MAX_HEADER_LAG` | `300` | Maximum tolerated header lag for `/healthz` (`0` disables the limit) |

### Monitoring Stack (Prometheus, Alertmanager, Grafana)

The root Compose service publishes metrics at `http://127.0.0.1:9090/metrics`.
The separate monitoring stack in a source checkout uses
`host.docker.internal:9090`. On Linux
the bridge gateway may be unable to reach a host loopback listener. Check
the scrape target as described in [Monitoring](MONITORING.md).

Set `GRAFANA_ADMIN_PASSWORD` in a private `monitoring/.env` file. Run the
following commands from the repository root. On a loopback-only Linux host,
run a native Prometheus scraper pointed at `127.0.0.1:9090`.
For two exchange gateways, use the [separate overlay](EXCHANGE_DEPLOYMENT.md#7-monitor-both-exchange-gateways)
to avoid conflicting with gateway B on port 9091.

```bash
docker compose --env-file monitoring/.env -f monitoring/docker-compose.yml up -d

# Grafana:      http://127.0.0.1:3000  (sign in with the configured password)
# Prometheus:   http://127.0.0.1:9091  (9090 is the node itself)
# Alertmanager: http://127.0.0.1:9093
```

Five dashboards (blockchain, latency, resources, throughput, cache) and the
alert rules are provisioned automatically. The Alertmanager webhooks point at
`alertmanager-webhook:5001`, a receiver you add to the stack. Details in
[MONITORING.md](MONITORING.md).

### Docker Health Checks

The base image and root Compose deployment check `/live` inside the
container. The exchange Compose pair checks `/healthz` instead. A syncing node can be live
while `/healthz` still reports HTTP 503. The image uses port `8080` by
default. To change it, set `NEO_HEALTH_PORT` so both the listener and
the probe use the same port. A CLI-only `--health-port` override leaves
the probe on its previous port.

```bash
# Direct Docker example. Substitute neo-mainnet for the MainNet container.
docker inspect --format='{{.State.Health.Status}}' neo-testnet
docker exec neo-testnet curl -fsS http://127.0.0.1:8080/live
docker exec neo-testnet curl -fsS http://127.0.0.1:8080/healthz

# Root Compose service. Its default health port is published on host loopback.
docker compose ps neo-node
curl -fsS http://127.0.0.1:9090/live
curl -fsS http://127.0.0.1:9090/healthz
```

For the two examples above, check the download, import or P2P phase with
`docker exec neo-testnet neo-node sync-status --storage /data/testnet`
or `docker compose exec -T neo-node neo-node sync-status --storage /data/testnet`.
Replace the path with the configured ledger directory on a different profile.

The private network supervisor and NeoFS storage role skip this N3
listener. With `--web` enabled, their management `/readyz` checks
block production and storage readiness respectively.

---

## Running a Node

### Starting the Node

#### Systemd Service (Recommended for Production)

For native service generation, first inspect `neo-node service plan` using
the [system integration guide](SYSTEM_INTEGRATION.md). The manual example
below uses a distinct `neo-node.service` unit. Keep only one instance on
each ledger and set of ports.

Install the binary and a reviewed MainNet profile at the paths below.
Create the `neo` account and group, working directory `/var/neo` and
writable directories `/var/neo/data`, `/var/neo/Plugins` and `/var/log/neo`.
Use absolute profile paths for any other stores and logs. When migrating,
retain the existing working directory or resolve all relative paths first.
Create `/etc/systemd/system/neo-node.service`.

```ini
[Unit]
Description=Neo N3 Rust Node
After=network-online.target
Wants=network-online.target
StartLimitIntervalSec=60s
StartLimitBurst=3

[Service]
Type=simple
User=neo
Group=neo
WorkingDirectory=/var/neo

# Binary and config
ExecStart=/opt/neo/neo-node --config /etc/neo/config.toml --network mainnet --storage /var/neo/data --health-port 8080

# Keep the service stopped on clean exit or a request for manual intervention.
Restart=on-failure
RestartPreventExitStatus=78
RestartSec=5
KillMode=mixed
KillSignal=SIGTERM
TimeoutStopSec=180s

# Resource limits
LimitNOFILE=65535
LimitNPROC=8192

# Security
NoNewPrivileges=true
ProtectSystem=strict
ProtectHome=true
ReadWritePaths=/var/neo/data /var/neo/Plugins /var/log/neo

# Environment
Environment=RUST_LOG=info
Environment=NEO_PLUGINS_DIR=/var/neo/Plugins
Environment=NEO_RS_SERVICE_MANAGER=systemd
Environment=NEO_RS_SERVICE_SCOPE=system

[Install]
WantedBy=multi-user.target
```

This standalone `Type=simple` unit starts without a console. Check
`/readyz` separately. For `Type=notify` and watchdog support use the
[packaged unit](../deployment/systemd/neo-node.service) with its own
paths, or [generate a service](SYSTEM_INTEGRATION.md). Install only one
unit for this ledger. To enable the console, add the
[console options](#console-deployment) to `ExecStart` and add the policy
directory to `ReadWritePaths`, for example `ReadWritePaths=/var/lib/neo`.
Create the directory with private access for the service account. With
`ProtectSystem=strict`, the profile in `/etc/neo` remains read-only.

Enable and start:
```bash
sudo systemctl daemon-reload
sudo systemctl enable neo-node
sudo systemctl start neo-node

# Liveness and readiness after bootstrap, on loopback
curl -sf http://127.0.0.1:8080/live
curl -sf http://127.0.0.1:8080/healthz
```

#### Direct Execution

```bash
# Basic start
./target/release/neo-node --network mainnet

# With custom data directory
./target/release/neo-node \
    --network mainnet \
    --storage /var/neo/data

# With logging options
RUST_LOG=info,neo_p2p=debug ./target/release/neo-node \
    --network mainnet

# Hardened loopback RPC with a private password file owned by the node account
./target/release/neo-node --network mainnet --rpc-hardened \
    --rpc-user reader --rpc-pass-file /etc/neo/rpc.password
```

### Monitoring

#### Health Check Endpoints

Enable a required listener with `--health-port`. Startup fails if the
requested socket cannot bind. An enabled `[telemetry.metrics]` section may
open a second socket for the same routes. A bind failure on that separate
optional port logs a warning and leaves the node running. Named N3 roles
other than `full` and `dev` enable loopback metrics on port `9090` by default. For colocated nodes use distinct ports or explicitly disable the
optional listener in `[telemetry.metrics]`. On ordinary N3
nodes, `neo_get_integrations` or the console's `GET /api/integrations`
shows which endpoints started and which are unavailable.

```bash
./target/release/neo-node \
    --network mainnet \
    --health-port 8080
# optional: a tighter readiness limit than the default 300 blocks
#   --health-max-header-lag 50
```

The listener is unauthenticated and binds `127.0.0.1` by default. Select
another address with `--health-bind` / `NEO_HEALTH_BIND` (IP literals only).
The node logs a warning whenever the bind is not loopback.

Use these endpoints for probes and metrics.

- `GET /live` and `GET /livez` return 200 during sync and graceful drain.
  A fatal error or shutdown returns 503 while the listener remains open.
- `GET /healthz` and its aliases `/health`, `/ready` and `/readyz` report
  readiness. Inspect `healthy`, `sample_status`, `current_height`, `header_height`,
  `lag`, `max_lag`, `rpc_enabled` and the role and indexer fields when present.
  A failed check, readiness pause, drain, shutdown or fatal error returns
  503. Exchange and archive require both indexes at the sampled ledger
  height even when the header lag check is disabled.
- `GET /metrics` exposes [Prometheus metrics](METRICS.md).

#### Status via JSON-RPC

These examples use the built-in loopback listener without credentials.
For Docker with HTTPS, follow [Authenticated RPC from the host](#authenticated-rpc-from-the-host).

```bash
# Block count (the latest height plus one)
curl -s -X POST http://localhost:10332 -H 'Content-Type: application/json' \
  -d '{"jsonrpc":"2.0","id":1,"method":"getblockcount","params":[]}'

# Peer information
curl -s -X POST http://localhost:10332 -H 'Content-Type: application/json' \
  -d '{"jsonrpc":"2.0","id":1,"method":"getpeers","params":[]}'

# Inspect readiness separately when running with --health-port 8080.
curl -isS http://127.0.0.1:8080/readyz
```

#### Log Management

Log configuration in TOML:
```toml
[logging]
level = "info"              # trace, debug, info, warn, error
format = "json"             # json, pretty, compact
file_enabled = true
file_path = "/var/log/neo/node.log"
max_file_size = "100MB"     # a number with B, KB, MB, GB or TB; 0 switches the limit off
max_files = 10               # numbered archives to keep (special modes 0 and 1 below)
```

The node rotates a nonempty file before a write would exceed `max_file_size`
(default `50MB`). A single oversized write stays together. The active log
remains at the configured path. With `max_files` set to 2 or more (default 5),
the node moves the previous log to `node.log.1` and shifts older archives up
to the first gap or the retention limit. Two special modes are supported.

- `max_files = 1` keeps only the active file and discards it at rotation.
- `max_files = 0` keeps existing archives and uses the first vacant suffix
  from 1 through 100,000. If all slots are full, rotation pauses.

The node reports a failed rotation on stderr and retries on a write after
one minute. It attempts to keep appending to the active log. A full disk
or a write error can still cause data loss. If a `.rotating` file remains
after interruption, follow the [recovery steps](OPERATIONS.md).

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

Size each volume from a representative node with the same network, history
and retention settings. Include MDBX, StaticFiles, plugin stores, logs,
download cache, extraction space and staged backup or restore copies.
An archive retaining historic trie nodes can need substantially more space
than a pruned node. See [storage measurements](OPERATIONS.md#data-and-storage).

**Important:** MDBX memory-mapped I/O requires fast, local durable storage. Avoid:
- Network-attached storage (NAS/NFS/SMB — incompatible with MDBX `mmap` locking)
- HDDs (insufficient random IOPS)
- tmpfs/ephemeral disks

---

## Upgrading

### Migration Procedures

#### Standard Upgrade

For supervisor-managed installations, follow the [upgrade guide](UPGRADE_GUIDE.md).
For the manual systemd unit above, build the reviewed version in a separate
checkout with the service's feature set. Finish the build before taking
the node offline. The example below uses the default features.

```bash
cargo build --release --locked -p neo-node
```

Run the [manual backup](#manual-backup) procedure below **without restarting**
and keep the verified backup path. Save the original binary separately.
In the same Bash session, install the build at the service's actual
`ExecStart` path. Stop on any failure and inspect the logs before proceeding.

```bash
previous="/opt/neo/neo-node-$(date -u +%Y%m%d-%H%M%S)"
test ! -e "$previous" &&
  sudo install -m 0755 /opt/neo/neo-node "$previous" &&
  sudo install -m 0755 target/release/neo-node /opt/neo/neo-node &&
  neo_maintenance --check-all &&
  sudo systemctl start neo-node
sudo journalctl -u neo-node --no-pager -n 50
curl -isS http://127.0.0.1:8080/readyz
```

#### Major Version Upgrade

For breaking changes (check CHANGELOG.md):

1. Export chain data if migration needed
2. For a resync, provision fresh storage and index directories and retain the old ones for rollback
3. Update configuration schema
4. Deploy and resync from genesis or bootstrap

### Backup/Restore

A backup contains one MDBX and StaticFiles snapshot per open store. The node
copies stores in sequence. During a live backup, an index can advance beyond
the ledger snapshot. Check the restored heights before serving queries.
Do not copy a running node's files directly because writes can be in flight.

`BACKUP_MANIFEST` records the block range, original paths and file checksums.
Each `store.<label>` maps a snapshot directory to the original store. A name
containing a comma, equals sign or backslash gets a label such as `store`.
Repeated names get a numeric suffix. Use the labels in the manifest for
`--to` and `--store`. Duplicate keys, empty or duplicate store names and any
listed database missing its file or checksum cause restore to stop.

#### Automated Backup

For an online backup, the running node must have `--web` enabled. The helper
uses bearer authentication. It works only when the console allows bearer
automation and has no enrolled authenticator. With MFA, use **Overview →
Storage & backup → Back up** in the console or schedule an offline backup.

Create `/backups` on the backup volume before startup and grant the node
account write access. For the manual systemd unit also add `/backups` to
`ReadWritePaths`. Add it to the [console options](admin-console.md#storage-backup)
using `--admin-backup-root /backups`. This permits new backup targets under
that directory and leaves the wallet and signer path restrictions unchanged.
Do not overlap an open store. Run `scripts/backup-rocksdb.sh` from the extracted
archive or source tree on the node host, using the same filesystem paths as the node.
The crontab example assumes you installed the helper under `/opt/neo/scripts`.

```bash
# Run once as an account that can read the private token file.
NEO_ADMIN_TOKEN_FILE=/etc/neo/admin.token \
  scripts/backup-rocksdb.sh --target "/backups/neo-node-$(date +%Y%m%d-%H%M%S)"

# Example daily crontab entry. The helper archives the completed copy and
# removes the unpacked backup directory.
0 2 * * * BACKUP_DIR=/backups NEO_ADMIN_TOKEN_FILE=/etc/neo/admin.token /opt/neo/scripts/backup-rocksdb.sh --archive >>/var/log/neo/backup.log 2>&1
```

The helper defaults to `http://127.0.0.1:49340`. Set `NEO_ADMIN_PORT` for a
different loopback port or `NEO_ADMIN_URL` for a trusted HTTPS origin.
Keep the credential out of the crontab. The token grants administrative
access beyond backups. Verify the unpacked directory with
`neo-node db verify-backup <backup_dir>` before relying on it.

The console retains only the latest backup job. The helper checks that
each poll matches the target and start time returned at launch. If another
job replaced the status, inspect the node log and verify the original
target before retrying. Use a new target each time. The `--archive` option
refuses an existing `<target>.tar.gz`.

The mainnet package's `deployment/mainnet/scripts/backup.sh` defaults to
`BACKUP_MODE=offline` and stops the service for the checkpoint. For
`BACKUP_MODE=online` it uses loopback, `NEO_ADMIN_PORT` (default `49340`)
and either `NEO_ADMIN_TOKEN_FILE` or `NEO_ADMIN_TOKEN`. Ensure that its
`BACKUP_DIR` is within an allowed backup root and protect the copied
configuration files as secrets. From a repository checkout on the mainnet
service host, with `--web --admin-backup-root /backups` enabled, use

```bash
BACKUP_MODE=online BACKUP_DIR=/backups NEO_ADMIN_TOKEN_FILE=/etc/neo/admin.token \
  deployment/mainnet/scripts/backup.sh
```

The package places the checkpoint under `data/` inside its timestamped
directory. Pass that `data/` directory to `neo-node db verify-backup`.

#### Manual Backup

For the manual systemd unit, use the service's working directory, account,
network, storage override and plugin directory. Prepare `/backups` as a
private writable parent. Supply any additional role options, environment
and credential files used by the service. A systemd runtime credential
directory may disappear on stop. The target must be new, and the source
must already contain an initialized ledger.

```bash
neo_maintenance() (
  cd /var/neo || exit 1
  sudo -u neo env NEO_PLUGINS_DIR=/var/neo/Plugins /opt/neo/neo-node \
    --network mainnet --config /etc/neo/config.toml --storage /var/neo/data \
    --health-port 8080 "$@"
)
backup="/backups/neo-node-$(date -u +%Y%m%d-%H%M%S)"
sudo systemctl stop neo-node &&
  neo_maintenance --backup-dir "$backup" &&
  sudo -u neo /opt/neo/neo-node db verify-backup "$backup"
```

For a validator or standby candidate, keep the original role and dBFT
configuration. When recovery logging is enabled, `--backup-dir` opens the
existing recovery MDBX (normally `ConsensusState`) for the checkpoint
before consensus starts. It leaves an unused recovery path uninitialized.
If the configured recovery state exists only as a file, the offline command
stops. Preserve the file separately and review the recovery configuration
before retrying. Keep the latest signing records separately in every case.

Check that the manifest includes the expected stores and network. For a
backup alone, restart with `sudo systemctl start neo-node`. For a manual
upgrade, keep the service stopped and continue the [upgrade](#standard-upgrade)
in the same shell.

#### Restore from Backup

**Keep all writers stopped throughout the restore, including the dry run.**
Check the remaining quorum before taking the node out of rotation. Suspend
external restarts and stop the service, supervisor and signers. Before
failover, isolate the old host so it cannot resume signing, even after reboot.
Preserve current stores, logs and the **latest** signing records separately.
Check that the service account can create and rename directories in each
target's parent and that there is room for a full staged copy.

Use a trusted, unpacked directory containing `BACKUP_MANIFEST` (the mainnet
package uses `data/`). Run as the service account in the original working
directory so relative paths resolve correctly. For the manual systemd example
above, replace the snapshot name and stop on any error.

```bash
backup=/backups/neo-node-20260128
cd /var/neo &&
  sudo systemctl stop neo-node &&
  sudo -u neo /opt/neo/neo-node db verify-backup "$backup" &&
  sudo -u neo grep -E '^(network|network_magic|block_height_at_(start|end)|stores|primary_store|store\.[^=]+)=' \
    "$backup/BACKUP_MANIFEST" &&
  sudo -u neo /opt/neo/neo-node db restore "$backup" --dry-run
```

Check the network magic, height range and **every** store path against the
service configuration. Each store is a separate checkpoint. Restoring an older
snapshot can rewind the ledger and indexes. Reconcile any later external
transactions before resuming deposits or withdrawals. Both restore tools check
the recorded SHA-256 sums and require one for each `mdbx.dat`. Neither proves
the snapshot is current or that it belongs to the intended network.

**Check the layout.** Both tools default to the manifest paths. Use real
directories and keep the backup separate from every target. Keep all targets
distinct. When restoring to the original paths, both tools stage these exact
children of the manifest's `primary_store` with the primary and move them as
one tree, in any manifest order.

- `ConsensusState`
- `Plugins/ApplicationLogs/ApplicationLogs_XXXXXXXX`
- `Plugins/TokensTracker/TokensBalanceData_XXXXXXXX`
- `Plugins/StateReads/StateReads_XXXXXXXX`

For plugins, `XXXXXXXX` is the manifest's decimal `network_magic` rendered as
eight uppercase hexadecimal digits. Each child needs its own snapshot and a
vacant location in the primary copy. Any other overlap stops the restore.
A shell `--store` override of the parent or child requires separate paths.
The whole previous tree moves aside. Save plugin configuration and any
other files outside the manifest separately and check them before restart.

With `--to ROOT`, both tools create separate `ROOT/<store name>`
destinations. Use the same options for preview and restore. Point `--storage`,
all plugin paths and `[dbft] recovery_logs` at the resulting stores. Use an
absolute path for the restored log store in `[application_logs] path`.
Relative application log paths resolve under the plugin directory.

**Preserve signing history independently of chain height.** Only top-level
`consensus-watermark-*.jsonl` records in the actual destination are merged
with the snapshot. A new `--to` tree cannot recover later votes from another
directory. Wallet and dedicated SecureSign consensus guards look beside the
dBFT recovery database. After relocation, check that exact directory for the
latest watermark, even if the primary copy also contains one. Keep unified
signer journals and signer-server data outside stores being replaced.

An initialized local `.lease` marker is renewed only after the restore tool
can lock it and merge the corresponding watermark. A legacy watermark without
a lease can still be merged. On Windows the native tool must release the lock
for the rename and reacquire it on the saved directory. No local lock can
exclude a signer on another host.

Restore refuses snapshot leases, nested consensus watermarks and signer-specific
`*.watermark.jsonl` or `double-sign-watermark.jsonl`. Keep the latest
`[signer_service] state_path` journal and its signing history together.
Never delete an old `.lock`, transplant a lease or reset a journal to
force startup. If ownership or the latest signed height and round are
uncertain, leave signing disabled and reconcile with the authoritative
signer records.

**Choose one restore tool.** The native command runs before loading the node
profile and **does not prompt**. For the in-place plan reviewed above, run

```bash
sudo -u neo /opt/neo/neo-node db restore "$backup"
```

Alternatively, preview the Bash script shipped with the distribution or
source tree, substituting its actual path. Repeat without `--dry-run` to
confirm interactively. The script's `--yes` option skips confirmation.

```bash
sudo -u neo bash /opt/neo/scripts/restore-backup.sh "$backup" --dry-run
```

Only the script supports repeated `--store NAME=PATH` overrides, which take
precedence over `--to`. It requires `sha256sum` or `shasum`, and Linux `flock`
for existing consensus leases. Its process and open-file checks depend on host
tools. Verify shutdown yourself.

Both tools stage all stores before replacing any and keep originals as
`<dir>.pre-restore-<timestamp>`. On a reported handoff failure they attempt
rollback in reverse order. After a power loss, forced termination or failed
rollback, keep the service stopped. Preserve the backup, remaining staged
trees, original directories and logs. Check every destination and watermark
before proceeding. Once consistent, start only the chosen instance and check
`/readyz`, advancing height, index coverage and the expected signing role.

Run the backup drill **manually** through GitHub Actions using
`.github/workflows/backup-drill.yml` from the repository. It covers online
backup, script restore, startup on the copies and offline backup. A disposable
validator then restores its ledger, ApplicationLogs and dBFT recovery store
in place, checks an old block and its log, and produces a new block.

#### Rolling Back

For a manual upgrade, check `previous` and `backup` against the recorded
paths from that upgrade. Preserve any new data before restoring an earlier
snapshot. Follow the [restore procedure](#restore-from-backup) only if a
data rollback is required. Keep the node stopped until the binary, profile
and all stores are compatible.

```bash
sudo systemctl stop neo-node &&
  sudo install -m 0755 "${previous:?set the saved binary path}" /opt/neo/neo-node
```

Use `neo_maintenance --check-all` with the restored profile, then restart
`neo-node.service` and confirm readiness.

---

## Troubleshooting

### Common Issues

#### Node won't start

```bash
# Check the manual service's configuration without opening its live store.
(
  cd /var/neo &&
  sudo -u neo env NEO_PLUGINS_DIR=/var/neo/Plugins /opt/neo/neo-node \
    --network mainnet --config /etc/neo/config.toml --storage /var/neo/data \
    --health-port 8080 --check-config
)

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
# Test the default unauthenticated loopback listener. For HTTPS use the
# server's trusted issuer and --user as in the host RPC example above.
curl -s -X POST \
    -H 'Content-Type: application/json' \
    --data '{"jsonrpc":"2.0","id":1,"method":"getversion","params":[]}' \
    http://127.0.0.1:10332

# Check if RPC is enabled in config
grep -A5 '\[rpc\]' /etc/neo/config.toml
```

### Support Resources

- [GitHub Issues](https://github.com/r3e-network/neo-rs/issues)
- [Operations Guide](./OPERATIONS.md)
- [Monitoring Guide](./MONITORING.md)
- [RPC Hardening Guide](./RPC_HARDENING.md)

---

## Security Checklist

- [ ] Use a verified native release or build with `--release --locked`
- [ ] Configure RPC authentication with both a username and a password file
- [ ] Disable CORS in production (`cors_enabled = false`)
- [ ] Run as non-root user
- [ ] Configure firewall (P2P port, RPC port)
- [ ] Configure native TLS for non-loopback RPC. A local proxy can terminate TLS when it reaches loopback in the same network namespace.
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
| `devnet --nodes 1` | 24101 | 24111 | One local validator |
| `devnet --nodes 4` | 24401–24404 | 24411–24414 | Four local validators |
| `devnet --nodes 7` | 24701–24707 | 24711–24717 | Seven local validators |

These are defaults for new [devnets](DEVNET.md). Each member's health port
is its RPC port plus 10. Check the saved network layout when using
`--base-port` or restarting an existing network.

### File Locations

| Component | Manual systemd example | Configurable |
|-----------|--------------|--------------|
| Binary | `/opt/neo/neo-node` | Yes |
| Config | `/etc/neo/config.toml` | Yes |
| Data | `/var/neo/data/` | Yes |
| Logs | `/var/log/neo/` | Yes |
| Plugins | `/var/neo/Plugins/` | Yes |
| PID | `systemctl show neo-node -p MainPID` | Managed by systemd |

### Makefile Reference

| Command | Description |
|---------|-------------|
| `make build-release` | Build release binaries |
| `make compose-up` | Start docker-compose stack |
| `make compose-down` | Stop docker-compose stack |
| `make preflight` | Run `--check-all` for both built-in networks, including storage checks |
| `make backup-rocksdb` | Consistent backup of a running node (MDBX snapshot via the admin console; target name retained for compatibility) |
| `make db-backup` | Consistent backup with the node stopped (`neo-node --backup-dir`) |
| `make db-restore` | Put a backup back in place |
| `make ci` | Run full CI checks |
