# Exchange Custody & Self-Hosted Node Deployment Guide

Production blueprint for running self-hosted `neo-rs` Neo N3 MainNet/TestNet nodes inside centralized exchanges, institutional custodians, and payment gateways (internal deposit scanning, hot/cold balance reconciliation, and offline HSM/MPC withdrawal broadcasting).

All exchange enhancements in `neo-rs` are **strictly additive**: standard Neo N3 JSON-RPC methods (`getblock`, `getapplicationlog`, `getrawtransaction`, `sendrawtransaction`, `getnep17balances`, `getnep17transfers`, `getstateroot`, `calculatenetworkfee`, etc.) maintain 100% byte-level compatibility with Neo C# `v3.11.6`.

---

## 1. Reference Architecture (Active-Active Dual-Node HA)

Tier-1 exchanges should run at least **two independent zero-wallet `neo-rs` nodes** across separate failure domains (AZs / racks) behind an internal L4/L7 load balancer:

```text
                    Neo N3 Public P2P Network (TCP 10333)
                         │                         │
                         ▼                         ▼
            ┌──────────────────────┐   ┌──────────────────────┐
            │   neo-exchange-a     │   │   neo-exchange-b     │
            │  (--rpc-exchange)    │   │  (--rpc-exchange)    │
            │  MDBX + StateRoot    │   │  MDBX + StateRoot    │
            │  AppLogs + Tokens    │   │  AppLogs + Tokens    │
            │  Zero private keys   │   │  Zero private keys   │
            └──────────┬───────────┘   └──────────┬───────────┘
                       │ /healthz (fail-closed)   │ /healthz (fail-closed)
                       └────────────┬─────────────┘
                                    ▼
                   Internal Load Balancer (mTLS / CIDR)
                     │               │               │
                     ▼               ▼               ▼
             Deposit Scanner   Reconciliation   Withdrawal Relay
             (/api/v1/blocks/   (getnep17*,     (Offline HSM/MPC ->
              {id}/transfers     getstateroot)   sendrawtransaction ->
              + /ws or webhook)                  /transactions/{h}/status)
```

### Why Dual-Node Fail-Closed `/healthz` Matters

The health listener (`/healthz` / `/readyz`) checks **both** chain synchronization **and** every enabled custody indexer (`ApplicationLogs` and `TokensTracker`). A node automatically transitions to **HTTP `503 Service Unavailable`** (and drains from the internal load balancer) whenever any of the following occurs:

- `header_lag > max_header_lag` (recommended `--health-max-header-lag 30`, ~7.5 minutes at 15 s blocks)
- `peer_count < min_peers` (recommended `--health-min-peers 3`, prevents isolated/eclipsed nodes with `lag == 0` from staying in the LB pool)
- `block_age_secs > max_block_age_secs` or `clock_skew_future_secs > max_block_age_secs` (recommended `--health-max-block-age-secs 120`, catches both stalled tips and broken host NTP clock synchronization required by CCSS Aspect 2.04)
- `application_logs` is disabled after an indexing error, reports `error_count > 0`, or lags `current_height` by more than `max_header_lag`
- `tokens_tracker` is disabled after an indexing error, reports `error_count > 0`, or lags `current_height` by more than `max_header_lag`

Sample healthy `/healthz` JSON response:

```json
{
  "healthy": true,
  "version": "1.2.0",
  "sample_status": "fresh",
  "sample_age_ms": 120,
  "draining": false,
  "shutting_down": false,
  "fatal_error": false,
  "current_height": 15951200,
  "header_height": 15951200,
  "lag": 0,
  "max_lag": 30,
  "peer_count": 24,
  "min_peers": 3,
  "latest_block_time_ms": 1766543210000,
  "block_age_secs": 8,
  "max_block_age_secs": 120,
  "clock_skew_future_secs": 0,
  "state_root_validated_index": 15951200,
  "rpc_enabled": true,
  "indexers": {
    "application_logs": {
      "healthy": true,
      "disabled": false,
      "indexed_height": 15951200,
      "lag": 0,
      "error_count": 0
    },
    "tokens_tracker": {
      "healthy": true,
      "disabled": false,
      "indexed_height": 15951200,
      "lag": 0,
      "error_count": 0
    }
  }
}
```

