# Operations Runbook

Practical checks and routines for running the `neo-node` daemon in production.

## Daily/regular checks
- Verify RPC health: `curl -sf -X POST -H "Content-Type: application/json" --data '{"jsonrpc":"2.0","id":1,"method":"getversion","params":[]}' http://127.0.0.1:20332`
- When piping RPC output to `jq`, prefer `curl --compressed` so gzipped responses are decoded correctly.
- Check sync status with RPC `getblockcount` and compare header height to trusted explorers/seeds.
- Inspect peers with RPC `getpeers` for connected peer counts and connection churn.
- Review logs: `journalctl -u neo-node -p warning..alert --since "1 hour ago"` (or tail the configured `neo-node` log path).

## Service control (systemd example)
- Restart: `sudo systemctl restart neo-node`
- Status: `sudo systemctl status neo-node`
- Logs: `journalctl -u neo-node -f`

## Data and storage
- Location: see `--storage` or TOML `storage.path` (`/var/neo/...` recommended; `/data/...` in Docker).
- Backups: a backup is one RocksDB checkpoint per open store, taken by RocksDB itself, plus a `BACKUP_MANIFEST` naming the stores and the block range. Never `tar` or copy the open data directory: such a copy races compaction and WAL rotation and can yield a store that fails to open or lacks its newest blocks. The target directory must not exist and must not lie inside a store; keep it off the data volume.
  - Node running: `make backup-rocksdb`, or `scripts/backup-rocksdb.sh --target /backups/neo-node-$(date +%F)` (`--archive` packs it afterwards). The node must run with `--admin-port` and `--admin-token`; the script reads the token from `NEO_ADMIN_TOKEN`. The admin console's Overview tab has a "back up now" button for the same job.
  - Node stopped: `neo-node --config <profile> --backup-dir /backups/neo-node-$(date +%F)`, or `make db-backup CONFIG=<profile>`; `deployment/mainnet/scripts/backup.sh` stops and restarts the service around it.
