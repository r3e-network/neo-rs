# TestNet Deployment Guide

How to build, run and verify a Neo N3 TestNet full node with `neo-node`. Every
command and path below exists in this repository; the guide makes no claim
about sync speed or resource use that the node has not reported itself.

## 1. Prerequisites

- Rust 1.100.0 (pinned by `rust-toolchain.toml`) and a C toolchain (for
  compiling `libmdbx` via `neo-storage`). See
  [CONTRIBUTING.md](CONTRIBUTING.md#development-setup).
- An SSD with room for the chain (plan for several hundred GB of free space).
- Inbound TCP 20333 reachable from the Internet, so other nodes can connect.
- `curl` for the verification commands.

## 2. Build

```bash
cargo build --release -p neo-node --features full
target/release/neo-node --version
```

Windows: `target\release\neo-node.exe`. Docker: see
[docs/DEPLOYMENT.md](docs/DEPLOYMENT.md).

## 3. Configuration

`neo-node` ships a built-in golden `testnet` profile (`--network testnet`), so no
TOML file is required for standard TestNet operation. To customize overrides, copy
`config/config.example.toml` or generate one with `neo-node init --role full`. The
node rejects unknown keys (`deny_unknown_fields`), so overrides only contain settings
the node reads.

| Section | Values | Notes |
|---------|--------|-------|
| `[network]` | `network_type = "testnet"`, `network_magic = 0x3554334E` | Selects the TestNet genesis block |
| `[storage]` | MDBX + StaticFiles (`backend = "mdbx"`), `./data/testnet` | See `config/config.example.toml` |
| `[p2p]` | `listen_port = 20333`, `max_connections = 100`, five `seed*t5.neo.org` seeds | |
| `[rpc]` | `127.0.0.1:20332`, `cors_enabled = true`, `auth_enabled = false`, `max_requests_per_second = 100`, `rate_limit_burst = 200` | Loopback only; raise `max_gas_invoke` for heavy contract calls |
| `[telemetry.metrics]` | `enabled = true`, `127.0.0.1:9090` | Serves `/metrics`, `/live` and `/healthz` |
| `[logging]` | JSON lines, `./logs/neo-node-testnet.log`, 100 MB x 10 files | |
| `[dbft]` | `enabled = false` | Full node, not a validator |

Storage sizes are in MiB, as the node reads them.

Validate a profile without starting the node:

```bash
target/release/neo-node --network testnet --check-config
```

## 4. Run

Directly:

```bash
target/release/neo-node --network testnet
```

Or with a custom override config:

```bash
target/release/neo-node --network testnet --config config/config.example.toml
```

Useful switches (see `neo-node --help` for all of them):

| Switch | Effect |
|--------|--------|
| `--health-port 8080` | Opens an additional health and metrics listener on loopback |
| `--logging-level debug` | Raises the log level |
| `--fast-sync` | Bootstraps from an NGD data package instead of syncing from genesis |
| `--import-acc <path>` | Imports a downloaded `.acc` package; see [docs/fast-sync.md](docs/fast-sync.md) |

The node resumes from whatever the storage path already holds. Stop it with
Ctrl+C; it shuts down gracefully.

### Faster initial sync

Syncing from genesis takes a long time. `--fast-sync` downloads the NGD
TestNet data package, verifies its MD5, imports it and continues from there.
The import-only measures and the `[fast_sync]` profile section are described
in [docs/fast-sync.md](docs/fast-sync.md).

## 5. Verify

With the node running (ports as in the shipped profile):

```bash
# Process is alive
curl -s http://127.0.0.1:9090/live
# {"live":true}

# Readiness: 200 once the block height is within 300 headers of the tip, 503 before
curl -s http://127.0.0.1:9090/healthz
# {"healthy":false,"current_height":1234,"header_height":5678,"lag":4444,"max_lag":300,"rpc_enabled":true}

# Prometheus exposition
curl -s http://127.0.0.1:9090/metrics | grep '^neo_block_height '

# Block count (count = height + 1) and peers, through RPC
curl -s http://127.0.0.1:20332 -H 'Content-Type: application/json' \
  -d '{"jsonrpc":"2.0","id":1,"method":"getblockcount","params":[]}'
curl -s http://127.0.0.1:20332 -H 'Content-Type: application/json' \
  -d '{"jsonrpc":"2.0","id":1,"method":"getpeers","params":[]}'
```

Compare `neo_block_height` on the node with the height shown by a public
TestNet explorer; `neo_header_height` leads while the node is catching up.

### After the sync

To check the stored chain rather than only its height, follow
[docs/PROTOCOL_CONSISTENCY.md](docs/PROTOCOL_CONSISTENCY.md). State roots can
be compared against the reference node with the tools in
[tools/state-root-diff](tools/state-root-diff/README.md).

## 6. Ports

| Port | Purpose | Reachable from |
|------|---------|----------------|
| 20333 | P2P | All hosts (open it in the firewall) |
| 20332 | RPC | `127.0.0.1` only |
| 9090 | Metrics and health (`/metrics`, `/live`, `/healthz`) | `127.0.0.1` only |
| 8080 | Health listener when `--health-port 8080` is given | `127.0.0.1` only |

The metrics routes are unauthenticated. Keep them on loopback and put a
reverse proxy with authentication in front of anything you expose.

## 7. Monitoring

- Metric families and their labels: [docs/METRICS.md](docs/METRICS.md).
- Prometheus, Alertmanager and Grafana stacks, alerts and dashboards:
  [docs/MONITORING.md](docs/MONITORING.md).
- `NeoNodeDown`, `NeoNodeNotReady` and `NeoBlockHeightStale` are the three
  alerts that page first during a sync; the others cover peers, storage and
  resources.

## 8. Measure

`scripts/benchmark` samples the metrics listener of a running node and
summarises the series (standard library Python only):

```bash
python scripts/benchmark/collect_metrics.py --duration 3600 --interval 10
python scripts/benchmark/analyze_results.py
```

The report lists the first and last height, the average and peak blocks per
second, peers, mempool size and readiness over the run. A node at the chain
tip stores one block every 15 seconds; higher rates only appear while
catching up.

## 9. Troubleshooting

| Symptom | Cause and fix |
|---------|---------------|
| `placeholder RPC credentials are refused` at start | `[rpc]` still has `rpc_user`/`rpc_pass` set to `CHANGE_ME`. Set real values, or remove both credentials (non-blank credentials enable auth even when `auth_enabled` is false). |
| Startup fails with a `ContractManagement` integrity error | The data directory is damaged. Move it aside and restore a backup, or re-bootstrap. Do not keep restarting on the same directory. |
| `/healthz` answers 503 | Normal while the header lag exceeds `--health-max-header-lag` (300 by default). Read `current_height` and `header_height` from the body to follow the catch-up. |
| `connection refused` on 9090 | `[telemetry.metrics]` is disabled, or the node was started with a different profile. |
| `Address already in use` at start | Another node or service holds the P2P, RPC or metrics port. Stop it or change the port in the profile. |
| `neo_connections` stays at 0 | Outbound TCP 20333 is blocked, or inbound 20333 is not forwarded. Check the firewall and the seed list. |
| MDBX lock error at start | A second node is using the same storage path. Stop it before starting another. |

## 10. Production checklist

- [ ] `neo-node --version` prints the expected version
- [ ] `--check-config` passes for the profile in use
- [ ] RPC and metrics are bound to `127.0.0.1`; only 20333 is exposed
- [ ] No `CHANGE_ME` credential left in the profile
- [ ] `/live` answers 200 and `/healthz` reaches 200
- [ ] Prometheus scrapes the node and `NeoNodeDown` is not firing
- [ ] A backup of the data directory exists and was restored once
- [ ] The stored chain passed [docs/PROTOCOL_CONSISTENCY.md](docs/PROTOCOL_CONSISTENCY.md)
