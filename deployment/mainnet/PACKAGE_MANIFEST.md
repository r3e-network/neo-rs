# Neo-RS Mainnet Deployment Package - Package Manifest

## Package Overview
- **Package Name**: neo-rs-mainnet (tracks the workspace version, see `Cargo.toml`)
- **Target Network**: Neo N3 Mainnet
- **Build Profile**: production
- **Features**: `full` (selected by `cargo build --features full`)
- **Created**: 2025-01-01
- **Status**: Ready for deployment (binary build required)

## Package Structure

```
deployment/mainnet/
├── DEPLOYMENT_MANIFEST.md      # Complete deployment documentation
├── PACKAGE_MANIFEST.md         # This file: package contents and workflow
├── README.md                   # Quick reference guide
├── BUILD_NOTES.md             # Build instructions and known issues
├── Dockerfile                  # Docker containerization
├── docker-compose.yml         # Complete stack deployment (node, Prometheus, Alertmanager, Grafana)
├── .env.example               # Compose variables (Grafana admin password)
│
├── bin/                       # Binary artifacts (to be populated)
│   └── neo-node               # Production binary (requires build)
│
├── config/                    # Configuration files
│   ├── mainnet.toml          # Standard mainnet config
│   ├── mainnet-docker.toml    # Config used by docker-compose.yml
│   └── mainnet-production.toml # Hardened production config
│
├── scripts/                   # Deployment and maintenance scripts
│   ├── install.sh            # Automated installation script
│   ├── healthcheck.sh        # Node health monitoring
│   ├── backup.sh             # Backup automation
│   └── migration/
│       └── migrate_from_csharp.sh  # C# to Rust migration
│
├── monitoring/                # Observability stack
│   ├── prometheus.yml        # Prometheus configuration
│   ├── alerts.yml            # Alert rules
│   ├── neo-node-dashboard.json  # Grafana dashboard
│   └── grafana/              # Grafana provisioning (datasource, dashboard provider)
│
└── docs/                      # Additional documentation
    └── SECURITY_CHECKLIST.md  # Security hardening guide
```

## File Inventory

### Documentation (5 files)
1. `DEPLOYMENT_MANIFEST.md` - Comprehensive deployment guide
2. `PACKAGE_MANIFEST.md` - This file
3. `README.md` - Quick reference and commands
4. `BUILD_NOTES.md` - Build instructions and troubleshooting
5. `docs/SECURITY_CHECKLIST.md` - Security hardening checklist

### Configuration (3 files)
1. `config/mainnet.toml` - Standard mainnet configuration
2. `config/mainnet-docker.toml` - Configuration of the compose `neo-node` service
3. `config/mainnet-production.toml` - Production-hardened configuration
   - RPC authentication enabled
   - Rate limiting configured
   - Resource limits set
   - Security settings optimized

### Scripts (4 files, all executable)
1. `scripts/install.sh` - Automated deployment script
   - System requirements validation
   - User and directory creation
   - Binary installation
   - Systemd service setup
   - Firewall configuration

2. `scripts/healthcheck.sh` - Health monitoring script
   - Service status
   - RPC endpoint check
   - Sync status
   - Peer connections
   - System resources
   - Metrics validation

3. `scripts/backup.sh` - Backup automation
   - Store backup (one consistent MDBX snapshot per store; `BACKUP_MODE=offline` or `online`)
   - Config backup
   - Backup layout verification
   - Retention policy (7 days)

4. `scripts/migration/migrate_from_csharp.sh` - Migration tool
   - C# node data analysis
   - Snapshot download
   - Migration guidance
   - Verification steps

### Containerization (2 files)
1. `Dockerfile` - Multi-stage production build
   - Rust 1.100.0 builder (`rust-toolchain.toml` pin)
   - Debian slim runtime
   - Security hardening
   - Health checks on the private health listener

2. `docker-compose.yml` - Complete stack
   - neo-node service
   - Prometheus monitoring
   - Alertmanager
   - Grafana dashboards
   - Volume management
   - Network isolation

### Monitoring (5 files)
1. `monitoring/prometheus.yml` - Metrics collection
   - 15s scrape interval
   - 30-day retention
   - Scrapes the node's `[telemetry.metrics]` listener
   - Loads `alerts.yml`

2. `monitoring/alerts.yml` - Alert rules routed to Alertmanager

3. `monitoring/neo-node-dashboard.json` - Grafana dashboard
   - Block height tracking
   - Transaction throughput
   - Peer connections
   - Resource utilization
   - Cache performance

4. `monitoring/grafana/datasources.yml` - Grafana datasource provisioning
5. `monitoring/grafana/dashboards.yml` - Grafana dashboard provisioning

### Binary (not included - requires build)
- `bin/neo-node` - Production binary
  - **Build Required**: See BUILD_NOTES.md
  - **Size**: about 27 MB (Linux x86_64, release profile, stripped)
  - **Features**: `full` feature set enabled

## Build Status

The binary is not committed to the repository. Build it on Linux (the
Dockerfile, recommended) or on Windows with the MSVC toolchain.

**Build Options** (see BUILD_NOTES.md):
1. Docker image (recommended, reproducible)
2. Native Linux build
3. Windows MSVC toolchain
4. CI/CD pipeline

## Deployment Prerequisites

### System Requirements
- **OS**: Linux (Ubuntu 22.04+, Debian 12+) or Windows Server 2022+
- **CPU**: 4+ cores (16+ recommended)
- **RAM**: 16GB minimum (64GB recommended)
- **Storage**: 500GB SSD minimum (2TB NVMe recommended)
- **Network**: 100 Mbps minimum (1 Gbps recommended)

