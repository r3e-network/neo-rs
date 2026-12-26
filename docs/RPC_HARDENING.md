# RPC Hardening

Recommendations and a sample `RpcServer.json` for running the RPC plugin securely.

## Placement
- `RpcServer.json` lives under `Plugins/RpcServer` relative to the config directory. In Docker/Compose, set `NEO_PLUGINS_DIR` to a writable, persistent path (defaults to `/data/Plugins`).

## Recommendations
- Bind to loopback (`127.0.0.1`) and front RPC with a reverse proxy (TLS/auth/rate limits) if exposing beyond localhost.
- Disable CORS unless you have a trusted origin list; prefer an allowlist instead of `*`.
- Set strong `rpc_user`/`rpc_pass` credentials if you cannot proxy-authenticate.
- Wallet RPCs (`openwallet`, `closewallet`, `dumpprivkey`, `importprivkey`, `getnewaddress`, `listaddress`, `getwalletbalance`, `getwalletunclaimedgas`, `calculatenetworkfee`, `sendfrom`, `sendtoaddress`, `sendmany`, `canceltransaction`) are refused with HTTP 401 unless `rpc_user` (`RpcUser`) and a non-empty `rpc_pass` (`RpcPass`) are configured and the request authenticates with them. This is stricter than the C# node, which serves them unauthenticated when no credentials are set. A loopback bind, TLS or a proxy in front does not lift the requirement; a node that uses wallet RPCs must configure both settings.
- Set sensible limits: `max_concurrent_connections`, `max_request_body_size`, `max_gas_invoke`, `max_fee`, `max_iterator_result_items`, `max_stack_size`.
- Optional built-in per-IP rate limiting is available via `max_requests_per_second` and `rate_limit_burst` (disabled when set to 0). Use a reverse proxy limiter for stronger guarantees.
- When credentials are configured, every request except a CORS preflight is authenticated from its headers before the body is read or parsed; a request without valid credentials gets HTTP 401 with a null JSON-RPC id and the connection is closed. Ahead of that, each peer IP is held to a separate admission budget, `admission_requests_per_second` / `admission_burst` (HTTP 429 when exceeded). It is never drawn from the per-method budget above. Left unset it is four times `max_requests_per_second` / `rate_limit_burst` and is off when those are 0; set `admission_requests_per_second` to 0 to turn it off on its own. The peer is always the TCP peer address (forwarding headers are ignored), so behind a reverse proxy all clients share the proxy's budget.
- `neo-node` writes `RpcServer.json` from its profile, so the same four limits are set under `[rpc]` in the node TOML: `max_requests_per_second`, `rate_limit_burst`, `admission_requests_per_second`, `admission_burst`. Keys left out of the profile keep the defaults above.
- A POST body must arrive within `request_body_timeout` seconds in total (default 120) and must not stall for longer than `request_body_idle_timeout` seconds (default 30); either set to 0 is off. A connection that misses a deadline is closed without a response, which frees its `max_concurrent_connections` slot. The deadlines cover receiving the body only, never the execution of the call. The total deadline bounds how slowly a body may be sent: a maximum-size transaction (about 137 KB as a `sendrawtransaction` body) needs about 1.2 KB/s, a body at the default 5 MiB `max_request_body_size` about 44 KB/s; raise `request_body_timeout` if clients on slower links post bodies that large.
- Keep `disabled_methods` populated for any RPC methods you do not need.
- Prefer environment overrides for secrets and endpoints in containers: `NEO_RPC_USER`, `NEO_RPC_PASS`, `NEO_RPC_TLS_CERT`, `NEO_RPC_TLS_PASS`, `NEO_RPC_BIND`, `NEO_RPC_PORT`, `NEO_RPC_ALLOW_ORIGINS`, `NEO_RPC_ALLOWED_IPS`, `NEO_RPC_DISABLED_METHODS`.
- Use `--rpc-allowed-ips` / `[rpc] allowed_ips` (e.g. `["127.0.0.1", "::1", "10.20.0.0/16"]`) to enforce a fail-closed TCP peer IP/CIDR allowlist at the HTTP gate before authentication, rate limiting, or body reads (`403 Forbidden`).
- Use the CLI `--rpc-hardened` switch to force auth, disable CORS, jail off `wallet_directory = ""`, and disable wallet/key-export/send/relay methods (`openwallet`, `closewallet`, `dumpprivkey`, `importprivkey`, `getnewaddress`, `getwalletbalance`, `getwalletunclaimedgas`, `listaddress`, `sendfrom`, `sendtoaddress`, `sendmany`, `canceltransaction`, `sendrawtransaction`, `relay`, `submitblock`, `sign`, `signmsg`, `startconsensus`, `listplugins`) at startup; this will also fail if credentials are missing.
- For self-hosted exchange custody nodes with offline HSM/MPC signing, use `--rpc-exchange` (or `neo-node init --role exchange`) instead of `--rpc-hardened`: it enforces auth, disables CORS, jails off `wallet_directory = ""`, blocks node-side wallet/signing/consensus methods (`openwallet`..`signmsg`, `startconsensus`, `submitblock`), and keeps `sendrawtransaction` plus deposit/fee read RPCs enabled. See [EXCHANGE_DEPLOYMENT.md](EXCHANGE_DEPLOYMENT.md).
- Built-in TLS is supported via `ssl_cert` / `ssl_cert_password` / `trusted_authorities` (or `NEO_RPC_TLS_*`). `trusted_authorities` accepts either direct **PEM CA certificate bundle file paths** (`.pem`/`.crt`/`.cer`, works inside Docker/Kubernetes without OS root-store installation) or OS-store SHA-256 certificate thumbprints. If `trusted_authorities` is set, at least one valid client CA root must load or the server refuses to start.
- Expose only what you need: avoid `listplugins` and `openwallet` on untrusted networks; keep them disabled or restrict via proxy ACLs.
- Compatibility note: set `NEO_LISTPLUGINS_COMPAT=fixture` (and optionally `NEO_PLUGIN_VERSION=3.0.0.0`) to emulate legacy C# `listplugins` output when needed for fixture-based clients.
- Default plugin set is limited to the stable services (`rpc-server`, `mdbx-store`, `application-logs`, `tokens-tracker`). `tokens-tracker` is optional and only exposes RPC methods when enabled. `state-service` is optional and only enabled when configured (or via `--state-root`). Consensus (`dBFT`) is opt-in via `[dbft]` / `[consensus]`.
- Keep the health/metrics listener on loopback (`--health-port`/`NEO_HEALTH_PORT`, bind `127.0.0.1` by default, override with `--health-bind`/`NEO_HEALTH_BIND`). It is unauthenticated: if you proxy `/healthz` or `/metrics`, ensure the proxy stays internal.
- Consider setting `--health-max-header-lag` to fail health checks on large sync gaps.

