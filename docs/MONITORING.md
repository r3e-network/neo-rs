# Monitoring and alerting

The repository ships a ready-made Prometheus, Alertmanager and Grafana stack.
It scrapes the node's `/metrics` listener, evaluates the [alert rules](#alerts)
for the node and host, and provisions five Grafana dashboards.

The metric names, routes and limits below are checked by tests in
`neo-node/src/ops/metrics/tests.rs`. Every PromQL expression in `monitoring/` must
query a family the node exports, and `docs/METRICS.md` must document exactly
the families the node exports.

## Prerequisite: expose the node's metrics

The node serves metrics on an unauthenticated listener bound to `127.0.0.1`.
Open it with a profile section:

```toml
[telemetry.metrics]
enabled = true
port = 9090
bind_address = "127.0.0.1"
```

or with `--health-port 9090` / `NEO_HEALTH_PORT=9090`. Confirm it:

```bash
curl -sf http://127.0.0.1:9090/live && curl -s http://127.0.0.1:9090/metrics | head -n 3
```

## The two stacks

| Stack | For a node running... | Scrapes | Compose file |
|-------|-----------------------|---------|--------------|
| `monitoring/` | on the Docker host, under systemd, or from the root `docker-compose.yml` | `host.docker.internal:9090` | `monitoring/docker-compose.yml` |
| `deployment/mainnet/` | as the `neo-node` service of the mainnet deployment stack | `neo-node:9090` | `deployment/mainnet/docker-compose.yml` |

Both bind every UI to `127.0.0.1` only. Reach Grafana from another machine
through an SSH tunnel or a reverse proxy that adds authentication:

```bash
ssh -L 3000:127.0.0.1:3000 -L 9091:127.0.0.1:9091 -L 9093:127.0.0.1:9093 node-host
```

## Start the `monitoring/` stack

```bash
cp monitoring/.env.example monitoring/.env     # set GRAFANA_ADMIN_PASSWORD
cd monitoring
docker compose up -d

# Or from the repository root, with the password exported
GRAFANA_ADMIN_PASSWORD=... make compose-monitor
make compose-monitor-down
```

There is no default Grafana password: `docker compose` refuses to start
without `GRAFANA_ADMIN_PASSWORD` in the environment or in `monitoring/.env`.

| Service | Image | Address | Purpose |
|---------|-------|---------|---------|
| Prometheus | `prom/prometheus:v3.5.0` | `http://127.0.0.1:9091` | Scrapes every 15 s, keeps 30 days, evaluates the alert rules every 15 s |
| Alertmanager | `prom/alertmanager:v0.28.1` | `http://127.0.0.1:9093` | Groups and routes firing alerts |
| Grafana | `grafana/grafana:11.5.3` | `http://127.0.0.1:3000` | Datasource `prometheus` and the dashboards, provisioned on start |
| node-exporter | `prom/node-exporter:v1.8.2` | `http://127.0.0.1:9100` | Host CPU, memory and filesystem |

`9090` is deliberately left to the node itself.

On a Linux host that binds the node to `127.0.0.1` only, `host.docker.internal`
resolves to the Docker bridge gateway and cannot reach it. Either change the
`neo-node` target in `monitoring/prometheus/prometheus.yml` to the bridge
address and bind the node's listener to it as well, or give Prometheus
`network_mode: host`.

## Dashboards

Provisioned into the `Neo N3` folder (deployment stack: `Neo-RS`):

| Dashboard | Panels |
|-----------|--------|
| Neo-RS Blockchain | Block and header height, sync lag, peers, blocks per second, mempool, P2P timeouts, dBFT recovery, witness cooldowns |
| Neo Node - Execution Latency | Profiling on/off, fast path mode, MPT stage and native hook time, speculative vs serial time, write-buffer flushes |
| Neo Node - Resource Utilization | Storage volume free/used, read cache and state root cache entries, host CPU/memory/filesystem |
| Neo Node - Throughput | Blocks per second, header lag, fast path eligibility, read cache hit ratio, write-buffer throughput, speculative execution |
| Neo-RS Cache Performance | Block read cache and state-root node cache hit ratios, resident entries, prefetch, warm state root |