Both `ApplicationLogs` and `TokensTracker` persist their durable height watermarks on disk so `/healthz` reports accurate `indexed_height` and `lag` immediately upon clean restart.

---

## 2. Quick Start & Configuration

### Generate a Config Template

```bash
neo-node init --role exchange --output exchange.toml
neo-node --network mainnet --config exchange.toml \
  --rpc-user exchange-custody \
  --rpc-pass-file /run/credentials/neo-node.service/neo_rpc_pass \
  --check-config
```

Ready-to-deploy production templates are also provided in [`deployment/exchange/`](../deployment/exchange/):

- [`deployment/exchange/exchange.toml`](../deployment/exchange/exchange.toml)
- [`deployment/exchange/docker-compose.yml`](../deployment/exchange/docker-compose.yml)
- [`deployment/exchange/.env.example`](../deployment/exchange/.env.example)

### Start with `--rpc-exchange`

```bash
neo-node run \
  --network mainnet \
  --config /etc/neo-node/exchange.toml \
  --rpc-exchange \
  --rpc-user exchange-custody \
  --rpc-pass-file /run/credentials/neo-node.service/neo_rpc_pass \
  --rpc-allowed-ips 127.0.0.1,::1,10.20.0.0/16 \
  --health-max-header-lag 30 \
  --health-min-peers 3 \
  --health-max-block-age-secs 120
```

---

## 3. Custody Security Controls (Zero-Wallet Node)

An exchange node **must never hold hot/cold private keys**. All signing must happen inside dedicated offline HSM or MPC custody services that push signed raw transactions to the node.

### `--rpc-exchange` Preset

Unlike `--rpc-hardened` (which also disables `sendrawtransaction`), `--rpc-exchange` is purpose-built for custody nodes:

1. **Disables all node-side wallet, signing, and consensus methods** (`openwallet`, `closewallet`, `listplugins`, `dumpprivkey`, `importprivkey`, `getnewaddress`, `getwalletbalance`, `getwalletunclaimedgas`, `listaddress`, `sendfrom`, `sendtoaddress`, `sendmany`, `canceltransaction`, `sign`, `signmsg`, `startconsensus`, `submitblock`).
2. **Keeps withdrawal relay & fee/read methods enabled** (`sendrawtransaction`, `calculatenetworkfee`, `invokescript`, `invokefunction`, `getblock`, `getapplicationlog`, `getrawtransaction`, `getnep17balances`, `getnep17transfers`, `getnep11balances`, `getnep11transfers`, `getstateroot`, `getproof`, and `/api/v1/*`).
3. **Jails off node-side wallets completely**: forces `wallet_directory = ""`, refuses to attach local NEP-6 / HSM / TEE wallets to RPC, disables CORS, and requires non-empty RPC credentials (`--rpc-pass-file` or systemd `$CREDENTIALS_DIRECTORY/neo_rpc_pass`).

### Defense-in-Depth Network & mTLS Controls

1. **Fail-Closed CIDR IP Allowlist (`allowed_ips` / `--rpc-allowed-ips`)**:
   - Supports IPv4, IPv6, CIDR prefixes (e.g. `10.20.0.0/16`, `fd00:custody::/48`), and automatically normalizes IPv4-mapped IPv6 addresses (`::ffff:10.20.1.5`).
   - Enforced at the `HttpGate` TCP peer address **before** BasicAuth, rate limiting, CORS, or request body reads (`403 Forbidden`, zero body bytes read from unauthorized peers). Forwarded HTTP headers are ignored.
   - Invalid CIDR syntax fails startup closed (`--check-config` catches typos immediately), and runtime `HttpGate` initialization also fails closed (`403 Forbidden` for all peers) if a malformed allowlist is ever supplied programmatically. Denied attempts log under `target: "neo::rpc::security"` and increment `neo_rpc_cidr_denied_total`.
