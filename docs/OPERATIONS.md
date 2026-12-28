# Operations Runbook

Practical checks and routines for running the `neo-node` daemon in production.

## Management access

- Check `neo-node --help` on the service host. The standard build includes
  the `admin` feature. A minimal MDBX-only build omits the Web options
  and still supports the N3 explorer. See [build options](DEPLOYMENT.md#feature-flags).
- Start the [management console](admin-console.md) with `--web`. It listens
  on `127.0.0.1:49340` by default. `NEO_ADMIN_PORT` only changes the port.
  On direct loopback, the temporary token appears once on an interactive
  terminal. Redirected stderr gives the temporary file path. Use a
  private `--admin-token-file` for a stable login. Keep the access
  policy file writable and backed up separately from the public node data.
  The file contains the enrolled authenticator secret.
- Review **Access security** for console sessions, IP rules and temporary
  bans. Web IP rules do not change SSH, P2P or RPC policy. With MFA enrolled,
  use a fresh code for each sensitive action.
- On N3 use the separate `--explorer` switch to expose a local, read-only block
  browser on `127.0.0.1:49341`. It needs no login. See [Devnet](DEVNET.md)
  for private-network supervision with one, four or seven validators.
- For [NeoFS storage](admin-console.md#neofs-monitoring), check `/api/neofs`
  after signing in. Check local shard health, the Netmap epoch and online
  membership separately. A healthy process can still be absent from the
  network. Diagnose missing metrics and a missing local plaintext gRPC
  listener separately. This role has no N3 explorer or transaction pool.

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
  - On a running node, use **Overview → Storage & backup → Back up** with
    `--web`. For a separate volume, add `--admin-backup-root /backups` at
    startup and choose a new directory under that existing root. The
    [automation helper](DEPLOYMENT.md#automated-backup) and
    `make backup-rocksdb BACKUP_DIR=/backups` require `NEO_ADMIN_TOKEN_FILE`
    or `NEO_ADMIN_TOKEN`, bearer automation enabled and no enrolled MFA.
  - Node stopped: `neo-node --config <profile> --backup-dir /backups/neo-node-$(date +%F)`, or `make db-backup CONFIG=<profile>`; `deployment/mainnet/scripts/backup.sh` stops and restarts the service around it.
- For store sizes, `neo-node --config <profile> --db-stat` opens the chain
  store read-only and prints disk usage, entries, bytes and share per table.
  On a running node, **Overview → Storage & backup → Measure** scans every
  open store (`POST /api/storage/measure`, report at `GET /api/storage`).
  Schedule this scan during a quiet period. Reading all entries may take
  minutes. A read error fails the measurement.
- [Restore from backup](DEPLOYMENT.md#restore-from-backup) offline. Stop the
  service, supervisor and signers, including automatic restarts. Isolate the
  old host before failover. As the service account, verify the unpacked
  directory with `neo-node db verify-backup DIR`. Check the network, height
  range and paths, then preview `neo-node db restore DIR --dry-run` or
  `scripts/restore-backup.sh DIR --dry-run`. Without `--dry-run` the native
  command writes immediately and the script prompts by default.
  - Keep destinations separate from the backup and one another. The original
    primary and its direct `ConsensusState` store can be restored together.
    With `--to ROOT`, update every ledger, index and recovery path.
  - An older ledger must never roll back signing history. Only consensus
    watermarks at the destination root are merged. Check the latest signer
    records separately after relocation. Never transfer a local `.lease` or
    clear a legacy `.lock` to start a replacement signer.
  - On interruption or failed rollback, keep all writers stopped and inspect
    every target, `.pre-restore-<timestamp>` directory and log. Resume one
    instance only after checking the stores and signing history.
  - The manual backup drill in the source tree (`.github/workflows/backup-drill.yml`)
    exercises the console gate, extra backup directory, restore and reboot.
- Disk space: keep at least 20% free where MDBX data and StaticFiles reside; monitor SSD space and inode usage.
- Network markers: on first boot the node writes `network.meta` (the network magic) into the storage directory; a later boot refuses a directory that is marked for another network, so use a matching directory per network. A directory without a marker is not trusted: before the marker is written, the node opens the store read-only and refuses to start when its block 0 is not the genesis block of the configured network (`Storage genesis mismatch ... holds the chain of another network`). Nothing is written in that case. Fix it by starting with the network the store belongs to, or by moving the store aside; deleting a marker does not turn a store into a first boot. An empty directory is still a first boot.
- Catch-up batching: while the node lags by more than 5,000 blocks the chain store runs in catch-up mode (batched MDBX commits without per-block sync). Leaving catch-up mode below a lag of 500 blocks returns the store to durable per-block commit semantics.
- Persistent stores with a resolved path normally use
  `<storage>/mempool.snapshot`. The `exchange` role defaults to
  `<storage>/mempool.bin`. Memory storage has no implicit snapshot path.
  Override the location with `[mempool] persistence_path` or set it to
  `""` to disable persistence.
- A clean shutdown saves pooled transactions. At startup the node renames
  the snapshot with a `.restoring` suffix, reads up to 1 GiB into the
  unverified set and schedules verification against the current chain.
  The snapshot is consumed on restore. If a previous restore was
  interrupted, the node skips that file and attempts to rename it with
  a `.quarantined` suffix. Inspect the logs before taking further action.
  A killed process cannot save the current pool.
- The P2P layer remembers up to 50,000 recently rejected transaction hashes,
  dropping the oldest first. It skips repeated announcements and payloads
  for cached hashes until the next block is persisted. A wallet can retry
  via `sendrawtransaction` on a node that enables it. Normal admission
  checks and any active local hold still apply.
- In **Peers**, review connections before [banning a peer](admin-console.md#peer-bans).
  A manual ban closes existing connections and also applies to trusted
  peers. To retain bans, set `ban_list_path` under `[p2p]`, for example
  `data/banlist.json`. The node attempts to save active bans after an
  operator change and on clean shutdown. Check `data.persistence` in the
  `POST /api/peers/setban` response. A value of `failed` calls for checking
  the node logs and storage. The live change remains in effect. Both
  writing and loading have a 4 MiB limit. Startup ignores expired entries.
  To clear all persisted bans, stop the node and remove the ban list file.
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
- `make preflight` runs `--check-all` against both built-in network profiles
  and opens their stores. Stop any other writer first.
- A missing or empty MainNet/TestNet storage directory starts fast sync automatically. `--fast-sync` (or `[fast_sync] enabled = true`) requests the same bootstrap on a later start. `NCSP v3` import refuses to wipe a store that already has chain data. See [fast-sync.md](fast-sync.md).
- Control import durability checkpoints with `NEO_IMPORT_FLUSH_INTERVAL` (default `1,000,000` blocks for `.acc` imports). Lower values reduce recovery loss window after crashes at the cost of throughput.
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
  `python3 scripts/continuous-stateroot-validation.py --local-config /etc/neo/config.toml`
- Override the local RPC explicitly when needed:
  `python3 scripts/continuous-stateroot-validation.py --local http://127.0.0.1:20332 --local-user "$NEO_RPC_USER" --local-pass "$NEO_RPC_PASS"`
- Override reference RPCs with repeated or comma-separated `--reference` flags. By default the validator rotates across `seed1` through `seed5`.
- The validator persists the last fully compared block to `/tmp/stateroot-last-validated` and writes structured status JSON to `/tmp/stateroot-validation.json` unless `--resume-file` / `--status-file` are overridden.
- Use `--once` to validate only up to the current local state-root height and exit, or `--stop-at <height>` for a bounded replay window.
- The compatibility shell entrypoint delegates to the Python validator and accepts environment overrides such as `LOCAL_CONFIG`, `LOCAL_RPC`, `REFERENCE_RPCS`, `STATUS_FILE`, and `RESUME_FILE`:
  `scripts/validate-stateroot-continuous.sh 500 5`

## Configuration changes

- For [role deployments](NODE_ROLES.md), preview with `--show-role`, then
  replace that option with `--check-config` and include the intended startup
  options. In particular, include `--web` to check console credentials and
  policy. Neither command starts a listener or proves election or wallet
  availability.
- Edit the TOML or use the [configuration editor](admin-console.md#configuration-editing)
  on a writable `--config` profile. Restart to activate the changes.
  Keep the previous profile and its `.bak` copy private.
- For a candidate, verify the expected public key and next-boot mode.
  Observation continues without signing after election. Standby needs a
  matching signer, synchronization and eligibility for the next block.
  Check the live signing height. Run only one active instance per signing
  identity. Use a separate [manual transfer signer](admin-console.md#manual-transfer-approval)
  for approvals with a wallet password and a new authenticator code.
- For Docker/compose, update env vars (`NEO_NETWORK`, `NEO_CONFIG`, `NEO_STORAGE`, `NEO_BACKEND`, ports) and `docker compose up -d` to re-create the container.
- After changes, confirm RPC health and peer counts; watch logs for errors on startup. CORS is disabled by default; if exposing RPC beyond localhost, place it behind a reverse proxy with TLS/auth/rate limiting instead of opening it directly.
- If file logging is enabled, ensure the chosen directory exists and is writable by the service.
  Reserve the numbered archive names and the `.rotating` suffix for the node.
  If a rotation stops halfway through, the writer attempts to restore the
  active log and backs off for one minute. A leftover `.rotating` file
  blocks further numbered rotations. After stopping the writer, preserve
  that file under a separate name and check the active log and archives
  before restarting. Check free space if the log keeps growing.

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
- In **Keys & signing → Key protection**, check the mode and attestation
  status. Only verified SGX evidence for this boot supports `hardware-sgx`.
  A simulated or debug enclave reports `host-sealed` and unverified
  attestation, including in a `tee-sgx` build.
- In strict mode, TEE initialization/self-check/attestation failures stop startup.
- With `--tee-auto`, setup failures also stop startup on the default and
  hardware backends. Continuing after a failure requires an explicitly
  selected software backend with privacy mode off.
- SGX runtime validation loop (includes peer checks, sync progress, repeated RPC validation, and TEE key-export denial checks):
  `scripts/validate-tee-sgx-runtime.sh --config /etc/neo/config.toml --iterations 100 --require-block-progress`.
- If strict SGX startup fails with non-terminal DCAP status (for example `0xA008`), use `--allow-non-terminal-qv` only as a temporary operator override while platform remediation is in progress.
- TestNet strict SGX validation example (real hardware + 100-loop runtime checks):
  `scripts/validate-tee-sgx-runtime.sh --config /etc/neo/testnet.toml --rpc-url http://127.0.0.1:20332 --storage /tmp/neo-tee-validate-storage --iterations 100 --require-block-progress --allow-non-terminal-qv`.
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

- Build with `cargo build --release --locked -p neo-node --features ai-diagnostics`
  and set `enabled = true` under `[diagnostics]` to start the diagnostics
  worker. The default `observe_only = true` evaluates and audits actions
  without executing them. For operator-requested transaction advice, also
  configure a [model provider](admin-console.md#optional-ai-review) and
  approve its use in **Access security**.
- The durable hash-chained audit trail lives at `diagnostics.audit_path`
  (JSONL). Its bounded tail is visible under **AI assistant**.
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
- Under `[diagnostics.model_provider.limits]`, the default allowance is
  100 requests and 100,000 estimated tokens per hour per process. The
  next reservation after `budget_window_ms` (default `3600000`) starts a
  new accounting window. Set it to `0` for a process-lifetime budget.
  Budget exhaustion leaves deterministic rules running. Provider responses
  above 1 MiB are rejected.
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
  `quarantine_expiries_audited` under **AI assistant**. The first two rise with
  evidence only; `quarantine_expiries_audited` rises only while labels were
  actually applied.
- An attacker can replay a victim's old signed transactions to make the rule
  label the victim. The label is short and proposal-local; treat
  `sender_bursts_detected` as a signal to inspect, not as a block list.

## Reviewing transactions during a stall

1. In **Overview**, check sample freshness, local block and header heights,
   peers and validator status. Compare with an independent node before
   drawing a conclusion about the network.
2. In **Mempool → Review**, find the hash or sender and inspect the exact
   fees, expiry height, signer scopes and script summary. A sender burst
   alone cannot establish that a specific transaction caused the stall.
3. Record the reason for any [manual decision](admin-console.md#mempool-review).
   A hold temporarily removes one transaction from this node's pool.
   Release runs normal checks again. An expired hold discards the local
   copy. Clearing an automatic proposal label is a separate action.
4. Refresh the transaction, then check whether heights advance and the
   pool drains. After a timeout, read the latest state before retrying.
   [Optional model advice](admin-console.md#optional-ai-review) needs an
   approved provider and an explicit access setting. It takes no action.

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