## Invoke result limits

`invokescript` and `invokefunction` use the Neo v3.11.6 response limits in bytes. Set them in the node's `[rpc]` section or in an RPC server entry in the plugin configuration. Both snake_case and PascalCase names are accepted.

| Setting | Neo v3.11.6 default | What counts |
| --- | ---: | --- |
| `max_item_response_size` (`MaxItemResponseSize`) | 102400 | One stack item or a notification's complete `state` array |
| `max_result_stack_size` (`MaxResultStackSize`) | 2147483647 | Successfully rendered stack items |
| `max_notifications_size` (`MaxNotificationsSize`) | 2147483647 | Successfully rendered notification states |

Use unquoted integers between 0 and 2147483647 in TOML. The JSON plugin also accepts signed 32-bit integer strings. Negative JSON limits have the same effect as zero. Out-of-range values fail configuration loading.

Neo-rs caps each total independently at **2 MiB** (2,097,152 bytes), including when configured above that value. A zero limit leaves no room for the affected items. An oversized item produces `error: Max size reached.` at its original position. A later smaller item can still fit. Event names, contract hashes and JSON-RPC envelope fields fall outside these totals, so the HTTP body can be larger. Verification and diagnostic traces retain their separate `max_stack_size` protection.

## Iterator results

Neo v3.11.6 returns an `IIterator` handle for each top-level iterator that fits the invoke response limits. The handle counts as a 27-byte `InteropInterface` value. Nested iterators expose only their type. Repeated occurrences of the same iterator have different IDs and share a cursor.