2. **Native TLS 1.3 + PEM Client CA Mutual TLS (`trusted_authorities`)**:
   - `[rpc] trusted_authorities` accepts **direct PEM CA bundle file paths** (`.pem` / `.crt` / `.cer`, one or more X.509 certificates per file) in addition to OS-store SHA-256 certificate thumbprints.
   - Works identically across Linux, Docker containers, Kubernetes Secret mounts, and Windows without requiring root CA installation into the OS trust store.
   - Startup fails closed if any configured PEM file is missing, unreadable, or contains zero valid certificates.

```toml
[rpc]
# Combined PEM file holding the server certificate chain and PKCS#8 private key (PEM-only; PKCS#12 .pfx is rejected)
tls_cert_file = "/etc/neo-node/tls/server.pem"
trusted_authorities = ["/etc/neo-node/tls/exchange-client-ca.pem"]
allowed_ips = ["10.20.0.0/16", "127.0.0.1", "::1"]
```

---

## 4. Deposit Scanning (Atomic, `HALT`-Only, Idempotent)

### Avoid the `1 + N` Race & `FAULT` Crediting Trap

Traditional Neo N3 deposit scanners call `getblock(h, 1)` followed by `N` separate `getapplicationlog(txid)` RPC calls — multiplying latency, creating cross-snapshot races, and risking crediting a `Transfer` notification emitted by a `FAULT`ed execution if the caller forgets to verify `vmstate == "HALT"`.

`neo-rs` solves both problems natively with **two atomic single-snapshot endpoints** (available out of the box on REST v1, and optionally as `experimental_*` JSON-RPC methods when `[rpc] enable_experimental_methods = true`):

#### 1. `GET /api/v1/blocks/{id}/transfers` & `GET /api/v1/blocks/transfers` (Recommended for Deposit Scanners)

Reads the block(s) and tip height from one chain snapshot and all block + transaction `ApplicationLogs` from one logs snapshot, then:

- **Fails closed** (`-32603` internal error) if `ApplicationLogs` is disabled or **any** block/transaction log is missing.
- **Strictly filters `vmstate == "HALT"`**: `FAULT`ed executions are excluded from `nep17_transfers`/`nep11_transfers` and counted in `faulted_tx_count`.
- **DEPOSafe fake-deposit defense**: negative `Transfer` amounts are rejected outright, every event carries `"asset_standard_verified"` verified against on-chain `ContractManagement` manifest `supported_standards` (`"NEP-17"` / `"NEP-11"`), and `?verified_only=true` drops spoofed `"Transfer"` notifications from non-standard contracts directly at the node.
- **Canonicalizes every transfer** with N3 Base58Check `from_address` / `to_address`, raw `from_hash` / `to_hash`, non-negative decimal string `amount`, and `(txid, execution_index, notification_index)` idempotency keys.
- **Server-side listed-asset whitelist & address filtering**: pass a comma-separated listed-asset allowlist `?asset=0xef40...,0xd2a4...` (up to 64 contract hashes) and/or `?address=N...&verified_only=true` on either single-block or range calls so unlisted/spam token contracts never enter the deposit pipeline.
- **Bounded range catch-up**: `GET /api/v1/blocks/transfers?from=15951200&to=15951263` scans up to **64 consecutive blocks** from a single chain + `ApplicationLogs` snapshot pair for fast post-maintenance scanner catch-up.
- **Reports finality metadata** (`confirmations` and `state_root_validated` against committee-verified `StateRoot`).

```bash
# Single block filtered strictly to listed NEO + GAS assets with on-chain NEP-17 manifest verification
curl -s -u exchange-custody:"$PASS" \
  "http://127.0.0.1:10332/api/v1/blocks/15951200/transfers?asset=0xef4073a0f2b305a38ec4050e4d3d28bc40ea63f5,0xd2a4cff31913016155e38e474a2c06d08be276cf&verified_only=true"

# Multi-block catch-up range (max 64 blocks per request)
curl -s -u exchange-custody:"$PASS" \
  "http://127.0.0.1:10332/api/v1/blocks/transfers?from=15951200&to=15951231&verified_only=true"
```

Response (`result` payload inside standard JSON-RPC 2.0 envelope):

