# RPC Hardening

Configure `neo-node` in the TOML profile under `[rpc]` or with CLI options.
The node builds the RPC plugin configuration in memory. The JSON example below
is for applications that load the plugin configuration directly.

## Listener and TLS

The default loopback listener can use HTTP. A non-loopback `neo-node`
listener requires Basic authentication, a positive request rate limit and
TLS. This includes `0.0.0.0` or `[::]` inside a container, even with host
publication on loopback. A reverse proxy that terminates TLS can use HTTP to
reach a node bound to loopback in the same network namespace.

Use `--rpc-user` and `--rpc-pass-file`. The `rpc` and `exchange` roles
require both credentials even on loopback. Set `--rpc-tls-cert`,
`NEO_RPC_TLS_CERT` or `[rpc] tls_cert_file` to a PEM file containing the
server certificate chain and its matching unencrypted private key. In a
plugin JSON entry, the equivalent path is `ssl_cert` or `SslCert`. Keep
the files private to the service account. For Docker, see
[authenticated RPC from the host](DEPLOYMENT.md#authenticated-rpc-from-the-host).

- RPC TLS accepts PEM only. Leave `NEO_RPC_TLS_PASS`, `tls_cert_password`,
  the CLI certificate password options and the systemd credential
  `neo_rpc_tls_cert_password` unset. A nonempty certificate password
  causes TLS loading to fail.
- Set `trusted_authorities` for client certificate authentication in addition
  to Basic authentication. Supply client CA PEM paths or SHA-256 thumbprints
  from the OS certificate store. The node must read each specified bundle
  and load at least one trusted certificate. A CA list alone leaves TLS off.
- With RPC enabled, run `--check-config` as the service account to load the
  configured TLS files without binding a port. `--check-all` also checks the
  storage directory without opening the database. Web profile validation
  checks for a configured certificate path on a non-loopback listener
  without reading the private key. Check server identity and trust from the
  client after startup.

## Recommendations
- Bind to loopback (`127.0.0.1`) and front RPC with a reverse proxy (TLS/auth/rate limits) if exposing beyond localhost.
- Disable CORS unless you have a trusted origin list. Authenticated RPC requires explicit origins if CORS is enabled.
- Configure a nonblank username and password together. Both enable Basic authentication even with `auth_enabled = false`. With `auth_enabled = true`, omitting either credential fails startup.
- Wallet operations such as `openwallet`, `listaddress`, `sign` and `sendtoaddress` require configured RPC credentials and an authenticated request, including behind a proxy. The stateless `calculatenetworkfee` and `verifymsg` methods have no extra wallet authentication requirement. They still use the listener's authentication and method policy.
- Use `max_connections` in the node's TOML and `max_concurrent_connections` in the plugin JSON. Review `max_request_body_size`, `max_gas_invoke`, `max_fee`, `max_iterator_result_items` and `max_stack_size`.
- The per-IP method limiter defaults to 100 requests per second with a burst of 200 before role overrides. A zero `rate_limit_burst` falls back to `max_requests_per_second`. A zero `max_requests_per_second` disables this limiter and is refused on non-loopback node listeners.
- When credentials are configured, every request except a CORS preflight is authenticated from its headers before the body is read or parsed; a request without valid credentials gets HTTP 401 with a null JSON-RPC id and the connection is closed. Ahead of that, each peer IP is held to a separate admission budget, `admission_requests_per_second` / `admission_burst` (HTTP 429 when exceeded). It is never drawn from the per-method budget above. Left unset it is four times `max_requests_per_second` / `rate_limit_burst` and is off when those are 0; set `admission_requests_per_second` to 0 to turn it off on its own. The peer is always the TCP peer address (forwarding headers are ignored), so behind a reverse proxy all clients share the proxy's budget.
- The TOML `[rpc]` section accepts `max_requests_per_second`, `rate_limit_burst`, `admission_requests_per_second` and `admission_burst`. Omitted keys keep the profile defaults.
- A POST body must arrive within 120 seconds in total with no stall over 30 seconds. These deadlines apply only to receiving the body. The connection closes without a response on timeout. Direct plugin integrations may adjust `request_body_timeout` and `request_body_idle_timeout` in JSON, in seconds. Zero disables the corresponding deadline. The node's TOML `[rpc]` section does not accept those two keys.
- Keep `disabled_methods` populated for any RPC methods you do not need.
- Containers can use `NEO_RPC_USER`, `NEO_RPC_TLS_CERT`, `NEO_RPC_BIND`, `NEO_RPC_PORT`, `NEO_RPC_ALLOW_ORIGINS`, `NEO_RPC_ALLOWED_IPS` and `NEO_RPC_DISABLED_METHODS`. Mount the RPC password and server PEM as read-only files.
- Use `--rpc-allowed-ips` / `[rpc] allowed_ips` (e.g. `["127.0.0.1", "::1", "10.20.0.0/16"]`) to enforce a fail-closed TCP peer IP/CIDR allowlist at the HTTP gate before authentication, rate limiting, or body reads (`403 Forbidden`).
- Use the CLI `--rpc-hardened` switch to force auth, disable CORS, jail off `wallet_directory = ""`, and disable wallet/key-export/send/relay methods (`openwallet`, `closewallet`, `dumpprivkey`, `importprivkey`, `getnewaddress`, `getwalletbalance`, `getwalletunclaimedgas`, `listaddress`, `sendfrom`, `sendtoaddress`, `sendmany`, `canceltransaction`, `sendrawtransaction`, `relay`, `submitblock`, `sign`, `signmsg`, `startconsensus`, `listplugins`) at startup; this will also fail if credentials are missing.
- Use `--role exchange` for an authenticated gateway with deposit indexes, role readiness checks and relay of externally signed withdrawals. `neo-node init --role exchange` generates a profile to load via `--config`. The standalone `--rpc-exchange` preset only applies the RPC restrictions. It leaves `sendrawtransaction` off its disabled list. The exchange role requires this method to remain available. Both conflict with `--rpc-hardened`. See [Exchange deployment](EXCHANGE_DEPLOYMENT.md).
- Expose only what you need: avoid `listplugins` and `openwallet` on untrusted networks; keep them disabled or restrict via proxy ACLs.
- Compatibility note: set `NEO_LISTPLUGINS_COMPAT=fixture` (and optionally `NEO_PLUGIN_VERSION=3.0.0.0`) to emulate legacy C# `listplugins` output when needed for fixture-based clients.
- Built-in MainNet and TestNet profiles enable the latest-state service. ApplicationLogs, TokensTracker and dBFT depend on the [role and active configuration](NODE_ROLES.md). Check the effective role with `--show-role`.
- Keep health and metrics on loopback. An explicit `--health-port` makes the probe mandatory. A separate profile metrics listener is optional. These routes do not use RPC authentication. Route only to nodes whose health listener returns HTTP 200 from `/readyz`.
- The independent [Agent](AGENT_GUIDE.md) listens only with `--agent` and its own token file. Enabling `[rpc] enable_mcp = true` exposes the separate RPC MCP route on the RPC listener in builds with `mcp`.

## Invoke result limits

`invokescript` and `invokefunction` use the Neo v3.11.6 response limits in bytes. Set them in the node's `[rpc]` section or in an RPC server entry in the plugin configuration. Both snake_case and PascalCase names are accepted.

| Setting | Neo v3.11.6 default | What counts |
| --- | ---: | --- |
| `max_item_response_size` (`MaxItemResponseSize`) | 102400 | One stack item or a notification's complete `state` array |
| `max_result_stack_size` (`MaxResultStackSize`) | 2147483647 | Successfully rendered stack items |
| `max_notifications_size` (`MaxNotificationsSize`) | 2147483647 | Successfully rendered notification states |

Use unquoted integers between 0 and 2147483647 in TOML. The JSON plugin also accepts signed 32-bit integer strings. Negative JSON limits have the same effect as zero. Out-of-range values fail configuration loading.

Neo-rs caps each total independently at **2 MiB** (2,097,152 bytes), including when configured above that value. A zero limit leaves no room for the affected items. An oversized item produces `error: Max size reached.` at its original position. A later smaller item can still fit. Event names, contract hashes and JSON-RPC envelope fields fall outside these totals, so the HTTP body can be larger. Verification and diagnostic traces retain their separate `max_stack_size` protection.

## Diagnostic call trees

Neo-rs can capture up to 16,384 diagnostic nodes. The JSON views `diagnostics.traces` and `diagnostics.invokedcontracts` show at most 24 frames along any branch, counting the root. Each frame adds an object and a child array. This leaves space for nested VM arguments and the response envelope in clients that accept 128 levels of JSON nesting. This is a local display limit and leaves execution, VM fees and consensus unchanged.

A view with omitted descendants sets `truncated: true` on the root and on the last visible node of each shortened branch. Other branches remain visible. A root marker can also indicate that the capture budget was reached. Check both views before using the output as a complete call history. The contract view omits syscall nodes by design.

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

For a direct plugin integration, adapt `config/Plugins/RpcServer/RpcServer.json.example` to your loader and replace the credentials before use.

The admission budget and the body deadlines are shown at their defaults; leaving a key out has the same effect:
- `admission_requests_per_second`: `null` derives the budget, four times `max_requests_per_second`, which leaves it off while that is 0 as in the sample. `0` turns it off whatever the per-method limit is; any other value is the number of requests admitted per peer IP per second.
- `admission_burst`: `null` or `0` uses `admission_requests_per_second` when that is set, otherwise four times the per-method burst (`rate_limit_burst`, or `max_requests_per_second` when that is 0).
- `request_body_timeout`: 120 seconds for the whole body; `0` removes the deadline.
- `request_body_idle_timeout`: 30 seconds without receiving any data; `0` removes the deadline.

## Reverse proxy (outline)
- Terminate TLS and perform auth/rate-limiting at the proxy (Nginx/Caddy/Envoy).
- Allow only the needed RPC methods/paths, and optionally IP-restrict.
- Ensure the proxy forwards to the bind address/port configured above (`127.0.0.1:20332` in the sample).
