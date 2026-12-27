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
| `--health-max-header-lag` / `NEO_HEALTH_MAX_HEADER_LAG` | `300` | Maximum permitted header lag in blocks. `0` disables the check |

When the flag and the profile name different sockets, both listeners open: a
container can keep its health check on a private port while a scraper reaches
the profile's. Bind another address only for a trusted scraper that cannot
reach the node over loopback.

## Health and metrics listener routes

| Route | Kind | Response |
|-------|------|----------|
| `GET /live`, `GET /livez` | Liveness | `503` during shutdown or a fatal error, independent of header lag |
| `GET /healthz`, `GET /readyz` | Readiness | Also returns `503` when the enabled lag check lacks a fresh sample or the lag exceeds the limit |
| `GET /health`, `GET /ready` | Readiness aliases | Same document as `/healthz` |
| `GET /metrics` | Metrics | Prometheus text format, `version=0.0.4` |

Use `/live` for restart probes and `/healthz` (or `/readyz`) for load balancer
and orchestration readiness. A restart probe pointed at `/healthz` would
recycle a node for the whole time it is still synchronising.

Readiness document:

```json
{
  "healthy": true,
  "sample_status": "fresh",
  "sample_age_ms": 120,
  "shutting_down": false,
  "fatal_error": false,
  "current_height": 1234567,
  "header_height": 1234567,
  "lag": 0,
  "max_lag": 300,
  "rpc_enabled": true
}
```

The metrics pump records the persisted and header heights together every second.
`sample_status` is `unavailable` before the first sample (`sample_age_ms: null`),
`fresh` through 5,000 ms, and `stale` after that. Only fresh values establish
the current lag. A sampled genesis height of zero is valid. With
`--health-max-header-lag 0`, `max_lag` is `null` and the header lag check is
disabled. A monitored role, a nonzero `--health-min-peers` or a nonzero
`--health-max-block-age-secs` still requires a fresh sample. A readiness
pause (`readiness_pause_ms`), draining, shutdown or a fatal error also
returns `503`.

When `ApplicationLogs` or `TokensTracker` is enabled, `/healthz` includes
an `indexers` object. Readiness fails if a configured indexer reports
that it is disabled, has recorded a write or commit error, or trails
`current_height` beyond the configured lag limit. Exchange and archive
roles require both indexes at the sampled height even when the lag
limit is disabled. Every route is GET only.

The RPC port has separate `/livez` and `/readyz` routes. They enforce RPC
authentication and rate limits and return `503` when the RPC service is
unavailable or persistence is poisoned. The height samples above belong to
the health and metrics listener.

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

Role series carry only the `role` label from a fixed set. An absent worker
or pending series means no current observation is available. Check the local
threshold and the progress of validated roots or delivered responses separately.
Use `/readyz` for traffic routing, which includes the other node checks.
For a current election sample on a signing candidate or consensus node,
both this endpoint and `/readyz` check the live dBFT controller for H+1.
A candidate in standby can be ready. A fixed consensus seat in standby
cannot. Readiness alone does not establish a network quorum.

