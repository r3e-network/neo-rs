# TestNet Deployment Guide

Use this guide for a **public Neo N3 TestNet** full node on neo-rs v1.3.
For a local chain that produces its own blocks, use [devnet](docs/DEVNET.md).

## Start a full node

Use an installed `neo-node` on `PATH` or [build it from source](neo-node/README.md).
In the same writable working directory, preview the profile, check the
launch arguments, then start the node in the foreground.

```sh
neo-node --network testnet --role full --show-role
neo-node --network testnet --role full --health-port 8080 --check-config
neo-node --network testnet --role full --health-port 8080
```

In v1.3.0, `--check-config` validates settings without creating the RPC
wallet directory or opening the node's file log. Use `--check-all` in
its place to also probe the storage directory. Both checks preserve
automatic fast sync on fresh storage.

With no profile or environment overrides, expect these settings.

| Setting | Value |
| --- | --- |
| Network magic | `894710606` (`0x3554334E`) |
| MDBX storage | `./data/testnet` relative to the working directory |
| P2P | TCP `20333` |
| JSON-RPC | `127.0.0.1:20332`, CORS disabled |
| Health and metrics | `127.0.0.1:8080` from the explicit flag. The full profile has no default metrics listener. |
| State and indexes | Pruned local state. ApplicationLogs, TokensTracker and dBFT are off. |

The [example TOML](config/config.example.toml) includes **MainNet** storage
and ports. For TestNet, start with the built-in settings above. If you
need overrides, generate a new file with
`neo-node init --role full --output testnet.toml` and add
`--config testnet.toml` to all three commands. Keep `--network testnet`.
Each [role](docs/NODE_ROLES.md) can have a different data directory.

## Follow the first sync

On fresh persistent storage the node normally selects the TestNet NGD
block archive, then catches up over P2P. To start from genesis over P2P,
add `--no-fast-sync` to the check and launch commands before first boot.

If a pre-release v1.3.0 check left `wallets/` in an otherwise unused
ledger directory, preserve it and use `--fast-sync` on the first launch
to request the TestNet archive explicitly. See [bootstrap selection](docs/fast-sync.md#fresh-storage).

In another terminal in the same working directory, watch the local sample
even before HTTP is available.

```sh
neo-node sync-status --storage ./data/testnet --follow
```

Once the listener starts, check liveness and readiness separately.

```sh
curl -fsS http://127.0.0.1:8080/live
curl -i http://127.0.0.1:8080/readyz
```

A 503 can indicate catch-up or another readiness condition. Check the
response and [metrics](docs/METRICS.md) before routing traffic. Keep the
unauthenticated probe on loopback. Stop the foreground node with Ctrl+C.

For interactive monitoring add [`--web`](docs/admin-console.md). A read-only
block explorer uses its own `--explorer` flag. For a host service or container
see [deployment examples](DEPLOYMENT_EXAMPLES.md).
