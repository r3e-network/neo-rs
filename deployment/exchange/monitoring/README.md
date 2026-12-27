# Exchange alerts

The [exchange monitoring overlay](../compose.monitoring.yml) loads only
[alerts.yml](alerts.yml) as its rule file. Keep [alerts.test.yml](alerts.test.yml)
beside it for development and CI. The fixture uses synthetic samples at the
same 15-second interval as the two gateway scrapes.

With Prometheus 3.5.0 tools installed, run from this directory.

```sh
promtool check rules alerts.yml
promtool test rules alerts.test.yml
```

Alternatively, with the pinned image already cached, run the tests offline
from this directory. The container sees just the two input files from the
checkout and needs no running node, credentials or monitoring service.

```sh
docker run --network none --pull never --rm --entrypoint /bin/promtool \
  --read-only --tmpfs /prometheus:rw,nosuid,noexec,size=8m \
  --tmpfs /tmp:rw,nosuid,noexec,size=32m --workdir /checks \
  --mount "type=bind,source=$PWD/alerts.yml,target=/checks/alerts.yml,readonly" \
  --mount "type=bind,source=$PWD/alerts.test.yml,target=/checks/alerts.test.yml,readonly" \
  prom/prometheus:v3.5.0 test rules alerts.test.yml
```

The tests assert firing and recovery for every rule, including staggered
outages, separate index failures, threshold equality and five-minute
counter windows. Update the expected instance labels and annotations if you
rename a gateway or change alert wording. See the deployment guide for
[live scrape and readiness checks](../../../docs/EXCHANGE_DEPLOYMENT.md#7-monitor-both-exchange-gateways).

The overlay uses Prometheus on host loopback port `9092`. Its
`neo-exchange-custody` group has 12 rules for the two gateway targets.
`NeoExchangeRoleUnavailable` fires after two minutes of successful scrapes
without `neo_node_role_ready{role="exchange"} == 1`. Check that the node runs
`--role exchange` and serves the current metric set. Compare its sampled height
with both indexers, then check `/readyz` before restoring traffic. A failed
scrape is covered by `NeoExchangeMetricsDown`.
Use the deployment guide's checks for this stack. The standalone
`scripts/verify-monitoring.sh` expects Prometheus on `9091`, a different
set of rules and a connected Alertmanager. In this deployment `9091`
belongs to gateway B's probe and the overlay has no alert receiver.
