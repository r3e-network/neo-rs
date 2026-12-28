<p align="center">
  <img src="assets/neo_rust_banner.png" alt="neo-rs banner" width="100%">
</p>

# neo-rs

A Rust implementation of Neo N3. Run a full node, operate a validator or
exchange, or start a local network that produces blocks on your machine.

[![Build Status](https://github.com/r3e-network/neo-rs/workflows/CI/badge.svg)](https://github.com/r3e-network/neo-rs/actions)
[![Release](https://img.shields.io/badge/release-v1.3.0-brightgreen.svg)](https://github.com/r3e-network/neo-rs/releases/tag/v1.3.0)
[![Neo N3 target](https://img.shields.io/badge/Neo%20N3-v3.11.6%20Iara-blue.svg)](https://github.com/neo-project/neo/releases/tag/v3.11.6)
[![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](https://opensource.org/licenses/MIT)
[![Rust Version](https://img.shields.io/badge/rust-1.100.0-blue.svg)](https://www.rust-lang.org)

[Release notes](docs/releases/v1.3.0.md) · [Documentation](docs/README.md) · [Upgrade guide](docs/UPGRADE_GUIDE.md) · [Architecture](ARCHITECTURE.md)

中文入口 · [快速同步与进度](README.native.md#同步进度) · [一键私网](docs/DEVNET.md) · [节点角色](docs/NODE_ROLES.md) · [管理台](docs/admin-console.md) · [交易所接入](docs/EXCHANGE_INTEGRATION.md) · [委员会签名](docs/COUNCIL.md)

<details>
<summary>Cross-client benchmark · nine workloads recorded 26 December 2026</summary>

<p align="center">
  <img src="assets/three_way_benchmark.png" alt="Neo N3 3-Way Performance Benchmark: neo-rs vs neo-go v0.125.0 vs neo-cli C# v3.11.6" width="100%">
</p>

These measurements cover selected workloads on a single x86-64 machine.
They predate v1.3.0. See [results and measurement limits](docs/archive/benchmarks-2026-12-26.md)
or open the [dark](assets/three_way_benchmark_dark.svg) and
[light](assets/three_way_benchmark_light.svg) vector charts.

</details>

## Quick Install

Choose a [v1.3.0 download](https://github.com/r3e-network/neo-rs/releases/tag/v1.3.0).
The native archives include `neo-node`, the `neo-anvil` sandbox,
[`neo-validator`](docs/neo-validator.md), an example profile, scripts and
[operator guides](README.native.md). Check the archive against the matching
`.sha256` before extracting it. The [browser light client](neo-web/README.md)
has its own download.

The installers verify the native archive checksum and install the three
programs and an example configuration. Review the [Bash](install.sh) or
[PowerShell](install.ps1) script before running it.

**Linux and macOS**

```sh
curl -fLO https://github.com/r3e-network/neo-rs/releases/download/v1.3.0/install.sh
bash install.sh --version v1.3.0
```

**Windows x86-64**

```powershell
Invoke-WebRequest https://github.com/r3e-network/neo-rs/releases/download/v1.3.0/install.ps1 -OutFile install.ps1
$env:NEO_RS_VERSION = 'v1.3.0'
.\install.ps1
```

Start a new terminal if the installer updated `PATH`. For an existing
deployment, review [storage paths, signers and rollback](docs/UPGRADE_GUIDE.md)
before replacing any executable.

## Quick Start

To try Neo N3 locally, run this in a dedicated working directory.

```sh
neo-node --version
neo-node devnet --nodes 4 --web --explorer
```

Use `--nodes 1`, `4` or `7`. [Devnet](docs/DEVNET.md) creates test identities,
starts the validators and prints the local addresses. Keep test keys separate
from real accounts. Stop the network with Ctrl+C. Restart from the same
directory to reuse its state.

| Optional interface | Default address | Purpose |
| --- | --- | --- |
| [`--web`](docs/admin-console.md) | `http://127.0.0.1:49340/` | Sign in with the admin token to monitor and manage the node or devnet. |
| [`--explorer`](docs/DEVNET.md#区块浏览器) | `http://127.0.0.1:49341/` | Browse blocks and transactions on an N3 network. Read-only, no login. |
| [`--agent`](docs/AGENT_GUIDE.md) | `http://127.0.0.1:49342/mcp` | Use `--agent-token-file PATH` for monitoring. Control actions require a separate token and permissions. |

Each interface starts only with its own switch. Keep management services on
loopback. The [console guide](docs/admin-console.md) covers login policy,
second factors, transaction review and optional AI assistance. Local pool
decisions affect this node's admission and relay policy.

## Run the node

Use a fresh directory for this example. For an existing instance, keep its
working directory, network, storage paths and credentials.

```sh
neo-node roles
neo-node --network mainnet --role full --show-role
neo-node --network mainnet --role full --storage ./data/mainnet --check-all
neo-node --network mainnet --role full --storage ./data/mainnet --health-port 8080
```

Follow progress from another terminal pointing at the same storage directory.

```sh
neo-node sync-status --storage ./data/mainnet --follow
```

Add `--json` for a stream of machine-readable updates. The viewer reads a
local status file. Watch the source, bytes, verification, import and peer
catch-up stages. Check [readiness](docs/MONITORING.md) at `/healthz` before
routing traffic. Use `/live` for liveness. For [TestNet](TESTNET-DEPLOYMENT-GUIDE.md),
use `--network testnet` and a different storage directory.

### Select history before the first start

A fresh persistent full node normally selects the signed NCSP catalog on
MainNet and the NGD block archive on TestNet. Choose a source that covers
the data your application will query.

| Need | Approach |
| --- | --- |
| Current chain state | [Compact fast sync](docs/fast-sync.md#choose-a-source) can omit older bodies and witnesses. An NCSP v3 tail replays the blocks after its cutoff. |
| Application logs, token history or persistent StateReads | [Indexed NCSP v4](docs/fast-sync.md#restore-role-indexes-with-ncsp-v4) can restore retained sections. Check coverage and configure explicit operator trust. |
| Independently executed history | Enable the required indexes before replaying from genesis with automatic fast sync disabled. Preserve the history your queries require. |

Check [what the proofs establish](docs/NCSP_INDEX_PROOFS.md) and the
[acceptance evidence](docs/NCSP_SYNC_ACCEPTANCE.md). A state root alone
cannot establish the completeness of historical receipts. Keep signing
records separate from any [cold replacement](docs/fast-sync.md#stage-a-cold-replacement).

## Configuration

Start with [role defaults](docs/NODE_ROLES.md) and use `--show-role` to
inspect the result. Generate an editable profile with
`neo-node init --role full --output node.toml`. Run `--check-config` with
your intended arguments before starting the service.

| Role | Operational considerations |
| --- | --- |
| `full`, `rpc`, `archive` | Select general operation, an authenticated read gateway or retained history. |
| [`exchange`](docs/EXCHANGE_DEPLOYMENT.md) | Keep keys outside the node. Configure authenticated RPC, indexes and [deposit reconciliation](docs/EXCHANGE_INTEGRATION.md). |
| `consensus`, `candidate` | Preserve durable signing records. A candidate observes elections by default. Opt in to dBFT standby with a matching identity. |
| [`council`](docs/COUNCIL.md) | Review a transaction body or a Neo3Scan proposal, simulate it and approve each signature manually. |
| `oracle`, `state-validator` | Provision the authorized signer and verify the on-chain designation. |
| `dev` | Use an in-memory node for development. Use `devnet` to produce blocks. |
| [`neofs`](docs/NODE_ROLES.md#neofs-storage) | Operate a storage node using an installed `neofs-node`. [Fetching N3 blocks from NeoFS](docs/neofs-sync.md) is a separate client operation. |

See the [CLI reference](docs/CLI_USAGE.md), [service integration](docs/SYSTEM_INTEGRATION.md)
and [operations guide](docs/OPERATIONS.md). Automatic upgrades are opt-in
with [`--autoupgrade`](docs/UPGRADE_GUIDE.md). For container deployments
use a versioned image and follow the [deployment guide](docs/DEPLOYMENT.md).

## Build

The repository pins [Rust 1.100.0](rust-toolchain.toml). See
[toolchain setup](docs/TOOLCHAIN.md) for native dependencies and
[neo-node](neo-node/README.md) for feature selection.

```sh
cargo build --locked --release -p neo-node
cargo test --locked --workspace
```

## Compatibility

The reference targets are Neo N3 v3.11.6 through HF_Iara and NeoVM v3.11.5.
[Protocol comparisons](docs/PROTOCOL_CONSISTENCY.md), [replay tools](tools/parity-oracle/README.md)
and [validation limits](docs/OPTIMIZATION_REVIEW.md) describe the evidence.

[Contributing](CONTRIBUTING.md) · [Security](SECURITY.md) · [Scripts](scripts/README.md) · [Changelog](CHANGELOG.md) · [MIT license](LICENSE)
