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
- Backups: a backup is a consistent MDBX + StaticFiles snapshot per open store plus a `BACKUP_MANIFEST` naming the stores and the block range. Never `tar` or copy the open data directory: such a copy races active write transactions and static-file appends and can yield an inconsistent store. The target directory must not exist and must not lie inside a store; keep it off the data volume.
  - Node running: `make backup-rocksdb`, or `scripts/backup-rocksdb.sh --target /backups/neo-node-$(date +%F)` (`--archive` packs it afterwards; script filename retained for cron/CI compatibility). The node must run with `--admin-port` and `--admin-token`; the script reads the token from `NEO_ADMIN_TOKEN`. The admin console's Overview tab has a "back up now" button for the same job.
  - Node stopped: `neo-node --config <profile> --backup-dir /backups/neo-node-$(date +%F)`, or `make db-backup CONFIG=<profile>`; `deployment/mainnet/scripts/backup.sh` stops and restarts the service around it.
- Store sizes: `neo-node --config <profile> --db-stat` opens the chain store read-only, prints its size on disk and a table of what holds the data (entries, bytes and share per table, largest first), then exits. It starts no node and writes nothing, so it is safe on any store; with a running node the "measure now" button on the admin console's Overview tab measures every open store (`POST /api/storage/measure`, report at `GET /api/storage`). The measurement reads every entry once (minutes on a synced node), so on a running node measure in a quiet moment. A read that fails during the scan fails the measurement instead of printing a partial table.
- Restore: stop the service first (the script refuses while a `neo-node` process runs), then `scripts/restore-backup.sh /backups/neo-node-2026-11-26` as the `neo` user. The stores go back to the paths recorded in the manifest; directories that are replaced are kept as `<dir>.pre-restore-<timestamp>`. `--dry-run` only prints the plan, `--to <dir>` restores the copies elsewhere first. Then start the service. `.github/workflows/backup-drill.yml` rehearses backup, restore and a node boot on the restored stores on every change to the backup code.
- Disk space: keep at least 20% free where MDBX data and StaticFiles reside; monitor SSD space and inode usage.
- Network markers: on first boot the node writes `network.meta` (the network magic) into the storage directory; a later boot refuses a directory that is marked for another network, so use a matching directory per network. A directory without a marker is not trusted: before the marker is written, the node opens the store read-only and refuses to start when its block 0 is not the genesis block of the configured network (`Storage genesis mismatch ... holds the chain of another network`). Nothing is written in that case. Fix it by starting with the network the store belongs to, or by moving the store aside; deleting a marker does not turn a store into a first boot. An empty directory is still a first boot.
- Catch-up batching: while the node lags by more than 5,000 blocks the chain store runs in catch-up mode (batched MDBX commits without per-block sync). Leaving catch-up mode below a lag of 500 blocks returns the store to durable per-block commit semantics.
- Mempool persistence (opt-in): set `[mempool] persistence_path`, for example `data/mempool.snapshot`. On a clean shutdown the node writes its pooled transactions to that file (temporary file, synced, then renamed; nothing of the previous file is left behind on a failed write). At the next start, after any import or fast sync and before it connects to the network, it reads the file back into the unverified set and verifies every transaction against the current chain; transactions that were mined, expired or now conflict are dropped by that pass. A file above 1 GiB is not read and is reported; the restore stops at the first transaction a full pool refuses. A node that is killed writes no snapshot, and the previous file is reused at the next start. Leave the key unset to keep nothing on disk.
- Refused transactions are not re-verified: a transaction the node refuses (invalid, expired, insufficient funds, pool full, and the like) is remembered by hash until the next block is persisted, and until then an `inv` for it is not requested and a `transaction` message carrying it is dropped. So a valid transaction that was refused for a reason a block can clear (a balance that arrives, a conflict that is mined) is accepted at the next block once a peer announces it again; a wallet should resubmit through `sendrawtransaction`, which is never filtered. Up to 50,000 hashes are kept, the oldest first to go.
- Peer bans: an address whose reputation falls below the threshold is banned by IP for one hour; trusted peers are never banned automatically. An operator bans or unbans an address by hand on the admin console's Peers tab (`POST /api/peers/setban`); a ban added there also closes the address's open connections and applies to trusted peers. To keep bans across restarts set `[p2p] ban_list_path`, for example `data/banlist.json`: the list is written on a clean shutdown and after every operator change (synced before the rename), and read back before the node connects. A file above 4 MiB is not read and is reported. A node that is killed loses the bans it issued itself since the last write; operator bans are not lost. To clear every ban, stop the node and delete the file.
- Version markers: the node writes `version.meta`; a stored version that differs from the running binary is reported as a warning (migration may be required).
- Fail-fast on persistent storage: the node aborts if MDBX cannot be opened instead of silently falling back to memory; check permissions and available disk if startup fails.
- ContractManagement integrity guard: startup validates persisted non-native contract state for malformed payloads and duplicate contract IDs. If the check fails, startup aborts with a corruption error instead of continuing with undefined VM behavior.
- If you see a ContractManagement corruption error (for example duplicate non-native contract IDs), restore from a known-good backup or resync from a clean storage directory.
- After upgrading to builds with strict prefix-bound `DataCache.find` behavior, any node that previously ran divergent state (unexpected tx `FAULT`s vs TestNet/MainNet reference) should resync from a clean data directory.
- Storage backward-prefix parity: `find(prefix, Backward)` includes keys with extra suffix bytes (for example `prefix + u32`) so reverse iteration matches C# NeoToken GAS-per-block lookups.
- Contract caller-hash parity: inter-contract caller resolution must use `ExecutionContextState.script_hash` (contract hash), not raw VM script bytes hash. Builds with incorrect caller resolution can make contract-originated native transfers (for example GAS `transfer`) return `false` unexpectedly and drift chain state; resync from a trusted snapshot after upgrading.
- A clean MainNet sync that dies at block 21373 with `GasToken burn failed ... Insufficient balance for burn` is not a bad database. Block 10550's Proxy deploy (`0x385501cb0288b2953db767b0dc971478539456cb`) faults when `_deploy` calls `System.Storage.GetContext` from inside `System.Contract.Call`, so the later cross-chain credit at block 21288 never lands. Resync only after the nested-syscall fix, from a clean directory. The same burn on an already-diverged store still means that store cannot be repaired in place.
- Neo N3 manifest compatibility: `manifest.permissions = []` is valid and means "cannot call other contracts". Nodes that reject empty permissions can diverge during contract deployment replay.
- Native return-value compatibility: for `System.Contract.CallNative` methods returning `Array`/`Map`/`Any`, an empty payload must map to VM `null` (not empty byte string). Incorrect handling can flip valid deployment flows from `HALT` to `FAULT`.
- Before deploying changes, run `neo-node --check-config --config <path>` to catch schema/credential/storage issues without starting the daemon.
- To verify the MDBX backend is reachable/writable, run `neo-node --check-storage --config <path>`; it will open the configured backend and exit.
- Shortcut: `neo-node --check-all --config <path>` runs both checks.
- For bundled configs, `make preflight` runs `--check-all` against MainNet and TestNet samples.
- A missing or empty MainNet/TestNet storage directory starts fast sync automatically. `--fast-sync` (or `[fast_sync] enabled = true`) requests the same bootstrap on a later start. `NCSP v3` import refuses to wipe a store that already has chain data. See [fast-sync.md](fast-sync.md).
- Control import durability checkpoints with `NEO_IMPORT_FLUSH_INTERVAL` (default `10000` blocks). Lower values reduce recovery loss window after crashes at the cost of throughput.
- With `--storage <path>`, each import checkpoint flush verifies persisted height/hash from on-disk storage; import aborts immediately on mismatch.
- During import progress logs, `local_view_height` is the in-process view and can be ahead of on-disk state between flush checkpoints.
- To auto-verify stop-height parity after an import-only run exits: `scripts/wait-import-and-verify-testnet.sh <importer_pid> <storage_path> <target_height> [rpc_url]`.
- To verify stop-height storage parity for a specific key (block hash + `getstateroot/getstate` vs local storage): `scripts/verify-testnet-storage-parity.sh <storage_path> <height> <script_hash> <contract_id> <key_suffix_hex> [rpc_url]`.
- Example (GAS totalSupply at TestNet height `128955`): `scripts/verify-testnet-storage-parity.sh data/repro-diverge-fixed-run 128955 0xd2a4cff31913016155e38e474a2c06d08be276cf -6 0b http://seed1t5.neo.org:20332`.
- For keys that do not exist at a given root, the parity script treats both remote `unknown storage item` and local missing key as `<none>` and reports parity success.
- Run storage-parity checks against a quiesced DB (for example after `--import-only` exits). The script now blocks when a live `neo-node` writer is detected on the same storage path; override only for debugging with `NEO_VERIFY_ALLOW_LIVE_DB=1`.
- When exposing RPC, prefer `--rpc-hardened` with `NEO_RPC_USER/NEO_RPC_PASS` to enforce auth, disable CORS, and keep risky methods disabled.
- Start with `--health-port` (or `NEO_HEALTH_PORT`) to open the loopback health and metrics listener; the bind is `127.0.0.1` unless `--health-bind`/`NEO_HEALTH_BIND` says otherwise (the node warns on a non-loopback bind — the routes are unauthenticated).
- On the health listener, use `GET /live` (alias `/livez`) for restart checks. It returns 503 during shutdown or a fatal error. Use `GET /healthz` (aliases `/health`, `/ready`, `/readyz`) for readiness. With the lag check enabled, readiness also returns 503 before the first height sample, when the sample is older than five seconds or when header lag exceeds `--health-max-header-lag` / `NEO_HEALTH_MAX_HEADER_LAG` (default 300). Setting the limit to 0 disables the age and lag checks.
- On the RPC listener, `/livez` and `/readyz` follow RPC authentication and rate limits. Both report 503 for `persistence_poisoned` or `rpc_server_unavailable`. Use the health listener to check the current header lag.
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

