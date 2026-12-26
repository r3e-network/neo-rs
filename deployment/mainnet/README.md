# Neo-RS Mainnet Deployment - Quick Reference

## Build Command
```bash
# Linux (recommended)
cargo build --release --locked --features full,ai-first,tee --package neo-node

# Windows (use MSVC toolchain)
cargo build --release --locked --features full,ai-first,tee,windows-tpm --package neo-node --target x86_64-pc-windows-msvc
```

## Deployment Steps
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
- **Docker deployment**: `docker compose up -d` starts Prometheus (`127.0.0.1:9091`), Alertmanager (`127.0.0.1:9093`) and Grafana (`127.0.0.1:3000`) with `monitoring/neo-node-dashboard.json` and `monitoring/alerts.yml` provisioned. Set `GRAFANA_ADMIN_PASSWORD` in `.env` first.
- **Native deployment**: point a Prometheus at `127.0.0.1:9090`, or use the stack in `monitoring/` at the repository root (see `docs/MONITORING.md`).
- **Health Check**: `./scripts/healthcheck.sh`
- **Logs**: `journalctl -u neo-node -f`

## Maintenance
- **Backup**: `./scripts/backup.sh` (one consistent MDBX snapshot per store plus the config, keeps 7 days; stops the service for the copy unless `BACKUP_MODE=online` is combined with `NEO_ADMIN_PORT` and `NEO_ADMIN_TOKEN`)
- **Restore**: stop the service, `sudo -u neo <repo>/scripts/restore-backup.sh /opt/neo-node/backups/<backup>/data`, start the service
- **Update**: Test in staging, stop node, replace binary, restart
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