```json
{
  "blockhash": "0x...",
  "index": 15951200,
  "time": 1766543210000,
  "confirmations": 12,
  "state_root_validated": true,
  "address_version": 53,
  "tx_count": 4,
  "faulted_tx_count": 0,
  "nep17_transfers": [
    {
      "txid": "0x...",
      "trigger": "Application",
      "execution_index": 0,
      "notification_index": 0,
      "asset": "0xd2a4cff31913016155e38e474a2c06d08be276cf",
      "from_hash": "0x...",
      "from_address": "N...",
      "to_hash": "0x...",
      "to_address": "N...",
      "amount": "150000000"
    }
  ],
  "nep11_transfers": []
}
```

#### 2. `GET /api/v1/blocks/{id}/applicationlogs`

Returns the complete raw Neo N3 `block_log` and all per-transaction `ApplicationLog` objects in one atomic call (ideal when scanning custom contract events beyond `Transfer`).

#### 3. Real-Time Push: WebSocket (`/ws`) & HMAC-SHA256 Webhooks

Enable push notifications with `NEO_WS_ENABLED=1` (and optionally `NEO_WEBHOOK_URL` + `NEO_WEBHOOK_SECRET_FILE`):

- **Strictly `HALT`-only**: `FAULT`ed executions are never pushed to `/ws` or outbound webhooks.
- **Commit-atomic**: notifications are buffered during block commit, dropped on rollback, and published only after the block commits durably.
- **Full correlation metadata**: every `notification` event carries `txid` (or `tx_hash` in raw webhook JSON), `blockhash` (`block_hash`), `blockheight` (`block_height`), and `notification_index` so consumers can deduplicate idempotently and cross-check against `/api/v1/blocks/{id}/transfers`.
- **Reconnect replay**: WebSocket subscriptions support `from_block` ring-buffer replay, and scanners should still run a height-cursor sweep over `/api/v1/blocks/{id}/transfers` as the authoritative source of truth.

#### 4. `POST /api/v1/reconcile/balances` (Atomic Proof-of-Reserves & Sweep Reconciliation)

Reads live NEP-17 balances for up to **200 addresses** (`N...` Base58Check or `0x...` `UInt160`) from **one consistent `TokensTracker` + chain snapshot pair**, eliminating cross-block balance skew during hourly Proof-of-Reserves audits and hot-wallet sweep reconciliation:

```bash
curl -s -u exchange-custody:"$PASS" \
  -H "Content-Type: application/json" \
  -d '{"addresses":["N...","0x..."]}' \
  http://127.0.0.1:10332/api/v1/reconcile/balances
```

Returns `{ blockindex, blockhash, state_root_hash, state_root_validated, tracker_indexed_height, address_version, accounts: [ { address, scripthash, unclaimed_gas, balance: [ { assethash, name, symbol, decimals, amount, lastupdatedblock } ] } ] }`. Including both `state_root_hash` and per-account `unclaimed_gas` from the same pinned chain snapshot allows Proof-of-Reserves auditors to reconcile NEO, claimed GAS, and accrued unclaimed GAS against a committee-signed MPT root (combined with read-only `verifymsg` wallet-ownership proofs).

### Deposit Confirmation & Finality Best Practice

Because Neo N3 uses **dBFT 2.0 single-block finality** (zero probabilistic reorgs once a block is committed by `2f + 1` consensus validators), exchanges should still apply two defense-in-depth checks before crediting user balances:

1. Verify `state_root_validated == true` (confirms committee `StateRoot` signature covers `block.index`).
2. Wait for your custody policy's confirmation threshold (typically `confirmations >= 2` or `>= 1` + `state_root_validated == true`) and deduplicate deposits on the composite key `(network, blockhash, txid, execution_index, notification_index)`.

---

## 5. Withdrawal Pipeline (Offline HSM/MPC + Rebroadcast + Audit)

### Recommended Flow

1. **Fee & Policy Oracle (`GET /api/v1/fees`)**: Query `/api/v1/fees` in one snapshot to obtain `current_height`, `recommended_valid_until_block` (`+200`), `fee_per_byte`, `exec_fee_factor`, `storage_price`, `max_valid_until_block_increment`, and live verified mempool `fee_per_byte` percentiles (`min`, `p50`, `p90`, `max`) alongside `calculatenetworkfee` / `invokescript`.
2. **Offline Signing (HSM/MPC)**: Sign the Neo N3 transaction inside your isolated HSM/MPC enclave.
3. **Optional Pre-Broadcast Dry-Run (`POST /api/v1/transactions/validate`)**: Validate the signed Base64 transaction against the node's anomaly firewall, full consensus verification (`verify_transaction` — ECDSA witnesses, GAS balance, `ValidUntilBlock`, conflicts, policy), and read-only VM `Application` dry-run (`vmstate == "HALT"` and `system_fee >= gasconsumed`) **without** mutating mempool or broadcasting to P2P peers (`testmempoolaccept` equivalent):