## TEE operation modes
- Strict TEE mode (fail-closed): `neo-node --config <path> --tee --tee-data-path <path>`.
- Prefer-TEE mode (fail-closed): `neo-node --config <path> --tee-auto --tee-data-path <path>`.
- Ordinary mode (no TEE): start without `--tee`/`--tee-auto`.
- A `hardware_tee` signer provider is accepted only when the node runs with
  `--tee` from a `tee-sgx` build and the enclave verified its SGX evidence at
  startup (not a simulated or a debug enclave). The provider must declare
  `security_level = "hardware_tee"`; it signs through the enclave wallet. With
  `--tee-auto`, a debug build, a `tee-sgx-sim` build or no TEE, startup fails
  with "refusing to substitute" instead of using a weaker signer. Such a node
  keeps `host_sealed_tee` (enclave wallet) or `nep6` for its signer provider.
- SGX identity pinning (strict mode): set `NEO_TEE_SGX_EXPECTED_MRENCLAVE` and/or
  `NEO_TEE_SGX_EXPECTED_MRSIGNER` (64 hex chars each) and `NEO_TEE_SGX_MIN_ISV_SVN`
  (decimal, at least 1) in the service environment. Startup then fails closed
  unless the verified quote carries exactly that enclave measurement, that
  signer or at least that security version; without a pin any enclave whose
  DCAP-verified quote binds the sealing key is accepted. An invalid value, or a
  pin set while the enclave is simulated (debug build, `tee-sgx-sim` build),
  refuses initialization instead of being ignored. The pin is compared at
  startup and again for every quote delivered by the quote service.