- Live checkpoint (short pause, copy, resume): `scripts/checkpoint-live-rocksdb.sh <writer_pid> <rocksdb_path> [checkpoint_root]`.
- Periodic live checkpoints with rotation: `scripts/checkpoint-live-rocksdb-loop.sh <writer_pid> <rocksdb_path> [interval_secs] [max_checkpoints] [checkpoint_root]` (default interval `1800`, retention `8`).
- Restore: stop the service first (the script refuses while a `neo-node` process runs), then `scripts/restore-backup.sh /backups/neo-node-2026-11-26` as the `neo` user. The stores go back to the paths recorded in the manifest; directories that are replaced are kept as `<dir>.pre-restore-<timestamp>`. `--dry-run` only prints the plan, `--to <dir>` restores the copies elsewhere first. Then start the service. `.github/workflows/backup-drill.yml` rehearses backup, restore and a node boot on the restored stores on every change to the backup code and once a week.
- Disk space: keep at least 20% free where RocksDB resides; monitor inode usage.
- Network markers: on first boot the node writes `network.meta` (the network magic) into the storage directory; a later boot refuses a directory that is marked for another network, so use a matching directory per network.
- Version markers: the node writes `version.meta`; a stored version that differs from the running binary is reported as a warning (migration may be required).
- Fail-fast on RocksDB: the node now aborts if RocksDB cannot be opened instead of silently falling back to memory; check permissions and available disk if startup fails.
- ContractManagement integrity guard: startup validates persisted non-native contract state for malformed payloads and duplicate contract IDs. If the check fails, startup aborts with a corruption error instead of continuing with undefined VM behavior.
- If you see a ContractManagement corruption error (for example duplicate non-native contract IDs), restore from a known-good backup or resync from a clean storage directory.
- After upgrading to builds with strict prefix-bound `DataCache.find` behavior, any node that previously ran divergent state (unexpected tx `FAULT`s vs TestNet/MainNet reference) should resync from a clean data directory.
- RocksDB backward-prefix parity: `find(prefix, Backward)` must include keys with extra suffix bytes (for example `prefix + u32`). Builds that start reverse iteration at the raw prefix can miss NeoToken GAS-per-block records, make `unclaimedGas` return `0` in live transfer paths, and drift state from early chain heights; resync from a clean checkpoint after upgrading.
- Contract caller-hash parity: inter-contract caller resolution must use `ExecutionContextState.script_hash` (contract hash), not raw VM script bytes hash. Builds with incorrect caller resolution can make contract-originated native transfers (for example GAS `transfer`) return `false` unexpectedly and drift chain state; resync from a trusted snapshot after upgrading.
- A clean MainNet sync that dies at block 21373 with `GasToken burn failed ... Insufficient balance for burn` is not a bad database. Block 10550's Proxy deploy (`0x385501cb0288b2953db767b0dc971478539456cb`) faults when `_deploy` calls `System.Storage.GetContext` from inside `System.Contract.Call`, so the later cross-chain credit at block 21288 never lands. Resync only after the nested-syscall fix, from a clean directory. The same burn on an already-diverged store still means that store cannot be repaired in place.
- Neo N3 manifest compatibility: `manifest.permissions = []` is valid and means "cannot call other contracts". Nodes that reject empty permissions can diverge during contract deployment replay.
- Native return-value compatibility: for `System.Contract.CallNative` methods returning `Array`/`Map`/`Any`, an empty payload must map to VM `null` (not empty byte string). Incorrect handling can flip valid deployment flows from `HALT` to `FAULT`.
- Before deploying changes, run `neo-node --check-config --config <path>` to catch schema/credential/storage issues without starting the daemon.
- To verify the RocksDB backend is reachable/writable, run `neo-node --check-storage --config <path>`; it will open the configured backend and exit.
- Shortcut: `neo-node --check-all --config <path>` runs both checks.
- For bundled configs, `make preflight` runs `--check-all` against MainNet and TestNet samples.
- For `--import-acc` bootstrap runs, the node defaults to `NEO_ROCKSDB_BATCH_PROFILE=high_throughput` (unless you set `NEO_ROCKSDB_BATCH_PROFILE` explicitly).
- `--fast-sync` (or `[fast_sync] enabled = true`) bootstraps from NGD data packages automatically — download, MD5 verify, import, acceleration — see [fast-sync.md](fast-sync.md).
- Control import durability checkpoints with `NEO_IMPORT_FLUSH_INTERVAL` (default `10000` blocks). Lower values reduce recovery loss window after crashes at the cost of throughput.
- With `--storage <path>`, each import checkpoint flush now verifies persisted height/hash from a fresh read-only on-disk RocksDB view; import aborts immediately on mismatch.
- During import progress logs, `local_view_height` is the in-process view and can be ahead of on-disk state between flush checkpoints.
- To auto-verify stop-height parity after an import-only run exits: `scripts/wait-import-and-verify-testnet.sh <importer_pid> <storage_path> <target_height> [rpc_url]`.
- To verify stop-height storage parity for a specific key (block hash + `getstateroot/getstate` vs local RocksDB): `scripts/verify-testnet-storage-parity.sh <storage_path> <height> <script_hash> <contract_id> <key_suffix_hex> [rpc_url]`.
- Example (GAS totalSupply at TestNet height `128955`): `scripts/verify-testnet-storage-parity.sh data/repro-diverge-fixed-run 128955 0xd2a4cff31913016155e38e474a2c06d08be276cf -6 0b http://seed1t5.neo.org:20332`.
- For keys that do not exist at a given root, the parity script treats both remote `unknown storage item` and local missing key as `<none>` and reports parity success.
- Run storage-parity checks against a quiesced DB (for example after `--import-only` exits). The script now blocks when a live `neo-node` writer is detected on the same storage path; override only for debugging with `NEO_VERIFY_ALLOW_LIVE_DB=1`.
- When exposing RPC, prefer `--rpc-hardened` with `NEO_RPC_USER/NEO_RPC_PASS` to enforce auth, disable CORS, and keep risky methods disabled.
- Start with `--health-port` (or `NEO_HEALTH_PORT`) to open the loopback health and metrics listener; the bind is `127.0.0.1` unless `--health-bind`/`NEO_HEALTH_BIND` says otherwise (the node warns on a non-loopback bind — the routes are unauthenticated).
- `GET /live` is the liveness probe (always `200` while the process runs). `GET /healthz` (aliases `/health`, `/ready`, `/readyz`) is the readiness probe: it returns 503 while the header lag is over `--health-max-header-lag` / `NEO_HEALTH_MAX_HEADER_LAG` (default 300; set 0 to disable). Never use `/healthz` as a restart probe, or a syncing node is recycled.
- For offline verification, you can open storage in read-only mode with `NEO_STORAGE_READONLY=1` and `--check-storage/--check-all`; the node will not start normally in read-only mode.
- For continuous state-root parity against official Neo RPC seeds, run:
  `python3 scripts/continuous-stateroot-validation.py --local-config neo_mainnet_node.toml`
