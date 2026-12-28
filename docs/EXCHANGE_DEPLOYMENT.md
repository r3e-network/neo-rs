# Exchange Custody & Self-Hosted Node Deployment Guide

Production blueprint for running self-hosted `neo-rs` Neo N3 MainNet/TestNet nodes inside centralized exchanges, institutional custodians, and payment gateways (internal deposit scanning, hot/cold balance reconciliation, and offline HSM/MPC withdrawal broadcasting).

The exchange REST routes and `experimental_*` methods extend the Neo N3 JSON-RPC interface. Available history depends on the sync mode, enabled indexes, and retention settings. Check the response fields below before advancing a scanner or reconciling a balance.

---

### Machine clients

A [local Agent](AGENT_GUIDE.md) can monitor the running gateway and reconcile transactions without receiving the Web administrator token or RPC password. Append `--agent --agent-token-file /run/secrets/exchange-read` to the existing N3 command. Connect over stdio with `neo-node mcp --agent-url http://127.0.0.1:49342/mcp --token-file /run/secrets/exchange-read`. This endpoint is off by default. It binds to loopback inside the node's network namespace. The base Compose pair leaves the Agent off. For containerized clients, use the [optional read-only overlay](EXCHANGE_INTEGRATION.md#compose-agent). It runs each client in the matching gateway's network namespace without publishing the Agent port. The RPC listener's optional `/mcp` route has separate settings and credentials.

Use `neo_get_transaction_statuses` with 1–64 unique transaction hashes. Check the network, common ledger height and tip hash, then evaluate each transaction's VM outcome and match actual `neo_get_block_transfers` events. Require complete index coverage before using `neo_reconcile_nep17_balances`. Local transaction observations can change after the common ledger snapshot. A transaction missing from the node does not authorize a second withdrawal. For a checkpointed scan and a durable handoff to a business system, see the [NEP-17 outbox](EXCHANGE_INTEGRATION.md).

For failover, check `neo_get_readiness` on both gateways. If narrowly authorized, a separate control client can pause one member's probe responses for 5–300 seconds with `neo_pause_readiness` while routing is verified. The gateway continues serving requests. Only a load balancer configured to honor these probes will stop sending new traffic. Apply [upgrades](UPGRADE_GUIDE.md) to independent installations one at a time.

## 1. Reference Architecture (Active-Active Dual-Node HA)

Tier-1 exchanges should run at least **two independent zero-wallet `neo-rs` nodes** across separate failure domains (AZs / racks) behind an internal L4/L7 load balancer:

```text
                    Neo N3 Public P2P Network (TCP 10333)
                         │                         │
                         ▼                         ▼
            ┌──────────────────────┐   ┌──────────────────────┐
            │   neo-exchange-a     │   │   neo-exchange-b     │
            │  --role exchange     │   │  --role exchange     │
            │  MDBX + StateRoot    │   │  MDBX + StateRoot    │
            │  AppLogs + Tokens    │   │  AppLogs + Tokens    │
            │  No custody keys     │   │  No custody keys   │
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

Point the load balancer at the node's health listener. With the example profile, use `curl -i -sS http://127.0.0.1:9090/readyz` to see the HTTP status and JSON payload. The `--web` port checks the admin console's own status. Stop routing traffic when the health listener's `/healthz` or `/readyz` returns **HTTP 503**. Readiness checks include the following conditions.

- `lag > max_lag` (the example uses `--health-max-header-lag 30`, measured in blocks)
- `peer_count < min_peers` (the example uses `--health-min-peers 3` so an isolated node with zero header lag is still withdrawn)
- `block_age_secs > max_block_age_secs` or `clock_skew_future_secs > max_block_age_secs` (the example uses `--health-max-block-age-secs 120`)
- Either required index (`application_logs` or `tokens_tracker`) is missing, disabled or reports `error_count > 0`.
- Either index has no recorded height or its height differs from `current_height`. Both indexes must report height 0 at genesis. This check applies to `--role exchange` and `--role archive` even when the header lag check is disabled.

The exchange role reports `state: "indexing"` during fast sync or while its required indexes are unhealthy. The admin console, `role_status` and `neo_node_role_ready{role="exchange"}` show the latest role observation. The node publishes the sampled ledger height, both index observations and role status together. During a commit an index can still be ahead of or behind the ledger. Mismatched heights or an expired sample cause readiness to return 503, even if the last role observation showed `ready: true`. Peer and block-age checks apply independently.

The node samples about once per second. A missing sample, a sample older than five seconds, draining, shutdown or a fatal error also prevents readiness. Peer and block-age thresholds default to zero (disabled) unless configured. Disabled thresholds appear as `null`. `/live` checks liveness separately.

A healthy exchange node reports the following fields on `/healthz`.

```json
{
  "healthy": true,
  "role": "exchange",
  "role_sample_current": true,
  "role_status": {
    "role": "exchange",
    "state": "running",
    "ready": true,
    "observed_height": 15951200,
    "application_logs_height": 15951200,
    "tokens_tracker_height": 15951200,
    "indexes_caught_up": true
  },
  "version": "1.3.1",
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

Readiness checks the selected services at the sampled tip. It cannot prove that an index covers a past range, that every account was seeded or that a legacy token cursor is bound to this ledger. Check `tracker_binding_verified` and `ncsp_balance_seed` on the balance response. Read each required receipt before advancing the scanner.

---

## 2. Quick Start & Configuration

### Generate a Config Template

Select `--role exchange`, `NEO_ROLE=exchange` or top-level `role = "exchange"` in TOML. The role enables authenticated RPC with a loopback allowlist, ApplicationLogs, NEP-17 and NEP-11 transfer history, and the latest-state service. It defaults to a 50,000-transaction pool and a 30-second local rebroadcast interval. Set an RPC user and supply its password through a protected file. The admin console and block explorer each need an explicit flag (`--web` and `--explorer` respectively).

The exchange role requires the NEP-17 tracker. You can omit NEP-11 or explicitly set `[tokens_tracker] track_history = false` and still pass role validation. Check both settings if clients require transfer history. `--show-role` lists the configured token standards but does not report history coverage.

For a standalone deployment, place a single-line RPC password in a private file readable by the service account. The examples use `/etc/neo-node/credentials/neo_rpc_pass`. A systemd credential under `/run/credentials` is available only to the active unit.

```bash
neo-node init --role exchange --output exchange.toml
neo-node --network mainnet --config exchange.toml --show-role
neo-node --network mainnet --config exchange.toml \
  --rpc-user exchange-custody \
  --rpc-pass-file /etc/neo-node/credentials/neo_rpc_pass \
  --check-config
