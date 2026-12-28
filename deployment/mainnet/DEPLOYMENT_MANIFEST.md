# Neo N3 MainNet deployment manifest

Use [Build notes](BUILD_NOTES.md) to prepare an installer or image. Choose
one of the [startup procedures](README.md) for this host. These examples
share P2P port 10333 and RPC port 10332, so do not run both unchanged
on one host. The [package manifest](PACKAGE_MANIFEST.md) lists the inputs.

## Runtime locations

| Item | Native systemd installation | MainNet Compose service |
| --- | --- | --- |
| Process | `neo-node.service`, account `neo` | `neo-node`, UID/GID 10001 |
| Working directory | `/opt/neo-node` | `/opt/neo-node` inside the container |
| Binary | `bin/neo-node` | `bin/neo-node` |
| Network | MainNet, magic `0x334F454E` | Same |
| Profile | `config/config.toml` | Built-in MainNet with Compose overrides |
| Ledger | `data/mainnet` | `data/mainnet` on the named data volume |
| P2P | TCP 10333 | Host TCP 10333 |
| RPC | HTTP on 127.0.0.1:10332 with the public example | HTTPS on host 127.0.0.1:10332 with Basic auth |
| Health and metrics | 127.0.0.1:8080 | Host 127.0.0.1:9090 and `neo-node:9090` on the metrics network |
| Logs | `journalctl -u neo-node` | `docker compose logs neo-node` |

The standalone MainNet image defaults to loopback health port 8080. Compose
overrides its full argument list and its health check. For the separate
root image see [container defaults](../../docs/DEPLOYMENT.md#basic-docker-run).

The standard release build includes `full,ai-first,tee` on Linux. Choose
the role and listeners at runtime. The examples start an ordinary N3 node.
Adding `--web`, `--agent` or `--explorer` enables only that listener.
See [role profiles](../../docs/NODE_ROLES.md) for a signing service,
exchange gateway or archive.

## First boot and migration

1. Review the actual paths, storage capacity, service account, RPC credentials
   and [checklist](docs/SECURITY_CHECKLIST.md). Use separate ledger and plugin
   paths for every writer. Keep a verified backup before replacing a node.
2. Choose the [history to retain](../../docs/fast-sync.md#choose-a-source).
   A fresh MainNet store normally uses the signed NCSP catalog. Compact
   packages can omit transaction bodies, witnesses and older logs.
   For replay from genesis, configure the required indexes before first start,
   disable automatic fast sync and omit explicit imports and download requests.
3. For a cold replacement, follow [v4 staging](../../docs/fast-sync.md#stage-a-cold-replacement).
   Use the eventual working directory, store paths and enabled indexes.
   Remove the fixed package path or URL before installing a supervised service.
   Preserve signing records outside the restore and isolate the previous signer.
4. For a C# node, keep the original store separate. The optional helper
   below recognizes a `Data_LevelDB_*` directory, may stop the `neo-cli`
   unit after confirmation and backs up the supplied directory. Check all
   writers have stopped first. Choose a new `BACKUP_DIR` outside both
   stores with enough free space. The script creates it with private
   permissions before checking the service. The helper prints a plan. It leaves the Neo-RS profile, ledger
   and wallets alone. For portable block packages see
   [ACC replay](../../docs/fast-sync.md).

```bash
sudo env CSHARP_DATA_DIR=/srv/neo-cli/chain \
  bash scripts/migration/migrate_from_csharp.sh
```

## Acceptance and monitoring

Run the matching command while the node is importing. From the Compose
directory, use the second command for a containerized deployment.

```bash
sudo -u neo /opt/neo-node/bin/neo-node sync-status --storage /opt/neo-node/data/mainnet
docker compose exec -T neo-node /opt/neo-node/bin/neo-node sync-status --storage /opt/neo-node/data/mainnet
```

- Check the sample age and phase. An HTTP listener may still be pending
  during import. Verify `/live` and `/readyz` separately after it opens.
- Confirm `getversion` reports `protocol.network = 860833102` and check
  that `getblockcount - 1` advances. Compare the block hash and state root
  with an independent MainNet reference at a common height.
- Verify receipt queries and historical proof availability for any ranges
  required by your applications. Readiness alone cannot establish coverage.
- Compose scrapes every 15 seconds and keeps 30 days of metrics. Inspect
  Prometheus targets and alerts on host port 9091 and Grafana on 3000.
  Configure an Alertmanager separately for notifications. For native
  deployment use a local scraper on port 8080 or adapt the target and network.

## Maintenance

Use the [operations runbook](../../docs/OPERATIONS.md) and
[upgrade guide](../../docs/UPGRADE_GUIDE.md). Keep space for the ledger,
plugin stores, download cache, backups and a staged restore. Verify
`neo-node db verify-backup BACKUP/data` and rehearse the
[restore](../../docs/DEPLOYMENT.md#restore-from-backup) on separate storage
before an upgrade. Replacing a binary or container does not roll back a
database. Preserve the latest signing history even when restoring older data.