```bash
curl -s -u exchange-custody:"$PASS" \
  -H "Content-Type: application/json" \
  -d '{"tx":"<BASE64_SIGNED_TX>","simulate":true}' \
  http://127.0.0.1:10332/api/v1/transactions/validate
```

4. **Broadcast (`sendrawtransaction`)**: Submit the signed raw transaction over mTLS + BasicAuth to the node.
   - Every submission writes a structured audit record under tracing target **`neo::rpc::tx_audit`** (`client_ip`, `tx_hash`, `sender`, `valid_until_block`, `network_fee`, `system_fee`, `size_bytes`, `outcome`) and increments `neo_rpc_tx_accepted_total` / `neo_rpc_tx_rejected_total` for SIEM & Prometheus alerting.
   - Accepted transactions are automatically registered in the node's bounded local-tx tracker (`MAX_TRACKED_LOCAL_TXS = 10,000`).
5. **Automatic Rebroadcast & Restart Survival**:
   - `[mempool] persistence_path` persists pending transactions across clean restarts.
   - `[mempool] rebroadcast_interval_secs = 30` periodically re-announces (`Inv(Transaction)`) locally submitted pending verified transactions (prioritized by soonest `ValidUntilBlock` expiry) to connected peers until they confirm on-chain or expire — preventing stuck withdrawals during transient P2P partitions.
6. **Unified Lifecycle Polling (`GET /api/v1/transactions/{hash}/status`)**:

```bash
curl -s -u exchange-custody:"$PASS" \
  http://127.0.0.1:10332/api/v1/transactions/0x.../status
```

Returns a single unambiguous state machine across chain ledger, verified/unverified mempool, recent-rejection cache, and rebroadcast tracker:

| `status` | Meaning | Recommended Withdrawal Worker Action |
|---|---|---|
| `confirmed` | Included on-chain; check `vmstate == "HALT"`, `confirmations`, and `state_root_validated` | If `HALT`: mark withdrawal succeeded. If `FAULT`: alert & reconcile (fee was burned, transfer reverted). |
| `mempool_verified` | Validated in local mempool; check `blocks_until_expiry` | Wait (auto-rebroadcast keeps peers notified). |
| `mempool_unverified` | Queued awaiting re-verification after block advance | Wait; alert if persistent. |
| `recently_rejected` | Rejected since last block (insufficient GAS, invalid signature, conflict, expired) | Inspect `neo::rpc::tx_audit` log; do **not** blindly resend same bytes. |
| `not_found` | Absent from ledger, mempool, and recent-reject cache | If `current_height > valid_until_block`: safe to mark expired and rebuild with a fresh nonce & `ValidUntilBlock`. |

---

## 6. Fast Bootstrap & Disk Sizing (`NCSP v3` + Sliding Windows)

### Zero-Trust Stateful Fast Sync (`NCSP v3`)

For rapid disaster recovery or spinning up a new exchange replica with full live NEP-17/NEP-11 balances and recent `ApplicationLogs`:

- Use **`NCSP v3`** (`--import-ncsp`) to bootstrap verified cutoff MPT state + locally VM-verified Section 6 token balances + full tail blocks (`ApplicationLogs` / `TokensTracker` / `StateRoot`) in minutes instead of replaying from genesis. See [docs/ncsp-v3.md](./ncsp-v3.md).
- For cold backups of a running exchange node, use online MDBX snapshots (`POST /api/backup/start` or offline `neo-node --backup-dir <dir>`). Never `tar` or copy an open MDBX directory.

### Bounded Disk Growth for Long-Running Custody Nodes

