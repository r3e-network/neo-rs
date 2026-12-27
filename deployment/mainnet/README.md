# Neo-RS Mainnet Deployment - Quick Reference

## Build Command
```bash
# Linux (recommended)
cargo build --release --locked --features full,ai-first,tee --package neo-node

# Windows (use MSVC toolchain)
cargo build --release --locked --features full,ai-first,tee,windows-tpm --package neo-node --target x86_64-pc-windows-msvc
```

## Docker Compose

Run Compose from `deployment/mainnet`. Copy `.env.example` to `.env` if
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
1. Build release binary (`cargo build --release --locked --features full,ai-first,tee --package neo-node`)
2. Run `./scripts/install.sh` (requires root)
3. Configure credentials in `/opt/neo-node/config/config.toml`
4. Fast-sync bootstrap happens automatically on an empty MainNet storage directory (signed NCSP v2), or pass `--fast-sync`
5. Start service: `systemctl start neo-node`
6. Verify: `./scripts/healthcheck.sh`

## Configuration Highlights
- **RPC**: localhost:10332 (authentication required)
- **P2P**: 0.0.0.0:10333
- **Metrics**: `http://127.0.0.1:9090/metrics` (`[telemetry.metrics]`)
- **Health**: `http://127.0.0.1:8080/live` (liveness), `/healthz` (readiness; `--health-port 8080` in the service unit)
- **Data**: /opt/neo-node/data/mainnet
- **Logs**: /opt/neo-node/logs/

## Security Checklist
- [x] RPC bound to localhost only
- [x] Authentication enabled (set credentials!)
- [x] Rate limiting: 100 req/s
- [x] Wallet methods disabled
- [x] Debug symbols stripped
- [x] Liveness (`/livez`) and readiness (`/healthz`) probes on loopback port 8080
- [ ] Configure firewall (allow 10333, block 10332 externally)
- [ ] Set file permissions (700 for data, 600 for config)
- [ ] Run as non-root user (neo:neo)
- [ ] Enable systemd hardening

## Monitoring
- **Node metrics**: `http://127.0.0.1:9090/metrics` (loopback only)
- [Docker Compose](#docker-compose) provisions Prometheus and Grafana with `monitoring/neo-node-dashboard.json` and `monitoring/alerts.yml`.
- **Native deployment**: point a Prometheus at `127.0.0.1:9090`, or use the stack in `monitoring/` at the repository root (see `docs/MONITORING.md`).
- **Health Check**: `./scripts/healthcheck.sh`
- **Logs**: `journalctl -u neo-node -f`

Enable the [management console](../../docs/admin-console.md) with `--web`, the
read-only browser with `--explorer`, or the [MCP endpoint](../../docs/AGENT_GUIDE.md)
with `--agent --agent-token-file PATH`. Each starts independently. Use separate
Web and Agent credentials. With this package's systemd unit, put the shared
access policy in a private writable location such as
`--admin-policy-file /opt/neo-node/data/admin.json`.

## Maintenance

- **Offline backups** with `./scripts/backup.sh` take one consistent MDBX snapshot per store plus the config and keep seven days by default. The script stops the service for the copy and restarts it if previously active.
- **Online backups** require `--web`, bearer access and a permitted, writable destination. Run the script from this repository checkout with `BACKUP_MODE=online` and `NEO_ADMIN_TOKEN_FILE` pointing to the Web login token. `NEO_ADMIN_PORT` defaults to `49340`. Use offline backup if MFA blocks automation. See [backup paths and verification](../../docs/DEPLOYMENT.md#backuprestore).
- **Restore**: stop the service, `sudo -u neo <repo>/scripts/restore-backup.sh /opt/neo-node/backups/<backup>/data`, start the service
- **Test updates** in staging, stop the node, replace the binary or container image, restart and verify readiness. The installed systemd unit protects the binary directory. Keep `--autoupgrade` off for that unit and for container deployments. See the [upgrade guide](../../docs/UPGRADE_GUIDE.md).
- **Migration from C#**: `./scripts/migration/migrate_from_csharp.sh`

## System Requirements
**Minimum**: 4 CPU cores, 16GB RAM, 500GB SSD
**Recommended**: 16+ CPU cores, 64GB RAM, 2TB NVMe SSD, 1Gbps network

## Toolchain Note
Use the MSVC C/C++ toolchain on Windows or GCC/Clang on Linux (`rust-toolchain.toml` pins Rust `1.100.0`).

## Support
- Repository: https://github.com/r3e-network/neo-rs
- Documentation: https://docs.rs/neo-rs
- Neo Network: https://neo.org