```

`--show-role` displays the selected role and a summary of its effective settings without starting the node. Run `--check-config` with the deployment credentials and all runtime overrides before starting the service. Neither command verifies existing index coverage. Choose the bootstrap mode in section 6 before first startup. Fresh persistent MainNet storage defaults to a snapshot that can omit earlier history.

The [deployment directory](../deployment/exchange/) includes these templates.

- [`deployment/exchange/exchange.toml`](../deployment/exchange/exchange.toml)
- [`deployment/exchange/docker-compose.yml`](../deployment/exchange/docker-compose.yml)
- [`deployment/exchange/compose.agent.yml`](../deployment/exchange/compose.agent.yml) enables a separate read token for each gateway. Keep the overlay in your Compose file list for later restarts and monitoring changes.
- [`deployment/exchange/compose.monitoring.yml`](../deployment/exchange/compose.monitoring.yml) adds optional monitoring for both gateways.
- [`deployment/exchange/.env.example`](../deployment/exchange/.env.example)

### Run the two gateways in Compose

The two containers use HTTPS for RPC, even though Docker publishes the RPC ports only on host loopback. Container RPC binds to the bridge. A non-loopback authenticated listener requires TLS. The standalone TOML still defaults to loopback. The HTTP examples in sections 4 and 5 assume that standalone listener and prompt for the RPC password. For Compose, use the HTTPS URL and matching `--cacert` shown below. If client authentication is enabled, add the client's `--cert` and `--key` files.

From `deployment/exchange` on a Linux host, copy `.env.example` to `.env` on first installation. Choose a pinned image and restrict `NEO_RPC_ALLOWED_IPS` to actual bridge and client addresses. The two nodes share one RPC password. If you already created `secrets/rpc_pass`, keep it. Otherwise enter a fresh value from your password manager so the client has the same password after the file changes ownership.

```bash
cp -n .env.example .env
(
  set -eC
  umask 077
  mkdir -p secrets
  IFS= read -rs -p 'RPC password ' rpc_password
  printf '\n'
  test -n "$rpc_password"
  printf '%s\n' "$rpc_password" > secrets/rpc_pass
)
```

Supply **two** PEM files, `secrets/rpc-a.pem` and `secrets/rpc-b.pem`. Each contains the corresponding certificate chain and an unencrypted private key. Use distinct server identities issued by your PKI, with subject alternative names covering the hostnames or IP addresses clients use. Distribute only the public trust roots to clients. No TLS key belongs in `.env`, a container image or a monitoring volume.

For an isolated trial only, the following Bash commands use OpenSSL 3 to create two short-lived identities. They stop on existing filenames. The matching `.crt` files contain only the public certificates.

```bash
(
  set -eCu
  umask 077
  mkdir -p secrets
  scratch=$(mktemp -d secrets/local-tls.XXXXXXXX)
  trap 'rm -f "$scratch/key.pem" "$scratch/leaf.crt" && rmdir "$scratch"' EXIT
  for id in a b; do
    name="neo-exchange-$id"
    openssl req -new -x509 -sha256 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 \
      -noenc -days 30 -subj "/CN=$name" \
      -addext "subjectAltName=DNS:$name,DNS:localhost,IP:127.0.0.1" \
      -addext 'basicConstraints=critical,CA:FALSE' -addext 'extendedKeyUsage=serverAuth' \
      -keyout "$scratch/key.pem" -out "$scratch/leaf.crt"
    cat "$scratch/leaf.crt" "$scratch/key.pem" > "secrets/rpc-$id.pem"
    cat "$scratch/leaf.crt" > "secrets/rpc-$id.crt"
  done
)
```

For a regular rootful Docker daemon, grant the image user access and start the pair. Use mapped IDs on remapped hosts. Keep the original volumes, project name, trust configuration and credentials when updating an existing deployment.

```bash
sudo chown 10001:10001 secrets/rpc_pass secrets/rpc-{a,b}.pem
sudo chmod 600 secrets/rpc_pass secrets/rpc-{a,b}.pem
(
  set -e
  docker compose config --quiet
  for service in neo-exchange-a neo-exchange-b; do
    docker compose run --rm --no-deps "$service" --role exchange \
      --rpc-pass-file /run/secrets/rpc_pass --check-config
  done
)
```

`docker compose config` checks the Compose model. Require both node preflights to succeed before starting. They open the mounted password, server PEM and any configured client CA files as the image user. They do not bind the ports or verify a client handshake.

```bash
docker compose up -d
```

For the trial, use each server's own public certificate with curl 7.82 or newer. Enter the RPC password at the prompts. With managed certificates, replace `--cacert` and the hostnames with the appropriate trust roots and names.

```bash
for pair in a:10332 b:10342; do
  curl --fail-with-body --cacert "secrets/rpc-${pair%:*}.crt" \
    --user exchange-custody --json '{"jsonrpc":"2.0","method":"getblockcount","params":[],"id":1}' \
    "https://127.0.0.1:${pair#*:}/"
done
```

Check both JSON results and the two readiness probes before sending traffic. A running, unsynchronized node can return a block count and still fail readiness. For metrics, follow [section 7](#7-monitor-both-exchange-gateways).

### Start the exchange role

For a standalone gateway, install your reviewed profile at `/etc/neo-node/exchange.toml`. Run both commands as the service account in its working directory. Use an explicit `--health-port` so a busy probe port prevents startup. A separate optional metrics listener can fail to bind without stopping the node.

```bash
gateway_args=(
  --network mainnet
  --config /etc/neo-node/exchange.toml
  --role exchange
  --rpc-user exchange-custody
  --rpc-pass-file /etc/neo-node/credentials/neo_rpc_pass
  --health-port 9090
  --health-max-header-lag 30
  --health-min-peers 3
  --health-max-block-age-secs 120
)
neo-node "${gateway_args[@]}" --check-config &&
  neo-node "${gateway_args[@]}"