| Component | Recommended Setting | Effect |
|---|---|---|
| `[storage]` | `backend = "mdbx"` (optional `NEO_MDBX_TIERING=cold_ledger_only` + `NEO_PRUNE_KEEP_BLOCKS=2102400`) | Keeps mutable state fast in MDBX while pruning ancient cold block segments |
| `[state_service]` | `enabled = true`, `full_state = false` | Validates live committee `StateRoot` without archive trie bloat |
| `[application_logs]` | `enabled = true`, optional `retention_blocks = 1000000` | Retains ~6 months of block/tx logs; prevents unbounded disk growth |
| `[tokens_tracker]` | `enabled = true`, `enabled_trackers = ["NEP-11", "NEP-17"]`, optional `retention_blocks = 1000000` + `max_transfers_per_account = 1000` | Preserves **100% of live balances** (`getnep17balances` / `getnep11balances`) while capping transfer history disk footprint |

---

## 7. Prometheus Alerting Rules (SRE Ready)

Expose metrics on loopback (`[telemetry.metrics] enabled = true`, `127.0.0.1:9090/metrics`) and scrape into Prometheus. See [docs/METRICS.md](./METRICS.md) for the full catalog.

```yaml
groups:
  - name: neo-exchange-custody
    rules:
      - alert: NeoNodeHeaderLagHigh
        expr: (neo_header_height - neo_block_height) > 20
        for: 2m
        labels: { severity: critical }
        annotations:
          summary: "neo-rs node lagging behind headers ({{ $value }} blocks)"

      - alert: NeoIndexerErrorDetected
        expr: increase(neo_application_logs_errors_total[5m]) > 0 or increase(neo_tokens_tracker_errors_total[5m]) > 0
        for: 0m
        labels: { severity: critical }
        annotations:
          summary: "Custody indexer reported persistence error; /healthz fails closed"

      - alert: NeoIndexerLagHigh
        expr: (neo_block_height - neo_application_logs_height) > 5 or (neo_block_height - neo_tokens_tracker_height) > 5
        for: 2m
        labels: { severity: critical }
        annotations:
          summary: "ApplicationLogs or TokensTracker lagging chain tip"

      - alert: NeoPeersCriticallyLow
        expr: neo_connections < 5
        for: 2m
        labels: { severity: warning }
        annotations:
          summary: "neo-rs P2P peer count below 5 ({{ $value }})"

      - alert: NeoWithdrawalBacklogHigh
        expr: neo_mempool_tracked_local_txs > 500
        for: 3m
        labels: { severity: warning }
        annotations:
          summary: "Large backlog of locally submitted pending withdrawals ({{ $value }})"

      - alert: NeoStateRootValidationStalled
        expr: (neo_block_height - neo_state_validated_root_index) > 50
        for: 5m
        labels: { severity: warning }
        annotations:
          summary: "Committee StateRoot validation lagging tip by {{ $value }} blocks"

      - alert: NeoRpcUnauthorizedCidrProbe
        expr: increase(neo_rpc_cidr_denied_total[5m]) > 0
        for: 0m
        labels: { severity: warning }
        annotations:
          summary: "Unauthorized peer IP rejected by RPC CIDR allowlist ({{ $value }} hits in 5m)"

      - alert: NeoRpcAuthFailureSpike
        expr: increase(neo_rpc_auth_failed_total[5m]) > 5
        for: 1m
        labels: { severity: critical }
        annotations:
          summary: "Repeated RPC BasicAuth failures detected ({{ $value }} in 5m)"

      - alert: NeoRpcDisabledMethodProbe
        expr: increase(neo_rpc_disabled_method_denied_total[5m]) > 0
        for: 0m
        labels: { severity: critical }
        annotations:
          summary: "Client invoked a disabled wallet/signing/admin RPC method ({{ $value }} in 5m)"

      - alert: NeoWithdrawalRejectionSpike
        expr: increase(neo_rpc_tx_rejected_total[5m]) > 5
        for: 1m
        labels: { severity: warning }
        annotations:
          summary: "Elevated sendrawtransaction rejection rate ({{ $value }} in 5m)"
```

---

## 8. Industry Custody Standards Alignment

