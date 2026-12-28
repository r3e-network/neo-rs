# Node synchronisation runner

Run these **source checkout** tools to start a node, sample its height
and save a session report. To watch an already running node, use
[`neo-node sync-status`](../../docs/fast-sync.md#observe-sync-progress)
with that node's storage path. It also shows download and restore phases
before an HTTP listener is ready.

## Start a node

From the repository root, build the [node](../../neo-node/README.md) and
choose the command for your platform. The runners require `curl` on PATH.

```bash
cargo build --release --locked -p neo-node
bash tools/sync-launcher.sh --interval 10
```

```bat
cargo build --release --locked -p neo-node
tools\sync-launcher.cmd --interval 10
```

If you already have `config/testnet-production.toml`, the runners keep
using it. On a clean checkout they start `neo-node --network testnet`,
store data in `./data/testnet` and query the loopback RPC on port 20332.
This connects to the public TestNet. Check your local profile before
launching. A custom file can select a different network and data directory.

| Launcher option | Behaviour |
| --- | --- |
| `--config <toml>` | Require this profile. A missing file fails the launch. |
| `--node <binary>` | Select a binary. Defaults to the release build, then `neo-node` on PATH. |
| `--interval <seconds>` | Poll every 1–3600 seconds. Defaults to 5. |

Paths for the binary and profile are relative to the repository root.
The Bash launcher calls [sync.sh](sync.sh). The Windows launcher invokes
[sync.bat](sync.bat) and [sync.ps1](sync.ps1) with Windows PowerShell 5.1.
For a direct PowerShell call, use `-Config`, `-Node` and `-Interval`.

## Select a profile

For an explicit TestNet profile with a local metrics listener, save this
as a new `testnet-monitor.toml` at the repository root. Choose a free port
and keep separate data directories for concurrent nodes.

```toml
role = "full"

[network]
network_type = "testnet"

[storage]
backend = "mdbx"
path = "./data/testnet-monitor"

[rpc]
enabled = false

[telemetry.metrics]
enabled = true
bind_address = "127.0.0.1"
port = 9090
```

```bash
./target/release/neo-node --config testnet-monitor.toml --check-config
bash tools/sync-launcher.sh --config testnet-monitor.toml
```

On Windows run `.\target\release\neo-node.exe --config testnet-monitor.toml --check-config`
and `.\tools\sync-launcher.cmd --config testnet-monitor.toml`.

The runners look for explicit `enabled = true` and `port` entries under
`[telemetry.metrics]` or `[rpc]` and query HTTP on `127.0.0.1`. The metrics
route `/healthz` reports both heights even when it returns 503. A height
sample alone does not prove readiness. The RPC fallback calls
`getblockcount`, subtracts one and leaves the header height unknown.
For nodes requiring authenticated RPC, use the metrics listener or
`sync-status` instead.

## Results

Press Ctrl+C to stop the node. The console shows heights, speed between
samples and uptime. Node output goes to `logs/neo-sync-<timestamp>.log`.
On node exit the runner writes
`reports/final-sync-report-<timestamp>.md` with first and last observed
heights, average speed when at least two samples are available, start and
stop times and the exit code. These are observations from the local node.
See [protocol consistency](../../docs/PROTOCOL_CONSISTENCY.md) for
independent checks.
