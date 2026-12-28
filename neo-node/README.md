# neo-node

`neo-node` runs a Neo N3 node. It also generates role profiles, starts
local dBFT networks and reports synchronisation progress.

## Build from a source checkout

Run from the repository root with the [workspace toolchain](../docs/TOOLCHAIN.md).

```sh
cargo build --release --locked -p neo-node
./target/release/neo-node --version
./target/release/neo-node roles
```

On Windows, use `.\target\release\neo-node.exe`. The default build includes
MDBX, the Web console and MCP support. The [crate features](Cargo.toml)
include `full` for NeoFS archive sync and SQLite wallets, and `ai-diagnostics`
for optional model integration. Use `--help` on your binary to check the
available commands.

## Start a local network

```sh
./target/release/neo-node devnet --nodes 4 --web --explorer
```

Choose **1, 4 or 7** validators. [Devnet](../docs/DEVNET.md) provisions local
test identities and starts the nodes. A standalone `--role dev` node does
not produce its own blocks. Enable the [management console](../docs/admin-console.md)
with `--web`, the read-only explorer with `--explorer`, or both. The
[local Agent](../docs/AGENT_GUIDE.md) has a separate `--agent` switch and
requires a dedicated token file.

## Configure a public network node

The built-in `mainnet` and `testnet` profiles work without a TOML file.
For an editable profile, choose a new output path and run the configuration
check with the same network and storage arguments you plan to use at startup.

```sh
./target/release/neo-node init --role full --output testnet.toml
./target/release/neo-node --network testnet --config testnet.toml --storage ./data/testnet --check-config
./target/release/neo-node --network testnet --config testnet.toml --storage ./data/testnet
```

Keep each network in its own directory. To observe this node from another
terminal in the same checkout, run
`./target/release/neo-node sync-status --storage ./data/testnet --follow`.
Before choosing an import source, review [history and snapshot coverage](../docs/fast-sync.md).
A compact snapshot can omit original transaction bodies and witnesses.

See the [example configuration](../config/config.example.toml),
[role requirements](../docs/NODE_ROLES.md), [CLI reference](../docs/CLI_USAGE.md)
and [documentation index](../docs/README.md). See [LICENSE](../LICENSE) for
the workspace licence.
