# Web admin console

## Overview

The node ships an optional embedded web management console (`neo-admin`
crate, `admin` feature — on by default). It is a single-file, dependency-free
UI served by the node itself on the same warp HTTP stack as the RPC server:
no Node.js/npm build, no external assets, nothing to install.

The console covers node operation end to end:

| Tab | Content |
|-----|---------|
| Overview | stat tiles (block/header height, peer lag, peers, mempool, uptime, storage volume, execution mode) with sparklines, live line charts for block/header height, peers and mempool, service chips, node identity |
| Peers | summary tiles (highest/average peer height) plus a sortable, searchable peer table (address, listen port, version, services, height, lag vs local, last seen) |
| Configuration | the full node profile as editable typed fields with key search, per-field revert, pending-change tracking, a review-and-apply diff modal, and a raw masked-TOML view |
| Identity | network identity (name, magic, listen port, seeds) and node data identity (storage, backend, build, profile path) |
| Keys & Wallets | active wallet backend, accounts (address, label, default/locked/has-key state) — read-only |
| Key Security | effective key security level (TEE/HSM/software), TEE posture with simulation warnings, recommendations |
| Signers | unified signer service status (default provider, policy version, request timeout), purposes, providers and principal tables |
| Logs | live tail of the node's log file with level chips, message/target search, follow mode and structured JSON parsing |
| Metrics | Prometheus text exposition with syntax coloring |

## Enabling

The console is opt-in at runtime and disabled unless a port is given:

| Flag / env | Default | Meaning |
|-----------|---------|---------|
| `--admin-port` / `NEO_ADMIN_PORT` | off | Binds the console on this port. Without it, no console starts. |
| `--admin-bind` / `NEO_ADMIN_BIND` | `127.0.0.1` | Bind address. Non-loopback binds require a static token (fail-closed otherwise). |
| `--admin-token` / `NEO_ADMIN_TOKEN` | none | Static bearer token. Must be at least 16 characters. |

```
neo-node --admin-port 49340
```

The token is accepted once at the UI unlock screen and kept in browser
`sessionStorage` for the tab session only.

## Authentication

- Bearer token on every `/api/*` call; the token digest (SHA-256) is held in
  memory and compared with a constant-time comparison.
- With no static token **and a loopback bind**, a 24-byte ephemeral token is
  generated per boot and logged once:
  `admin console: generated ephemeral token (loopback bind, valid for this boot only)`
  (log target `neo::admin`). Grab it from the node log to unlock the UI.
- A non-loopback bind without a static token refuses to start.
- `/` (the UI document) and `/healthz` are public; everything else under
  `/api/` requires the token. 401 carries no hints about the token.
- The UI document is served with a restrictive CSP (`default-src 'none'`,
  inline style/script only, `connect-src 'self'`) plus `X-Content-Type-Options`
  and a short cache window.

## Configuration editing

Editing goes through a deliberately narrow pipeline:

1. `GET /api/config` returns the profile as a typed JSON tree; values whose
   key names look secret (`*pass*`, `*secret*`, `*token*`, `*credential*`)
   are masked as `********` and never leave the node.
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
   `<profile>.bak` backup, and land via temp-file + atomic rename.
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
| GET | `/api/peers` | token | Connected-peer table: address, listen port, version, services, reported height, last seen (503 when unavailable) |
| GET | `/api/logs` | token | Bounded tail of the node's log file (last 256 KiB, ≤ 400 entries; 503 when file logging is off) |
| GET | `/api/metrics` | token | Prometheus text exposition (503 when metrics are off) |

Wallet and key operations are read-only by design; secret material, wallet
files and HSM/TEE keys are never exposed through the console. Key rotation
and TEE operations belong to their dedicated tools (`neo-wallets`,
`neo-hsm`, `neo-tee`) and are surfaced here only as status.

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
- the log tail source resolves the log file exactly like `init_tracing`
  (file logging enabled + file path or dated `neo-node-*.log`) and re-reads a
  bounded tail per request — JSON lines are parsed into structured entries;
- wallet/signer/TEE reports are assembled from the live runtime handles
  (`NodeWalletProvider`, `NodeSignerRuntime`, TEE facts passed at startup).

The console runs as a `BackgroundTasks` entry ("admin console") and shuts
down with the node's graceful shutdown sequence.

## Test coverage

- `cargo test -p neo-admin` — 25 tests: auth (401 without/wrong token),
  route surface, CSP headers, masked config view over HTTP, PUT roundtrip
  with validation, peers and logs endpoints, bad-body/unknown-path handling,
  fail-closed config validation, plus `config_api` unit tests for masking,
  type checks, null-removal, comment preservation and validator failure.
- Feature combos: `cargo check -p neo-node --no-default-features`
  (console compiled out), `--features tee`, `--features tee-sgx`
  (console + TEE coexistence).