- The admin console **Key Security** tab reports mode `hardware-sgx`, "Attestation:
  verified" and security level `hardware` only when the enclave verified its SGX
  evidence on this boot. A simulated or debug enclave reports `host-sealed` and
  "unverified" with a note, also in a `tee-sgx` build.
- In strict mode, TEE initialization/self-check/attestation failures stop startup.
- In opportunistic mode, the node logs a warning and continues without TEE when TEE setup fails.
- SGX runtime validation loop (includes peer checks, sync progress, repeated RPC validation, and TEE key-export denial checks):
  `scripts/validate-tee-sgx-runtime.sh --iterations 100 --require-block-progress`.
- If strict SGX startup fails with non-terminal DCAP status (for example `0xA008`), use `--allow-non-terminal-qv` only as a temporary operator override while platform remediation is in progress.
- TestNet strict SGX validation example (real hardware + 100-loop runtime checks):
  `scripts/validate-tee-sgx-runtime.sh --config neo_testnet_node.toml --rpc-url http://127.0.0.1:20332 --storage /tmp/neo-tee-validate-storage --iterations 100 --require-block-progress --allow-non-terminal-qv`.
- If another local process already binds default P2P ports (for example `10333`/`20333`), run validation with alternate ports:
  `--listen-port 30333 --rpc-port 30332 --rpc-url http://127.0.0.1:30332`.
