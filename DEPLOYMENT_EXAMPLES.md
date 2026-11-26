# Deployment examples

Four ways to run the node, from a developer machine to a mainnet server, plus
the monitoring that goes with each. Details for every option are in
[docs/DEPLOYMENT.md](docs/DEPLOYMENT.md); this page is the index.

## Option 1: Docker Compose, node only (testnet by default)

`docker-compose.yml` at the repository root builds the image and starts one
container with persistent volumes, a memory limit and a liveness probe.

```bash
cp .env.example .env            # NEO_NETWORK, ports, limits; see the comments inside
docker compose up -d --build neo-node
docker compose logs -f neo-node
```

| Endpoint | Address | Notes |
|----------|---------|-------|
| P2P | `0.0.0.0:20333` / `10333` | The only port reachable from other hosts |
| RPC | `127.0.0.1:20332` / `10332` | Loopback; `NEO_RPC_BIND=0.0.0.0` only behind an authenticating proxy |
| Health and metrics | `127.0.0.1:9090` | `/live`, `/healthz`, `/readyz`, `/metrics` |

Run the stack from [monitoring/](monitoring/) next to it (Option 4).

## Option 2: Docker Compose, mainnet deployment package

`deployment/mainnet/` is the production package: hardened profiles, the image
build, Prometheus and Grafana in the same compose project, and install, backup,
health-check and migration scripts for the native path. The deployment
stack has its own environment file:

```bash
cd deployment/mainnet
cp .env.example .env                           # then set GRAFANA_ADMIN_PASSWORD
cp config/mainnet-docker.toml config/mainnet.local.toml
$EDITOR config/mainnet.local.toml                # rpc.rpc_user / rpc.rpc_pass
$EDITOR docker-compose.yml                       # point the bind mount at mainnet.local.toml
docker compose up -d --build
docker compose ps
```

| Endpoint | Address |
|----------|---------|
| P2P | `0.0.0.0:10333` |
| RPC | `127.0.0.1:10332` (credentials required; the node refuses the shipped placeholder) |
| Node metrics and health | `127.0.0.1:9090` (metrics), container port 8080 (health) |
| Prometheus | `127.0.0.1:9091` |
| Grafana | `127.0.0.1:3000`, folder `Neo-RS` |

## Option 3: Native install under systemd

Build a stripped binary and run the package's installer on a Linux host:

```bash
cargo build --profile production --features full --package neo-node
mkdir -p deployment/mainnet/bin
cp target/production/neo-node deployment/mainnet/bin/

# on the server, from deployment/mainnet/
sudo ./scripts/install.sh                        # user, directories, hardened unit, firewall
sudo nano /opt/neo-node/config/mainnet-production.toml   # rpc_user / rpc_pass
sudo systemctl start neo-node
./scripts/healthcheck.sh
```

The unit starts the node with `--health-port 8080`: `/live` is the liveness
probe, `/healthz` answers 503 while the header lag is over the limit. Metrics
are on `127.0.0.1:9090`. For monitoring on the same host run Option 4 without
Docker: `sudo scripts/setup-monitoring.sh` (from the repository root).

## Option 4: Monitoring

| Where the node runs | Use |
|---------------------|-----|
| Root compose, systemd, or a bare binary on the Docker host | `monitoring/docker-compose.yml` (scrapes `host.docker.internal:9090`) |
| `deployment/mainnet/docker-compose.yml` | its own `prometheus` and `grafana` services (scrape `neo-node:9090`) |
| Linux host without Docker | `scripts/setup-monitoring.sh`, then `scripts/verify-monitoring.sh` |

```bash
cp monitoring/.env.example monitoring/.env        # set GRAFANA_ADMIN_PASSWORD
cd monitoring && docker compose up -d
GRAFANA_AUTH=admin:<password> ../../scripts/verify-monitoring.sh
```

Prometheus `127.0.0.1:9091`, Alertmanager `127.0.0.1:9093`, Grafana
`127.0.0.1:3000`. Alert delivery needs a receiver: see
[docs/MONITORING.md](docs/MONITORING.md#routing-and-receivers).

## Verifying a running node

```bash
# Liveness and readiness
curl -sf http://127.0.0.1:9090/live
curl -s  http://127.0.0.1:9090/healthz | jq .      # "healthy", heights, "lag", "max_lag"

# Key series
curl -s http://127.0.0.1:9090/metrics | grep -E '^neo_(block_height|header_height|connections) '

# Useful PromQL once Prometheus is up
#   neo_header_height - neo_block_height                sync lag
#   rate(neo_block_height[5m]) * 60                     blocks per minute
#   neo_storage_read_cache_hits_total
#     / (neo_storage_read_cache_hits_total + neo_storage_read_cache_misses_total)
```

## Checklist

- [ ] RPC credentials set (the node refuses `CHANGE_ME` and similar placeholders)
- [ ] RPC and metrics listeners bound to loopback; only P2P published
- [ ] Liveness probe on `/live`, readiness on `/healthz` (not the other way round)
- [ ] Grafana password set; no `admin/admin`
- [ ] Alertmanager webhooks point at a running receiver
- [ ] `[execution] profiling = true` if you want the latency panels and rules
- [ ] Backups scheduled (`deployment/mainnet/scripts/backup.sh`: one RocksDB checkpoint per store) and a restore rehearsed with `scripts/restore-backup.sh`
