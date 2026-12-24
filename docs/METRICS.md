# Metrics and health endpoints

`neo-node` exposes one unauthenticated HTTP listener that serves health and
Prometheus metrics. Because nothing gates the routes, it binds `127.0.0.1` by
default and reports only values a scraper needs (no filesystem paths, no keys).

## Enabling the listener

Either of the following opens it:

- a command line flag / environment variable: `--health-port <port>` or
  `NEO_HEALTH_PORT=<port>`;
- a profile section:

  ```toml
  [telemetry.metrics]
  enabled = true
  port = 9090
  bind_address = "127.0.0.1"
  ```

Related settings:

| Setting | Default | Meaning |
|---------|---------|---------|
| `--health-bind` / `NEO_HEALTH_BIND` | `127.0.0.1` | Bind address (must be an IP literal) |
| `[telemetry.metrics] port` | `9090` | Port when the section does not set one |
| `--health-max-header-lag` / `NEO_HEALTH_MAX_HEADER_LAG` | `300` | Header lag at which readiness fails; `0` disables the check |

When the flag and the profile name different sockets, both listeners open: a
container can keep its health check on a private port while a scraper reaches
the profile's. Bind another address only for a trusted scraper that cannot
reach the node over loopback.

## Routes

| Route | Kind | Response |
|-------|------|----------|
| `GET /live` | Liveness | `200 {"live":true}` for as long as the process runs |
| `GET /healthz`, `GET /readyz` | Readiness | JSON document; `503` while the header lag exceeds the limit |
| `GET /health`, `GET /ready` | Readiness aliases | Same document as `/healthz` |
| `GET /metrics` | Metrics | Prometheus text format, `version=0.0.4` |

Use `/live` for restart probes and `/healthz` (or `/readyz`) for load balancer
and orchestration readiness. A restart probe pointed at `/healthz` would
recycle a node for the whole time it is still synchronising.

Readiness document:

```json
{
  "healthy": true,
  "current_height": 1234567,
  "header_height": 1234567,
  "lag": 0,
  "max_lag": 300,
  "rpc_enabled": true
}
```

`max_lag` is `null` when the lag check is disabled. Every route is GET only.

```bash
curl -s http://127.0.0.1:9090/live
curl -s http://127.0.0.1:9090/healthz | jq .
curl -s http://127.0.0.1:9090/metrics | head
```

## Metric families

Most metric families are written directly (`neo-node/src/ops/metrics/prometheus.rs`
and `telemetry.rs`), while the JSON-RPC counters are gathered from the shared
Prometheus registry (`neo-rpc-server`). Every label set is bounded by
construction, so the exposition cannot grow with chain activity.

### Node and chain

| Metric | Type | Meaning |
|--------|------|---------|
| `neo_node_info` | gauge | Constant `1`; carries the node name and version as the labels `name` and `version` |
| `neo_block_height` | gauge | Highest block persisted |
| `neo_header_height` | gauge | Highest header seen |
| `neo_verified_height` | gauge | Highest block verified by the header sync |
| `neo_mempool_verified` | gauge | Verified transactions in the mempool |
| `neo_mempool_unverified` | gauge | Unverified transactions in the mempool |
| `neo_connections` | gauge | Active P2P connections |
| `neo_timeouts_total` | counter | P2P timeouts since process start |
| `neo_storage_free_bytes` | gauge | Free space on the volume holding the configured storage path |
| `neo_storage_total_bytes` | gauge | Size of that volume |

Free share of that volume:

```promql
neo_storage_free_bytes / neo_storage_total_bytes
```

### dBFT consensus and SecureSign

Counters and gauges tracking live validator dBFT participation and remote
SecureSign enclave/gateway signing latency.

| Metric | Type | Meaning |
|--------|------|---------|
| `neo_consensus_commits_total` | counter | Total dBFT `Commit` messages broadcast by this validator |
| `neo_consensus_last_commit_timestamp_seconds` | gauge | Unix timestamp of the latest dBFT `Commit` broadcast |
| `neo_consensus_primary_proposals_total` | counter | Total dBFT `PrepareRequest` proposals broadcast as primary |
| `neo_consensus_view_changes_total` | counter | Total dBFT view changes observed by this validator |
| `neo_consensus_height` | gauge | Current dBFT consensus round block height |
| `neo_consensus_view` | gauge | Current dBFT consensus view number |
| `neo_securesign_rpcs_total` | counter | Total SecureSign remote signing RPCs attempted |
| `neo_securesign_errors_total` | counter | Total SecureSign remote signing RPC errors |
| `neo_securesign_slow_rpcs_total` | counter | Total SecureSign signing RPCs exceeding the slow threshold |
| `neo_securesign_rpc_duration_ms_sum` | counter | Cumulative SecureSign signing RPC latency in milliseconds |
| `neo_securesign_last_rpc_duration_ms` | gauge | Latency of the most recent SecureSign signing RPC in milliseconds |
| `neo_securesign_keepalive_up` | gauge | `1` when the latest SecureSign readiness/keepalive probe returned `Single` |