### Software Dependencies
- Rust 1.100.0, pinned by `rust-toolchain.toml` (for building)
- C/C++ compiler (GCC 11+/Clang 15+ on Linux, MSVC 2022+ on Windows); `libmdbx` is compiled from source and linked statically
- OpenSSL 3.0+ (build headers)

## Configuration Highlights

### Security Features
- ✅ RPC localhost binding (127.0.0.1)
- ✅ Authentication required
- ✅ Rate limiting (100 req/s)
- ✅ CORS disabled
- ✅ Wallet methods disabled
- ✅ Systemd hardening enabled
- ⚠️ **ACTION REQUIRED**: Set RPC credentials

### Performance Optimizations
- Predictive prefetch enabled
- Tiered cache system (512MB tier3)
- Parallel processing (rayon)
- Optimized MDBX + StaticFiles storage engine
- 50,000 mempool capacity

### Network Configuration
- **P2P Port**: 10333 (public)
- **RPC Port**: 10332 (localhost only)
- **Health listener**: 8080 on loopback (`--health-port`; `/live`, `/healthz`, `/readyz`, `/metrics`)
- **Metrics listener**: 9090 (`[telemetry.metrics]`; published on 127.0.0.1 by docker-compose.yml)
- **Max Connections**: 100 peers
- **Seed Nodes**: seed1-5.neo.org

## Deployment Workflow

### Quick Start (Linux)
```bash
# 1. Build binary (on Linux or in Docker)
cargo build --profile production --features "full" --package neo-node
cp target/production/neo-node deployment/mainnet/bin/

# 2. Run installation
cd deployment/mainnet
sudo ./scripts/install.sh

# 3. Configure credentials
sudo nano /opt/neo-node/config/mainnet-production.toml
# Set username and password

# 4. Download snapshot (optional, faster)
sudo -u neo wget https://sync.ngd.network/mainnet-snapshot-latest.tar.gz
sudo -u neo tar -xzf mainnet-snapshot-latest.tar.gz -C /opt/neo-node/data/

# 5. Start node
sudo systemctl start neo-node

# 6. Monitor
sudo journalctl -u neo-node -f
./scripts/healthcheck.sh
```

### Docker Deployment

Prepare the [Compose environment and RPC files](README.md#docker-compose)
before starting. These commands use the existing `.env` and read-only files.

```bash
cd deployment/mainnet
docker compose config --quiet
docker compose up -d --build

# Verify
curl -fsS http://127.0.0.1:9090/live
docker compose ps

# Monitor
docker compose logs -f neo-node
```

## Post-Deployment Validation

### Critical Checks
- [ ] Service started successfully
- [ ] Blockchain syncing (check block height)
- [ ] Peer connections >10
- [ ] RPC endpoint responding
- [ ] Metrics endpoint accessible
- [ ] No errors in logs
- [ ] Firewall rules applied
- [ ] Backups configured

### Performance Validation
- [ ] Block processing <1s
- [ ] RPC latency <50ms (p95)
- [ ] Memory usage stable <32GB
- [ ] CPU usage <80% average

## Maintenance Procedures

### Daily
- Monitor sync status
- Check peer connections
- Review error logs
- Verify disk space

### Weekly
- Run health check script
- Verify backup completion
- Review metrics dashboards
- Check for updates

### Monthly
- Security updates
- Performance review
- Capacity planning
- Backup restoration test

## Support Resources

### Documentation
- Full Manifest: `DEPLOYMENT_MANIFEST.md`
- Quick Reference: `README.md`
- Build Guide: `BUILD_NOTES.md`
- Security: `docs/SECURITY_CHECKLIST.md`

### External Resources
- Repository: https://github.com/r3e-network/neo-rs
- Documentation: https://docs.rs/neo-rs
- Neo Network: https://neo.org

### Contact
- Maintainer: R3E Network <jimmy@r3e.network>
- License: MIT

## Package Integrity

### Checksums (to be generated after binary build)
```bash
# Generate checksums
cd deployment/mainnet
find . -type f -exec sha256sum {} \; > CHECKSUMS.sha256
```

### Verification
```bash
# Verify package integrity
sha256sum -c CHECKSUMS.sha256
```

## Known Limitations

### Build Notes
- ✅ Use Linux (Docker/GCC/Clang) or Windows MSVC toolchain with pinned Rust `1.100.0`

### Runtime Considerations
- Initial sync: 2-3 days from genesis (use snapshot instead)
- Memory usage: Can peak at 32GB during initial sync
- Disk I/O: Heavy during sync, requires SSD with high IOPS

### Feature Status
- ✅ Full node functionality
- ✅ RPC server
- ✅ State service and MPT trie
- ✅ Prometheus metrics
- ⚠️ Oracle service (requires additional configuration)
- ⚠️ NeoFS integration (optional, requires NeoFS deployment)

## Version History
- v0.17.0 (2025-01-01): Initial mainnet deployment package

## Next Steps

1. **Build Binary**: Follow BUILD_NOTES.md to compile the production binary (or use the Docker image)
2. **Security Review**: Complete SECURITY_CHECKLIST.md
3. **Deploy**: Run install.sh and follow the deployment workflow
4. **Monitor**: `docker compose up -d` starts Prometheus, Alertmanager and Grafana with the dashboards and alerts provisioned
5. **Backup**: Configure automated backups
6. **Test**: Validate all functionality before mainnet launch

---

**Package Status**: Ready for deployment (pending binary build)  
**Maintainer**: R3E Network  