- Fail-closed auto check: run with an invalid evidence path and `--tee-auto` and verify startup aborts (no cleartext fallback) unless `[tee] backend = "software"`.
- Ordinary-mode control check: run without `--tee`/`--tee-auto` on a clean storage path and verify `getconnectioncount > 0`, `getblockcount` increases, and `invokefunction ... totalSupply` returns `HALT`.
- Useful log checks:
  - strict enable: `verified SGX quote and sealing key binding in strict mode`
  - auto fail-closed: startup error when `--tee-auto` cannot initialize TEE (unless software backend)
  - auto success: `TEE auto mode: runtime initialized successfully`

## Monitoring hints
- Start the loopback listener with `--health-port <port>`. Read `sample_status` and `sample_age_ms` from `/healthz` before using the heights. Treat `unavailable` and `stale` as missing current evidence. See [the metrics guide](METRICS.md) for the readiness rules and the `/metrics` exposition.
- The admin console uses a separate one-second status poll. On `/api/overview`, `updated_at_unix` records the start of collection. Zero means the first sample is pending. A missing, future-dated or more than ten-second-old sample sets `stale`. A busy pool or unavailable peer table leaves the previous timestamp intact. The scorecard withholds sync and peer points for stale observations.
- With StateService enabled, the sync score considers both the local root's distance from the block tip and the validated root's distance from the local root. Either gap above 4 blocks prevents full credit. A gap above 50 fails the check. Missing or reversed indices cannot establish zero lag.
- Track:
  - `neo_block_height` and `neo_header_height` (their difference is the sync lag)
  - `neo_connections` and `neo_timeouts_total` for peer churn
  - `neo_mempool_verified` / `neo_mempool_unverified`
  - `neo_storage_free_bytes` / `neo_storage_total_bytes` for the MDBX storage volume
  - `neo_mdbx_max_readers` for the effective reader slot limit and `neo_mdbx_num_readers` for the high-water mark. Equal values can persist after recovery. Check for current `MDBX_READERS_FULL` errors and failed reads before acting.
  - `neo_consensus_*` and `neo_securesign_*` for dBFT consensus and SecureSign gRPC latency/keepalive (see `docs/METRICS.md`)
  - Process memory and FD count (`nofile` should allow >= 65535)
- `make compose-monitor` (or `GRAFANA_ADMIN_PASSWORD=... docker compose -f monitoring/docker-compose.yml up -d`) starts the ready-made Prometheus/Alertmanager/Grafana stack in `monitoring/`; it scrapes `host.docker.internal:9090` and provisions five dashboards and the alert rules.
- See `docs/MONITORING.md` for ports, the alert list and troubleshooting.