### JSON-RPC server

| Metric | Type | Meaning |
|--------|------|---------|
| `neo_rpc_requests_total` | counter | Total HTTP/WebSocket JSON-RPC requests handled |
| `neo_rpc_errors_total` | counter | JSON-RPC requests that returned an error response |

### Execution fast path

Direct native NEP-17 dispatch (`[execution] mode = "auto"` or `"verify"`).

| Metric | Type | Labels | Meaning |
|--------|------|--------|---------|
| `neo_fast_path_mode` | gauge | `mode` = `canonical`, `auto`, `verify` | `1` for the active execution mode |
| `neo_fast_path_direct_attempts_total` | counter | | Direct dispatches that ran, including faulted ones |
| `neo_fast_path_direct_outcomes_total` | counter | `outcome` = `halt`, `fault` | Direct dispatches by final VM state |
| `neo_fast_path_eligibility_declines_total` | counter | | Parsed transfers rejected by the eligibility checks |
| `neo_fast_path_eligibility_decline_reasons_total` | counter | `reason` = `engine_state`, `native_unavailable`, `participant_kind`, `fixed_fee_whitelist`, `instruction_budget` | Declines per check |
| `neo_fast_path_canonical_fallbacks_total` | counter | | Verify-mode executions that fell back to the canonical interpreter |
| `neo_fast_path_verification_mismatches_total` | counter | | Dual executions whose direct and canonical fingerprints diverged; any increase is a correctness signal |

### Speculative parallel execution

`[execution] parallel_enabled = true`.

| Metric | Type | Labels | Meaning |
|--------|------|--------|---------|
| `neo_parallel_speculative_blocks_total` | counter | | Blocks whose transactions ran speculatively |
| `neo_parallel_speculative_transactions_total` | counter | | Speculative runs, including those later discarded |
| `neo_parallel_conflicts_total` | counter | | Speculative runs rejected by ordered validation |
| `neo_parallel_reexecutions_total` | counter | | Transactions re-executed serially after a conflict |
| `neo_parallel_serial_fallbacks_total` | counter | | Blocks routed to the serial loop while parallel execution was enabled |
| `neo_parallel_seconds_total` | counter | `phase` = `speculative`, `serial` | Wall-clock seconds in the scheduler |

### Storage acceleration

| Metric | Type | Labels | Meaning |
|--------|------|--------|---------|
| `neo_storage_acceleration_enabled` | gauge | `component` = `write_buffer` | Whether the active store runs the component and reports telemetry |
| `neo_storage_write_buffer_{flushes,operations_written,bytes_written}_total` | counter | | Write-batch buffer flushes |
| `neo_storage_write_buffer_flush_seconds_total` | counter | | Cumulative flush time |
| `neo_storage_write_buffer_flush_timeouts_total` | counter | | Flushes triggered by the delay timeout |
| `neo_storage_write_buffer_pending_{operations,bytes}` | gauge | | Buffered and not yet flushed |
| `neo_state_root_node_cache_enabled` | gauge | | Whether the state-root node cache is active |
| `neo_state_root_node_cache_{hits,misses}_total` | counter | | State-root MPT node lookups |
| `neo_state_root_node_cache_{entries,capacity}` | gauge | | Resident and configured entries |
| `neo_state_root_warm_root_{nodes,bytes}` | gauge | | Nodes and bytes retained for the warm state root |

### Profiling timers

These only advance with `[execution] profiling = true`;
`neo_execution_profiling_enabled` tells a dashboard whether they are live.

| Metric | Type | Labels | Meaning |
|--------|------|--------|---------|
| `neo_execution_profiling_enabled` | gauge | | `1` when profiling is accumulating |
| `neo_mpt_stage_seconds_total` | counter | `stage` = `update`, `commit`, `root_hash`, `hash`, `serialization`, `hash256`, `node_cache`, `node_read`, `node_deserialize`, `node_encode`, `node_write` | MPT persistence time per stage |
| `neo_native_hook_seconds_total` | counter | `phase` = `on_persist`, `post_persist` | Native hook time per block phase |
| `neo_native_hook_empty_block_seconds_total` | counter | `phase` | The empty-block subset of the above |

The stages and phases nest (`update` contains the others), so compare shares
rather than summing them.

## Useful queries

```promql
# Sync lag in blocks (same value `/healthz` reports as `lag`)
neo_header_height - neo_block_height

# Blocks persisted per minute
rate(neo_block_height[5m]) * 60

# Share of wall-clock time per MPT stage (profiling must be on)
rate(neo_mpt_stage_seconds_total[5m])
```

## Guards

`neo-node/src/ops/metrics/tests/` keeps the documentation honest: every metric
name above is compared with the exported exposition, and every PromQL
expression in `monitoring/` (dashboards and alert rules) must reference a
family the node exports.