| Metric | Type | Meaning |
|--------|------|---------|
| `neo_node_info` | gauge | Constant `1`; carries the node name and version as the labels `name` and `version` |
| `neo_node_role_ready` | gauge | Local role check. Expires with the health sample. Exchange and archive also require both indexes and the role observation at this height. |
| `neo_node_role_sample_current` | gauge | Fresh role observation at the sampled block height |
| `neo_node_role_worker_running` | gauge | Local Oracle or state validator worker running, only when sampled at that height |
| `neo_node_role_required_signatures` | gauge | Threshold for the sampled designation, including other members |
| `neo_node_role_pending` | gauge | Pending local Oracle responses or state roots when reported by a current worker sample |
| `neo_block_height` | gauge | Current local persisted block height. It can fall after a restore |
| `neo_header_height` | gauge | Highest header seen |
| `neo_verified_height` | gauge | Reserved for a verified-height tracker. Remains zero when uncollected |
| `neo_mempool_verified` | gauge | Verified transactions in the mempool |
| `neo_mempool_unverified` | gauge | Unverified transactions in the mempool |
| `neo_connections` | gauge | Active P2P connections. This count alone cannot establish validator quorum |
| `neo_timeouts_total` | counter | P2P timeouts since process start |
| `neo_storage_free_bytes` | gauge | Free space on the volume holding the configured storage path |
| `neo_storage_total_bytes` | gauge | Size of that volume |
| `neo_mdbx_map_size_bytes` | gauge | Configured MDBX memory map ceiling in bytes (emitted when MDBX is active) |
| `neo_mdbx_used_bytes` | gauge | Current MDBX allocated database bytes (emitted when MDBX is active) |
| `neo_mdbx_max_readers` | gauge | Effective reader slot limit reported by the open MDBX environment |
| `neo_mdbx_num_readers` | gauge | Reader slot high-water mark reported by MDBX |
| `neo_deferred_relay_pending` | gauge | Pending deferred relay transactions (emitted when deferred relay is active) |
| `neo_state_local_root_index` | gauge | Zero-based local StateService root index |
| `neo_state_validated_root_index` | gauge | Quorum-validated root index when both indices are available |
| `neo_state_tip_lag_blocks` | gauge | Persisted block height minus local root index |
| `neo_state_lag` | gauge | Local root index minus validated root index |
| `neo_application_logs_height` | gauge | Highest block height durably indexed by ApplicationLogs (emitted when ApplicationLogs is enabled) |
| `neo_application_logs_errors_total` | counter | Total ApplicationLogs handler errors or panics since startup (emitted when ApplicationLogs is enabled) |
| `neo_tokens_tracker_height` | gauge | Highest block height indexed by TokensTracker (emitted when TokensTracker is enabled) |
| `neo_tokens_tracker_errors_total` | counter | Total TokensTracker handler errors or panics since startup (emitted when TokensTracker is enabled) |
| `neo_mempool_tracked_local_txs` | gauge | Locally submitted (`sendrawtransaction`) pending transactions tracked for automatic rebroadcast |
| `neo_mempool_rebroadcasts_total` | counter | Total periodic `Inv(Transaction)` rebroadcasts emitted for locally submitted pending transactions |
| `neo_mempool_admission_witness_timeouts_total` | counter | Admission attempts that reached the local witness verification deadline |
| `neo_mempool_witness_ban_hits_total` | counter | Firewall checks deferred by an active witness cooldown, including preflight checks |
| `neo_mempool_witness_bans_active` | gauge | Signed transaction versions on local cooldown at the last poll |
| `neo_mempool_witness_bans_total` | counter | New cooldowns by `stage` (`admission`, `reverification` or `proposal`) |
| `neo_witness_worker_capacity` | gauge | Dedicated local verification threads initialized in this process |
| `neo_witness_worker_in_flight` | gauge | Reserved slots, including checks finishing after their caller returned |
| `neo_witness_worker_overdue` | gauge | Outstanding checks at or beyond their caller's deadline |
| `neo_witness_worker_oldest_overdue_seconds` | gauge | Longest time past a caller's deadline, in seconds with millisecond resolution |
| `neo_witness_worker_deferred_total` | counter | Checks deferred without a verdict, including duplicates and capacity pressure |
| `neo_trial_worker_capacity` | gauge | Dedicated application simulation threads initialized in this process |
| `neo_trial_worker_in_flight` | gauge | Reserved simulation slots, including work still running after the caller returned |
| `neo_trial_worker_overdue` | gauge | Outstanding simulations at or beyond the caller's reply deadline |
| `neo_trial_worker_oldest_overdue_seconds` | gauge | Longest time past a simulation reply deadline, in seconds with millisecond resolution |
| `neo_trial_worker_deferred_total` | counter | Simulations deferred without a result, including duplicates and capacity pressure |

The admission counter matches the console's `witness_timeouts_total`. A retry
counts again if verification runs and times out, including fresh admission
after an operator requests `release` or `recheck`. Read-only preflight,
simulation, hits on an existing cooldown, routine pool reverification and
proposal selection do not increment this counter.

The first admission timeout allows a retry after the original job finishes.
A second timeout on that signed version within 60 seconds starts a cooldown.
If the original job is still running at least five seconds after the caller
stopped waiting, a maintenance tick can start the cooldown without a retry.
This includes work that started late and returned a deferral to its caller.
Such a deferral adds no admission timeout. A later cooldown still increments
the `admission` stage counter. Reverification and primary proposal selection can each
start one on the first full witness timeout. Only new cooldowns increment
the stage counters. A manual extension retains the existing stage and hit count.

The hit counter counts matching checks even when a busy node cannot update
the individual record. A single transaction can account for many hits.
An explicit operator rule takes precedence and does not increment this
counter. All three counters reset on restart.