## Storage retention and state-reads indexing

- `[application_logs] retention_blocks = <N>` and `[tokens_tracker] retention_blocks = <N>` enable sliding-window pruning of aged execution logs and transfer history while preserving current NEP-17/NEP-11 balances (default `0` = retain full history).
- `[tokens_tracker] max_transfers_per_account = <N>` (JSON alias `MaxTransfersPerAccount`, default `0` = unlimited) independently caps retained sent and received transfers per account in exact C# `QueryTransfersDescending` order across live commits, dual-lane parallel replay, and offline compaction, without adding metadata keys or touching live `0xe8`/`0xf8` balances.
- `[state_reads] enabled = true` records zstd-compressed per-block storage read sets served via `getblockstatereads` (set `retention_blocks > 0` for a bounded window).
- `[dbft.remote_signer]` connects a validator to a SecureSign gRPC daemon over WireGuard using workload HMAC authentication (`workload_token_file` or `SECURE_SIGN_WORKLOAD_TOKEN`; plaintext tokens in TOML are rejected).

### TokensTracker upgrades

New archive templates select both NEP-11 and NEP-17. Existing configurations keep their selected standards. Set `enabled_trackers = ["NEP-11", "NEP-17"]` in `[tokens_tracker]` to select both. An empty list tracks neither.

The default index is `TokensBalanceData_{0}`. The Neo v3.11.6 sample JSON explicitly uses the singular `TokenBalanceData`. Each `{0}` expands to the eight-digit uppercase network ID, such as `334F454E` for mainnet. Paths without a placeholder gain the network suffix automatically. Use separate physical directories for each network.

With MDBX, the node prefers the network-specific index. If only an older unsuffixed index exists, including the previous Rust default `TokenBalanceData`, the node leaves it untouched, logs both paths and skips TokensTracker. Verify the network offline before migrating the index to the indicated path. If the network is uncertain, rebuild the index from the correct chain in a separate directory. An explicit `{0}` template selects its own index directly.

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
- Stall rule (fixed thresholds, no model): when the node makes no progress for
  30 s, 90 s or 300 s while peers are connected, the detector reports level 1, 2
  or 3 and the worker applies `IncreaseSampling`: the sampling interval is
  halved (100 ms floor) so evidence is collected faster. It returns to
  `sampling_interval_ms` as soon as the detector sees the chain healthy again.
  Without connected peers the result is `unknown` and nothing is applied.
- The stall action, the sender-burst rule and their audit entries are applied
  before any model call. The advisory model diagnosis runs on its own task, one
  at a time, so a slow or unreachable provider delays none of them.
- Model budget: `diagnostics.model_provider.limits` caps the provider per
  process (`request_budget` = 100 requests and `token_budget` = 100,000
  estimated tokens by default) and the budget is never reset. Once it is used
  up the model is not called again until restart (audited as `budget_exhausted`);
  the deterministic rules keep working. A provider response above 1 MiB is
  rejected.
- The audit trail is hash-chained and a journal that fails verification is
  refused rather than partially trusted. That makes edits evident, not
  impossible: the chain is not anchored outside the node, so an attacker with
  write access to `audit_path` can replace it with a consistent chain. Ship it
  off the host if it has to serve as evidence.
- Sender admission-burst rule (`sender_burst_window_ms`, `sender_burst_threshold`,
  `sender_burst_max_quarantined`): the mempool reports every correctly signed
  admission it refuses, and `sender_burst_threshold` refusals of one sender
  inside the window produce evidence and an audited finding. The rule is
  deterministic and makes no model call, so it also works without a model
  provider credential.
- The rule only records evidence until `allow_transaction_quarantine = true`
  and `observe_only = false`. Then up to `sender_burst_max_quarantined` of that
  sender's pooled transactions are left out of this node's own block proposals
  until the label expires (30 s at most, 1% of the pool, two episodes per
  transaction). The transactions stay in the pool, are still relayed and are
  still included in blocks proposed by other nodes.