| Standard / Reference | Requirement | `neo-rs` Exchange Implementation |
| --- | --- | --- |
| **Tier-1 CEX HA Architecture** (Binance / Ceffu / OKX pattern) | Multi-node zero-wallet VPC cluster, automated LB failover on lag/isolation, fast snapshot DR | Active-active `docker-compose.yml`, `--rpc-exchange` fail-closed zero-wallet check, `/healthz` lag + peer quorum (`--health-min-peers`) + stale-tip gate (`--health-max-block-age-secs`), `NCSP v3` stateful fast sync |
| **Neo Official Exchange Guide (`docs.neo.org`)** | Mandatory `ApplicationLogs` + `TokensTracker` + `RpcServer`, strict `vmstate == "HALT"` check before crediting `Transfer` | Built-in `ApplicationLogs` + `TokensTracker` with durable watermarks, atomic single-snapshot `/api/v1/blocks/{id}/transfers` & range scan enforcing `vmstate == "HALT"` |
| **DEPOSafe Fake-Deposit Defense** | Prevent forged `Transfer` events, negative amounts, and unlisted spam tokens | Rejects negative amounts, verifies on-chain `ContractManagement` manifest `supported_standards` (`verified_only=true`), supports comma-separated listed-asset whitelist (`?asset=0x...,0x...`) |
| **Binance Proof of Reserves (PoR)** | Point-in-time reserve balance reconciliation + cryptographic state proof + ownership verification | `POST /api/v1/reconcile/balances` pins one snapshot for up to 200 accounts with `state_root_hash` + `unclaimed_gas`; `getproof` + read-only `verifymsg` stay enabled under `--rpc-exchange` |
| **CCSS Levels 1–3 (Aspect 1.03, 1.04, 2.04)** | Signing isolation, authenticated/encrypted RPC, NTP time integrity, immutable SIEM audit logging | Zero-wallet `--rpc-exchange`, native TLS 1.3 + PEM mTLS + fail-closed CIDR `HttpGate`, NTP clock-skew detection in `/healthz`, structured `neo::rpc::security` & `neo::rpc::tx_audit` logs + Prometheus counters (`neo_rpc_cidr_denied_total`, `neo_rpc_auth_failed_total`, `neo_rpc_disabled_method_denied_total`) |
| **Offline HSM/MPC Withdrawal Pipeline** | Pre-broadcast dry-run, fee oracle, priority rebroadcast, unified status polling | `GET /api/v1/fees`, `POST /api/v1/transactions/validate` (zero-side-effect consensus + VM dry-run), VUB-priority auto-rebroadcast, `GET /api/v1/transactions/{hash}/status` |

---

## 9. Pre-Production Checklist

- [ ] Node starts with `--rpc-exchange` and zero private keys / wallets on disk (`wallet_directory = ""`, `--wallet`/`--hsm` absent).
- [ ] `neo-node run --network mainnet --config exchange.toml --rpc-exchange --check-config` exits `0`.
- [ ] `allowed_ips` restricts RPC to internal scanner/custody CIDRs; verify an unlisted IP receives HTTP `403`.
- [ ] TLS 1.3 + PEM client CA mTLS (`trusted_authorities`) verified with a valid client certificate and rejected without one.
- [ ] RPC credentials loaded via `--rpc-pass-file` or systemd `LoadCredential` (`0600` permissions, never in shell history or Compose env).
- [ ] Internal load balancer routes exclusively to nodes returning HTTP `200` on `/healthz` with `--health-max-header-lag 30 --health-min-peers 3 --health-max-block-age-secs 120`.
- [ ] Deposit scanner consumes `/api/v1/blocks/{id}/transfers?asset=<LISTED_HASHES>&verified_only=true` (strict `HALT`-only), checks `state_root_validated == true`, and deduplicates on `(blockhash, txid, execution_index, notification_index)`.
- [ ] Withdrawal worker dry-runs via `POST /api/v1/transactions/validate`, logs `neo::rpc::tx_audit` and `neo::rpc::security` to SIEM/WORM storage, polls `/api/v1/transactions/{hash}/status`, and verifies `vmstate == "HALT"` on confirmation.
- [ ] Both `neo-exchange-a` and `neo-exchange-b` run on independent volumes with scheduled `neo-node --backup-dir` / online MDBX backups.