`neo_mempool_witness_bans_active` counts witness versions of the same transaction separately and
excludes manual holds and other quarantine policies. Release, expiry and
confirmation can lower the gauge. A local timeout alone does not establish
that a transaction is invalid.

Custom witness verification and application simulation each have a separate
thread pool per process. The simulation pool serves transaction preflight
with simulation enabled, console previews and Council reviews. Canonical
block execution uses neither pool. Each pool reports zeros until first use.
Scraping starts no workers and exposes no transaction identifiers.

When a caller stops waiting, unfinished work can retain a slot and a read
snapshot until the worker returns. A deferral gives no verdict and adds no
timeout strike. `WitnessWorkerOverdue` and `TrialWorkerOverdue` warn
independently when one job on a reachable target remains at least 30
seconds past its deadline. Short delays do not add up. Check CPU pressure,
database readers, storage latency and the affected pool's workload.
Neither warning triggers a restart or a blacklist entry.

The Blockchain and Mainnet Node dashboards use the bundled `neo-node`
scrape job. If you renamed the job, update the selectors in the worker
panels. `Not started` means zero worker threads. This is expected before
first use. If deferrals increase with zero capacity, check thread startup
errors. `Offline` indicates a failed scrape and `No metric` a reachable
target without the capacity series. Occupancy requires nonzero capacity.
The deferral graph estimates the increase over five minutes. It includes
duplicates and does not count unique transactions.

Each StateService lag gauge is omitted if either input is missing or the
subtraction would be negative. Equal observed heights produce a real zero.
Block and header heights, peer count, mempool counts, StateService roots
and the deferred relay queue are published together once per poll. The
sources are read sequentially. A busy pool retains both counts from the
previous successful read until the next observation.

The effective MDBX limit can exceed the configured reader count. The
high-water mark can remain at that limit after every reader has closed.
Use reader allocation errors and RPC recovery to diagnose current pressure.

Free share of that volume:

```promql
neo_storage_free_bytes / neo_storage_total_bytes
```

### Block application VM activity

A running node with a metrics listener samples its own live VM activity on
each scrape, without opening a ledger snapshot or waiting for a new block.
The four series carry no labels or identifiers. They are absent when the
monitor is disabled or the node instance is gone.

| Metric | Type | Meaning |
|--------|------|---------|
| `neo_block_vm_tracked` | gauge | Tracked block application VM attempts still running |
| `neo_block_vm_oldest_seconds` | gauge | Elapsed time of the oldest tracked attempt in seconds with millisecond resolution, zero when idle |
| `neo_block_vm_untracked_total` | counter | Attempts that could not reserve a monitoring slot and continued without observation |
| `neo_block_vm_slow_total` | counter | Tracked attempts that ended after running for at least 30 seconds |

These metrics cover ordinary execution, speculative attempts, re-execution
and replay while monitoring is enabled. A transaction can run more than
once. No count establishes confirmation or a successful execution. The
monitor excludes preflight, witness checks and simple native transfers that
bypass the VM. An increase in `neo_block_vm_untracked_total` means the
gauges and slow count may understate actual activity.

The Blockchain and Mainnet Grafana dashboards show running calls,
oldest elapsed time and estimated slow completions and missed calls over
five minutes. In the status panel, **Idle** means zero tracked calls,
**No metric** means a reachable exporter omitted the series, and **Offline**
means the scrape failed. A target removed from the scrape configuration
can disappear entirely. The two charts leave gaps for missing data.

The bundled rules evaluate `BlockVmExecutionDelayed` every 30 seconds.
They warn when the latest sample from a reachable target shows an attempt
running for at least 30 seconds. An attempt can finish between evaluations
and increment the slow counter without triggering a warning. Check CPU
pressure, storage latency and block progress. Do not skip transactions,
delete the database or trigger an automatic restart in response to this alert.

### dBFT consensus and SecureSign

Counters and gauges tracking live validator dBFT participation and remote
SecureSign enclave/gateway signing latency.

