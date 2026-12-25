# Web admin console

## Overview

The node ships an optional embedded web management console (`neo-admin`
crate, `admin` feature — on by default). It is a single-file, dependency-free
UI served by the node itself on the same warp HTTP stack as the RPC server:
no Node.js/npm build, no external assets, nothing to install.

The console covers node operation end to end:

| Tab | Content |
|-----|---------|
| Overview | stat tiles (block/header height, peer lag, peers, mempool, uptime, storage volume, execution mode) with sparklines, live line charts for block/header height, peers and mempool, service chips, node identity with active-role chips, storage backup status with a "back up now" button, store sizes per table with a "measure now" button |
| Peers | summary tiles (highest/average peer height), a sortable, searchable peer table (address, listen port, version, services, height, lag vs local, last seen) with a `ban` button per row, and a banned-addresses card (add a ban for 1 hour to 30 days, lift a ban) |
| Configuration | the full node profile as editable typed fields with key search, per-field revert, pending-change tracking, a review-and-apply diff modal, and a raw masked-TOML view |
| Identity | network identity (name, magic, listen port, seeds) and node data identity (storage, backend, build, profile path) |
| Node Roles | per-role cards (oracle incl. NeoFS sub-form, consensus, state service, RPC, signer service, AI agent) showing live running state vs profile configuration, with typed forms that write the matching TOML sections |
| Keys & Wallets | active wallet backend, accounts (address, label, default/locked/has-key state), plus wallet actions: create a NEP-6 wallet, open/inspect an existing one, attach a wallet as the node wallet (`[unlock_wallet]`) |
| Key Security | effective key security level (TEE/HSM/software), TEE posture with simulation warnings, RPC credential rotation, recommendations |
| Signers | unified signer service status (default provider, policy version, request timeout), purposes, providers and principal tables, plus signer-service configuration bound to a wallet key |
| AI Agent | diagnostics worker status (worker/sampler/mode/kill switch/model provider), runtime counters, `[diagnostics]` configuration incl. the optional model provider, a bounded audit-trail view, and deterministic on-demand diagnosis |
| Logs | live tail of the node's log file with level chips, message/target search, follow mode and structured JSON parsing |
| Metrics | Prometheus text exposition with syntax coloring |
| Monitoring | telemetry overview: Better Stack log-forwarding status (counters, last success/error, deep link, non-secret configuration) and the `[telemetry.metrics]` Prometheus card |

## Enabling

The console is opt-in at runtime and disabled unless a port is given:

