# Zero-Downtime & Automated Node Upgrade Guide

Production guide for upgrading `neo-rs` across single-node deployments, Cosmovisor-style height-scheduled upgrades, and Tier-1 active-active zero-downtime clusters.

---

## 1. Why `neo-rs` Upgrades Need Zero Resync

- **Versioned Storage Schema (`neo_schema.json`)**: Every persistent `MDBX + StaticFiles` directory records `(schema_version, backend, node_version)`. All `1.x` releases preserve schema compatibility — upgrading binaries never requires wiping or resyncing the chain database.
- **Mempool & Peer State Continuity**: Graceful shutdown persists pending verified mempool transactions (`[mempool] persistence_path`), peer anchors, and ban lists, then flushes MDBX, `StateService`, `ApplicationLogs`, and `TokensTracker` watermarks cleanly.
- **Graceful Load-Balancer Drain (`--shutdown-drain-secs`)**: On `SIGTERM` or staged upgrade triggers, `/healthz` and `/readyz` flip to HTTP `503` (`"draining": true`) immediately while `/live` remains `200 OK` and RPC keeps serving in-flight requests until the load balancer completes draining.
- **Atomic Inode Replacement**: Both `neo-node upgrade apply` and `install.sh` stage into a same-directory temporary file and `rename()` atomically — avoiding Linux `ETXTBSY` ("Text file busy") even while an older `neo-node` process is running.

---

## 2. Mode A — True Zero-Downtime Rolling Upgrade (Dual-Node HA / Exchange)

For **0.000% RPC downtime and zero dropped requests**, run two independent nodes behind an internal load balancer probing `/healthz` (`deployment/exchange/docker-compose.yml` enables `NEO_SHUTDOWN_DRAIN_SECS=15` out of the box):

```bash
# Docker Compose dual-node zero-downtime rolling upgrade
./scripts/rolling-upgrade.sh docker \
  --compose-file deployment/exchange/docker-compose.yml \
  --image ghcr.io/r3e-network/neo-rs:v1.3.0 \
  --expect-version 1.3.0

# Systemd dual-node zero-downtime rolling upgrade
./scripts/rolling-upgrade.sh systemd \
  --service-a neo-exchange-a.service --health-a http://127.0.0.1:9090/healthz \
  --service-b neo-exchange-b.service --health-b http://127.0.0.1:9091/healthz \
  --version v1.3.0 --expect-version 1.3.0
```

What `scripts/rolling-upgrade.sh` enforces automatically:
1. Refuses to start unless **both** Node A and Node B currently return `200 OK` on `/healthz`.
2. Pulls the new image (or stages + SHA-256 verifies the new binary) **before** touching any live process.
3. Drains Node A cleanly for `NEO_SHUTDOWN_DRAIN_SECS` (LB shifts 100% of traffic to Node B), restarts Node A, and waits for **3 consecutive `200 OK` `/healthz` checks** matching `"version": "1.3.0"` (plus header lag, peer quorum, block age, and both indexers caught up).
4. Aborts automatically **before** touching Node B if Node A fails verification.

---

## 3. Mode B — Cosmovisor-Style Automated Upgrade with Canary Rollback (`--supervise`)

For single nodes or scheduled Neo N3 hardfork upgrades, run `neo-node` under its built-in supervisor (`--supervise`):

```bash
neo-node --supervise --network mainnet \
  --config /etc/neo-node/config.toml \
  --upgrade-dir /var/lib/neo-node/upgrades \
  --shutdown-drain-secs 15
```

### Stage an Upgrade Offline (Zero Impact on Running Node)

```bash
# 1. Check whether a newer GitHub Release exists
neo-node upgrade check --storage /var/lib/neo-node

# 2. Download, SHA-256 verify, and preflight-test (--version + --check-config) offline:
#    - Omit --apply-at-height for immediate graceful drain & live swap (~1s restart)
#    - Pass --apply-at-height <H> to auto-swap exactly when the chain commits height H
neo-node upgrade stage \
  --version v1.3.0 \
  --config /etc/neo-node/config.toml \
  --upgrade-dir /var/lib/neo-node/upgrades \
  --apply-at-height 16000000

# Air-gapped / locally compiled binary staging:
neo-node upgrade stage \
  --binary /path/to/audited/neo-node \
  --sha256 <64-hex-sha256> \
  --config /etc/neo-node/config.toml \
  --upgrade-dir /var/lib/neo-node/upgrades
```

### Automatic Swap & Canary Probation Rollback

1. When the trigger arrives (immediately or at `--apply-at-height`), the running child executes the full graceful LB drain, flushes MDBX + indexers + `mempool.bin`, and exits with code **`75`** (`EX_TEMPFAIL`).
2. The `--supervise` parent re-verifies the staged binary's SHA-256, backs up the previous known-good binary into `<upgrade-dir>/backups/`, atomically replaces the executable, and respawns immediately with **0 ms backoff**.
3. **Automatic Canary Rollback**: If the new binary crashes or exits with a fatal configuration error (`78`) before surviving the canary probation window (default **120 s**, configurable via `NEO_UPGRADE_CANARY_SECS`), the supervisor automatically verifies and restores the previous known-good binary, records the failure reason in `upgrade-state.json`, and brings the node back online automatically.

---

## 4. Mode C — Fast Manual Upgrade & Instant Rollback

```bash
# Inspect current status, staged plan, schema version, and rollback backup
neo-node upgrade status --storage /var/lib/neo-node

# Stage -> atomically replace on disk (zero ETXTBSY while node is running) -> restart
neo-node upgrade stage --version latest --config /etc/neo-node/config.toml
neo-node upgrade apply
systemctl restart neo-node

# One-line curl installer also replaces binaries atomically and saves <bin>.prev
curl -fsSL https://github.com/r3e-network/neo-rs/releases/latest/download/install.sh | bash

# Instant verified rollback to previous binary
neo-node upgrade rollback
systemctl restart neo-node
```

---

## 5. Consensus Validator Upgrade Checklist (Zero Double-Sign Safety)

- `neo-rs` persists its dBFT signing watermark durably with `fsync` (`NCON v1`) before broadcasting any `PrepareRequest` / `PrepareResponse` / `Commit`.
- Never run two validator processes with the same consensus signing key simultaneously (disable any external auto-restart watchdog before switching hosts).
- Stage and preflight-test (`neo-node upgrade stage --config ...`) **before** the maintenance window, restart immediately after a committed block (outside your primary proposal slot), and verify `getversion`, `getblockcount`, and `getconnectioncount` upon return.
