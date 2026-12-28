# Neo-RS MainNet deployment

Choose one path below. This directory is part of the source checkout.
The [native release archive](../../README.native.md) also supports
[service management](../../docs/SYSTEM_INTEGRATION.md) without this installer.
Review [data and port assignments](DEPLOYMENT_MANIFEST.md) before upgrading.

## Docker Compose

Run Compose from `deployment/mainnet` in a matching checkout.
Copy `.env.example` to `.env` if
needed and set `GRAFANA_ADMIN_PASSWORD` and `NEO_RPC_USER`. When upgrading,
move the RPC password out of `NEO_RPC_PASS` and remove that entry from
`.env`. The container now reads the password from a file.

Provide two existing files **outside the checkout** on the Docker host.
The defaults below can be changed in `.env`. Give both files to UID/GID
`10001:10001` with mode `0600` for this Linux image. Compose mounts them
read-only and refuses missing paths.

| Host path setting | Default | Contents |
| --- | --- | --- |
| `NEO_RPC_PASS_HOST_PATH` | `/etc/neo/rpc.password` | A nonempty RPC password on one line |
| `NEO_RPC_TLS_HOST_PATH` | `/etc/neo/rpc.pem` | Server certificate chain and matching unencrypted private key in one PEM file |

The container listens on all interfaces, so RPC requires TLS and Basic
authentication. The host publishes it at `https://127.0.0.1:10332`.
Use a certificate with IP subject alternative name `127.0.0.1` and trust
its issuer in the client. The [host RPC example](../../docs/DEPLOYMENT.md#authenticated-rpc-from-the-host)
shows a verified request. Substitute port `10332` and your RPC username.

```bash
docker compose config --quiet
docker compose up -d --build
docker compose ps
curl -fsS http://127.0.0.1:9090/live
curl -sS http://127.0.0.1:9090/healthz
```

The image runs under `/opt/neo-node`. The named data volume mounts at
`/opt/neo-node/data`. Compose uses port `9090` for liveness, readiness
and metrics. A readiness response of HTTP 503 can be normal during sync.
Prometheus scrapes `neo-node:9090/metrics` and lists alerts at
`http://127.0.0.1:9091/alerts`. Grafana is at `http://127.0.0.1:3000`.

## Native deployment steps

For a fresh Linux systemd installation, [prepare `bin/neo-node`](BUILD_NOTES.md)
and verify its release before running the installer as root. The script
checks the executable with `--version`. It requires an absent or empty
`/opt/neo-node` directory and refuses a symlink, an existing
`neo-node.service` or a local drop-in directory. Use the
[upgrade guide](../../docs/UPGRADE_GUIDE.md) for an existing deployment.
If an installation was interrupted, inspect its files before continuing.

Use a dedicated `neo` group. The installer creates a system account when
needed. A pre-existing `neo` account must be a non-root member of that
group. From this directory or the private Linux bundle, review and run
`sudo bash scripts/install.sh`. It enables `neo-node.service` at boot and can
open TCP 10333 via UFW or firewalld. It leaves startup to the operator.

Root owns the installation directory, `bin/` and the executable. The
service can write to `data/`, `logs/` and `backups/` (mode 0700). Root owns
the profile, with read access for the `neo` group. Keep the directory at
0750 and the file at 0640 when editing it.

Review `/opt/neo-node/config/config.toml` before starting or rebooting.
The source example enables loopback RPC on 10332 without credentials.
For Basic auth supply both `rpc_user` and `rpc_pass` under `[rpc]` in the
private profile, or configure a [credential file](../../docs/RPC_HARDENING.md).
Keep the same credentials available for maintenance. Review the
[operator checklist](docs/SECURITY_CHECKLIST.md).

Choose the [bootstrap source](../../docs/fast-sync.md#choose-a-source) before
first startup. Empty MainNet storage normally selects the signed NCSP
catalog. For history from genesis, disable automatic bootstrap and configure
the required indexes first.

```bash
(
  cd /opt/neo-node &&
  sudo -u neo ./bin/neo-node --network mainnet --config ./config/config.toml \
    --storage ./data/mainnet --health-port 8080 --check-config
) && sudo systemctl start neo-node

sudo -u neo /opt/neo-node/bin/neo-node sync-status --storage /opt/neo-node/data/mainnet
curl -fsS http://127.0.0.1:8080/live
curl -sS http://127.0.0.1:8080/readyz
```

The HTTP listener can take time to open during bootstrap. Use
`sudo journalctl -u neo-node -f` for the startup log.

## Monitoring
- [Docker Compose](#docker-compose) provisions Prometheus and Grafana with `monitoring/neo-node-dashboard.json` and `monitoring/alerts.yml`.
- For the native installation, point a local Prometheus at `127.0.0.1:8080/metrics`.
  A separate `[telemetry.metrics]` port is optional.
- Run `bash scripts/healthcheck.sh` for a diagnostic summary on the native
  host with `curl` and `jq`. Supply `RPC_USER` and `RPC_PASS` via your credential
  manager for authenticated RPC. Override `RPC_URL`, `HEALTH_URL` or
  `METRICS_URL` for custom listeners. Use the HTTP status of `/readyz`
  for automation. The diagnostic script continues after individual failures.

Enable the [management console](../../docs/admin-console.md) with `--web`, the
read-only browser with `--explorer`, or the [MCP endpoint](../../docs/AGENT_GUIDE.md)
with `--agent --agent-token-file PATH`. Each starts independently. Use separate
Web and Agent credentials. With this package's systemd unit, put the shared
access policy in a private writable location such as
`--admin-policy-file /opt/neo-node/data/admin.json`.

## Maintenance

- **Offline backups** with `sudo bash scripts/backup.sh` take one consistent MDBX snapshot per store plus the config and keep seven days by default. The script stops the service for the copy and restarts it if previously active.
- **Online backups** require `--web`, bearer access and a permitted, writable destination. Run the script from this repository checkout with `BACKUP_MODE=online` and `NEO_ADMIN_TOKEN_FILE` pointing to the Web login token. `NEO_ADMIN_PORT` defaults to `49340`. Use offline backup if MFA blocks automation. See [backup paths and verification](../../docs/DEPLOYMENT.md#backuprestore).
- Follow the [offline restore procedure](../../docs/DEPLOYMENT.md#restore-from-backup)
  from `/opt/neo-node`. Use the installed `bin/neo-node` with
  `db verify-backup` and `db restore --dry-run` on the backup's `data/` directory first.
- **Test updates** in staging, stop the node, replace the binary or container image, restart and verify readiness. The installed systemd unit protects the binary directory. Keep `--autoupgrade` off for that unit and for container deployments. See the [upgrade guide](../../docs/UPGRADE_GUIDE.md).
- For C# LevelDB, review [backup and bootstrap planning](DEPLOYMENT_MANIFEST.md#first-boot-and-migration).

## System Requirements
**Minimum**: 4 CPU cores, 16GB RAM, 500GB SSD
**Recommended**: 16+ CPU cores, 64GB RAM, 2TB NVMe SSD, 1Gbps network

## Toolchain Note
Use the MSVC C/C++ toolchain on Windows or GCC/Clang on Linux (`rust-toolchain.toml` pins Rust `1.100.0`).

## Support
- Repository: https://github.com/r3e-network/neo-rs
- [Documentation index](../../docs/README.md)
- Neo Network: https://neo.org
