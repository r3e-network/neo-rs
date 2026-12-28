# MainNet deployment checklist

Use this with the [runtime manifest](../DEPLOYMENT_MANIFEST.md). Record the
checks made on the target host. A template alone cannot establish the deployed
configuration.

## Before starting

- [ ] Identify the build with `neo-node --version` and verify the expected
  release archive or image digest. Source builds use `--release --locked`.
  The workspace release profile enables fat LTO, one codegen unit, panic
  unwinding and `strip = "none"`.
- [ ] Verify the actual service command and account. The native installer
  writes `/etc/systemd/system/neo-node.service` for `neo:neo` and enables
  it at boot. Inspect the unit before starting it. The Compose image runs
  as UID/GID 10001.
- [ ] Check the ledger and plugin directories, filesystem ownership and
  available space. The installer uses mode 0700 for data, logs and backups.
  Root owns the executable. The configuration directory and
  `/opt/neo-node/config/config.toml` belong to `root:neo` with modes
  0750 and 0640 respectively. Check membership of this dedicated group.
- [ ] Confirm that the MainNet profile, fast-sync choice and retained history
  meet the application's requirements. Use the service account for
  [configuration preflight](../README.md#native-deployment-steps).
- [ ] Check which ports are published. P2P uses TCP 10333. Restrict access to
  RPC and the unauthenticated health and metrics listener. Verify firewall
  rules after installation. The installer can add a rule for P2P.
- [ ] Configure both RPC credentials when authentication is required.
  The public example permits unauthenticated loopback access. Review CORS,
  request limits and disabled methods in the actual profile. Consult the
  [RPC guide](../../../docs/RPC_HARDENING.md) before changing the bind address.
- [ ] For [Compose](../README.md#docker-compose), use the RPC password file and
  a server PEM readable by the container account. Verify the client trusts
  the certificate issuer and that the address matches the certificate.
  Keep the Grafana password, RPC files and local `.env` outside source control.
- [ ] Verify Web, Agent and explorer listeners are enabled only where intended.
  Use distinct credentials for the [administration console](../../../docs/admin-console.md)
  and [Agent](../../../docs/AGENT_GUIDE.md). Keep the console policy private
  and back it up separately.
- [ ] For signing roles, check the expected account, role and signing history.
  Preserve dBFT recovery and watermark files separately. Fence the previous
  signer before replacement. See the [validator checklist](../../../docs/UPGRADE_GUIDE.md#consensus-validator-upgrade-checklist).

## After starting

- [ ] Check liveness and readiness separately, including the sample age,
  role and index state where available. Confirm the node is making progress.
- [ ] Confirm monitoring can scrape the intended target. Route alerts to
  your on-call system. The MainNet stack alone displays alerts in Prometheus.
- [ ] Verify logging, retention and access to logs and backups. The native
  unit uses the journal. The Compose service uses Docker's rotating JSON log.
- [ ] Check [backup and restore](../../../docs/DEPLOYMENT.md#backuprestore)
  with the service account. Verify checksums, the network and all store paths,
  including any stores outside the ledger directory. Protect configuration
  copies and practice restoring in isolation.
- [ ] Record the upgrade and rollback procedure, service owners and escalation
  contacts. Recheck these items when changing network, role or release.