| Flag / env | Default | Meaning |
|-----------|---------|---------|
| `--admin-port` / `NEO_ADMIN_PORT` | off | Binds the console on this port. Without it, no console starts. |
| `--admin-bind` / `NEO_ADMIN_BIND` | `127.0.0.1` | Bind address. Non-loopback binds require a static token (fail-closed otherwise). |
| `--admin-token` / `NEO_ADMIN_TOKEN` | none | Static bearer token. Must be at least 16 characters. |
| `--admin-trusted-proxy` / `NEO_ADMIN_TRUSTED_PROXY` | none | Reverse proxy the console accepts requests from (see [Behind a reverse proxy](#behind-a-reverse-proxy)). |

```
neo-node --admin-port 49340
```

The token is accepted once at the UI unlock screen and kept in browser
`sessionStorage` for the tab session only.

## Authentication

- Bearer token on every `/api/*` call; the token digest (SHA-256) is held in
  memory and compared with a constant-time comparison.
- `NEO_ADMIN_TOKEN` is hidden from `--help` output (`hide_env_values`), as are
  the other secret environment overrides (`NEO_RPC_USER`, `NEO_RPC_PASS`,
  `NEO_RPC_TLS_PASS`, `NEO_WALLET_PASSWORD`).
- With no static token **and a loopback bind**, a 24-byte ephemeral token is
  generated per boot and logged once:
  `admin console: generated ephemeral token (loopback bind, valid for this boot only)`
  (log target `neo::admin`). Grab it from the node log to unlock the UI.
- A non-loopback bind without a static token refuses to start.
- `/` (the UI document) and `/healthz` are public; everything else under
  `/api/` requires the token. 401 carries no hints about the token.

### Brute-force throttling

Failed token attempts are throttled so online guessing is impractical (the
policy is fixed — there are no knobs):

- 3 failures from one source are tolerated (typos); the 4th failure opens an
  exponential backoff window for that source (200 ms doubling, capped at 8 s).
  While the window is open, the source is answered with `429` + `Retry-After`
  **even with the correct token** — a throttled caller cannot be told apart
  from an attacker. A successful login clears the window.
- Token failures from **at least 32 distinct sources within 60 s** trip a
  global circuit breaker: authentication is locked for 60 s for every
  non-loopback caller — **even with the correct token**. One address alone
  can never trip it, so a lone attacker cannot lock the operator out. The
  lock keeps its schedule: attempts refused during a lock are not counted,
  so a flood cannot push the expiry out. A caller reaching the console over
  loopback is not held by the global lock (it is still subject to the
  per-source backoff); anything that can reach loopback can already read the
  token from the node log. The per-source table is bounded at 256 entries.
- Reports are GET-only and actions are POST-only; anything else is `405`.
- Request bodies on writing routes (`PUT /api/config`, all POST actions) are
  capped at 64 KiB — larger bodies are refused with `413` before being read.
- Every response — including 401/405/413 — carries `X-Content-Type-Options:
  nosniff`, `Cache-Control: no-store`, `Referrer-Policy: no-referrer` and
  `X-Frame-Options: DENY`; the UI document additionally carries the CSP below.
- The UI document is served with a restrictive CSP (`default-src 'none'`,
  inline style/script only, `connect-src 'self'`).
- Server data never lands inside an inline event handler: every node address,
  path or key is rendered through `esc()` (incl. single quotes) and read by
  delegated listeners from `data-*` attributes. The dashboard link is opened
  only for `http:`/`https:` URLs (`noopener noreferrer`); anything else is
  shown as text.

## Behind a reverse proxy

The console speaks plain HTTP, so anything beyond the host belongs behind a
TLS terminating proxy. By default the console keys throttling on the TCP
peer, which for a proxied console is the proxy itself: every client then
shares one backoff window and a single attacker can hold the operator out of
it. Declare the proxy to key on the real client instead:

```
neo-node --admin-port 49340 --admin-token "$NEO_ADMIN_TOKEN" \
         --admin-trusted-proxy 127.0.0.1
```

- Only connections from that address are accepted; anything else gets `403`
  before its token is looked at.
- The client address is the **rightmost** `X-Forwarded-For` entry — the hop
  the proxy appended, not what the client claims. Configure the proxy to
  append the address it saw (`proxy_set_header X-Forwarded-For
  $proxy_add_x_forwarded_for;`, or `$remote_addr` on the last hop).
- A request from the proxy without a usable header is refused (`403`) rather
  than folded into a shared window, so a forgotten header is noticed at once.
- Without `--admin-trusted-proxy` forwarding headers are ignored.

The bind address should still be loopback unless the proxy runs on another
host; the non-loopback token requirement is unchanged.

## Configuration editing

Editing goes through a deliberately narrow pipeline:

1. `GET /api/config` returns the profile as a typed JSON tree; values whose
   key names look secret are masked as `********` and never leave the node.
   The rule is recursive over tables, array-of-tables and inline tables, and
   matches `pass`, `secret`, `token`, `credential`, `private`, `mnemonic`,
   `api_key`, `access_key`, `signing_key`, `key_hex`, `epoch_key`, plus the
   standalone words `key` and `wif` (so `[committee].epoch_key_hex` is masked
   too; names containing `public` are kept).
2. `PUT /api/config` accepts a list of `{table, key, value}` changes:
   - only **existing** keys can be changed (no new keys or sections);
   - the new value must match the existing TOML type;
   - the masked placeholder is refused, so masked secrets cannot be
     corrupted by accident — a real secret is replaced by entering the
     actual value;
   - `null` removes an optional key;
   - arrays are replaced wholesale.
3. Before writing, the merged profile is re-parsed as `NodeConfig` and run
   through the same `validate_node_config` gate as startup (storage path,
   backend, protocol, hardened-RPC rules). An invalid edit never touches
   the profile.
4. Writes preserve formatting and inline comments (toml_edit), write a
   `<profile>.bak` backup, and land via temp-file + atomic rename. The backup
   and the replacement keep the profile's own permission bits (Unix); a
   failed rename removes the temporary file.
5. Every successful apply reports `restart_required: true` — the console
   changes the profile on disk, never live runtime state.

## API

| Method | Path | Auth | Purpose |
|--------|------|------|---------|
| GET | `/` | none | Single-file console document |
| GET | `/healthz` | none | Liveness probe |
| GET | `/api/overview` | token | Node snapshot (heights, peers, mempool, storage, features, staleness) |
| GET/PUT | `/api/config` | token | Masked profile view / validated change set |
| GET | `/api/keys` | token | Wallet backend + account metadata (read-only) |
| GET | `/api/signers` | token | Signer service report (providers, purposes, principals) |
| GET | `/api/tee` | token | TEE mode, privacy posture, attestation state |
| GET | `/api/peers` | token | Connected-peer table: address, listen port, version, services, reported height, last seen; `banned` lists the bans in force (503 when unavailable) |
| GET | `/api/logs` | token | Bounded tail of the node's log file (last 256 KiB, ≤ 400 entries; 503 when file logging is off) |
| GET | `/api/metrics` | token | Prometheus text exposition (503 when metrics are off) |
| GET | `/api/roles` | token | Per-role live state vs profile configuration for the six node roles (oracle incl. NeoFS, consensus incl. `[dbft]` mirror, state service, RPC, signer service, AI agent) |
| GET | `/api/monitoring` | token | Telemetry report: `[telemetry.metrics]` configuration plus Better Stack forwarder configuration and live status counters |
| GET | `/api/ai-agent` | token | Diagnostics worker status snapshot, `[diagnostics]` configuration (incl. model provider metadata — never the credential), and a bounded audit-trail tail |
| GET | `/api/backup` | token | Storage backup job: `state` (`idle`, `running`, `done`, `failed`), target, stores, block heights, elapsed time, error |
| POST | `/api/backup/start` | token | Copy every open MDBX store into `target` (see [Storage backup](#storage-backup)) |
| GET | `/api/storage` | token | Store sizes: per store the size on disk, entries, key and value bytes, and its tables with entries, bytes and share (see [Store sizes](#store-sizes)) |
| POST | `/api/storage/measure` | token | Measure every open store; answers the running job |
| POST | `/api/peers/setban` | token | Ban or unban one IP address (see [Peer bans](#peer-bans)) |
| POST | `/api/wallet/create` | token | Create a NEP-6 wallet with a freshly generated key (NEP-2 encrypted on write; private key never displayed or logged) |
| POST | `/api/wallet/open` | token | Open an existing NEP-6 wallet, verify the password, list public account metadata |
| POST | `/api/wallet/attach` | token | Point `[unlock_wallet]` in the profile at a wallet file (password is never written; see below) |
| POST | `/api/security/rotate-rpc-credentials` | token | Generate fresh `rpc.rpc_user`/`rpc.rpc_pass` via the OS RNG, enable RPC auth, write them to the profile (credentials shown once) |
| POST | `/api/signers/configure` | token | Generate a full `[signer_service]` section bound to a wallet's default key-backed account, validated with the node's startup checks |
| POST | `/api/roles/configure` | token | Write the TOML section for one role (`oracle`, `consensus`, `state_service`, `rpc`, `signer_service`, `ai_agent`) from a whitelisted field set; validated, `.bak` backup, atomic replace, restart required |
| POST | `/api/telemetry/configure` | token | Write `[telemetry.metrics]` and the non-secret `[telemetry.betterstack]` fields (the source token itself is never written — it stays in the environment variable) |
| POST | `/api/ai-agent/diagnose` | token | Run one deterministic on-demand diagnosis (consensus snapshot export + stall classification); no model call, no profile write, no restart required |

## Peer bans

The node bans an address by itself when its reputation score falls below the
threshold (one hour; trusted peers are never banned automatically). An operator
can do the same by hand, as Bitcoin Core's `setban` and `listbanned`:

- `GET /api/peers` lists the bans in force under `banned`: address, reason,
  issue time and end time.
- `POST /api/peers/setban` with `{"ip": "203.0.113.7", "command": "add"}` bans
  one IP address. `bantime` (seconds, default 86400) sets the term and
  `reason` (default `banned by operator`) is kept with it. `"command":
  "remove"` lifts the ban. The answer is the list in force after the change.
- An added ban takes effect at once: the address's open connections are closed
  and new ones are refused until the term ends. It applies to trusted peers
  as well, so unban a seed node after an investigation instead of waiting.
- With `[p2p] ban_list_path` set, the list is written to that file on a clean
  shutdown and right after an operator change, and read back before the node
  connects at the next start (`docs/OPERATIONS.md`).

## Storage backup

`POST /api/backup/start` with `{"target": "<directory>"}` copies every store the
node has open into a new directory while the node keeps running, and answers
with the running job:

- Each store is copied through MDBX's own consistent snapshot copy API, so it is one point in
  time. The node's database files are never read at file level while they change.
- The target is resolved to an absolute path, must not exist yet, and must not
  lie inside or around an open store (400 otherwise). A second job is refused
  while one is running.
- The copy runs on its own thread; poll `GET /api/backup` until `state` is
  `done` or `failed`. The node logs `storage backup written` or `storage
  backup failed` (target `neo`).
- The directory holds one subdirectory per store and a `BACKUP_MANIFEST`
  (format, network, block height and hash at the start, store names and source
  paths, `primary_store`). The job state lives in memory and is lost on restart.
  On a node without an MDBX store the job ends as `failed`.
- The Overview tab pre-fills the target with `<storage path>-backup-<UTC
  timestamp>`, a sibling of the storage directory.

The copy keeps the node online but does not verify itself. Restore is offline
by design: stop the node and run `scripts/restore-backup.sh <backup>`.
`neo-node --backup-dir <directory>` writes the same layout with the node
stopped. `docs/OPERATIONS.md` has the runbook.

## Store sizes

The MDBX store keeps entries in one B+Tree data table keyed by contract id and
storage prefix (with immutable cold ledger payloads offloaded to `StaticFiles`
segments). What tells logical tables apart is the leading key bytes. A
measurement therefore streams every live entry of every open store once and sums
the key and value lengths per group of leading key bytes (as `reth db stat`):

- `POST /api/storage/measure` starts a measurement and answers the running
  job; poll `GET /api/storage` until `state` is `done` or `failed`. The
  report holds, per store, the size of its directory on disk, the number of
  entries, the summed key and value bytes, and its tables largest first,
  each with entries, bytes and share. A second measurement is refused while
  one is running.
- It reads every store: seconds on a small node, minutes on a synced one.
  The scan takes no snapshot and bypasses the block cache, so it pins nothing
  and the node's working set stays cached. The node keeps writing meanwhile,
  so the figures are a close estimate and not one point in time.
- The size on disk and the summed key and value bytes are two views of one
  store, and either can be the larger: MDBX adds B+Tree page overhead and free
  pages alongside `StaticFiles` cold segment files.
- Tables are named after what keyed them. In the chain store the ledger's
  four tables are `LedgerContract.Blocks`, `LedgerContract.Block hashes`,
  `LedgerContract.Transactions` and `LedgerContract.Current block`, any other
  table of a native contract is `<contract>.0x<prefix>` (the storage prefix
  that follows the contract id), the state service's records are
  `State service.State trie nodes`, `State service.State roots` and so on,
  and a deployed contract's is `Contract <id> 0x<prefix>`. Every other table
  shows its key prefix in hex, as do the tables of stores that are not keyed
  by contract id (such as `ApplicationLogs`).
- The Overview tab lists the twelve largest tables per store and has a
  "measure now" button. The report lives in memory and is lost on restart.
  A node without an MDBX store answers `failed`.
- `neo-node --db-stat` prints the chain store's report in the same layout and
  exits (`docs/OPERATIONS.md`). It starts no node: the store is opened
  read-only, so the report changes nothing, whatever the profile says about
  the network. It covers the chain store only, and needs a build with the
  `mdbx` / `full` feature. A store that a running node holds can be
  read this way too; for a running node, the console's measurement is the
  better tool.

## Operator actions

The action endpoints answer `{"ok": true, "data": …}` on success and
`{"error": "message"}` with HTTP 400/503 otherwise. Actions run on the blocking
pool (NEP-2 key derivation is deliberately slow) and embed only the node-side
behavior — `neo-admin` itself stays node-agnostic via the injected
`AdminActions`.

Security invariants for every action:

- **Private keys never leave the node.** `POST /api/wallet/create` generates
  the key, NEP-2 encrypts it, and the file is written — the response contains
  only address, script hash and compressed public key.
- **Wallet passwords are never persisted.** `POST /api/wallet/attach` writes
  `[unlock_wallet] path` + `is_active`, never a password. At boot the password
  comes from `NEO_WALLET_PASSWORD` / `--wallet-password` (the profile field
  also works, but is discouraged as it stores a secret on disk).
- **Every profile write is validated first.** Attach, rotation and signer
  configuration re-parse the merged profile with the node's own loader and
  startup validation before anything is written; a `.bak` backup is kept and
  the write is atomic. All actions report `restart_required: true` — they
  change the profile on disk, never live runtime state.
- **RPC credentials are shown exactly once.** Rotation returns the generated
  pair in the response only; afterwards they exist only inside the profile.
- **The signer configuration cannot brick the boot.** The generated section
  is checked with the same `validate_service_config` gate the node runs at
  startup, and the action refuses to run unless the profile already unlocks
  the bound wallet (an enabled signer service without a wallet fails boot).
- **Role and telemetry writes accept only known keys.** `POST
  /api/roles/configure` and `POST /api/telemetry/configure` copy a fixed
  per-role whitelist of fields into the profile with `toml_edit` (formatting
  and comments preserved), create missing sections when needed, re-parse the
  merged profile with the node's own loader and startup validation before
  anything is written, and keep a `.bak` backup with an atomic replace. All
  report `restart_required: true` — they change the profile on disk, never
  live runtime state. The consensus role mirrors `enabled`/`auto_start` into
  an existing `[dbft]` table (which takes precedence at boot) so the two
  sections cannot drift apart.
- **The Better Stack source token never touches the profile.** Only
  non-secret `[telemetry.betterstack]` fields are writable from the console;
  the token is read at startup from the environment variable named by
  `source_token_env` (default `NEO_BETTERSTACK_TOKEN`). With forwarding
  enabled and the variable missing or blank, the node refuses to boot
  (fail-closed).
- **On-demand diagnosis is deterministic and side-effect free.** `POST
  /api/ai-agent/diagnose` runs one consensus snapshot export and the
  deterministic stall classification. The worker audits this observation
  without requesting a model, changing sampling intervals or running a playbook.
  The console and the MCP tool `neo_ai_diagnose_node` show the same `sync`
  assessment. `peer_gap_blocks` is the positive difference between the highest
  advertised peer height and the local tip, or zero when local is at least as
  high. It is null when disconnected or a fresh peer sample is unavailable.
  `no_progress_ms` is null if the clock moved backwards. `reason` describes
  that sample and `next_check` suggests a read-only follow-up. An advertised
  height cannot establish a network-wide outage. A validator verdict requires a
  live consensus snapshot from the local height within `event_freshness_ms`.
- **Peer bans are explicit and live.** `POST /api/peers/setban` changes the
  running node at once, unlike the profile actions above: one IP address,
  one term in seconds, no subnet form and no permanent ban. The action never
  touches the profile; the ban list file is the only thing it writes.

Typical flow: create (or open) a wallet on the Keys & Wallets tab → "use as
node wallet" → set `NEO_WALLET_PASSWORD` in the node environment → restart →
configure the signer service on the Signers tab → restart.

## Architecture

`neo-admin` is node-agnostic: it sits below `neo-node` in the dependency
graph and receives all node state through injected sources
(`AdminSources` — snapshot store, config source, keys/signers/TEE report
closures, metrics provider). `neo-node/src/admin.rs` is the only adapter:

- a 1-second status pump mirrors the metrics pump reads (block/header
  height, peers, mempool, sync state, per-peer height snapshots, sampled
  storage-volume figures) into a `NodeSnapshotStore` and `PeerTableStore`;
  snapshots older than 10 s are flagged stale in `/api/overview`;
- the config validator re-uses startup validation;
- the log tail source reads the file the log sink was opened on (the path
  `init_tracing` resolved, fixed for the run; a daemon's redirected console
  log included) and re-reads a bounded tail per request — JSON lines are
  parsed into structured entries. The sink rotates the file by size underneath
  (`docs/DEPLOYMENT.md`); the newest log stays at that path;
- wallet/signer/TEE reports are assembled from the live runtime handles
  (`NodeWalletProvider`, `NodeSignerRuntime`, TEE facts passed at startup);
- the roles report merges profile TOML state with the live facts passed at
  startup (which services actually started), the monitoring report exposes
  the Better Stack forwarder status Arc created by `init_tracing` alongside
  the telemetry configuration, and the AI agent report serializes the live
  `AiAgentRuntime` status plus a bounded tail of the durable
  `diagnostics.audit_path` JSONL (same bounded-tail pattern as the log
  source).

The console runs as a `BackgroundTasks` entry ("admin console") and shuts
down with the node's graceful shutdown sequence.

The operator actions are injected as `AdminActions` closures by
`neo-node/src/admin.rs`: wallet create/open against the protocol settings,
attach/rotation against the profile path with the shared config validator,
signer configuration built from the wallet's default key-backed account
using the canonical encoding and algorithm constants from `neo-wallets`, role
and telemetry writes against the profile with the same validator, and
on-demand diagnosis against the live `AiAgentRuntime` handle, storage backups
against the `BackupController`, store measurements against the
`StoreStatController`, and peer bans against the local node's live ban list.

## Test coverage

- `cargo test -p neo-admin` — 56 tests:
  - auth: 401 without/wrong token; brute-force throttling over HTTP (429 +
    `Retry-After` after the grace, the correct token refused inside the
    window) and at the state-machine level (a single-source flood never trips
    the global lock, 32 distinct sources within the window do, stale failures
    do not count, refusals during a lock cannot extend it, loopback is not
    held by it, forwarding headers are ignored without a trusted proxy, only
    the proxy may call once one is configured and the rightmost forwarded hop
    is the client); a proxied route test (per-client isolation, forged
    leftmost hop, 403 for connections that skip the proxy or arrive without
    the header);
  - method enforcement on report/action routes (405), oversized-body refusal
    (413), global security headers on API responses, route surface, CSP
    headers, PUT roundtrip with validation, peers and logs endpoints,
    bad-body/unknown-path handling, action dispatch (auth, 503 when
    unavailable, success/error/empty-body paths, and route-precedence
    regression tests for `/api/signers/configure` and `/api/roles/configure`
    vs `/api/roles`), fail-closed config validation;
  - config view: recursive masking with extended secret names and the
    placeholder refused, permission-preserving atomic writes, type checks,
    null-removal, comment preservation and validator failure;
  - the store size report and its action: 405 on the wrong method, 503
    without a source, the measure action needs the token and its answer is
    not shadowed by the report source;
  - UI guards embedded in the tests: no server data inside inline handlers,
    http(s)-only links.
- `cargo test -p neo-ai-agent` — 69 tests, including `status()` snapshot
  serialization and deterministic `diagnose_now()` over the existing memory
  audit-log fixtures.
- `cargo test -p neo-node` — 174 tests (default `admin` build) including:
  Better Stack forwarder unit tests (fail-closed on a missing/blank token,
  NDJSON batching, drop counting on queue overflow, and a local HTTP server
  asserting the POSTed `Authorization: Bearer` body), `[telemetry.betterstack]`
  config parse/default/`deny_unknown_fields` tests, and admin adapter unit
  tests for the role/telemetry/diagnose actions (section creation, `[dbft]`
  mirroring, model-provider creation with runtime limits, whitelists,
  unsupported value shapes, audit-tail parsing and caps).
- `cargo test -p neo-node --no-default-features --features tee` — 177 tests
  (the tee combo compiles the console out and covers the TEE-ordering
  fail-closed paths).
- Feature combos: `cargo clippy --all-targets` clean for default,
  `--no-default-features` (console compiled out), `--features tee`, and
  `--features tee-sgx`; `cargo fmt --all -- --check` clean.
- Live verification: the console was unlocked against a running testnet
  node and every new surface exercised in a real browser — overview role
  chips, all six role cards with running badges, a role save with the
  restart toast, the Monitoring Better Stack/metrics cards, the AI Agent
  status/config/audit cards, and an on-demand diagnosis run with its verdict
  panel.