| Metric | Type | Meaning |
|--------|------|---------|
| `neo_consensus_commits_total` | counter | Total dBFT `Commit` messages queued locally by this validator |
| `neo_consensus_last_commit_timestamp_seconds` | gauge | Unix timestamp of the latest locally queued dBFT `Commit` |
| `neo_consensus_primary_proposals_total` | counter | Total dBFT `PrepareRequest` proposals queued locally as primary |
| `neo_consensus_view_changes_total` | counter | Total dBFT view changes observed by this validator |
| `neo_consensus_height` | gauge | Block height of the last local dBFT event |
| `neo_consensus_view` | gauge | View number of the last local dBFT event |
| `neo_consensus_recovery_enabled` | gauge | Whether automatic dBFT recovery actions are enabled. Monitoring continues when disabled. |
| `neo_consensus_recovery_state` | gauge | One active `state` among `starting`, `healthy`, `disconnected`, `stalled`, `unresponsive`, `backoff`, `exhausted`, `stopped` and `unknown` |
| `neo_consensus_heartbeat_age_seconds` | gauge | Age of the last local worker heartbeat, omitted until a heartbeat is available |
| `neo_consensus_recovery_retry_in_seconds` | gauge | Time left before the worker restart, present during backoff |
| `neo_consensus_recovery_actions_total` | counter | Worker restarts and queued requests by `action`. Values are `restart_actor`, `request_recovery` and `retry_peers`. |
| `neo_consensus_candidate_standby` | gauge | `1` for a healthy, ready candidate on standby. Omitted unless the candidate and watchdog observations agree at the current sampled height. |
| `neo_securesign_rpcs_total` | counter | Total SecureSign remote signing RPCs attempted |
| `neo_securesign_errors_total` | counter | Total SecureSign remote signing RPC errors |
| `neo_securesign_slow_rpcs_total` | counter | Total SecureSign signing RPCs exceeding the slow threshold |
| `neo_securesign_rpc_duration_ms_sum` | counter | Cumulative SecureSign signing RPC latency in milliseconds |
| `neo_securesign_last_rpc_duration_ms` | gauge | Latency of the most recent SecureSign signing RPC in milliseconds |
| `neo_securesign_keepalive_up` | gauge | `1` when the latest SecureSign readiness/keepalive probe returned `Single` |

The height and view pair starts at zero. It records the last locally queued
`Commit`, locally queued `PrepareRequest` or transition to a higher view.
A backup can be in the next round before it queues a message. Standby and
stopped nodes retain their last event, and a replay can report an older
height or view. Local queueing does not establish peer delivery, quorum
or block persistence. Check fresh role and heartbeat data before deciding
whether the node is participating. See [consensus operations](NODE_ROLES.md#consensus-recovery).

The six watchdog families apply only to named `consensus` and `candidate` roles
with a local dBFT watchdog. The `role` label distinguishes them. A worker can
keep reporting heartbeats while the chain is stalled. An `unresponsive` state
indicates a missing or overdue heartbeat or a worker being cancelled after a
timeout. A healthy standby candidate can have no commits. Check the restart
counter for short backoff periods that fall between scrapes.

### JSON-RPC server

| Metric | Type | Meaning |
|--------|------|---------|
| `neo_rpc_requests_total` | counter | Total HTTP/WebSocket JSON-RPC requests handled |
| `neo_rpc_errors_total` | counter | JSON-RPC requests that returned an error response |
| `neo_rpc_cidr_denied_total` | counter | Total RPC HTTP requests rejected by the peer IP/CIDR allowlist (`allowed_ips`) |
| `neo_rpc_auth_failed_total` | counter | Total RPC HTTP requests rejected for missing or invalid BasicAuth credentials |
| `neo_rpc_disabled_method_denied_total` | counter | Total JSON-RPC calls rejected because the requested method is disabled |
| `neo_rpc_tx_accepted_total` | counter | Total raw transactions accepted via `sendrawtransaction` |
| `neo_rpc_tx_rejected_total` | counter | Total raw transactions rejected via `sendrawtransaction` (firewall or verification failure) |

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

Opt-in via `[execution] parallel_enabled = true` (default is `false`, matching
NeoSystem / Block-STM off-by-default).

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
# Header lag in blocks, floored at zero as in /healthz
clamp_min(neo_header_height - neo_block_height, 0)

# Net change in local block height per minute over five minutes
(neo_block_height - neo_block_height offset 5m) / 5

# Share of wall-clock time per MPT stage (profiling must be on)
rate(neo_mpt_stage_seconds_total[5m])
```

Compare each node with its own earlier sample. Both samples must be available.
A negative result means the node reports a lower height. Counter functions such
as `rate` or `increase` would treat a drop as a reset. During catch-up, local
height can advance faster than the network produces blocks.

## Guards

`neo-node/src/ops/metrics/tests/` keeps the documentation honest: every metric
name above is compared with the exported exposition, and every PromQL
expression in `monitoring/` (dashboards and alert rules) must reference a
family the node exports.