Enable `session_enabled` to read values with `traverseiterator`. With sessions disabled, a top-level iterator still has an ID but there is no retained session. Clients that previously used the inline `iterator` and `truncated` fields must switch to explicit traversal.

Sessions default to disabled. Neo v3.11.6 sets the global pool to 100 sessions. Rust still limits each client to 8 by default. If you enabled sessions and relied on the previous implicit pool of 32, set `max_sessions = 32` in `[rpc]` or `"MaxSessions": 32` in the RPC server JSON. The selected network requires a positive 32-bit signed integer even when sessions are disabled.

## Sample `Plugins/RpcServer/RpcServer.json`
This example is for TestNet (magic `894710606`, port `20332`). Adjust `network`, `port`, and credentials for MainNet or your network.

```json
{
  "PluginConfiguration": {
    "Servers": [
      {
        "network": 894710606,
        "bind_address": "127.0.0.1",
        "port": 20332,
        "ssl_cert": "",
        "ssl_cert_password": "",
        "trusted_authorities": [],
        "max_concurrent_connections": 40,
        "max_requests_per_second": 0,
        "rate_limit_burst": 0,
        "admission_requests_per_second": null,
        "admission_burst": null,
        "max_request_body_size": 5242880,
        "rpc_user": "change-me",
        "rpc_pass": "change-me-strongly",
        "enable_cors": false,
        "allow_origins": [],
        "keep_alive_timeout": 60,
        "request_headers_timeout": 15,
        "request_body_timeout": 120,
        "request_body_idle_timeout": 30,
        "max_gas_invoke": 2000000000,
        "max_fee": 10000000,
        "max_iterator_result_items": 100,
        "max_stack_size": 65535,
        "max_item_response_size": 102400,
        "max_result_stack_size": 2147483647,
        "max_notifications_size": 2147483647,
        "disabled_methods": ["openwallet", "listplugins"],
        "session_enabled": false,
        "max_sessions": 100,
        "session_expiration_time": 60,
        "find_storage_page_size": 50
      }
    ],
    "UnhandledExceptionPolicy": "Ignore"
  }
}
```

You can copy `config/Plugins/RpcServer/RpcServer.json.example` into your plugin directory and adjust it for your environment.

The admission budget and the body deadlines are shown at their defaults; leaving a key out has the same effect:
- `admission_requests_per_second`: `null` derives the budget, four times `max_requests_per_second`, which leaves it off while that is 0 as in the sample. `0` turns it off whatever the per-method limit is; any other value is the number of requests admitted per peer IP per second.
- `admission_burst`: `null` or `0` uses `admission_requests_per_second` when that is set, otherwise four times the per-method burst (`rate_limit_burst`, or `max_requests_per_second` when that is 0).
- `request_body_timeout`: 120 seconds for the whole body; `0` removes the deadline.
- `request_body_idle_timeout`: 30 seconds without receiving any data; `0` removes the deadline.

## Reverse proxy (outline)
- Terminate TLS and perform auth/rate-limiting at the proxy (Nginx/Caddy/Envoy).
- Allow only the needed RPC methods/paths, and optionally IP-restrict.
- Ensure the proxy forwards to the bind address/port configured above (`127.0.0.1:20332` in the sample).