- Watch `admission_failures_observed`, `sender_bursts_detected` and
  `quarantine_expiries_audited` on the AI Agent tab. The first two rise with
  evidence only; `quarantine_expiries_audited` rises only while labels were
  actually applied.
- An attacker can replay a victim's old signed transactions to make the rule
  label the victim. The label is short and proposal-local; treat
  `sender_bursts_detected` as a signal to inspect, not as a block list.

## Continuous State Root Validation
Continuous state root validation is handled by the scripts in `scripts/`. The Python validator `scripts/continuous-stateroot-validation.py` continuously compares every local root returned by `getstateroot` to an official Neo RPC snapshot (defaults to `http://seed1.neo.org:10332`) and writes a JSON status file (default `--output /tmp/stateroot-validation.json`) containing `total_compared`, `total_mismatched`, `rate_per_second`, and the last 100 mismatches. Run it with `python3 scripts/continuous-stateroot-validation.py --local http://127.0.0.1:10332 --reference http://seed1.neo.org:10332 --batch 500 --workers 8 --output /tmp/stateroot-validation.json`. The validator will pause when the local node lags, report progress to stdout, and stop automatically if more than 10 mismatches are detected so you can inspect the JSON and log output for the first divergence.

If the node is running with RPC authentication (`--rpc-hardened` / `NEO_RPC_USER` + `NEO_RPC_PASS`), keep the validator on the node host so it can reach `http://127.0.0.1:10332` without a proxy. You can either allow an unauthenticated loopback interface or wrap the validator in a helper that injects the `Authorization: Basic` header before each request; the script itself uses `http.client` so it must see the same request headers you would hit the RPC with manually.

For an operator-friendly long-lived process, use `scripts/validate-stateroot-continuous.sh`. It batches a range of heights (default 1,000 blocks per iteration), compares each local root to `http://seed1.neo.org:10332`, and writes progress to `/tmp/stateroot-validation.log` while storing the next block to validate in `/tmp/stateroot-last-validated`. Export `LOCAL_RPC="http://127.0.0.1:20332"` and `REF_RPC="http://seed1.neo.org:10332"` before running `./scripts/validate-stateroot-continuous.sh [batch_size] [sleep_seconds]`. The script shells out to `curl -s --compressed` for each RPC call, so enable Basic auth by adding `-u "$NEO_RPC_USER:$NEO_RPC_PASS"` to the `curl` command inside the helper if your local node enforces credentials on loopback.

The shell wrapper logs every mismatch (first one is kept in `FIRST_MISMATCH` and the loop aborts if there are 10+ mismatches) and appends JSON-friendly status information to the log file. The resume file lets you restart the validator without rechecking previously validated blocks; read `/tmp/stateroot-last-validated` after a restart to confirm where the next batch begins. For post-mortem analysis, check both `stateroot-validation.log` and the JSON summary from the Python validator, and keep the official Neo seed list (`seed1`–`seed5`) handy in case you need to rotate the reference RPC to avoid throttling.

## Incident response basics
- If out of sync: restart, then check peers/ports and compare network magic/seed list. If the DB is corrupt, restore from the latest good backup and resync.
- If startup fails with a ContractManagement integrity error, do not keep restarting the same data directory. Move the corrupted directory aside, restore a backup, or re-bootstrap/resync.
- If RPC is overloaded: raise `rpc.max_connections` / `NEO_RPC_PORT` and place a reverse proxy with rate limits; consider moving RPC to a dedicated instance.
- If disk is full: expand the volume, prune old backups/logs, and keep MDBX + StaticFiles on fast, durable storage.
- If plugin state looks off: check loaded plugins via the `listplugins` RPC (enable it behind auth/proxy only when you need remote visibility; it is disabled by default in production).

## Upgrades
- Backup data and configs.
- Deploy new binaries (or rebuild Docker image), then restart the service.
- Watch logs during catch-up; verify RPC health and height parity after upgrade.
