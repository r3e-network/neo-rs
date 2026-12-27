# Deployment examples

Choose a node deployment and then its monitoring setup. See the
[deployment guide](docs/DEPLOYMENT.md) for details. For native systemd,
launchd and Windows services, start with the read-only
[`neo-node service plan` preview](docs/SYSTEM_INTEGRATION.md).

## Option 1: Docker Compose, node only (testnet by default)

`docker-compose.yml` at the repository root builds the image and starts one
container with persistent volumes, a memory limit and a liveness probe.

```bash
cp -n .env.example .env         # Review the network and ports before startup.
docker compose up -d --build neo-node
docker compose logs --tail 50 neo-node
```

| Endpoint | Address | Notes |
|----------|---------|-------|
| P2P | `0.0.0.0:20333` / `10333` | The only port reachable from other hosts |
| RPC | `127.0.0.1:20332` / `10332` | The built-in listener uses container loopback. Use the [HTTPS override](docs/DEPLOYMENT.md#authenticated-rpc-from-the-host) for host access. |
| Health and metrics | `127.0.0.1:9090` | `/live`, `/healthz`, `/readyz`, `/metrics` |

Choose a scraper that can reach the node's loopback publication (Option 4).

## Option 2: Docker Compose, mainnet deployment package

The [mainnet package](deployment/mainnet/README.md#docker-compose) runs the
node, Prometheus and Grafana together. Prepare its own `.env` with
`GRAFANA_ADMIN_PASSWORD` and `NEO_RPC_USER`. The service also needs a
password file and a server PEM, both readable only by UID 10001. Their
default host paths are `/etc/neo/rpc.password` and `/etc/neo/rpc.pem`.

```bash
cd deployment/mainnet
docker compose config --quiet
docker compose up -d --build
docker compose ps
```

| Endpoint | Address |
|----------|---------|
| P2P | `0.0.0.0:10333` |
| RPC | `https://127.0.0.1:10332` with Basic authentication |
| Node metrics and health | `http://127.0.0.1:9090` serves `/metrics`, `/live` and `/healthz` |
| Prometheus | `127.0.0.1:9091` |
| Grafana | `127.0.0.1:3000`, folder `Neo-RS` |

## Option 3: Native install under systemd

This example uses the MainNet package's `neo-node.service` on a fresh
Linux host. The installer writes a system unit, enables it at boot and
updates supported firewalls. Review it before use. Start at the repository
root and use the profile path the installer copies.

```bash
cargo build --release --locked --features full,ai-first,tee --package neo-node
mkdir -p deployment/mainnet/bin deployment/mainnet/config
cp target/release/neo-node deployment/mainnet/bin/
./target/release/neo-node init --role full --output deployment/mainnet/config/config.toml

cd deployment/mainnet
sudo bash scripts/install.sh
sudoedit /opt/neo-node/config/config.toml
(
  cd /opt/neo-node &&
  sudo -u neo ./bin/neo-node --network mainnet --config config/config.toml \
    --storage data/mainnet --health-port 8080 --check-config
) && sudo systemctl start neo-node
curl -fsS http://127.0.0.1:8080/live
curl -isS http://127.0.0.1:8080/readyz
```

Keep the RPC listener on loopback and review [authentication and TLS](docs/RPC_HARDENING.md)
before starting. The generated `full` profile has no separate metrics
listener. The installed unit serves `/metrics`, `/live` and `/readyz` on
`127.0.0.1:8080`. Allow for initial sync before expecting readiness.

## Option 4: Monitoring

| Where the node runs | Use |
|---------------------|-----|
| Node reachable from the monitoring containers at `host.docker.internal:9090` | [Standalone monitoring stack](monitoring/) |
| `deployment/mainnet/docker-compose.yml` | its own `prometheus` and `grafana` services (scrape `neo-node:9090`) |
| Exchange gateway pair | [Exchange monitoring overlay](docs/EXCHANGE_DEPLOYMENT.md#7-monitor-both-exchange-gateways) scrapes both nodes over the Compose network |
| Linux host with loopback-only metrics | Run the scraper on the host. See the native example below. |

From the repository root, use the following commands for the standalone
stack only. On Linux the Docker host gateway cannot normally reach the
loopback-only publication in Option 1. Check the scrape target before
relying on alerts.

```bash
cp -n monitoring/.env.example monitoring/.env
# Set GRAFANA_ADMIN_PASSWORD in the private monitoring/.env file.
docker compose --env-file monitoring/.env -f monitoring/docker-compose.yml up -d
bash scripts/verify-monitoring.sh
```

Prometheus `127.0.0.1:9091`, Alertmanager `127.0.0.1:9093`, Grafana
`127.0.0.1:3000`. [Alert delivery needs a receiver](docs/MONITORING.md#routing-and-receivers).

For a fresh Linux monitoring installation on the same host as Option 3,
use the native installer from the repository root. For Option 1, substitute
`9090` for `8080` in both commands. The verifier expects the full stack,
including Alertmanager. The MainNet and exchange bundles have separate
checks.

```bash
sudo env NODE_METRICS_TARGET=127.0.0.1:8080 bash scripts/setup-monitoring.sh
NODE_URL=http://127.0.0.1:8080 bash scripts/verify-monitoring.sh
```

## Verifying a running node

Use port `8080` for Option 3. The following examples use the Compose defaults.

```bash
# Liveness and readiness
curl -sf http://127.0.0.1:9090/live
curl -s  http://127.0.0.1:9090/healthz | jq .      # "healthy", heights, "lag", "max_lag"

# Key series
curl -s http://127.0.0.1:9090/metrics | grep -E '^neo_(block_height|header_height|connections) '

# Useful PromQL once Prometheus is up
#   neo_header_height - neo_block_height                sync lag
#   deriv(neo_block_height[5m]) * 60                     blocks per minute
```

## Checklist

- [ ] RPC credentials set (the node refuses `CHANGE_ME` and similar placeholders)
- [ ] RPC and metrics host ports bound to loopback, only P2P exposed externally
- [ ] Liveness probe on `/live`, readiness on `/healthz` (not the other way round)
- [ ] Grafana password set; no `admin/admin`
- [ ] Alertmanager webhooks point at a running receiver
- [ ] `[execution] profiling = true` if you want the latency panels and rules
- [ ] Backups scheduled (`neo-node db backup` / `deployment/mainnet/scripts/backup.sh`: consistent MDBX backup) and a restore rehearsed with `scripts/restore-backup.sh`