- Override the local RPC explicitly when needed:
  `python3 scripts/continuous-stateroot-validation.py --local http://127.0.0.1:20332 --local-user "$NEO_RPC_USER" --local-pass "$NEO_RPC_PASS"`
- Override reference RPCs with repeated or comma-separated `--reference` flags. By default the validator rotates across `seed1` through `seed5`.
- The validator persists the last fully compared block to `/tmp/stateroot-last-validated` and writes structured status JSON to `/tmp/stateroot-validation.json` unless `--resume-file` / `--status-file` are overridden.
- Use `--once` to validate only up to the current local state-root height and exit, or `--stop-at <height>` for a bounded replay window.
- The compatibility shell entrypoint delegates to the Python validator and accepts environment overrides such as `LOCAL_CONFIG`, `LOCAL_RPC`, `REFERENCE_RPCS`, `STATUS_FILE`, and `RESUME_FILE`:
  `scripts/validate-stateroot-continuous.sh 500 5`

## Configuration changes
- Edit the TOML and restart the service to apply changes.
- For Docker/compose, update env vars (`NEO_NETWORK`, `NEO_CONFIG`, `NEO_STORAGE`, `NEO_BACKEND`, ports) and `docker compose up -d` to re-create the container.
- After changes, confirm RPC health and peer counts; watch logs for errors on startup. CORS is disabled by default; if exposing RPC beyond localhost, place it behind a reverse proxy with TLS/auth/rate limiting instead of opening it directly.
- Ensure the configured log directory exists and is writable (defaults to `/data/Logs` in the production TOML; create it on bare metal or mount it in containers).
- Native-contract strict security checks are **opt-in**:
  - default (`NEO_NATIVE_STRICT_SECURITY` unset): compatibility-first behavior for consensus parity.
  - strict mode (`NEO_NATIVE_STRICT_SECURITY=1`): enables additional native guard/invariant checks for hardening experiments.
  - do not enable strict mode on production consensus nodes unless you have validated full chain parity for your exact network/data set.

## TEE operation modes
- Strict TEE mode (fail-closed): `neo-node --config <path> --tee --tee-data-path <path>`.
- Opportunistic mode (prefer TEE, fallback to ordinary node): `neo-node --config <path> --tee-auto --tee-data-path <path>`.
- Ordinary mode (no TEE): start without `--tee`/`--tee-auto`.
- In strict mode, TEE initialization/self-check/attestation failures stop startup.
- In opportunistic mode, the node logs a warning and continues without TEE when TEE setup fails.
- SGX runtime validation loop (includes peer checks, sync progress, repeated RPC validation, and TEE key-export denial checks):
  `scripts/validate-tee-sgx-runtime.sh --iterations 100 --require-block-progress`.