```

The profile binds RPC to loopback. Adding CIDRs to `--rpc-allowed-ips` alone cannot make it reachable from other hosts. To bind a private network address, configure TLS, Basic authentication, a positive request limit and an allowlist for the intended clients. See [RPC hardening](RPC_HARDENING.md).

### Upgrade an existing node

For a [rolling upgrade](UPGRADE_GUIDE.md#rolling), use the running Compose project's name and pass `--compose-file` once per file in the original order, starting with the base file. Include [webhook settings](#webhook-override) and [monitoring](#7-monitor-both-exchange-gateways) if deployed. Confirm both gateways' readiness and version. If webhooks are enabled, verify delivery. Then persist the approved `NEO_IMAGE` in `.env` or your deployment manager. The upgrade script leaves that setting unchanged on disk.

`--rpc-exchange` remains available as an RPC preset. On its own it leaves index and role-monitoring settings unchanged. To adopt the full profile, select `--role exchange` and preserve the existing network, `--storage` path, plugin directory (`NEO_PLUGINS_DIR`) and `[mempool] persistence_path`. Compare `--show-role` with the current deployment before switching. Keep the wallet, dBFT, oracle and state-signing services on separate nodes.

Moving from plugin JSON settings requires an extra check. The role creates TOML sections for ApplicationLogs, TokensTracker and StateService. These take precedence over plugin JSON files even when supplied by role defaults. Copy your intended plugin paths, supported standards and retention settings into the node profile before switching.

Use `NEP-11` and `NEP-17` in `enabled_trackers`. The exchange and archive profiles now normalize mixed case. Older builds could accept `nep-17` during role validation but run only the other configured tracker. A shared cursor could advance without NEP-17 records. Correcting the name enables future indexing. Rebuild or restore the missing history and balances before using that index for reconciliation.

Relative index paths resolve under `NEO_PLUGINS_DIR` (default `data/Plugins` under the working directory) in each plugin's subdirectory. Overriding `--storage` alone does not move them. Keep the literal `{0}` in `[tokens_tracker] db_path` so each network has its own store. The node appends `_{0}` when the placeholder is absent. If it finds only an older MDBX index without a network ID, it can decline to open that tracker. Verify the network and height offline before migrating or rebuilding it. A matching height alone cannot identify the network.

The Compose example keeps each node's existing `/data` volume, including `/data/exchange`, `/data/Plugins` and `/data/exchange/mempool.bin`. Use a role-capable image and preserve the Compose project name when upgrading. Use separate volumes for a different network. Keep the existing `secrets/rpc_pass` readable by container UID 10001. Follow the generation steps in the Compose file only on first install.

The example publishes both P2P listeners externally and binds RPC and health ports to host loopback. The supplied Compose file and TOML pin container ports 10333 and 10332 even on TestNet. The generated `init` template uses network-specific defaults instead. Restrict `NEO_RPC_ALLOWED_IPS` to the source addresses the containers actually see. The CLI or environment list replaces the TOML list.

---

## 3. Custody Security Controls (Zero-Wallet Node)

An exchange node **must never hold hot/cold private keys**. All signing must happen inside dedicated offline HSM or MPC custody services that push signed raw transactions to the node.

### RPC policy

The exchange role applies the `--rpc-exchange` policy automatically. Combining it with `--rpc-hardened` is rejected because that preset disables withdrawal relay.

1. **Disables all node-side wallet, signing, and consensus methods** (`openwallet`, `closewallet`, `listplugins`, `dumpprivkey`, `importprivkey`, `getnewaddress`, `getwalletbalance`, `getwalletunclaimedgas`, `listaddress`, `sendfrom`, `sendtoaddress`, `sendmany`, `canceltransaction`, `sign`, `signmsg`, `startconsensus`, `submitblock`).
2. **Keeps withdrawal relay and reads available by default.** The role requires `sendrawtransaction`. Other methods such as `calculatenetworkfee`, `invokescript`, `getapplicationlog`, `getnep17transfers` and `getproof` still depend on the relevant service, stored data and configured disabled methods.
3. **Prevents wallet attachment.** This preset forces `wallet_directory = ""`, disables CORS and requires non-empty RPC credentials. Supply the password through `--rpc-pass-file` or the systemd credential `$CREDENTIALS_DIRECTORY/neo_rpc_pass`.

### Defense-in-Depth Network & mTLS Controls

1. **Fail-Closed CIDR IP Allowlist (`allowed_ips` / `--rpc-allowed-ips`)**:
   - Supports IPv4, IPv6, CIDR prefixes (e.g. `10.20.0.0/16`, `fd00:1234:5678::/48`), and automatically normalizes IPv4-mapped IPv6 addresses (`::ffff:10.20.1.5`).
   - Enforced at the `HttpGate` TCP peer address **before** BasicAuth, rate limiting, CORS, or request body reads (`403 Forbidden`, zero body bytes read from unauthorized peers). Forwarded HTTP headers are ignored.
   - Invalid CIDR syntax fails startup closed (`--check-config` catches typos immediately), and runtime `HttpGate` initialization also fails closed (`403 Forbidden` for all peers) if a malformed allowlist is ever supplied programmatically. Denied attempts log under `target: "neo::rpc::security"` and increment `neo_rpc_cidr_denied_total`.
2. **Native TLS with PEM client CA authentication (`trusted_authorities`)**
   - `[rpc] trusted_authorities` accepts **direct PEM CA bundle file paths** (`.pem` / `.crt` / `.cer`, one or more X.509 certificates per file) in addition to OS-store SHA-256 certificate thumbprints.
   - Set `tls_cert_file` as well as `trusted_authorities`. The RPC listener needs the server certificate and key to enable TLS. A client CA list alone does not start a TLS listener.
   - With RPC and TLS enabled, `--check-config`, `--check-all` and startup load the same PEM files. An unreadable or empty CA bundle fails validation. Leave certificate password settings unset. The supplied Compose pair uses server TLS and Basic authentication. To require mTLS, mount the client CA bundle read-only in each gateway and add its container path to `[rpc] trusted_authorities` in the existing profile. Keep Basic authentication enabled.

```toml
[rpc]
# Server chain and matching unencrypted key together in one PEM file.
tls_cert_file = "/etc/neo-node/tls/server.pem"
trusted_authorities = ["/etc/neo-node/tls/exchange-client-ca.pem"]
allowed_ips = ["10.20.0.0/16", "127.0.0.1", "::1"]
```

---

## 4. Idempotent Deposit Scanning with `HALT` Receipts

### What the standard token RPCs report

`getnep17balances` and `getnep11balances` list indexed balances. `lastupdatedblock` applies to one balance row. Both methods can omit rows under `[tokens_tracker] max_results` or when asset metadata cannot be resolved. Neither reports the tracker's current height, block hash, a pagination cursor or completeness. If the server reports that balances changed during its internal scan, retry the entire request. For NEP-17 reconciliation use `/api/v1/reconcile/balances` or `experimental_getbatchnep17balances` and check all three flags below.

`getnep17transfers` and `getnep11transfers` read `sent` and `received` from one tracker snapshot. The timestamp bounds are inclusive Unix milliseconds. An omitted, null or zero start defaults to seven days before the request time. The equivalent end defaults to now. Each direction returns up to `max_results` entries (default 1,000), newest first. The standard must be enabled and `track_history` must be true. Otherwise the server returns a method-not-found error.

An empty list cannot establish that there were no transfers. The tracker may still be catching up, a snapshot may omit earlier history, or retention may have pruned entries. `max_results = 0` also returns empty lists. If a direction reaches the cap, earlier entries can be missing even at the last returned timestamp. Scan block receipts for the full range before advancing a deposit cursor.

### Avoid the `1 + N` Race & `FAULT` Crediting Trap

The ledger and ApplicationLogs commit separately. On a newly confirmed transaction, `getapplicationlog(txid)` can briefly return `-105` before the receipt becomes visible. Retry with backoff up to a fixed deadline. If a receipt is still missing, keep the last fully scanned height and hash, compare another replica and check index coverage. Never credit a `Transfer` emitted by a `FAULT` execution.

The exchange REST routes return a JSON-RPC envelope. Check the HTTP status and the `error` or `result` member. A successful HTTP response can contain an RPC error. The matching `experimental_*` methods on `POST /` require `[rpc] enable_experimental_methods = true` (default `false`). The REST routes work without this switch and still apply authentication, rate limits and the configured `disabled_methods` list.

| REST route | JSON-RPC method |
|---|---|
| `GET /api/v1/blocks/{id}/transfers` | `experimental_getblocktransfers` |
| `GET /api/v1/blocks/transfers` | `experimental_getblocktransfersrange` |
| `GET /api/v1/blocks/{id}/applicationlogs` | `experimental_getblockapplicationlogs` |
| `POST /api/v1/reconcile/balances` | `experimental_getbatchnep17balances` |
| `GET /api/v1/fees` | `experimental_getfeeinfo` |
| `POST /api/v1/transactions/validate` | `experimental_validaterawtransaction` |
| `GET /api/v1/transactions/{hash}/status` | `experimental_gettransactionstatus` |
| `GET /api/v1/transactions/{hash}/receipt` | Read-only ledger receipt. Shares access controls with `experimental_gettransactionstatus` |

#### 1. `GET /api/v1/blocks/{id}/transfers` & `GET /api/v1/blocks/transfers` (Recommended for Deposit Scanners)

Each request pins one chain snapshot for blocks, the tip, state roots and current contract manifests, plus one `ApplicationLogs` snapshot for the block and transaction logs. A range request covers at most **64 consecutive blocks**.

- The scanner requires the logs service and all requested logs. Treat a failed request as an incomplete scan and keep the previous cursor.
- The range response pairs `current_height` and `tip_hash` from one ledger snapshot. Validate each row's height, `blockhash` and `previousblockhash`. On restart, use the saved height plus one and match the first parent hash against your saved block hash. Keep the old cursor on any discrepancy. See the [read-only checkpoint example](../scripts/agent_scan.py). The [Agent](AGENT_GUIDE.md) provides `neo_get_block_transfers_range` with the same inclusive 64-block limit and an additional `network_magic`.
- ApplicationLogs now serializes notifications before spending the remaining diagnostic budget on the return stack. An exhausted budget adds `notifications_truncated` to the execution. A missing suffix, an ambiguous legacy execution that exhausted its budget or an unrenderable transfer argument on a selected asset prevents a successful transfer scan. Preserve the last completed cursor and recover complete logs. Upgrading the node alone cannot recover omitted events.
- Both transfer queries compare transaction inclusion heights and available ledger VM results with the logs before filtering. A contradictory result in either direction fails the entire page. A full record must carry a final result starting at the transaction block's Huyao activation height. Older `NONE` records, compact hash-only rows and pruned bodies still use logs. The comparison adds one keyed lookup per transaction in the pinned snapshot. It borrows the record bytes and skips deserializing transactions and witnesses.
- On a retained block, status and transfer queries check the header hash, height, transaction Merkle root and uniqueness of transaction hashes. A status query checks inclusion in that list and verifies any retained transaction body against its key. If the record and block disagree, the whole request fails, including an Agent batch. A failed confirmation read leaves the local registration intact. A historical NCSP snapshot may retain only a transaction-to-height mapping and an optional block hash. In that case `blocktime` is null and the index alone cannot establish transfer details.
- The extended status response for a confirmed transaction includes `execution_evidence`. `consistent` means the ledger and log agree. `ledger_only`, `log_only` and `unknown` identify missing evidence. Pause automation on `conflict`, `invalid_ledger` or `ambiguous_log` even if `vmstate` is present. Keep the raw logs for diagnosis, compare a second node and retain the last fully reconciled cursor.
- Only successful executions contribute transfers. Legacy native `OnPersist` or `PostPersist` receipts recorded as `BREAK` are treated as `HALT`. A transaction with only repeated `FAULT` executions contributes one to `faulted_tx_count`. Multiple executions containing a success or an explicit non-application trigger in a transaction log stop the scan. Older transaction logs may omit the trigger. An ambiguous log cannot supply a missing transaction VM state. Native block executions have a null `txid` and do not increment this counter.
- Each transfer includes N3 addresses, raw script hashes, a non-negative decimal `amount`, and execution and notification indexes. For `asset_standard_verified`, the node recognizes native NEO and GAS as NEP-17 by contract hash. For other tokens it reads the manifest at the tip pinned for the query. If a contract is updated or removed, repeating an old scan with `verified_only=true` can change the result. Keep an explicit list of accepted contracts. For historical reconciliation compare the unfiltered records with the original receipts.
- Pass up to 64 contract hashes in `?asset=0xef40...,0xd2a4...` or use the alias `assets`. Supplying both names or a blank filter returns an error. In JSON-RPC, an empty asset array matches nothing. Omitting the asset filter allows all assets. Combine it with `address` to match a sender or recipient.
- For the exact requested height, `state_root_validated` is `true` for a stored signed root, `false` for an unsigned root and `null` when the root is unavailable. The highest validated index can skip heights. Check each block's flag independently.

To diagnose a missing signature, call `getstateheight` with no parameters or
`GET /api/v1/stateheight`. `localrootindex` tracks local state roots.
`validatedrootindex` tracks the highest root with a state-validator witness.
Either can be `null`. Height 0 means genesis. For example, a gateway can
restore a pinned checkpoint at H and report `localrootindex=H` while
`validatedrootindex` is earlier or `null`. Check `getstateroot(H)` and its
`witnesses` at the required height. A later signed root cannot satisfy a
deposit policy that requires a signature at H.

```bash
# Choose heights covered by your local logs. This request selects NEO and GAS events.
curl --fail-with-body -sS --user exchange-custody \
  "http://127.0.0.1:10332/api/v1/blocks/15951200/transfers?asset=0xef4073a0f2b305a38ec4050e4d3d28bc40ea63f5,0xd2a4cff31913016155e38e474a2c06d08be276cf&verified_only=true"

