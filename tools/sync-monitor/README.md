# Node synchronisation runner

Runs `neo-node` with a profile and prints its synchronisation progress until
the node stops. Every figure comes from the running node; the scripts estimate
and validate nothing.

| File | Platform |
|------|----------|
| `sync.sh` | Linux, macOS, Git Bash |
| `sync.ps1` | Windows PowerShell 5.1 and later |
| `sync.bat` | Thin wrapper that runs `sync.ps1` |
| `../sync-launcher.sh`, `../sync-launcher.cmd` | Forward their arguments to the scripts above |

## Usage

Run from any directory; paths are resolved from the repository root.

```bash
cargo build --release -p neo-node
tools/sync-launcher.sh                                   # config/testnet-production.toml
tools/sync-launcher.sh --config config/mainnet.toml --interval 10
```

```bat
cargo build --release -p neo-node
tools\sync-launcher.cmd
tools\sync-launcher.cmd --config config\testnet-production.toml
```

| Option | Meaning |
|--------|---------|
| `--config <toml>` | Node profile |
| `--node <binary>` | `neo-node` executable; default `target/release/neo-node`, then `neo-node` on `PATH` |
| `--interval <seconds>` | Seconds between progress lines (default 5) |

The node resumes from whatever the configured storage already holds; there is
no "resume from height" switch. Press Ctrl+C to stop the node.

## Output

- Console: one line per interval with the block height, header height, the
  average speed since the previous line and the uptime.
- `logs/neo-sync-<timestamp>.log`: the node's console output (the node's own
  file log is configured by `[logging]`).
- `reports/final-sync-report-<timestamp>.md`: first and last observed height,
  average speed, start and stop time, node exit code.

## Where the height comes from

- If the profile enables `[telemetry.metrics]`, the scripts read
  `GET /healthz` on that listener. The node answers 503 with the same body
  while the header lag exceeds the configured maximum, so the body is read
  rather than the status.
- Otherwise `getblockcount` is called on the `[rpc]` port and 1 is subtracted
  (the RPC returns the number of blocks).

A profile with neither listener is rejected. `curl` must be installed.