- If strict SGX startup fails with non-terminal DCAP status (for example `0xA008`), use `--allow-non-terminal-qv` only as a temporary operator override while platform remediation is in progress.
- TestNet strict SGX validation example (real hardware + 100-loop runtime checks):
  `scripts/validate-tee-sgx-runtime.sh --config neo_testnet_node.toml --rpc-url http://127.0.0.1:20332 --storage /tmp/neo-tee-validate-storage --iterations 100 --require-block-progress --allow-non-terminal-qv`.
- If another local process already binds default P2P ports (for example `10333`/`20333`), run validation with alternate ports:
  `--listen-port 30333 --rpc-port 30332 --rpc-url http://127.0.0.1:30332`.
- Opportunistic fallback check: run with an invalid evidence path and verify log line `TEE auto mode: runtime initialization failed; continuing without TEE`, then verify RPC/P2P still progresses.
- Ordinary-mode control check: run without `--tee`/`--tee-auto` on a clean storage path and verify `getconnectioncount > 0`, `getblockcount` increases, and `invokefunction ... totalSupply` returns `HALT`.
- Useful log checks:
  - strict enable: `verified SGX quote and sealing key binding in strict mode`
  - auto fallback: `TEE auto mode: runtime initialization failed; continuing without TEE`
  - auto success: `TEE auto mode: runtime initialized successfully`

## Monitoring hints
- Start the node with `--health-port <port>` (loopback by default): `/live` is the liveness probe, `/healthz` (alias `/readyz`) answers 503 while the header lag is over `NEO_HEALTH_MAX_HEADER_LAG` (default 300), `/metrics` serves the Prometheus exposition.
- Track:
  - `neo_block_height` and `neo_header_height` (their difference is the sync lag)
  - `neo_connections` and `neo_timeouts_total` for peer churn
  - `neo_mempool_verified` / `neo_mempool_unverified`
  - `neo_storage_free_bytes` / `neo_storage_total_bytes` for the RocksDB volume
  - Process memory and FD count (`nofile` should allow >= 65535)
- `make compose-monitor` (or `GRAFANA_ADMIN_PASSWORD=... docker compose -f monitoring/docker-compose.yml up -d`) starts the ready-made Prometheus/Alertmanager/Grafana stack in `monitoring/`; it scrapes `host.docker.internal:9090` and provisions five dashboards and the alert rules.
- See `docs/MONITORING.md` for ports, the alert list and troubleshooting.

## Better Stack log forwarding

