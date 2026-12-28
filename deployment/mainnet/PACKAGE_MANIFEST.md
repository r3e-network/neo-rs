# Neo N3 MainNet package manifest

The source tree provides an optional MainNet deployment. The [native release
archive](../../README.native.md) and the [root container](../../docs/DEPLOYMENT.md#docker-deployment)
have separate layouts. Check the actual binary with `neo-node --version`.

## Source tree

| Path relative to this directory | Purpose |
| --- | --- |
| [README.md](README.md) | Native and Compose startup |
| [BUILD_NOTES.md](BUILD_NOTES.md) | Build commands and an optional private Linux installer bundle |
| [DEPLOYMENT_MANIFEST.md](DEPLOYMENT_MANIFEST.md) | Runtime paths, bootstrap choices and acceptance checks |
| [docs/SECURITY_CHECKLIST.md](docs/SECURITY_CHECKLIST.md) | Operator checklist |
| [Dockerfile](Dockerfile) | MainNet image built with the repository root as context |
| [docker-compose.yml](docker-compose.yml), [.env.example](.env.example) | MainNet node, Prometheus and Grafana |
| [monitoring/prometheus.yml](monitoring/prometheus.yml), [monitoring/alerts.yml](monitoring/alerts.yml) | Scrape target and alert rules |
| [monitoring/neo-node-dashboard.json](monitoring/neo-node-dashboard.json), [datasource](monitoring/grafana/datasources.yml), [dashboard provider](monitoring/grafana/dashboards.yml) | Grafana provisioning |
| [scripts/install.sh](scripts/install.sh) | Linux user, directories, binary, profile, systemd unit and P2P firewall rule |
| [scripts/healthcheck.sh](scripts/healthcheck.sh) | Native service and local endpoint diagnostics |
| [scripts/backup.sh](scripts/backup.sh) | Store checkpoints and a configuration copy |
| [scripts/migration/migrate_from_csharp.sh](scripts/migration/migrate_from_csharp.sh) | Optional C# LevelDB backup and bootstrap plan |

## Locally supplied files

- The installer expects `bin/neo-node`. Build it or supply an independently
  verified matching Linux binary. Invoke the shell scripts with Bash from
  this directory.
- For a fresh native install, optionally supply `config/config.toml` here.
  Otherwise the installer copies [the workspace example](../../config/config.example.toml)
  when available, or generates a full-node template with `neo-node init --role full`.
  A nonempty `/opt/neo-node` or existing service stops installation before
  the script changes the account, files or service.
- Compose reads the settings in [README.md](README.md#docker-compose). Provide
  the RPC password and PEM on the Docker host, outside the build context.
  Keep `.env`, credentials, data volumes and backups out of the distributable files.
- For online backup, run from a checkout with the matching
  [console helper](../../scripts/backup-rocksdb.sh). Restore with the native
  `db restore` command or [restore script](../../scripts/restore-backup.sh)
  after verification. See [restore instructions](../../docs/DEPLOYMENT.md#restore-from-backup).

Historical deployment instructions may refer to `config/mainnet-production.toml`
or `config/mainnet-docker.toml`. Check the actual service arguments before
upgrading. The installer uses `config/config.toml` and this Compose stack passes
its configuration through arguments, environment and read-only mounts.
