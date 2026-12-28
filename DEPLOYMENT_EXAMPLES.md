# Deployment examples

Choose one deployment at a time. The native examples use neo-rs v1.3
with `neo-node` on `PATH` and a writable working directory. For source
builds see the [node README](neo-node/README.md).

## Local private network

```sh
neo-node devnet --nodes 4 --web --explorer
```

Use `1`, `4` or `7` validators. The default network directory is
`.neo-devnet/<nodes>`. Restart with the same directory to reuse the chain.
[`--web`](docs/admin-console.md) starts the authenticated management
console. `--explorer` independently starts the read-only block browser.
See [private networks](docs/DEVNET.md) for ports, login and node controls.
Keep generated test identities separate from production.

## Public full node

For [TestNet](TESTNET-DEPLOYMENT-GUIDE.md), use its built-in profile and
`./data/testnet`. To run a MainNet full node instead, use the following
commands in a separate working directory.

```sh
neo-node --network mainnet --role full --storage ./data/mainnet --health-port 8080 --check-config
neo-node --network mainnet --role full --storage ./data/mainnet --health-port 8080
```

For a directory probe, replace `--check-config` with `--check-storage`.
Use `--check-all` for both checks. A writable probe can create a missing
directory or test an existing one with a temporary file. With
`--storage-read-only` the directory must already exist. These checks
leave the database closed. See [CLI preflight](docs/CLI_USAGE.md#preflight-checks-without-starting-networking).

Fresh MainNet storage normally selects a signed compact snapshot.
Choose [history and index coverage](docs/fast-sync.md#choose-a-source)
before the first boot. To watch progress from a second terminal in the
same directory, run `neo-node sync-status --storage ./data/mainnet --follow`.

## Preview an operating system service

Use an existing directory dedicated to this instance. The plan below
shows how the service would run with TestNet data under `./data/testnet`.
It leaves the service manager unchanged.

```sh
neo-node service plan --name testnet --work-dir . -- --network testnet --role full --health-port 8080
```

Check the executable, account, working directory and ports. Stop a
foreground copy before handing the directory to a service. See
[systemd, launchd and Windows services](docs/SYSTEM_INTEGRATION.md)
for installation, startup and status checks. Each instance needs its
own writable storage and non-conflicting listeners.

## Docker Compose

From the repository root on a Docker host, review the
[Compose file](docker-compose.yml) and [environment options](.env.example).
With no overrides the root project starts one TestNet node using
`/data/testnet` on a named volume. Check any existing `.env` and volumes
before starting.

```sh
docker compose config --quiet
docker compose up -d --build neo-node
docker compose logs --tail 50 neo-node
```

The root project publishes both networks' P2P ports on the host.
It publishes health and metrics at `127.0.0.1:9090` by default.
The built-in RPC listener uses container loopback. For access from the
host follow [authenticated RPC](docs/DEPLOYMENT.md#authenticated-rpc-from-the-host).

The [MainNet deployment](deployment/mainnet/README.md#docker-compose)
has a separate Compose project with TLS, RPC credentials, Prometheus
and Grafana. Prepare its files before launch. For an exchange, use
[the exchange deployment](docs/EXCHANGE_DEPLOYMENT.md) and keep signing
outside the node.

## Verify and monitor

Once the native listener is available, check liveness and readiness.
For the root Compose project substitute port `9090`.

```sh
curl -fsS http://127.0.0.1:8080/live
curl -i http://127.0.0.1:8080/readyz
```

Inspect the readiness response before routing clients. Keep these
unauthenticated endpoints on a trusted network. Choose a
[monitoring setup](docs/MONITORING.md) whose scraper can reach the node.
For authenticated local tools see [Agent setup](docs/AGENT_GUIDE.md).