# Multi-block catch-up range (max 64 blocks per request)
curl --fail-with-body -sS --user exchange-custody \
  "http://127.0.0.1:10332/api/v1/blocks/transfers?from=15951200&to=15951231&verified_only=true"
```

The single-block `result` has this shape. A range returns its blocks in `result.blocks`, with the filter settings and totals at the range level.

```json
{
  "blockhash": "0x...",
  "previousblockhash": "0x...",
  "index": 15951200,
  "time": 1766543210000,
  "confirmations": 12,
  "state_root_validated": true,
  "address_version": 53,
  "verified_only": true,
  "tx_count": 4,
  "faulted_tx_count": 0,
  "nep17_transfers": [
    {
      "txid": "0x...",
      "trigger": "Application",
      "execution_index": 0,
      "notification_index": 0,
      "asset": "0xd2a4cff31913016155e38e474a2c06d08be276cf",
      "asset_standard_verified": true,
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

Use this endpoint to fetch the block log and transaction receipts from one committed ApplicationLogs snapshot when scanning custom contract events. Check each required receipt and execution before advancing the cursor.

#### 3. Real-Time Push: WebSocket (`/ws`) & HMAC-SHA256 Webhooks

Set `NEO_WS_ENABLED=1` to enable `/ws`. Configuring `NEO_WEBHOOK_URL` also enables `/ws` by default. Set `NEO_WS_ENABLED=0` for webhook-only delivery. `NEO_WS_ENABLED` and `NEO_WEBHOOK_ALLOW_PRIVATE` accept `1`, `true`, `yes` or `on` to enable, and `0` or `false` to disable.

Use a separate signing secret for the webhook. The node reads `NEO_WEBHOOK_SECRET_FILE` first. If unset, it checks the systemd credential `neo_webhook_secret` and finally `NEO_WEBHOOK_SECRET`. An explicit unreadable file fails preflight.

With RPC enabled, `--check-config` and the admin console's configuration preflight both validate the webhook target and signing secret using the node's environment and credentials. Run preflight with the same files and environment as the service. Confirm actual delivery and signature verification separately at the receiver.

- The node buffers contract notifications from `HALT` executions and discards them on rollback. Mempool add/remove events do not establish transaction inclusion or execution success.
- Committed notifications can include `blockhash`, `blockheight`, `txid` and `notification_index` (`block_hash`, `block_height`, `tx_hash` and `notification_index` in webhook event data). Block-level triggers can omit the transaction ID. The notification index is local to an execution. Retrieve the receipt to obtain `execution_index` before deduplication.
- `from_block` replays a bounded in-memory buffer. Fast sync can skip notifications, and the node truncates notification capture above 8,192 events per block. Resume from the last fully scanned height using the transfer routes.

<a id="webhook-override"></a>

The Compose file passes `NEO_WS_ENABLED` to both services. Putting webhook variables in `.env` alone does not pass them to a container. For example, save the following first-service override as `compose.webhook.yml` alongside `docker-compose.yml` and mount a separate secret readable by UID 10001. Replace the example destination. Configure the second service separately if required and deduplicate deliveries from both replicas.

```yaml
services:
  neo-exchange-a:
    environment:
      NEO_WEBHOOK_URL: "https://custody.example.org/neo/webhook"
      NEO_WEBHOOK_SECRET_FILE: /run/secrets/webhook_secret
      NEO_WEBHOOK_EVENTS: block_added,notification
    volumes:
      - ./secrets/webhook_secret:/run/secrets/webhook_secret:ro
```

From `deployment/exchange`, validate the pair with `docker compose -f docker-compose.yml -f compose.webhook.yml config --quiet`. Include the same project name and all deployed overrides in that command and every subsequent `up`. A gateway can pass readiness without sending any webhook if the override is omitted.

#### 4. `POST /api/v1/reconcile/balances` (NEP-17 balance reconciliation)

Reads NEP-17 balances for up to **200 addresses** (`N...` Base58Check or `0x...` `UInt160`) from a pinned tracker snapshot and a pinned chain snapshot. The two stores can advance independently. Replace the example account with the one you are reconciling.

```bash
curl --fail-with-body -sS --user exchange-custody \
  -H "Content-Type: application/json" \
  -d '{"addresses":["0xb8a020fce295c9e36ab7ec3502c9ebbabf2d8878"]}' \
  http://127.0.0.1:10332/api/v1/reconcile/balances
```

For JSON-RPC, pass the address array as one positional parameter, for example `"params":[["N...","0x..."]]`. The `result` includes `blockindex`, `blockhash`, `state_root_hash`, `state_root_validated`, `tracker_indexed_height`, `height_consistent`, `tracker_binding_verified`, `nep17_balance_gap`, `ncsp_balance_seed`, `address_version` and `accounts` in request order, including duplicates. Each account includes `address`, `scripthash`, `unclaimed_gas`, `balance`, `balances_complete` and `metadata_timed_out`.

Before summing balances, check all three flags below. For each network and `blockhash`, count each pair of account `scripthash` and token `assethash` only once. Asking for an address and its equivalent script hash returns the same account twice, even when every flag is true.

- `height_consistent` requires the tracker height to equal `blockindex`. A missing or damaged cursor, a known block or network mismatch, or a scanned balance row newer than the cursor makes it false. Retry if the snapshots straddled a block commit.
- `tracker_binding_verified` requires the stored network, height and block hash to match the node and its chain snapshot. An older height-only index can report `height_consistent=true` with `tracker_binding_verified=false`. Verify the backup independently before trusting its balances.
- Each account's `balances_complete` is false if a balance update remains unresolved, a scan or result limit omitted rows, the node could not resolve asset metadata or a scanned row is newer than the tracker cursor. It is false for **every** account when `nep17_balance_gap` is present and non-null.

If the tracker cannot read a balance after a transfer, it records the affected account and asset. The previous amount may still appear, or the asset may be absent. Pause reconciliation for that account even if the node is ready and the tracker is at the tip. A later successful update for the same pair clears the record, including when the balance reaches zero. Reading the report again or pruning transfer history cannot repair the index. If the pair stays unresolved, check the contract balance at the same height and replay the affected blocks from a known good backup. Older indexes cannot report failures that predate this tracking.

`nep17_balance_gap` comes from the same database snapshot as the balances. `{"reason":"skipped","height":42}` reports the latest known height skipped by the NEP-17 balance index. `{"reason":"invalid_record"}` means the node could not establish the validity of the gap record. Either result requires checking the index and restoring or rebuilding the missing range before relying on the balances. A gap confined to NEP-11 balances or transfer history does not invalidate a NEP-17 balance report. `null` means no known skipped NEP-17 balance range. Accounts can still have unresolved updates, and older databases may lack records of skipped ranges.

Even with all three flags true, check coverage before treating a missing asset as zero. NCSP Section 6 holder hints are optional. A non-native balance omitted at the cutoff can remain absent if later blocks never touch that account and asset. Compare the expected assets with contract balances at the same height or use an index replayed from genesis.

For a recorded NCSP import, `ncsp_balance_seed.cutoff_height` and `ncsp_balance_seed.cutoff_hash` identify the original cutoff. The object remains tied to this cutoff as `blockindex` advances, including after a restart. Its counts cover the entire import, independent of the requested addresses.

- `holder_hints` counts Section 6 inputs across both token standards. Zero means the snapshot supplied no hints.
- `nep17_verified_rows` counts verified NEP-17 balance rows written from those hints. It excludes native NEO and GAS seeded from the cutoff state. It can be zero even with hints present. A positive count cannot prove coverage of a specific account, asset or history range.

An object with `holder_hints: 0` records a known import with no hints. A missing or `null` object means the source is unknown. This includes older indexes, unbound or inconsistent snapshots, unavailable cutoff hashes and ordinary replay without a recorded NCSP seed. None of these fields certifies replay from genesis. A missing verification flag on an older server cannot satisfy a required check.

An account with `metadata_timed_out=true` is incomplete because the VM reported a deadline fault while reading at least one token's metadata. Other omissions may coexist. Retry the batch with a short backoff and a fixed deadline, then recheck all three flags. The node can retry on the same block. A timeout is shared across affected accounts only within that request.

Treat a missing `metadata_timed_out` field from an older server as `false` when deciding whether to retry. A false or missing value does not establish completeness. If an account stays incomplete, pause reconciliation and check the configured result limits, asset contract and index health.

### Deposit Confirmation & Finality Best Practice

A committed block establishes inclusion. A custody service still needs to check the execution outcome and apply its crediting policy.

1. If your policy requires a signed state root, require `state_root_validated == true`. This indicates the stored root at this block's height carries a state-validator witness. A missing root or witness leaves this check unsatisfied.
2. Wait for the required number of confirmations. The inclusion block counts as one. Deduplicate deposits on `(network, blockhash, txid, execution_index, notification_index)`.

---

## 5. Withdrawal Pipeline (Offline HSM/MPC + Rebroadcast + Audit)

### Recommended Flow

1. Query `GET /api/v1/fees` for chain policy and a separate sample of up to 512 verified mempool transactions. `recommended_valid_until_block` adds at most 200 blocks, capped by the policy increment and the maximum representable height. For fractional prices after Faun, divide `exec_fee_factor_with_decimals` by `exec_fee_factor_scale` using exact arithmetic. The legacy `exec_fee_factor` field contains only the integer part.
2. Sign the transaction in the offline HSM or MPC environment.
3. Send the signed Base64 transaction to `POST /api/v1/transactions/validate`. The node checks the firewall, ledger and a snapshot of pool admission rules including pending fees, conflicts and replacement costs. The check reserves no funds or pool space and does not relay the transaction. Admission can change before broadcast.

With `simulate=true` (the default), `System.Runtime.GasLeft` observes the transaction's system fee. `simulation.rpc_gas_capped` indicates that the RPC work limit is lower. A simulation can still halt successfully within that limit. Check `valid`, `verify_result`, `simulation.vmstate` and `simulation.system_fee_sufficient` together. With `simulate=false` or `firewall_blocked=true`, the node skips application execution and returns `simulation: null`.

`simulation.timed_out=true` means this node reached the local 200 ms execution deadline. The response retains `valid=false` and `simulation.vmstate="FAULT"`. Treat the VM trial as inconclusive and inspect the independent admission result. Check load and transaction expiry before a bounded retry. A contract can supply its own fault message, so use the typed flag to classify a timeout. Keep the signed transaction out of the broadcast queue while its preflight is unresolved.

A busy local witness worker returns `valid=false`, `verify_result="UnableToVerify"`, `reason="preflight_witness_busy"` and `simulation=null`. The `retry_after_ms` hint of 250 ms suggests when to check again. This response starts no cooldown. Check transaction status and expiry before retrying. Limit retries and alert an operator if the verifier stays busy.

Application trials for preflight, Web review and Council preview share four separate workers. If the identical signed bytes are already being simulated at this store or all trial workers are busy, the preflight returns `reason="preflight_simulation_busy"` with the same 250 ms hint. No additional simulation starts. The independent `verify_result` may still be `Succeed`. Always require `valid=true` before relying on a preflight.

For an unconfirmed transaction, the first preflight that reaches its own local deadline also returns `reason` and `retry_after_ms`. A witness check that expires (`preflight_witness_timeout`) skips application execution. For `preflight_simulation_timeout` the first attempt includes a VM fault only if the engine reports its own timeout. The caller allows up to 10 ms after the 200 ms budget for that report. A late success or a missing reply leaves `simulation=null` and `valid=false`. An unfinished trial keeps its slot and snapshot until the call returns. No late reply can authorize a withdrawal. An ordinary contract fault starts no delay.

The RPC server remembers up to 256 such deadlines for five seconds, keyed by snapshot height and the decoded transaction including witnesses. Matching retries report `valid=false`, `verify_result="UnableToVerify"`, `firewall_blocked=false` and `simulation=null`. Retries do not renew the timer. A request with `simulate=false` can still check admission during a simulation delay. A new height or changed witnesses require fresh checks. These hints apply only to preflight and never add a mempool ban. For an already confirmed transaction, look up the recorded execution instead of relying on a fresh simulation.

If the local witness cooldown matches the signed transaction, the node skips verification and simulation. For an unconfirmed transaction the preflight reports `verify_result="UnableToVerify"`, `reason="witness_timeout"`, `retry_after_ms`, `firewall_blocked=true` and `simulation=null`. Both `sendrawtransaction` and `relay` return code `-500` for this cooldown, including when it first takes effect during admission. Decode `error.data` as a JSON **string** containing `verify_result`, `reason` and `retry_after_ms`. These fields are specific to this local delay. A single local failure before isolation can still return `-32603` without a retry hint. Other verification errors can carry plain text. Check the transaction status first. A confirmed withdrawal takes precedence (`-501` on resubmission). If still unconfirmed, wait at least the indicated interval and recheck validity and expiry before retrying the same bytes. Do not create a replacement payment on a timeout. See [operator review](admin-console.md#witness-timeouts).

Save the request body `{"tx":"<BASE64_SIGNED_TX>","simulate":true}` with the actual signed bytes in a private file named `withdrawal-preflight.json`.

```bash
curl --fail-with-body -sS --user exchange-custody \
  -H "Content-Type: application/json" \
  --data-binary @withdrawal-preflight.json \
  http://127.0.0.1:10332/api/v1/transactions/validate
```

If experimental RPC is enabled, the equivalent request to `POST /` uses positional parameters. The second parameter is optional and defaults to `true`. Both forms validate the same signed bytes and use the same VM limits.

```json
{"jsonrpc":"2.0","id":1,"method":"experimental_validaterawtransaction","params":["<BASE64_SIGNED_TX>",true]}
```

The decoded transaction cannot exceed 102,400 bytes. Include `Content-Length` on both POST requests. The node rejects chunked requests with HTTP 411. The request body must fit the configured limit and, for the REST route, a 192 KiB limit.

4. **Broadcast (`sendrawtransaction`)**: Submit the signed raw transaction over mTLS + BasicAuth to the node.
   - Firewall rejections and completed admission decisions write structured audit records under tracing target `neo::rpc::tx_audit` and increment `neo_rpc_tx_accepted_total` or `neo_rpc_tx_rejected_total`. Malformed requests or failures before a decision may have no transaction audit record. Record the transaction ID and RPC outcome in your withdrawal service.
   - Accepted transactions are automatically registered in the node's bounded local-tx tracker (`MAX_TRACKED_LOCAL_TXS = 10,000`).
5. **Automatic rebroadcast after a clean restart**
   - With persistent storage the exchange role defaults to `mempool.bin` in the storage directory. Override `[mempool] persistence_path` to preserve a custom snapshot path. An explicitly blank path disables the snapshot.
   - A clean shutdown saves pending transactions and marks locally tracked withdrawals by network and hash. Startup consumes up to 1 GiB of the snapshot and rechecks transactions before relay. The reader skips marked records with a mismatched network or hash. Snapshots from older versions and ordinary peer transactions carry no local rebroadcast marker. Older nodes skip marker lines and still read the transaction rows.
   - With `rebroadcast_interval_secs = 30`, each interval announces up to 256 verified, tracked withdrawals to connected peers. Each round starts with the earliest expiry and continues in batches until it reaches the last eligible transaction. With no connected peers, the next batch waits. Restarting begins a new round.
   - Keep the signed bytes and transaction ID in your withdrawal service. A crash, expiry or failed recheck can leave a withdrawal outside the pool. The snapshot only saves transactions still in the pool, so a withdrawal removed or held for review is excluded.
6. **Unified lifecycle polling (`GET /api/v1/transactions/{hash}/status`)**

```bash
read -r -p 'Transaction hash (0x and 64 hex digits) ' txid
[[ $txid =~ ^0x[0-9a-fA-F]{64}$ ]] &&
  curl --fail-with-body -sS --user exchange-custody \
    "http://127.0.0.1:10332/api/v1/transactions/$txid/status"
```

The status endpoint checks the ledger, live mempool and recent rejections. For a confirmed transaction, the ledger's final VM state takes precedence. Earlier blocks may record no final state. In that case the endpoint uses the application log, or returns `vmstate: null` if the log is unavailable. A missing VM state leaves the execution outcome unresolved.

`tracked_for_rebroadcast` indicates local registration. It can remain true while the transaction is absent from the pool, held or waiting for verification. Only verified pool entries qualify for announcements, and registration alone does not establish delivery. While a registration is live, the status response includes `valid_until_block` and `blocks_until_expiry` even for a locally absent transaction. A successful REST or experimental RPC status check clears registration on confirmation or when `current_height >= valid_until_block`, even if periodic rebroadcasting is disabled. Agent inspection never changes the registration. Periodic cleanup may still run independently.

For read-only reconciliation, request `GET /api/v1/transactions/{hash}/receipt`. This route checks the committed ledger and application log without querying the mempool or changing relay registrations. It returns the same inclusion height, confirmations, block hash and time, root validation flag, VM state and execution evidence as a confirmed status. It excludes scripts, exception text, event payloads and all pending-transaction details. A receipt of `not_found` only means the node has no locally committed record. Use `/status` for pending or rejected transactions and never infer that it is safe to send a second payment from a missing receipt.

When block bodies are pruned, `blockhash` or `blocktime` can be null. Where a backing block remains, reads check the header, height, transaction list and inclusion. A contradiction between the height index and the tip hash is an error even if the body is absent. A read error does not advance the reconciliation cursor. Keep the last verified checkpoint and compare a second healthy node.

The [read-only Agent](AGENT_GUIDE.md) exposes `local_rebroadcast` in `neo_get_node_status`. Compare `tracked` with `capacity` and check `interval_secs`, `worker.state`, `worker.last_heartbeat_ms` and `last_cycle`. A zero interval disables the worker while registrations can still exist. A `no_peers` or `peers_unavailable` cycle preserves the next batch. `queued` counts announcements handed to the local P2P task. Confirm actual inclusion and execution separately.

After compact NCSP sync, a transaction below the traceable window may have only its hash and inclusion height. Both `gettransactionheight` and the status endpoint return that height. The status response sets `transaction_available` to `false` and returns `null` for `sender`, `valid_until_block`, `network_fee` and `system_fee`. The block hash and timestamp may also be unavailable.

For a confirmed transaction, both `/status` and `/receipt` distinguish inclusion, available content and provenance.

| Field | Interpretation |
| --- | --- |
| `transaction_available` | `true` means a body can be read. A reconstructed body can contain placeholder witnesses. |
| `compact_history` | `true` through the recorded compact cutoff, `false` outside it or for a known import without a compact range, `null` if provenance is unknown. |
| `witnesses_may_be_incomplete` | `true` when the body is available in the compact range, otherwise `null`. A hash-only record has no body to inspect. |

The transaction ID excludes witnesses. Keep the original signed bytes in the withdrawal system for comparison. Neither `compact_history=false` nor an absent warning establishes byte-for-byte identity. Use `execution_evidence` and the actual transfer events separately for settlement.

| `status` | Meaning | Recommended Withdrawal Worker Action |
|---|---|---|
| `confirmed` | The ledger records inclusion | Check `vmstate`, confirmations, the expected transfer event, and any required state-root witness. Reconcile a fault or an unknown outcome before taking further action. |
| `mempool_verified` | Validated in the local mempool | Monitor `blocks_until_expiry` and rebroadcast tracking. |
| `mempool_unverified` | Queued for re-verification after a restart or block advance | Check header lag and alert if the status persists. |
| `recently_rejected` | This node recently rejected a transaction with this hash | Match your submission against this node's `neo::rpc::tx_audit` records. Peer submissions and manual rechecks can also produce this status without an RPC audit entry. If the source is unclear, verify the signed bytes and repeat preflight. |
| `not_found` | This node has no record in its ledger, mempool or recent rejections | A new block cannot include the transaction once `current_height >= valid_until_block`. Check sync progress and reconcile prior inclusion before replacing it. |

---

## 6. Fast Bootstrap & Disk Sizing

### Choose the history your scanner needs

On fresh persistent storage, `exchange` defaults to the MainNet NCSP catalog or the TestNet NGD catalog. Only the default MainNet catalog can select the [pinned v2 checkpoint](fast-sync.md#single-mainnet-v2-exception). For independent history from genesis, start with empty ledger and index directories, enable the required trackers and `track_history`, and leave retention and per-account limits unset. For P2P replay, add `--no-fast-sync` to your normal authenticated startup command or set `auto = false` under `[fast_sync]` and omit all other bootstrap sources. You can also supply a complete `.acc` starting at genesis. Disabling automatic bootstrap later does not backfill an existing index.

[Compact NCSP v3](ncsp-v3.md) imports verified state at cutoff `H` and replays any tail starting at `H+1`. A balance seed at `H` does not create earlier transfers or receipts. A zero-tail snapshot records an unexecuted anchor in ApplicationLogs. Above genesis the role waits for the next executed block to report a current log index.

To migrate retained receipts and transfer indexes, use the [v4 exchange procedure](fast-sync.md#restore-role-indexes-with-ncsp-v4). Stop the source, export with `--export-ncsp PATH --export-ncsp-indexes` and sign the package separately. A compact source keeps its original cutoff. An archive requiring historical proofs needs a complete full-state source.

[Check the receiving profile offline](CLI_USAGE.md#choose-an-ncsp-package) before importing. Use `ncsp inspect` with `--role exchange`, the gateway's `--config` and its network. Compare `target.requirements` with `history`. The package must supply the requested token standards and transfer history. Log retention, tracker retention and the per-account cap must match. A gateway requiring logs cannot restore an unexecuted compact tip. `target.package_compatible=true` does not establish receipt continuity.

Import once on fresh stores with `--import-ncsp PATH --trust-ncsp-indexes --import-only`, an independently pinned operator key and independent reference RPCs. Supply the exchange RPC credentials for export and import. The offline check needs no RPC credentials. To [pin the approved v4 file](fast-sync.md#pin-the-approved-v4-file), add `--ncsp-package-sha256 HEX` to the import using the report's `package_sha256`. To check the recorded source on later starts, keep `trust_indexes = true` and `package_sha256` under `[fast_sync]` and remove the one-shot import arguments.

After normal startup, read `snapshot_history` from authenticated `GET /api/roles` or the Agent's `neo_get_sync_status`. If the v4 `source` object is present, match `source.package_sha256` to the transferred file and `source.operator_key_sha256` to the pinned operator's raw public key digest.

For a second source, [compare independently replayed indexes](NCSP_INDEX_PROOFS.md#compare-independently-replayed-indexes) at the same checkpoint and retention settings. Pin both `application_logs` and `tokens_tracker` with `--expect-index` during inspection. To require both matches at import, include their approved digests in the local policy's `expected_indexes` and use [`--ncsp-policy` with the package and root pins](SYSTEM_INTEGRATION.md#ncsp-service-policy) from the first import.

Check `source.assurance` in the installed record. `matched_indexes` lists what the receiver compared against the policy. `source.indexes` alone describes the original package, including services disabled locally. If a state-validator signature is mandatory, use `root_authority=state_validator` and check `state_validator_witness=true`. The explicit `pinned_checkpoint` alternative can accept an unsigned root. Missing `assurance` leaves the policy checks unknown. Even a verified `proof` covers only contract state. It cannot establish that a receipt exists or a transfer occurred.

Compare the saved scanner cursor with `compact_through` (inclusive) and `application_logs.verified_from` (first checked height at import). A missing record or range gives no coverage guarantee. `tokens_tracker.transfers=true` indicates that transfer indexing was enabled. Verify receipts and transfers at the actual cursor before resuming. Neither a matching tip nor the imported counts prove that the range is still readable.

If the gateway also restored StateReads, [`snapshot_history.state_reads.coverage`](admin-console.md#ncsp-import-history) describes recorded storage reads. Its `continuous_from` is independent of the first verified receipt and must not advance a deposit cursor.

### Recover after interrupted indexing

For a fresh ledger, choose empty directories for both indexes. The exchange and archive roles check these paths before writing genesis, which could otherwise overwrite an existing log cursor.

If the ledger contains only the canonical genesis block, these roles can recover missing indexes on startup. The node executes genesis on an empty in-memory snapshot and writes only the empty indexes. It keeps the actual ledger and matching indexes intact. Each index commits independently, so a restart can complete an interrupted recovery. A nonempty store without a cursor at height 0 requires operator review. Don't use such a directory as a new index.

Above genesis, `--role exchange` and `--role archive` check both indexes before normal sync and live service. The log cursor must match the tip height and hash, tip receipts must be readable and TokensTracker must be at the same height. Older logs without a cursor can start with a warning if all tip receipts are readable. Readiness still requires the log service to report a current height. A zero-tail import without a matching cutoff marker needs recovery if its tip receipts are absent.

TokensTracker stores the network and block hash alongside its height at the final successful index commit, including a verified NCSP cutoff with no tail. Both roles reject conflicting or damaged records, including a stale binding left by a downgrade. A legacy height-only cursor can start with a warning. Startup leaves it unchanged. Subsequent commits identify the new tip only. Verify older balances and history separately after restoring a backup.

When TokensTracker advances with a standard or transfer history disabled, it records which indexes it skipped. It also records a gap if the next indexed range starts above the previous cursor plus one. When a node opens a new, empty index and the first fully indexed block is 3, the skipped range ends at 2. The same inference cannot be made for a nonempty legacy store without a cursor or a batch with an unknown start.

On restart, `exchange` and `archive` reject known gaps in the indexes the profile requests, even if a later block brought the shared cursor up to date. For example, a node that indexed only NEP-11 cannot resume as an exchange requiring NEP-17 balances. Restore matching stores or replay into fresh storage. The legacy `--rpc-exchange` preset alone skips this role check.

The history check applies to the configured `retention_blocks` window. At height 8 a window of 3 covers blocks 6 through 8. Enlarging it can expose an older gap. A zero or unset window includes every recorded gap. A skipped balance update remains relevant regardless of retention.

At a compact NCSP cutoff only disabled balance standards are recorded as gaps. History tracking starts with the executed tail. Older stores may lack these records, so successful startup cannot establish historical coverage.

If a balance or transfer write fails, the affected tracker discards its pending batch and the shared checkpoint stays at the last complete block. Other token standards can already have written rows. A serial `.acc` import reports a failed final index commit even if the ledger advanced. Check the stored tips before restarting or using any balances.

If the very first batch leaves rows in a previously empty index without a checkpoint, the node remembers that the index started empty. For example, if one standard commits at height 3 and the other fails, restarting as an ordinary node and continuing at 4 records a gap through 3. Switching roles cannot recover the missing prefix. Restore a matching backup or replay from genesis into fresh storage.

If the ledger commits a block whose logs failed to save, later receipts can remain readable while the log cursor stays behind. ApplicationLogs records the missed height with the next successful write or shutdown flush. The exchange and archive startup checks reject that gap. Keep the replica out of rotation until the affected range has been restored and verified.

1. Drain the affected replica. Preserve the scanner cursor and the original stores. Check the network, absolute plugin paths and file permissions.
2. [Restore matching stores](./DEPLOYMENT.md#restore-from-backup) or replay into fresh storage with both indexes enabled. Resuming an `.acc` on the existing ledger skips committed blocks. For NCSP, choose a v3 replay tail or retained v4 indexes covering the required range.
3. Verify the restored heights, block hashes and receipts from the saved cursor through the tip before resuming deposits.

For an offline backup, stop the node and use the same working directory, network, role, profile, `--storage` override (if any) and `NEO_PLUGINS_DIR` as the service. The exchange role still validates RPC credentials. If systemd provided the password, use a protected source file that remains readable after the service stops. Adjust the password path below and choose a new backup directory.

```bash
neo-node --network mainnet \
  --config /etc/neo-node/exchange.toml \
  --role exchange \
  --rpc-user exchange-custody \
  --rpc-pass-file /etc/neo-node/credentials/neo_rpc_pass \
  --backup-dir /var/backups/neo-node/exchange-mainnet-001
```

The command requires an initialized ledger for that network. It exits before writing genesis or attempting any index recovery. Run log rewrites and `NEO_EXIT_AFTER_GENESIS` separately.

For online backups use `POST /api/backup/start` on an authenticated `--web` instance. It captures each store separately. Confirm the restored tips agree before using either kind of backup. Never copy an open MDBX directory directly.

### Bounded Disk Growth for Long-Running Custody Nodes

| Component | Recommended Setting | Effect |
|---|---|---|
| `[storage]` | `backend = "mdbx"` (optional `NEO_MDBX_TIERING=cold_ledger_only` + `NEO_PRUNE_KEEP_BLOCKS=2102400`) | Keeps mutable state fast in MDBX while pruning ancient cold block segments |
| `[state_service]` | `enabled = true`, `full_state = false` | Keeps current state. `auto_verify` is disabled for the exchange role. Check `state_root_validated` separately for each required height. |
| `[application_logs]` | `enabled = true`, optional `retention_blocks = 1000000` | Limits retained logs in blocks. Size this window for the expected block interval and longest scanner outage. |
| `[tokens_tracker]` | `enabled = true`, `track_history = true`, `enabled_trackers = ["NEP-11", "NEP-17"]`, optional `retention_blocks = 1000000` and `max_transfers_per_account = 1000` | Limits transfer history independently of indexed balances. The account cap applies per standard and direction. It can shorten the block window for a busy account. |

---

## 7. Monitor both exchange gateways

A Prometheus process on the host can scrape `http://127.0.0.1:9090/metrics` for A and `http://127.0.0.1:9091/metrics` for B. For a containerized scraper, use the [optional Compose file](../deployment/exchange/compose.monitoring.yml) below. The separate single-node monitoring stack in the source checkout (`monitoring/docker-compose.yml`) uses host port 9091 for Prometheus. Its host-gateway target cannot reach a Linux listener bound only to host loopback.

The optional file adds Prometheus on `127.0.0.1:9092` and Grafana on `127.0.0.1:3000`. Prometheus scrapes `neo-exchange-a:9090` and `neo-exchange-b:9090` over the existing Compose bridge every 15 seconds. Grafana connects to Prometheus on a separate bridge. Only the two existing P2P ports are published beyond host loopback. Neither monitoring service mounts the RPC password or TLS keys.

### Prepare the files

Use the extracted release bundle or a source checkout that contains both `deployment/exchange` and `monitoring/grafana`. Keep their relative paths intact. Run the commands in Bash from `deployment/exchange`. For a **new** pair, prepare `.env`, the RPC password and both TLS identities as described in [Run the two gateways in Compose](#run-the-two-gateways-in-compose). Review the network, image and bootstrap choices before starting. For an **existing** pair, keep the same project name, overrides, volumes and credentials.

The supplied node image runs as UID 10001. Both nodes mount `secrets/rpc_pass` read-only at `/run/secrets/rpc_pass`. Grafana runs as UID 472 and uses a different file to initialize its `admin` account on the first start of its data volume. On Linux with an ordinary rootful Docker daemon, create that file once using a password from your password manager.

```bash
(
  set -eC
  umask 077
  IFS= read -rs -p 'Grafana admin password ' password
  printf '\n'
  test -n "$password"
  printf '%s' "$password" > secrets/grafana_admin_password
  sudo chown 472:0 secrets/grafana_admin_password
)
sudo stat -c '%n %u:%g %a' secrets/rpc_pass secrets/grafana_admin_password
```

Expect `10001:10001 600` and `472:0 600` respectively. Adjust ownership for user namespace mappings if necessary. Keep both files out of `.env`. Changing the file after initialization does not rotate the password stored by Grafana.

### Start and verify

Keep the base file first so relative mounts resolve correctly. If you already use a project name or other override files, include those same options in the function. Check that the two additional host ports are free.

```bash
exchange_stack() {
  # For gateways already using compose.agent.yml, retain -f compose.agent.yml too.
  docker compose -f docker-compose.yml -f compose.monitoring.yml "$@"
}
exchange_stack config -q
exchange_stack up -d
```

For running gateways, use `exchange_stack up -d --no-deps prometheus grafana` in place of the last command to start only the two monitoring services. Once the containers are running, allow two scrape intervals and check the targets, rules and individual readiness responses.

```bash
exchange_stack ps
exchange_stack exec -T prometheus promtool check config /etc/prometheus/prometheus.yml
curl -fsSG http://127.0.0.1:9092/api/v1/query --data-urlencode 'query=up{job="neo-node"}'
curl -fsS 'http://127.0.0.1:9092/api/v1/rules?type=alert'
curl -fsS http://127.0.0.1:3000/api/health
curl -isS http://127.0.0.1:9090/readyz
curl -isS http://127.0.0.1:9091/readyz
```

Expect `neo-exchange-a:9090` and `neo-exchange-b:9090` as separate `instance` values with a sample of `1`, and the 12 rules in `neo-exchange-custody`. Compare **Metrics reachable** with **Exchange role and sample freshness** in Grafana. `NeoExchangeRoleUnavailable` reports a reachable gateway with no positive exchange role check for two minutes, including an unexpected role or missing metric. Run the [offline rule checks](../deployment/exchange/monitoring/README.md) when changing thresholds. The standalone `scripts/verify-monitoring.sh` expects a different rule set and an Alertmanager. A successful scrape only proves that the metrics endpoint answered. During initial sync or an indexing failure, either gateway may still return HTTP 503. Route traffic only to members returning HTTP 200 from `/readyz`.

In [Grafana](http://127.0.0.1:3000), open **Neo N3 → Neo Exchange Gateways** to compare heights, peer counts, index lag, index errors and pending local transactions by instance. Both nodes follow the same chain. Summing their block rates would count the same work twice.

The [exchange rules](../deployment/exchange/monitoring/alerts.yml) also cover failed scrapes, state-root lag, RPC access failures and rejected transactions. The sample thresholds are independent of readiness. A missing metric leaves its rule without input. For example, the state-root check needs both a local and a validated root index. Review thresholds and metric availability against the [metrics catalog](METRICS.md).

Prometheus shows pending and firing alerts [locally](http://127.0.0.1:9092/alerts). The example sends no notifications. Configure an Alertmanager and your own receiver before relying on paging.

---

## 8. Operational Responsibilities

| Control | Operator responsibility | What the node provides |
| --- | --- | --- |
| **High availability** | Isolate failures and route only to ready replicas | The Compose example runs two services on one host with separate volumes. Arrange separate failure domains and an external load balancer for host-level failover. Use `/readyz` with peer and block-age thresholds. |
| **Deposit processing** | Require a successful execution and a matching transfer before crediting an account | The block and range scanners read receipts from ApplicationLogs. TokensTracker provides separate balance and transfer history queries. |
| **Asset verification** | Identify deposits from approved contracts | `verified_only=true` checks native NEO and GAS hashes or the current manifest's token standard. Apply `asset` to restrict the contract hashes. A manifest declaration alone cannot establish that the transfer represents an accepted asset. |
| **Reserve reconciliation** | Compare account balances at one block and verify asset coverage | `POST /api/v1/reconcile/balances` pins separate chain and tracker snapshots for up to 200 accounts. Verify their height, binding and source before summing balances. |
| **Audit records** | Export and retain RPC and withdrawal decisions | Structured `neo::rpc::security` and `neo::rpc::tx_audit` logs and Prometheus counters support monitoring. Arrange immutable log retention outside the node. |
| **Offline withdrawal signing** | Sign outside the node and confirm the resulting execution | `GET /api/v1/fees`, `POST /api/v1/transactions/validate`, periodic rebroadcast of eligible withdrawals and `GET /api/v1/transactions/{hash}/status` |

---

## 9. Pre-Production Checklist

- [ ] `--show-role` reports `exchange`, both custody indexes, the expected storage path and `sendrawtransaction` enabled. No node-side wallet or signing service is configured.
- [ ] `--check-config` exits `0` with the exact service flags and credentials from section 2.
- [ ] `allowed_ips` restricts RPC to internal scanner/custody CIDRs; verify an unlisted IP receives HTTP `403`.
- [ ] Clients verify the server's TLS certificate and name. Where mTLS is required, configure `trusted_authorities` and verify that the handshake requires a trusted client certificate.
- [ ] RPC credentials loaded via `--rpc-pass-file` or systemd `LoadCredential` (`0600` permissions, never in shell history or Compose env).
- [ ] Internal load balancer routes exclusively to nodes returning HTTP `200` on `/healthz` with `--health-max-header-lag 30 --health-min-peers 3 --health-max-block-age-secs 120`.
- [ ] Reconciliation checks `height_consistent`, `tracker_binding_verified` and every account's `balances_complete`. Record the `ncsp_balance_seed` value when present. Confirm coverage for each listed asset after a restore or an NCSP import.
- [ ] The deposit scanner uses `/api/v1/blocks/{id}/transfers?asset=<LISTED_HASHES>&verified_only=true`, checks successful execution and any required state-root witness, and deduplicates on `(network, blockhash, txid, execution_index, notification_index)`.
- [ ] Withdrawal worker dry-runs via `POST /api/v1/transactions/validate`, logs `neo::rpc::tx_audit` and `neo::rpc::security` to SIEM/WORM storage, polls `/api/v1/transactions/{hash}/status`, and verifies `vmstate == "HALT"` on confirmation.
- [ ] Both `neo-exchange-a` and `neo-exchange-b` run on independent volumes with scheduled `neo-node --backup-dir` / online MDBX backups.

To exercise the gateway locally, run the following tests from the repository root. They create isolated private chains with temporary keys and credentials. They cover authenticated relay, dry-run isolation, successful and reverted transfers, receipt and balance reconciliation after restart, and a pending withdrawal while the sole validator is disconnected.

```bash
cargo test --locked -p neo-node --features admin,ai-diagnostics \
  --test devnet_smoke -- --ignored --test-threads=1 exchange::
```