The blockchain dashboards in both stacks show [dBFT recovery](NODE_ROLES.md#consensus-recovery) and [local witness cooldowns](admin-console.md#witness-timeouts). Check the target's `up` series first. An unreachable node contributes no current values to the two status panels. A candidate can be healthy while it waits for election. Compare heartbeat age with block height and peer count before restarting a worker.

The five-minute plots estimate events from cumulative counters. A repeated check of an already isolated version counts as a hit without another VM timeout. One unsigned transaction can have multiple signed versions. Read-only preflight delays do not create isolations.

Dashboards are read-only in the UI (`allowUiUpdates: false`); edit the JSON in
`monitoring/grafana/dashboards/` so the change survives. Grafana reloads the
files every 30 s.

The Latency dashboard is flat unless `[execution] profiling = true` in the node
profile; the `Execution profiling` panel shows `0` in that case. The host panels
are empty if you remove the node-exporter service.

## Alerts

Rules live in `monitoring/prometheus/alerts/`. Thresholds are starting points:
`HighHeaderLag` uses 300 blocks to match the default readiness limit
(`NEO_HEALTH_MAX_HEADER_LAG`), and `MempoolSaturation` uses 5000 transactions,
a tenth of the shipped profile's capacity.

### Chain, network and execution (`neo-blockchain.yml`)

| Alert | Severity | Fires when |
|-------|----------|------------|
| `NodeMetricsDown` | critical | The metrics endpoint could not be scraped for 2 minutes |
| `BlockSyncStalled` | critical | For 5 consecutive minutes, a successful scrape reports a height no higher than 10 minutes earlier |
| `HighHeaderLag` | warning | Block persistence is more than 300 blocks behind the headers for 10 minutes |
| `WitnessWorkerOverdue` | warning | A custom witness check on a reachable node is still running at least 30 seconds past its deadline |
| `TrialWorkerOverdue` | warning | An application simulation on a reachable node is still running at least 30 seconds past its reply deadline |
| `BlockVmExecutionDelayed` | warning | A tracked block VM attempt on a reachable node has run for at least 30 seconds |
| `SustainedWitnessDeferrals` | warning | A reachable node defers at least one check per second on average over 2 minutes, sustained for 2 minutes |
| `MempoolSaturation` | warning | More than 5000 transactions in the mempool for 10 minutes |
| `FastPathVerificationMismatch` | warning | A direct-dispatch transfer produced a different fingerprint than the canonical interpreter in the last hour |
| `NoPeers` | critical | No P2P connections for 2 minutes |
| `LowPeerCount` | warning | Fewer than 3 peers for 10 minutes |
| `P2PTimeoutsHigh` | warning | More than one P2P timeout per second for 10 minutes |
| `ConsensusWorkerUnresponsive` | warning | The local dBFT worker reports an unresponsive state for 15 seconds |
| `ConsensusRecoveryExhausted` | critical | The worker restart budget is exhausted |
| `ConsensusWorkerRestarted` | warning | At least one local dBFT worker restart was observed in the last 5 minutes |

The three duration alerts measure a single outstanding operation. They fire on the first qualifying sample. Check CPU pressure and storage latency. For a [block VM attempt](admin-console.md#block-vm-activity), compare the observed height and transaction ID with local block progress. The alert alone cannot establish that a transaction is invalid or authorize a restart.

`SustainedWitnessDeferrals` counts local checks, including withdrawal preflight. Review the [signed versions](admin-console.md#witness-timeouts), client retry intervals and node load before making a policy change. Adjust the threshold to the traffic on this node.

The recovery counters belong to the current process. Check the supervisor log for process replacements. Compare the tip with an independent node on the same network before taking a validator offline. A peer count does not measure voting quorum. See [consensus recovery](NODE_ROLES.md#consensus-recovery).

### Persistence and execution (`neo-performance.yml`)

Only evaluated on live data when profiling is on; otherwise the counters stay
flat and the rules stay silent.

| Alert | Severity | Fires when |
|-------|----------|------------|
| `SlowMptStage` | warning | One MPT stage takes more than half of the wall-clock time for 10 minutes |
| `SlowNativeHooks` | warning | One native hook phase takes more than a fifth of the wall-clock time for 10 minutes |
| `SpeculativeConflictsHigh` | info | More than a quarter of the speculative blocks conflict for 15 minutes |

### Host and storage (`neo-resources.yml`)

| Alert | Severity | Fires when |
|-------|----------|------------|
| `HostMemoryHigh` | critical | Host memory usage above 90% for 5 minutes |
| `HostCpuHigh` | warning | Host CPU usage above 90% for 10 minutes |
| `DiskSpaceLow` | warning | Less than 20% free on the chain data volume for 5 minutes |
| `DiskSpaceCritical` | critical | Less than 10% free on the chain data volume for 2 minutes |

`HostMemoryHigh` and `HostCpuHigh` read node-exporter. They describe the whole
host, not the memory limit of a container the node cannot see.

### Routing and receivers

`monitoring/alertmanager/alertmanager.yml` groups by `alertname`, `cluster` and
`service`, waits 10 s before the first notification and repeats every 12 hours.
`severity: critical` goes to `neo-critical` and to the default receiver,
`severity: warning` to `neo-warning`, everything else to `neo-team`. A critical
alert inhibits a warning with the same `alertname` on the same `instance`.

All three receivers are webhook receivers pointing at
`http://alertmanager-webhook:5001/neo[/critical|/warning]`. That host is not
started by the stack: add a service named `alertmanager-webhook` to
`monitoring/docker-compose.yml` that relays to Slack, PagerDuty, e-mail or
your incident tool, or replace the URLs with your own receiver. `localhost` is
the Alertmanager container itself and is never a valid target here.

Test the path end to end:

```bash
curl -X POST http://127.0.0.1:9093/api/v2/alerts \
  -H 'Content-Type: application/json' \
  -d '[{"labels":{"alertname":"TestAlert","severity":"warning","instance":"manual"}}]'
```

## Native installation (no containers)

`scripts/setup-monitoring.sh` installs Prometheus, Alertmanager and Grafana
from their release archives as systemd services and renders the repository
configuration for a node on the same host:

```bash
sudo scripts/setup-monitoring.sh              # installs into /usr/local/bin, /etc, /var/lib
sudo systemctl start prometheus alertmanager grafana-server
scripts/verify-monitoring.sh                  # checks every endpoint, the target and the rules
```

The rendered `/etc/prometheus/prometheus.yml` is `monitoring/prometheus/prometheus.yml`
with `host.docker.internal` replaced by `127.0.0.1` and the Prometheus UI moved
to port `9091`, because the node itself owns `9090`. The script refuses to
install over an existing `/etc/prometheus` without `--force`.

## Verify

```bash
# The node
curl -s http://127.0.0.1:9090/healthz | jq .

# Prometheus sees the target and loaded the rules
curl -s 'http://127.0.0.1:9091/api/v1/targets?state=active' | jq '.data.activeTargets[] | {job, health}'
curl -s http://127.0.0.1:9091/api/v1/rules?type=alert | jq '.data.groups[].name'

# Alertmanager is linked from Prometheus
curl -s http://127.0.0.1:9091/api/v1/alertmanagers | jq '.data.activeAlertmanagers'
```

Prometheus reloads its configuration and rules without a restart:

```bash
curl -X POST http://127.0.0.1:9091/-/reload
```

## Troubleshooting

| Symptom | Cause and fix |
|---------|---------------|
| `NodeMetricsDown` fires, `curl 127.0.0.1:9090/metrics` works on the host | The Prometheus container cannot reach the node's loopback listener. See the Linux note above. |
| Target `DOWN` with `connection refused` | The listener is not open: enable `[telemetry.metrics]` or pass `--health-port`. Check the port in the `neo-node` job matches the node's. |
| Panels show "No data" for `neo_mpt_*` / `neo_native_hook_*` | Expected with profiling off; set `[execution] profiling = true`. |
| Panels show "No data" for `node_*` series | node-exporter was removed from the compose file, or it cannot read `/proc` (Windows and macOS hosts). |
| Grafana shows an empty folder | Check that `monitoring/grafana/dashboards/` is mounted and that `docker compose logs grafana` has no provisioning errors. |
| `GRAFANA_ADMIN_PASSWORD is required` | Export the variable or create `monitoring/.env` from `monitoring/.env.example`. |
| Alerts fire but nothing arrives | The `alertmanager-webhook` receiver is not running; see "Routing and receivers". |
| `HighHeaderLag` while importing a snapshot | Expected. The same condition makes `/healthz` answer 503; use `/live` for restart probes. |
| Port `9090` already in use by a previous Prometheus install | The stack's Prometheus listens on `9091`; remove the old service or change the mapping. |

## Related

- [METRICS.md](METRICS.md): every metric family, label set and health route.
- [DEPLOYMENT.md](DEPLOYMENT.md): container and systemd deployment.
- [OPERATIONS.md](OPERATIONS.md): day-to-day signals to watch.
- `deployment/mainnet/monitoring/`: the same stack for the mainnet deployment compose file.