Opt-in log shipping to [Better Stack](https://betterstack.com) via `[telemetry.betterstack]`:

```toml
[telemetry.betterstack]
enabled = true
# source_token_env = "NEO_BETTERSTACK_TOKEN"        # default; names the env var
# endpoint = "https://in.logbetterstack.com/"        # default
# level = "info"                                     # minimum level forwarded
# batch_size = 256                                   # lines per POST
# flush_interval_ms = 2000                           # max latency per batch
# max_queue = 10000                                  # bounded queue; oldest dropped
# dashboard_url = "https://logs.betterstack.com/..." # console deep link
```

- **The source token never lives in the TOML.** Set the environment variable
  named by `source_token_env` (default `NEO_BETTERSTACK_TOKEN`) in the
  service unit / container; the node reads it once at startup.
- **Fail-closed:** with `enabled = true` and the variable missing or blank,
  the node refuses to boot rather than silently dropping logs. Leave
  `enabled = false` (the default) on nodes that should not ship logs.
- Lines are batched as NDJSON and POSTed with
  `Authorization: Bearer <token>`; the queue is bounded (`max_queue`) and
  overflow drops the oldest lines and counts them — a stalled sink never
  blocks node threads.
- Check live counters (sent/dropped lines, send errors, batches, last
  success/error) on the admin console **Monitoring** tab or via
  `GET /api/monitoring`.

## AI agent (diagnostics) operations

- `[diagnostics]` enables the capability-limited diagnostics worker;
  `observe_only = true` evaluates and audits actions without executing them.
- The durable hash-chained audit trail lives at `diagnostics.audit_path`
  (JSONL); its bounded tail is visible on the admin console **AI Agent** tab.
- The model provider credential is supplied via the environment variable
  named by `diagnostics.model_provider.credential_env` — never in the profile.
- `POST /api/ai-agent/diagnose` ("run diagnosis now" in the console) is
  deterministic — one consensus snapshot export plus stall classification,
  no model call and no restart — safe to run at any time.

## Continuous State Root Validation
Continuous state root validation is handled by the scripts in `scripts/`. The Python validator `scripts/continuous-stateroot-validation.py` continuously compares every local root returned by `getstateroot` to an official Neo RPC snapshot (defaults to `http://seed1.neo.org:10332`) and writes a JSON status file (default `--output /tmp/stateroot-validation.json`) containing `total_compared`, `total_mismatched`, `rate_per_second`, and the last 100 mismatches. Run it with `python3 scripts/continuous-stateroot-validation.py --local http://127.0.0.1:10332 --reference http://seed1.neo.org:10332 --batch 500 --workers 8 --output /tmp/stateroot-validation.json`. The validator will pause when the local node lags, report progress to stdout, and stop automatically if more than 10 mismatches are detected so you can inspect the JSON and log output for the first divergence.

If the node is running with RPC authentication (`--rpc-hardened` / `NEO_RPC_USER` + `NEO_RPC_PASS`), keep the validator on the node host so it can reach `http://127.0.0.1:10332` without a proxy. You can either allow an unauthenticated loopback interface or wrap the validator in a helper that injects the `Authorization: Basic` header before each request; the script itself uses `http.client` so it must see the same request headers you would hit the RPC with manually.

For an operator-friendly long-lived process, use `scripts/validate-stateroot-continuous.sh`. It batches a range of heights (default 1,000 blocks per iteration), compares each local root to `http://seed1.neo.org:10332`, and writes progress to `/tmp/stateroot-validation.log` while storing the next block to validate in `/tmp/stateroot-last-validated`. Export `LOCAL_RPC="http://127.0.0.1:20332"` and `REF_RPC="http://seed1.neo.org:10332"` before running `./scripts/validate-stateroot-continuous.sh [batch_size] [sleep_seconds]`. The script shells out to `curl -s --compressed` for each RPC call, so enable Basic auth by adding `-u "$NEO_RPC_USER:$NEO_RPC_PASS"` to the `curl` command inside the helper if your local node enforces credentials on loopback.

The shell wrapper logs every mismatch (first one is kept in `FIRST_MISMATCH` and the loop aborts if there are 10+ mismatches) and appends JSON-friendly status information to the log file. The resume file lets you restart the validator without rechecking previously validated blocks; read `/tmp/stateroot-last-validated` after a restart to confirm where the next batch begins. For post-mortem analysis, check both `stateroot-validation.log` and the JSON summary from the Python validator, and keep the official Neo seed list (`seed1`–`seed5`) handy in case you need to rotate the reference RPC to avoid throttling.

## Incident response basics
- If out of sync: restart, then check peers/ports and compare network magic/seed list. If the DB is corrupt, restore from the latest good backup and resync.
- If startup fails with a ContractManagement integrity error, do not keep restarting the same data directory. Move the corrupted directory aside, restore a backup, or re-bootstrap/resync.
- If RPC is overloaded: raise `rpc.max_connections` / `NEO_RPC_PORT` and place a reverse proxy with rate limits; consider moving RPC to a dedicated instance.
- If disk is full: expand the volume, prune old backups/logs, and keep RocksDB on fast, durable storage.
- If plugin state looks off: check loaded plugins via the `listplugins` RPC (enable it behind auth/proxy only when you need remote visibility; it is disabled by default in production).

## Upgrades
- Backup data and configs.
- Deploy new binaries (or rebuild Docker image), then restart the service.
- Watch logs during catch-up; verify RPC health and height parity after upgrade.
