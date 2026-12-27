# Monitoring stack

Prometheus, Alertmanager, Grafana and node-exporter for a node that runs
outside this compose project: on the Docker host, under systemd, or in the
`docker-compose.yml` at the repository root. The mainnet deployment has its own
copy under `deployment/mainnet/monitoring/`.

The full guide is [docs/MONITORING.md](../docs/MONITORING.md); every metric is
listed in [docs/METRICS.md](../docs/METRICS.md).

## Start

```bash
# 1. The node must expose its metrics listener
#    ([telemetry.metrics] enabled = true, port 9090, or --health-port 9090)
curl -sf http://127.0.0.1:9090/live

# 2. The stack (no default Grafana password)
cp monitoring/.env.example monitoring/.env     # set GRAFANA_ADMIN_PASSWORD
cd monitoring && docker compose up -d
# or, from the repository root:
GRAFANA_ADMIN_PASSWORD=... make compose-monitor
```

| Service | Address |
|---------|---------|
| Grafana | `http://127.0.0.1:3000` (folder `Neo N3`) |
| Prometheus | `http://127.0.0.1:9091` |
| Alertmanager | `http://127.0.0.1:9093` |
| node-exporter | `http://127.0.0.1:9100` |

`9090` stays with the node. Everything is bound to `127.0.0.1`.

## Layout

```
monitoring/
├── docker-compose.yml
├── .env.example
├── prometheus/
│   ├── prometheus.yml          # scrapes host.docker.internal:9090
│   └── alerts/                 # rules grouped by subsystem
│       ├── neo-blockchain.yml  # sync, dBFT recovery, peers, mempool, fast path
│       ├── neo-performance.yml # MPT stages, native hooks, speculation
│       └── neo-resources.yml   # host CPU/memory, chain data volume
├── alertmanager/
│   └── alertmanager.yml        # routes by severity to http://alertmanager-webhook:5001
└── grafana/
    ├── datasources.yml         # uid `prometheus`
    ├── dashboards.yml          # file provider, reloaded every 30 s
    └── dashboards/
        ├── blockchain.json
        ├── latency.json
        ├── resource-utilization.json
        ├── throughput.json
        └── cache-performance.json
```

## Before you rely on the alerts

- `alertmanager-webhook` is not started by this stack. Add a service with that
  name that relays to your chat, pager or ticketing tool, or edit
  `alertmanager/alertmanager.yml`.
- `BlockSyncStalled` fires when a reachable node reports a height at or below
  its height ten minutes earlier for five consecutive minutes. Compare with
  another node and check for a recent restore. Grafana shows the net change
  per second over five minutes for each node. The 15-second scrape interval
  is independent of the network's block interval.
- `HighHeaderLag` applies above 300 blocks, the default readiness limit.
  Adjust the rule and panel thresholds if you change the limit.
- `NoPeers` and `LowPeerCount` warn about zero and fewer than three P2P
  connections respectively. Adjust them for your topology. A single-validator
  private network can run without peers. Check validator participation
  separately to assess quorum.
- `neo_mpt_*` and `neo_native_hook_*` panels and rules need
  `[execution] profiling = true` in the node profile.

## Checks

Run the tests in `neo-node/src/ops/metrics/tests/` to check exported metric
names, bind mount sources and the Grafana datasource.

```bash
cargo test -p neo-node --features full metrics::tests
```
